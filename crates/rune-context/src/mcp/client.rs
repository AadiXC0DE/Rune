//! The MCP client: transports, lifecycle, and the tool surface.
//!
//! A client holds one session per configured server. A server that cannot be
//! reached is marked failed without failing its siblings, unless it is declared
//! required, in which case connecting fails as a whole and the children already
//! started are stopped. An automatic reconnect is counted against the server's
//! restart limit and the count is visible in the status report. The limit bounds
//! reconnects in a row: a call that succeeds restores it.
//!
//! A server that stops between calls is reconnected by the next call: a stdio
//! child that has exited is restarted before the call is sent, and a call that
//! never reached the server is sent again on a new session. A call the server
//! did receive is never sent twice, so a tool cannot run twice. A server that is
//! gone, its command not found or its URL answering 404 or 410 on connect, is
//! marked unavailable for the rest of the session and its calls fail at once.
//!
//! With a cache directory, each listing is written to disk, and a server that
//! has not answered at startup offers its cached tools until it does.
//!
//! A host connects its servers all at once with `connect_all`, which returns
//! when each has answered or failed, or with `start`, which returns at once and
//! lets a call wait for the one server it needs.
//!
//! A call borrows its server: the entry leaves the shared state while the call
//! runs, so a call that takes minutes holds up neither other servers nor what is
//! asked about this one. A call answered with a job borrows it for each look at
//! the job, and other calls to the same server run in between.
//!
//! Two kinds of servers are spoken to. The older ones begin with a handshake. The
//! others know none: each request says all there is to know. A handshake is what
//! a server is offered first, because the older kind may leave anything else
//! unanswered, and a start would wait for that in vain. One that refuses it is
//! asked whether it is of the other kind, which is remembered between sessions,
//! so that later starts begin with the listing itself.
//!
//! Two rules keep a broken server from taking the session down with it. Every
//! operation is bounded, so a hung server cannot hold a turn open: a report of
//! progress starts the wait anew, and only up to a limit for the whole call. And a
//! credential whose expiry is unknown is treated as valid: the server answers
//! with a rejection if it disagrees, and only that answer triggers a reconnect.

use std::io::{BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use camino::{Utf8Path, Utf8PathBuf};
use serde_json::{Value, json};

use rune_core::SortedMap;
use rune_core::budget::{BudgetSet, LimitName};
use rune_core::channel::{Receiver, RecvTimeoutError, Sender};
use rune_core::error::{ErrorCode, Result, RuneError};

use crate::mcp::cache;
use crate::mcp::config::{ServerConfig, Transport};
#[cfg(not(target_family = "wasm"))]
use crate::mcp::http_transport::HangUp;
use crate::mcp::progress::{self, Reporter};
use crate::mcp::protocol::{self, Incoming, MAX_FRAME_BYTES, RpcError, STATELESS_VERSION};
use crate::mcp::schema::{ProjectedTool, Projection, project_page};
use crate::mcp::stateless::{self, Sign};

/// Method names, kept here so a typo is a compile error rather than a
/// server-side `method not found`.
const INITIALIZE: &str = "initialize";
const INITIALIZED: &str = "notifications/initialized";
const TOOLS_LIST: &str = "tools/list";
const TOOLS_CALL: &str = "tools/call";

/// Asks for the state of a job, for its result, and for its end.
const TASKS_GET: &str = "tasks/get";
const TASKS_RESULT: &str = "tasks/result";
const TASKS_CANCEL: &str = "tasks/cancel";

/// Answers what a job asks, where there is no handshake.
const TASKS_UPDATE: &str = "tasks/update";

/// The only revision with jobs in it. The next one took them out again, for an
/// extension that this revision does not know.
const JOBS_VERSION: &str = "2025-11-25";

/// Notification that a request is given up.
const CANCELLED: &str = "notifications/cancelled";

/// Client name reported at initialization.
const CLIENT_NAME: &str = "rune";

/// JSON-RPC code a server uses to report a rejected or expired credential.
///
/// The MCP revisions this client speaks have no other way to say it: the
/// transport-level 401 exists only on an HTTP transport.
const UNAUTHORIZED_CODE: i64 = -32001;

/// Bytes read from a pipe in one call.
const CHUNK_BYTES: usize = 8 * 1024;

/// How long a server that printed a broken message is still waited for. The line
/// may have been its answer, and then no other comes.
const BROKEN_ANSWER: Duration = Duration::from_secs(2);

/// Time a terminated child is given to exit before it is killed outright.
const TERMINATE_GRACE: Duration = Duration::from_millis(500);

/// Time between checks while waiting for a child to exit.
const POLL_INTERVAL: Duration = Duration::from_millis(5);

/// Time a shutdown waits for processes that were still starting to be ended.
const STARTING_GRACE: Duration = Duration::from_secs(3);

/// Time between cancellation checks during a stdio tool call.
const CANCELLATION_POLL: Duration = Duration::from_millis(25);

/// Longest a remote server is given to take note of a call that is given up.
#[cfg(not(target_family = "wasm"))]
const CANCEL_NOTICE: Duration = Duration::from_secs(5);

/// Longest a local server is given to take note of a call that is given up,
/// before it is ended.
const LAST_WORD: Duration = Duration::from_millis(250);

/// Longest a server is given to end a job, and to answer a look at one that is
/// stopped meanwhile.
const JOB_GRACE: Duration = Duration::from_secs(1);

/// Longest until the first look at a job: many are done at once, and the
/// interval a server asks for is meant for those that are not.
const FIRST_LOOK: Duration = Duration::from_secs(1);

/// Longest a server that refused a handshake is waited for when it is asked
/// whether it needs none. It has just answered, so it is up.
const DISCOVERY: Duration = Duration::from_secs(5);

/// Most often a server may ask for something before it runs one call.
const MOST_QUESTIONS: usize = 8;

/// How much longer a connection lasts than the wait for it, so that the wait
/// ends first and says why.
#[cfg(not(target_family = "wasm"))]
const MARGIN: Duration = Duration::from_secs(5);

/// Longest one call is given, where a setting asks for no bound.
const LONGEST: Duration = Duration::from_hours(8760);

/// What a stdio server's startup error observes when its program is missing.
const COMMAND_NOT_FOUND: &str = "command not found";

fn check_cancelled(cancelled: Option<&dyn Fn() -> bool>) -> Result<()> {
    if cancelled.is_some_and(|cancelled| cancelled()) {
        return Err(RuneError::new(
            ErrorCode::Cancelled,
            "the mcp call was cancelled",
        ));
    }
    Ok(())
}

/// How long one request is waited for.
#[derive(Clone, Copy)]
struct Patience {
    /// Longest the server may say nothing of it.
    silence: Duration,
    /// Longest it may take in all, however much is said of it.
    limit: Duration,
}

impl Patience {
    /// The same wait whatever the server says.
    const fn fixed(timeout: Duration) -> Self {
        Self {
            silence: timeout,
            limit: timeout,
        }
    }
}

/// When a request that was sent is given up.
struct Clock {
    patience: Patience,
    limit: Option<Instant>,
    deadline: Option<Instant>,
}

impl Clock {
    fn start(patience: Patience) -> Self {
        let mut clock = Self {
            patience,
            limit: Instant::now().checked_add(patience.limit),
            deadline: None,
        };
        clock.heard();
        clock
    }

    /// Starts the wait anew, within the limit: the server is at work.
    fn heard(&mut self) {
        let silence = Instant::now().checked_add(self.patience.silence);
        self.deadline = match (silence, self.limit) {
            (Some(silence), Some(limit)) => Some(silence.min(limit)),
            (silence, limit) => silence.or(limit),
        };
    }

    fn left(&self) -> Duration {
        remaining(self.deadline)
    }

    /// Why the request was given up.
    fn error(&self, server: &str, method: &str) -> RuneError {
        let Patience { silence, limit } = self.patience;
        if limit > silence && remaining(self.limit).is_zero() {
            too_long(
                &format!("server `{server}` was still at work on `{method}`"),
                limit,
            )
        } else {
            timeout_error(server, method, silence)
        }
    }
}

/// A tool call the server answered with a job.
struct Job {
    server: String,
    tool: String,
    id: String,
    /// Whether a process of ours runs it, which takes it along when it ends.
    local: bool,
    /// The session of the server that started it.
    session: u64,
    /// Whether its server takes no handshake, whose jobs say by themselves how
    /// they ended.
    stateless: bool,
    patience: Patience,
    limit: Option<Instant>,
}

impl Job {
    fn deadline_passed(&self) -> bool {
        remaining(self.limit).is_zero()
    }

    /// The error for a job nobody can say anything about any more.
    fn lost(&self, why: &str) -> RuneError {
        RuneError::new(
            ErrorCode::TransportFailure,
            format!(
                "server `{}` lost the job it was running for `{}`: {why}",
                self.server, self.tool
            ),
        )
        .with_hint("part of the work may be done; look before running it again")
    }
}

/// Programs that deliver a signal to a process group, tried in order.
#[cfg(unix)]
const KILL_PROGRAMS: [&str; 2] = ["/bin/kill", "kill"];

/// What a server contributed, or why it did not.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Failure {
    /// Server that failed.
    pub server: String,
    /// Why it failed.
    pub error: RuneError,
}

/// Told of each server that [`Client::start`] could not connect, with the state
/// it was left in, before any call waiting for that server goes on. It runs
/// while the client is locked, so it must not call the client.
pub type OnFailure = Arc<dyn Fn(&Failure, &ServerStatus) + Send + Sync>;

/// The outcome of connecting a set of servers.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct ConnectReport {
    /// Names of the servers that are connected.
    pub connected: Vec<String>,
    /// Servers that did not connect, with the reason.
    pub failed: Vec<Failure>,
}

impl ConnectReport {
    /// Returns true when every configured server connected.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.failed.is_empty()
    }
}

/// A server, as reported by status output.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ServerStatus {
    /// Configured name.
    pub name: String,
    /// Transport kind.
    pub transport: &'static str,
    /// Whether the server is connected right now.
    pub connected: bool,
    /// Revision negotiated at initialization.
    pub protocol_version: Option<String>,
    /// Tools the server contributed.
    pub tools: usize,
    /// Entries the server sent that could not be projected.
    pub warnings: Vec<String>,
    /// Automatic reconnects already spent.
    pub restarts: u32,
    /// Credential expiry the server reported, absent when it reported none.
    pub credential_expires_at_ms: Option<u64>,
    /// Why the server is not connected, when it is not.
    pub last_error: Option<String>,
    /// Whether the tools come from the cache because the server has not
    /// answered in this session.
    pub cached: bool,
    /// Whether the server is gone for the rest of the session.
    pub unavailable: bool,
    /// Whether the server is still starting.
    pub starting: bool,
    /// Whether the server refused to connect without a login.
    pub needs_login: bool,
}

/// The result of one tool call.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct CallOutcome {
    /// Server that ran the tool.
    pub server: String,
    /// Tool name the server knows.
    pub tool: String,
    /// Whether the server reported the call as a failed result.
    pub is_error: bool,
    /// Content blocks the server returned.
    pub content: Value,
    /// Text of the content blocks, bounded by `max_tool_result_bytes`.
    pub text: String,
    /// True when `text` was cut to fit.
    pub truncated: bool,
    /// Images among the content blocks, in order.
    pub images: Vec<ResultImage>,
}

/// An image a tool returned, as the server sent it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ResultImage {
    /// Media type the server named.
    pub media_type: String,
    /// The bytes in base64.
    pub data: String,
}

/// Connects to MCP servers and dispatches their tools.
///
/// This client has no offline policy. A host must exclude remote servers before
/// calling `connect_all` when offline. Stdio children are spawned without the
/// shell sandbox, so their own network traffic requires host-supplied isolation.
#[derive(Debug)]
pub struct Client {
    limits: BudgetSet,
    variables: Arc<dyn Variables>,
    state: Mutex<State>,
    /// Servers connected, recorded whenever a connection changes, so a count
    /// can be read while a tool call holds the state.
    connected: AtomicUsize,
    /// Servers configured and enabled.
    configured: AtomicUsize,
    /// Signalled when a server has finished starting.
    started: Condvar,
}

/// Resolves the environment values a transport's credentials come from.
///
/// Credential values are read through this rather than from the process
/// directly, so a caller can supply a fixed set and a test never has to mutate
/// process-wide state.
pub trait Variables: Send + Sync + std::fmt::Debug {
    /// Returns the value of an environment variable, if it is set.
    fn value(&self, name: &str) -> Option<String>;
}

/// Supplies an HTTP server's bearer token and replaces one it rejected.
pub trait Authorizer: Send + Sync + std::fmt::Debug {
    /// The token to send, when one is stored.
    fn token(&self) -> Option<String>;
    /// Obtains a new token after a rejection; false when none could be had.
    fn refresh(&self) -> bool;
}

/// Reads variables from the process environment.
#[derive(Clone, Copy, Debug, Default)]
pub struct ProcessEnvironment;

impl Variables for ProcessEnvironment {
    fn value(&self, name: &str) -> Option<String> {
        std::env::var(name).ok()
    }
}

/// A fixed set of variable values.
#[derive(Clone, Debug, Default)]
pub struct FixedEnvironment(SortedMap<String, String>);

impl FixedEnvironment {
    /// Builds a set from name and value pairs.
    #[must_use]
    pub fn new(pairs: impl IntoIterator<Item = (String, String)>) -> Self {
        Self(pairs.into_iter().collect())
    }
}

impl Variables for FixedEnvironment {
    fn value(&self, name: &str) -> Option<String> {
        self.0.get(name).cloned()
    }
}

#[derive(Debug, Default)]
struct State {
    servers: Vec<ServerEntry>,
    shutdown: bool,
    /// Tool names each restricted server may expose, by server name.
    allow: SortedMap<String, Vec<String>>,
    /// Servers whose tools are refused without contacting them.
    disabled: rune_core::SortedSet<String>,
    /// Bearer token sources, by server name.
    authorizers: SortedMap<String, Arc<dyn Authorizer>>,
    /// Where tool listings are kept between sessions.
    cache: Option<Utf8PathBuf>,
    /// Set to end the servers that are still starting.
    stop: Arc<AtomicBool>,
}

impl State {
    /// A fresh entry with the server's allow list, token source and cache.
    fn entry(&self, config: ServerConfig) -> ServerEntry {
        let mut entry = ServerEntry::new(config);
        entry.allow = self.allow.get(&entry.config.name).cloned();
        entry.authorizer = self.authorizers.get(&entry.config.name).cloned();
        entry.cache.clone_from(&self.cache);
        entry
    }
}

/// One configured server and its live session.
#[derive(Debug)]
struct ServerEntry {
    config: ServerConfig,
    /// Tool names to keep from the listing; `None` keeps every tool.
    allow: Option<Vec<String>>,
    /// Where an HTTP server's bearer token comes from.
    authorizer: Option<Arc<dyn Authorizer>>,
    session: Option<Session>,
    /// How many sessions were opened, which tells this one from the last.
    sessions: u64,
    tools: Arc<Vec<ProjectedTool>>,
    /// The server's names of the tools it runs as jobs, in this session.
    jobs: Vec<String>,
    /// Whether it takes a request to end a job.
    ends_jobs: bool,
    /// Whether it proved to take no handshake.
    stateless: bool,
    warnings: Vec<String>,
    protocol_version: Option<String>,
    credential_expires_at_ms: Option<u64>,
    restarts: u32,
    /// Reconnects since the last successful call, held to the restart limit.
    streak: u32,
    last_error: Option<String>,
    /// The code of the failure in `last_error`.
    last_code: Option<ErrorCode>,
    /// Where this server's listing is kept between sessions.
    cache: Option<Utf8PathBuf>,
    /// Whether `tools` came from the cache rather than from the server.
    cached: bool,
    /// Why the server is gone for the rest of the session, once it is.
    gone: Option<String>,
    /// Whether the last call failed before the server received it.
    unsent: bool,
    /// Whether another thread is still connecting this server. The entry then
    /// holds only what is known without it.
    starting: bool,
    /// Ends a startup in progress when set.
    stop: Option<Arc<AtomicBool>>,
    /// What the server was like when a call borrowed it. The entry then only
    /// keeps its place.
    lent: Option<Box<ServerStatus>>,
}

/// Puts a borrowed server back, however the call that had it ended.
struct Loan<'a> {
    client: &'a Client,
    entry: Option<ServerEntry>,
}

impl Drop for Loan<'_> {
    fn drop(&mut self) {
        let Some(mut entry) = self.entry.take() else {
            return;
        };
        let mut state = self
            .client
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if state.shutdown {
            entry.close();
        }
        // Without a place it was replaced meanwhile, and ends here.
        if let Some(place) = state
            .servers
            .iter_mut()
            .find(|place| place.lent.is_some() && place.config.name == entry.config.name)
        {
            *place = entry;
        }
        self.client.record_counts(&state);
        drop(state);
        self.client.started.notify_all();
    }
}

/// Why a local server that ended by itself is not connected.
pub const ENDED: &str = "it ended by itself; the next call starts it again";

impl Client {
    /// Builds a client whose bounds come from a limit set.
    #[must_use]
    pub fn new(limits: &BudgetSet) -> Self {
        Self::with_variables(limits, Arc::new(ProcessEnvironment))
    }

    /// Builds a client that resolves credential variables through `variables`.
    #[must_use]
    pub fn with_variables(limits: &BudgetSet, variables: Arc<dyn Variables>) -> Self {
        Self {
            limits: limits.clone(),
            variables,
            state: Mutex::new(State::default()),
            connected: AtomicUsize::new(0),
            configured: AtomicUsize::new(0),
            started: Condvar::new(),
        }
    }

    /// Returns the servers connected and the servers configured, without
    /// waiting for a call in progress.
    #[must_use]
    pub fn server_count(&self) -> (usize, usize) {
        (
            self.connected.load(Ordering::Relaxed),
            self.configured.load(Ordering::Relaxed),
        )
    }

    /// Records the connection counts of a state.
    fn record_counts(&self, state: &State) {
        let connected = state
            .servers
            .iter()
            .filter(|entry| match &entry.lent {
                Some(status) => status.connected,
                None => entry.session.is_some(),
            })
            .count();
        self.connected.store(connected, Ordering::Relaxed);
        self.configured
            .store(state.servers.len(), Ordering::Relaxed);
    }

    /// Limits the tools a server exposes to `tools`, applied at its next
    /// connection. A listed name the server does not offer is a warning.
    pub fn restrict_tools(&self, server: &str, tools: Vec<String>) {
        if let Ok(mut state) = self.state.lock() {
            state.allow.insert(server.to_owned(), tools);
        }
    }

    /// Sends the bearer token `authorizer` supplies to an HTTP server, from its
    /// next connection on.
    pub fn authorize_with(&self, server: &str, authorizer: Arc<dyn Authorizer>) {
        if let Ok(mut state) = self.state.lock() {
            state.authorizers.insert(server.to_owned(), authorizer);
        }
    }

    /// Keeps each server's tool listing in `directory`, and offers a server's
    /// cached tools while it has not answered. Applies from the next connection.
    pub fn cache_tools_in(&self, directory: Utf8PathBuf) {
        if let Ok(mut state) = self.state.lock() {
            state.cache = Some(directory);
        }
    }

    /// Notices the local servers that ended by themselves since the last look, and
    /// names them. Nothing is looked at while a server is being connected.
    pub fn look_for_ended(&self) -> Vec<String> {
        let Ok(mut state) = self.state.try_lock() else {
            return Vec::new();
        };
        let mut ended = Vec::new();
        for entry in &mut state.servers {
            if entry.exited() {
                entry.disconnect();
                entry.record_failure(&RuneError::new(ErrorCode::TransportFailure, ENDED));
                ended.push(entry.config.name.clone());
            }
        }
        if !ended.is_empty() {
            self.record_counts(&state);
        }
        ended
    }

    /// Refuses every later call to one server's tools without contacting it.
    pub fn disable(&self, server: &str) {
        if let Ok(mut state) = self.state.lock() {
            state.disabled.insert(server.to_owned());
        }
    }

    /// Whether calls to a server's tools are refused.
    #[must_use]
    pub fn is_disabled(&self, server: &str) -> bool {
        self.state
            .lock()
            .is_ok_and(|state| state.disabled.contains(server))
    }

    /// Takes in one more server, which [`Client::reconnect`] or the first call connects.
    pub fn add(&self, config: ServerConfig) -> Result<()> {
        let mut state = self.lock()?;
        if !state
            .servers
            .iter()
            .any(|entry| entry.config.name == config.name)
        {
            let entry = state.entry(config);
            state.servers.push(entry);
        }
        self.record_counts(&state);
        Ok(())
    }

    /// Stops one server's session and connects it again, keeping its tool names.
    ///
    /// The other servers go on meanwhile, and a call to this one waits for it, as it
    /// does while one starts.
    pub fn reconnect(&self, server: &str) -> Result<()> {
        self.wait_started(Some(server), None, &|| false);
        let mut state = self.lock()?;
        if state.shutdown {
            return Err(RuneError::new(
                ErrorCode::InvalidState,
                "the mcp client has been shut down",
            ));
        }
        let index = state
            .servers
            .iter()
            .position(|entry| entry.config.name == server)
            .ok_or_else(|| {
                RuneError::new(
                    ErrorCode::NotFound,
                    format!("no MCP server named `{server}`"),
                )
            })?;
        let config = state.servers.get(index).map(|entry| entry.config.clone());
        let fresh = config.map(|config| (state.entry(config.clone()), state.entry(config)));
        let stop = Arc::clone(&state.stop);
        let (Some(entry), Some((mut place, mut connecting))) =
            (state.servers.get_mut(index), fresh)
        else {
            return Err(RuneError::new(
                ErrorCode::NotFound,
                format!("no MCP server named `{server}`"),
            ));
        };
        if entry.lent.is_some() {
            return Err(RuneError::new(
                ErrorCode::InvalidState,
                format!("MCP server {server} is running a call; reconnect it when that has ended"),
            ));
        }
        place.starting = true;
        place.tools = Arc::clone(&entry.tools);
        entry.close();
        // A job of the session that ends here is not taken for one of the next.
        connecting.sessions = entry.sessions;
        connecting.stop = Some(stop);
        *entry = place;
        self.record_counts(&state);
        drop(state);
        let result = Self::open_entry(&self.limits, &self.variables, &mut connecting);
        if let Err(error) = &result {
            connecting.offer_cached(&self.limits, error);
        }
        connecting.stop = None;
        let mut state = self.lock()?;
        if state.shutdown {
            connecting.close();
        }
        if let Some(place) = state
            .servers
            .iter_mut()
            .find(|place| place.starting && place.config.name == server)
        {
            *place = connecting;
        }
        self.record_counts(&state);
        drop(state);
        self.started.notify_all();
        result
    }

    /// Connects every enabled server supplied by the host, without an offline check.
    pub fn connect_all(&self, servers: &[ServerConfig]) -> Result<ConnectReport> {
        let mut state = self.lock()?;
        state.shutdown = false;
        state.stop = Arc::default();
        state.servers = servers
            .iter()
            .filter(|config| config.enabled)
            .map(|config| state.entry(config.clone()))
            .collect();
        let report = self.connect_state(&mut state);
        self.record_counts(&state);
        report
    }

    /// Starts connecting every enabled server and returns without waiting, each
    /// server on a thread of its own.
    ///
    /// A server offers its cached tools until it answers. A call to one waits
    /// for it to finish starting, and [`Client::wait_started`] waits for one or
    /// for all. Like [`Client::connect_all`], this makes no offline check.
    pub fn start(self: &Arc<Self>, servers: &[ServerConfig], failed: &OnFailure) -> Result<()> {
        let mut state = self.lock()?;
        let stop = Arc::new(AtomicBool::new(false));
        state.shutdown = false;
        state.stop = Arc::clone(&stop);
        let enabled = || servers.iter().filter(|config| config.enabled);
        let connecting: Vec<ServerEntry> = enabled()
            .map(|config| {
                let mut entry = state.entry(config.clone());
                entry.stop = Some(Arc::clone(&stop));
                entry
            })
            .collect();
        state.servers = enabled()
            .map(|config| {
                let mut entry = state.entry(config.clone());
                entry.starting = true;
                entry.load_cached(&self.limits);
                entry
            })
            .collect();
        self.record_counts(&state);
        drop(state);
        for mut entry in connecting {
            let config = entry.config.clone();
            let client = Arc::downgrade(self);
            let (limits, variables) = (self.limits.clone(), Arc::clone(&self.variables));
            let report = Arc::clone(failed);
            let spawned = std::thread::Builder::new()
                .name("rune-mcp-start".to_owned())
                .spawn(move || {
                    let result = Self::open_entry(&limits, &variables, &mut entry);
                    // With no client left there is nobody to serve: dropping
                    // the entry ends its process.
                    if let Some(client) = client.upgrade() {
                        client.finish_start(entry, result.err(), &report);
                    }
                });
            if let Err(error) = spawned {
                let mut entry = ServerEntry::new(config);
                let error = RuneError::from(error);
                entry.record_failure(&error);
                self.finish_start(entry, Some(error), failed);
            }
        }
        Ok(())
    }

    /// Puts a server that finished starting in the place kept for it.
    fn finish_start(&self, mut entry: ServerEntry, error: Option<RuneError>, failed: &OnFailure) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let shutdown = state.shutdown;
        if let Some(place) = state
            .servers
            .iter_mut()
            .find(|place| place.starting && place.config.name == entry.config.name)
        {
            entry.stop = None;
            if shutdown {
                entry.close();
            } else if let Some(error) = error {
                // Tools the host has already offered stay callable, so a call
                // tries the server again or says what is wrong with it.
                entry.tools = std::mem::take(&mut place.tools);
                entry.cached = !entry.tools.is_empty();
                // What a server that is gone listed once is not offered again.
                if entry.gone.is_some()
                    && let Some(directory) = &entry.cache
                {
                    let _ = std::fs::remove_file(cache::file(directory, &entry.config));
                }
                let failure = Failure {
                    server: entry.config.name.clone(),
                    error,
                };
                failed(&failure, &entry.status());
            }
            *place = entry;
        }
        self.record_counts(&state);
        drop(state);
        self.started.notify_all();
    }

    /// Whether a server that is still starting has no known tools yet.
    #[must_use]
    pub fn awaits_listing(&self) -> bool {
        self.state
            .lock()
            .is_ok_and(|state| state.servers.iter().any(ServerEntry::is_unlisted))
    }

    /// Waits for servers that are starting: for the one named, or without a
    /// name for every one whose tools are not known yet. Gives up after `limit`
    /// or once `cancelled` says so. Returns the awaited servers that failed,
    /// the one named also when it had failed before.
    pub fn wait_started(
        &self,
        server: Option<&str>,
        limit: Option<Duration>,
        cancelled: &dyn Fn() -> bool,
    ) -> Vec<Failure> {
        let deadline = limit.and_then(|limit| Instant::now().checked_add(limit));
        let Ok(mut state) = self.state.lock() else {
            return Vec::new();
        };
        let awaited: Vec<String> = state
            .servers
            .iter()
            .filter(|entry| match server {
                Some(server) => entry.config.name == server,
                None => entry.is_unlisted(),
            })
            .map(|entry| entry.config.name.clone())
            .collect();
        let of = |entry: &&ServerEntry| awaited.contains(&entry.config.name);
        while state.servers.iter().filter(of).any(|entry| entry.starting) {
            let left = deadline.map_or(CANCELLATION_POLL, |deadline| {
                remaining(Some(deadline)).min(CANCELLATION_POLL)
            });
            if left.is_zero() || cancelled() {
                break;
            }
            state = match self.started.wait_timeout(state, left) {
                Ok((state, _)) => state,
                Err(_) => return Vec::new(),
            };
        }
        state
            .servers
            .iter()
            .filter(of)
            .filter(|entry| !entry.starting && entry.session.is_none())
            .filter_map(|entry| {
                Some(Failure {
                    server: entry.config.name.clone(),
                    error: RuneError::new(entry.last_code?, entry.last_error.clone()?),
                })
            })
            .collect()
    }

    /// Returns every tool the connected servers expose.
    pub fn tools(&self) -> Vec<ProjectedTool> {
        self.state
            .lock()
            .map(|state| {
                state
                    .servers
                    .iter()
                    .flat_map(|entry| entry.tools.iter().cloned())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Returns one server's status, or `None` when it is not configured.
    pub fn server(&self, name: &str) -> Option<ServerStatus> {
        self.state.lock().ok().and_then(|state| {
            state
                .servers
                .iter()
                .find(|entry| entry.config.name == name)
                .map(ServerEntry::status)
        })
    }

    /// Returns every configured server's status.
    pub fn status(&self) -> Vec<ServerStatus> {
        self.state
            .lock()
            .map(|state| state.servers.iter().map(ServerEntry::status).collect())
            .unwrap_or_default()
    }

    /// Calls a tool by its projected name.
    pub fn call(&self, name: &str, arguments: &Value) -> Result<CallOutcome> {
        self.call_cancellable(name, arguments, &|| false)
    }

    /// Calls a tool, checking cancellation while waiting for the server.
    ///
    /// The server is told that the call is cancelled. A stdio server is then
    /// ended with all it started, so nothing goes on, and the next call starts it
    /// again. A remote server is no longer waited for.
    pub fn call_cancellable(
        &self,
        name: &str,
        arguments: &Value,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<CallOutcome> {
        self.call_followed(name, arguments, cancelled, &|_| {})
    }

    /// Calls a tool as [`Client::call_cancellable`] does, and passes on what the
    /// server says of the call while it runs: one short line at a time, a few in
    /// a second at most.
    ///
    /// The lines are the server's words, for a person to watch. A call that is
    /// reported on may take longer than the operation timeout, up to
    /// `mcp_call_limit_ms`. One that the server answers with a job is followed
    /// until the job ends, and its result returned. A cancelled job is ended at
    /// the server, which keeps running.
    pub fn call_followed(
        &self,
        name: &str,
        arguments: &Value,
        cancelled: &dyn Fn() -> bool,
        tell: &dyn Fn(&str),
    ) -> Result<CallOutcome> {
        let mut heard = Reporter::new(tell);
        let wanted = |entry: &ServerEntry| entry.tools.iter().any(|tool| tool.name == name);
        let found = self.borrow(&wanted, cancelled, |entry, cancelled| {
            let server = entry.config.name.clone();
            if self.is_disabled(&server) {
                return Err(RuneError::new(
                    ErrorCode::InvalidState,
                    format!("MCP server {server} is disabled for this session"),
                ));
            }
            let Some(tool) = entry
                .tools
                .iter()
                .find(|tool| tool.name == name)
                .map(|tool| tool.server_tool.clone())
            else {
                return Ok(None);
            };
            // The parameters are built once so a retry replays the exact call the
            // server rejected rather than one rebuilt from the same arguments.
            let params = json!({ "name": tool, "arguments": arguments });
            let answer = self.call_entry(entry, &params, cancelled, &mut heard)?;
            let patience = entry.patience(&self.limits);
            let version = entry.protocol_version.as_deref();
            let stateless = version == Some(STATELESS_VERSION);
            let job = if stateless {
                (progress::field(&answer, "resultType") == "task").then_some(&answer)
            } else {
                progress::job(&answer).filter(|_| version == Some(JOBS_VERSION))
            };
            let job = job.map(|state| {
                let job = Job {
                    server: server.clone(),
                    tool: tool.clone(),
                    id: progress::field(state, "taskId").to_owned(),
                    local: matches!(entry.config.transport, Transport::Stdio { .. }),
                    session: entry.sessions,
                    stateless,
                    patience,
                    limit: Instant::now().checked_add(patience.limit),
                };
                (job, state.clone())
            });
            Ok(Some((server, tool, answer, job)))
        })?;
        let Some((server, tool, mut answer, job)) = found.flatten() else {
            return Err(
                RuneError::new(ErrorCode::NotFound, format!("no mcp tool named `{name}`"))
                    .with_hint("list the tools again; a server may have restarted"),
            );
        };
        if let Some((job, state)) = job {
            answer = self.follow(&job, state, cancelled, &mut heard)?;
        }
        let limit = self.limits.get_usize(LimitName::MaxToolResultBytes);
        Ok(reduce_result(&server, &tool, &answer, limit))
    }

    /// Takes the first server that is `wanted` out of the shared state for
    /// `work`, and puts it back after. Waits while it is starting or another
    /// call has it. `work` is given a cancellation of its own, which ending the
    /// client sets too. `None` when no server is wanted.
    fn borrow<T>(
        &self,
        wanted: &dyn Fn(&ServerEntry) -> bool,
        cancelled: &dyn Fn() -> bool,
        work: impl FnOnce(&mut ServerEntry, &dyn Fn() -> bool) -> Result<T>,
    ) -> Result<Option<T>> {
        let mut state = self.lock()?;
        let place = loop {
            check_cancelled(Some(cancelled))?;
            if state.shutdown {
                return Err(RuneError::new(
                    ErrorCode::InvalidState,
                    "the mcp client has been shut down",
                ));
            }
            let mut places = state.servers.iter_mut();
            let Some(place) = places.find(|entry| wanted(entry)) else {
                return Ok(None);
            };
            if !place.starting && place.lent.is_none() {
                break place;
            }
            state = self
                .started
                .wait_timeout(state, CANCELLATION_POLL)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        };
        let keeps = place.stand_in();
        let mut loan = Loan {
            client: self,
            entry: Some(std::mem::replace(place, keeps)),
        };
        let stop = Arc::clone(&state.stop);
        drop(state);
        let cancelled = || cancelled() || stop.load(Ordering::SeqCst);
        match &mut loan.entry {
            Some(entry) => work(entry, &cancelled).map(Some),
            None => Ok(None),
        }
    }

    /// Follows a job until it ends and returns its result.
    fn follow(
        &self,
        job: &Job,
        mut state: Value,
        cancelled: &dyn Fn() -> bool,
        heard: &mut Reporter<'_>,
    ) -> Result<Value> {
        let mut said = String::new();
        let mut look = FIRST_LOOK;
        let mut failed = false;
        // Whether `state` is the answer to a look, and the questions answered.
        let mut looked = false;
        let mut answered: Vec<String> = Vec::new();
        // When the server last answered.
        let mut alive = Instant::now();
        let ended = 'job: loop {
            let status = progress::field(&state, "status");
            if matches!(status, "" | "cancelled") {
                return Err(job.lost(if status.is_empty() {
                    "it does not say how the job is"
                } else {
                    "the job was cancelled there"
                }));
            }
            let words = progress::clean(progress::field(&state, "statusMessage"));
            if words != said {
                heard.say(words.clone());
                said = words;
            }
            // Asking for the result of a job that waits for input is how its
            // server gets to ask for it.
            let waits = status == "input_required";
            let done = waits || matches!(status, "completed" | "failed");
            // Without a handshake a look says it all: how the job ended, or what
            // it asks. The answer to the call itself may leave that out.
            if job.stateless {
                if let Some(ending) = progress::ending(&state) {
                    return ending;
                }
                if looked && done && !waits {
                    return Err(job.lost("it says that the job has ended, but not how"));
                }
                match self.answer_job(job, &state, &mut answered, cancelled, heard) {
                    Ok(()) => {}
                    // It is still asked at the next look.
                    Err(error) if !job.local && is_passing(&error) => {}
                    Err(error) if is_passing(&error) => return Err(job.lost(error.message())),
                    Err(error) => break error,
                }
            }
            if !done || looked && job.stateless || failed {
                let pause = progress::interval(&state).min(look);
                let from = Instant::now();
                while from.elapsed() < pause && !job.deadline_passed() {
                    if let Err(error) = check_cancelled(Some(cancelled)) {
                        break 'job error;
                    }
                    heard.tick();
                    let left = pause.saturating_sub(from.elapsed());
                    std::thread::sleep(left.min(CANCELLATION_POLL));
                }
                look = Duration::MAX;
                if job.deadline_passed() {
                    let what = format!(
                        "the job server `{}` runs for `{}` was not done",
                        job.server, job.tool
                    );
                    break too_long(&what, job.patience.limit);
                }
            }
            let done = done && !job.stateless;
            let method = if done { TASKS_RESULT } else { TASKS_GET };
            failed = false;
            match self.ask_about(job, method, None, job.patience, cancelled, heard) {
                Ok(mut answer) if done => {
                    // Its server may leave out what the status says.
                    if status == "failed"
                        && let Some(answer) = answer.as_object_mut()
                    {
                        answer.insert("isError".to_owned(), Value::Bool(true));
                    }
                    return Ok(answer);
                }
                Ok(answer) => {
                    state = answer;
                    looked = true;
                    alive = Instant::now();
                }
                Err(error) if error.code() == ErrorCode::Cancelled => break error,
                // A remote server can be out of reach for a while, and its jobs go
                // on meanwhile.
                Err(error)
                    if !job.local
                        && is_passing(&error)
                        && alive.elapsed() < job.patience.silence =>
                {
                    failed = true;
                }
                Err(_) if waits && done => {
                    break RuneError::new(
                        ErrorCode::Unsupported,
                        format!(
                            "the job server `{}` runs for `{}` waits for input Rune cannot give",
                            job.server, job.tool
                        ),
                    );
                }
                // What the call itself failed with.
                Err(error) if done && !is_passing(&error) => return Err(error),
                Err(error) => return Err(job.lost(error.message())),
            }
        };
        self.end_job(job);
        Err(ended)
    }

    /// Answers what a job asks, each question once.
    fn answer_job(
        &self,
        job: &Job,
        state: &Value,
        answered: &mut Vec<String>,
        cancelled: &dyn Fn() -> bool,
        heard: &mut Reporter<'_>,
    ) -> Result<()> {
        let asked: serde_json::Map<String, Value> = state
            .get("inputRequests")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter(|(key, _)| !answered.contains(key))
            .map(|(key, question)| (key.clone(), question.clone()))
            .collect();
        if asked.is_empty() {
            return Ok(());
        }
        let keys: Vec<String> = asked.keys().cloned().collect();
        let asked = Value::Object(asked);
        self.ask_about(
            job,
            TASKS_UPDATE,
            Some(&asked),
            job.patience,
            cancelled,
            heard,
        )?;
        answered.extend(keys);
        Ok(())
    }

    /// Sends one request about a job to the server that runs it, with the answers
    /// to the `questions` of the job.
    fn ask_about(
        &self,
        job: &Job,
        method: &str,
        questions: Option<&Value>,
        patience: Patience,
        cancelled: &dyn Fn() -> bool,
        heard: &mut Reporter<'_>,
    ) -> Result<Value> {
        let wanted = |entry: &ServerEntry| entry.config.name == job.server;
        self.borrow(&wanted, cancelled, |entry, cancelled| {
            if job.local && (entry.sessions != job.session || entry.session.is_none()) {
                return Err(RuneError::new(
                    ErrorCode::TransportFailure,
                    "it was ended meanwhile",
                ));
            }
            if entry.session.is_none() {
                entry.reconnect_for_call(&self.limits, &self.variables)?;
            }
            // Giving up on a local server ends it, so it is left the time a
            // healthy one needs to answer.
            let asked = Instant::now();
            let cancelled = || asked.elapsed() > JOB_GRACE && cancelled();
            let mut params = json!({ "taskId": job.id });
            let Some(session) = entry.session.as_mut() else {
                return Err(unavailable(&job.server));
            };
            if let (Some(questions), Some(params)) = (questions, params.as_object_mut()) {
                params.insert(
                    "inputResponses".to_owned(),
                    session.answers(questions, &job.tool)?,
                );
            }
            session.exchange(method, &params, patience, &cancelled, heard)
        })?
        .ok_or_else(|| unavailable(&job.server))
    }

    /// Has the server end a job nobody waits for any more. A local server that
    /// cannot do so is ended itself.
    fn end_job(&self, job: &Job) {
        let from = Instant::now();
        let late = || from.elapsed() > JOB_GRACE;
        let wanted = |entry: &ServerEntry| entry.config.name == job.server;
        let ends = self.borrow(&wanted, &late, |entry, _| {
            if !entry.ends_jobs && entry.sessions == job.session {
                entry.end_local();
            }
            Ok(entry.ends_jobs)
        });
        if matches!(ends, Ok(Some(true))) {
            let quiet = |_: &str| {};
            let _ = self.ask_about(
                job,
                TASKS_CANCEL,
                None,
                Patience::fixed(JOB_GRACE),
                &late,
                &mut Reporter::new(&quiet),
            );
        }
    }

    /// Reconnects every configured server from scratch.
    pub fn reload(&self) -> Result<ConnectReport> {
        let mut state = self.lock()?;
        if state.shutdown {
            return Err(RuneError::new(
                ErrorCode::InvalidState,
                "the mcp client has been shut down",
            ));
        }
        let cached: Vec<ServerConfig> = {
            for entry in &mut state.servers {
                entry.close();
            }
            state
                .servers
                .iter()
                .map(|entry| entry.config.clone())
                .collect()
        };
        state.servers = cached
            .into_iter()
            .map(|config| state.entry(config))
            .collect();
        let report = self.connect_state(&mut state);
        self.record_counts(&state);
        report
    }

    /// Stops every session, terminating every child process.
    ///
    /// Terminating a child rather than dropping the handle is the point: a
    /// server blocked on a read would otherwise keep running for the life of the
    /// machine.
    pub fn shutdown(&self) {
        if let Ok(mut state) = self.state.lock() {
            for entry in &mut state.servers {
                entry.close();
            }
            state.shutdown = true;
            state.stop.store(true, Ordering::SeqCst);
            self.record_counts(&state);
            // A process still starting, or running a call, belongs to its thread,
            // which ends it now and must be let: this process may exit right after.
            let deadline = Instant::now().checked_add(STARTING_GRACE);
            while state.servers.iter().any(|entry| {
                (entry.starting || entry.lent.is_some())
                    && matches!(entry.config.transport, Transport::Stdio { .. })
            }) && !remaining(deadline).is_zero()
            {
                state = match self.started.wait_timeout(state, remaining(deadline)) {
                    Ok((state, _)) => state,
                    Err(_) => return,
                };
            }
        }
    }

    /// Connects the servers already in state.
    fn connect_state(&self, state: &mut State) -> Result<ConnectReport> {
        let mut report = ConnectReport::default();
        let mut fatal: Option<RuneError> = None;
        for entry in &mut state.servers {
            match Self::open_entry(&self.limits, &self.variables, entry) {
                Ok(()) => report.connected.push(entry.config.name.clone()),
                Err(error) => {
                    let name = entry.config.name.clone();
                    entry.session = None;
                    entry.record_failure(&error);
                    if entry.config.required {
                        fatal =
                            Some(error.with_hint(format!(
                                "server `{name}` is required and did not start"
                            )));
                        break;
                    }
                    entry.offer_cached(&self.limits, &error);
                    report.failed.push(Failure {
                        server: name,
                        error,
                    });
                }
            }
        }
        if let Some(error) = fatal {
            for entry in &mut state.servers {
                entry.close();
            }
            return Err(error);
        }
        Ok(report)
    }

    /// Opens one entry, spending a reconnect on a rejected credential.
    fn open_entry(
        limits: &BudgetSet,
        variables: &Arc<dyn Variables>,
        entry: &mut ServerEntry,
    ) -> Result<()> {
        match entry.establish(limits, variables) {
            Err(error) if error.code() == ErrorCode::AuthenticationRequired => {
                Self::spend_restart(entry, true)?;
                entry.establish(limits, variables)
            }
            other => other,
        }
    }

    /// Runs one tool call, reconnecting at most once: when the credential is
    /// rejected, when the server stopped since the last call, or when the call
    /// never reached the server.
    fn call_entry(
        &self,
        entry: &mut ServerEntry,
        params: &Value,
        cancelled: &dyn Fn() -> bool,
        heard: &mut Reporter<'_>,
    ) -> Result<Value> {
        if entry.gone.is_some() {
            return Err(unavailable(&entry.config.name));
        }
        // A stdio server that exited since the last call is noticed before the
        // call is sent, so the call goes to a new process instead.
        if entry.exited() {
            entry.disconnect();
            let error = RuneError::new(
                ErrorCode::TransportFailure,
                format!("server `{}` exited", entry.config.name),
            );
            entry.record_failure(&error);
        }
        // A session a failure dropped is reopened before the call. A credential
        // the server already reported as expired is refreshed before the call,
        // so the rejection is not paid for first.
        let mut reconnected = false;
        if entry.session.is_none() && entry.last_error.is_some() {
            let credential = entry.last_code == Some(ErrorCode::AuthenticationRequired);
            Self::spend_restart(entry, credential)?;
            reconnected = true;
        }
        if entry.session.is_none() || !entry.credential().is_usable(now_ms()) {
            entry.reconnect_for_call(&self.limits, &self.variables)?;
        }
        check_cancelled(Some(cancelled))?;
        let outcome = match entry.call(params, &self.limits, cancelled, heard) {
            Err(error) if error.code() == ErrorCode::AuthenticationRequired => {
                Self::spend_restart(entry, true)?;
                entry.establish(&self.limits, &self.variables)?;
                check_cancelled(Some(cancelled))?;
                match entry.call(params, &self.limits, cancelled, heard) {
                    // A credential rejected twice is not going to recover, so
                    // the session is closed rather than left half usable.
                    Err(again) if again.code() == ErrorCode::AuthenticationRequired => {
                        entry.close();
                        Err(again)
                    }
                    other => other,
                }
            }
            // The server never received the call, so sending it again on a new
            // session cannot run the tool twice.
            Err(_) if entry.unsent && !reconnected => {
                Self::spend_restart(entry, false)?;
                entry.reconnect_for_call(&self.limits, &self.variables)?;
                check_cancelled(Some(cancelled))?;
                entry.call(params, &self.limits, cancelled, heard)
            }
            other => other,
        };
        if outcome.is_ok() {
            entry.streak = 0;
        }
        outcome
    }

    /// Spends one reconnect from an entry's budget and tears it down.
    ///
    /// The budget is what makes a rejected credential or a stopped server
    /// recoverable without letting a permanently broken server be retried in a
    /// loop. It counts reconnects since the last successful call.
    fn spend_restart(entry: &mut ServerEntry, credential: bool) -> Result<()> {
        entry.disconnect();
        if entry.streak >= entry.config.restart_limit {
            entry.close();
            return Err(if credential {
                RuneError::new(
                    ErrorCode::AuthenticationRequired,
                    format!(
                        "server `{}` rejected the credential and its reconnect budget is spent",
                        entry.config.name
                    ),
                )
                .with_hint("raise mcp_restart_limit to allow another reconnect")
            } else {
                RuneError::new(
                    ErrorCode::TransportFailure,
                    format!(
                        "server `{}` stopped answering and its reconnect budget is spent",
                        entry.config.name
                    ),
                )
                .with_hint("raise mcp_restart_limit to allow another reconnect")
            });
        }
        entry.streak = entry.streak.saturating_add(1);
        entry.restarts = entry.restarts.saturating_add(1);
        Ok(())
    }

    /// Locks the state, reporting a poisoned lock as an internal failure.
    fn lock(&self) -> Result<MutexGuard<'_, State>> {
        self.state.lock().map_err(|err: PoisonError<_>| {
            RuneError::new(
                ErrorCode::Internal,
                format!("the mcp client state is unavailable: {err}"),
            )
        })
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl ServerEntry {
    /// Builds an entry for a configured server, without connecting.
    fn new(config: ServerConfig) -> Self {
        Self {
            config,
            allow: None,
            authorizer: None,
            session: None,
            sessions: 0,
            tools: Arc::default(),
            jobs: Vec::new(),
            ends_jobs: false,
            stateless: false,
            warnings: Vec::new(),
            protocol_version: None,
            credential_expires_at_ms: None,
            restarts: 0,
            streak: 0,
            last_error: None,
            last_code: None,
            cache: None,
            cached: false,
            gone: None,
            unsent: false,
            starting: false,
            stop: None,
            lent: None,
        }
    }

    /// What stands in for the server while a call has it: its tools stay offered
    /// and its state is the last one known.
    fn stand_in(&self) -> Self {
        Self {
            tools: Arc::clone(&self.tools),
            lent: Some(Box::new(self.status())),
            ..Self::new(self.config.clone())
        }
    }

    /// How long a tool call is waited for: as long as the server goes on
    /// reporting, up to the limit for one call. A longer operation timeout still
    /// holds.
    fn patience(&self, limits: &BudgetSet) -> Patience {
        let silence = self.config.operation_timeout();
        let limit = Duration::from_millis(limits.get_bytes(LimitName::McpCallLimitMs));
        Patience {
            silence,
            limit: limit.max(silence),
        }
    }

    /// Ends a local server; the next call starts it again.
    fn end_local(&mut self) {
        if matches!(self.session, Some(Session::Stdio(_))) {
            self.disconnect();
        }
    }

    /// Records why the server is not connected.
    fn record_failure(&mut self, error: &RuneError) {
        self.last_error = Some(error.message().to_owned());
        self.last_code = Some(error.code());
    }

    /// Whether the session is a stdio child that has exited.
    fn exited(&mut self) -> bool {
        match &mut self.session {
            Some(Session::Stdio(session)) => session.exited(),
            _ => false,
        }
    }

    /// Offers the cached listing of a server that has not answered, so its
    /// tools stay available and the first call connects it. A server that
    /// answered with a refusal, or is gone, offers nothing.
    fn offer_cached(&mut self, limits: &BudgetSet, error: &RuneError) {
        if self.gone.is_some()
            || !self.tools.is_empty()
            || !matches!(
                error.code(),
                ErrorCode::Timeout | ErrorCode::TransportFailure
            )
        {
            return;
        }
        self.load_cached(limits);
    }

    /// Whether the server is starting and nothing is known of its tools.
    fn is_unlisted(&self) -> bool {
        self.starting && self.tools.is_empty()
    }

    /// Takes the server's tools from its cached listing, when there is one.
    fn load_cached(&mut self, limits: &BudgetSet) {
        let Some(directory) = &self.cache else {
            return;
        };
        let cap = limits
            .get_bytes(LimitName::McpSearchResultBytes)
            .saturating_mul(2);
        let Some(mut tools) = cache::load(directory, &self.config, cap) else {
            return;
        };
        if let Some(allow) = &self.allow {
            tools.retain(|tool| allow.contains(&tool.server_tool));
        }
        self.cached = !tools.is_empty();
        self.tools = Arc::new(tools);
    }

    /// Returns the credential lifetime the server reported.
    fn credential(&self) -> Credential {
        Credential {
            expires_at_ms: self.credential_expires_at_ms,
        }
    }

    /// Returns the entry's status.
    fn status(&self) -> ServerStatus {
        if let Some(lent) = &self.lent {
            return lent.as_ref().clone();
        }
        let stray = match &self.session {
            Some(Session::Stdio(session)) => session.stray.warning(),
            _ => None,
        };
        ServerStatus {
            name: self.config.name.clone(),
            transport: self.config.transport.kind(),
            connected: self.session.is_some(),
            protocol_version: self.protocol_version.clone(),
            tools: self.tools.len(),
            warnings: self.warnings.iter().cloned().chain(stray).collect(),
            restarts: self.restarts,
            credential_expires_at_ms: self.credential_expires_at_ms,
            last_error: self.last_error.clone(),
            cached: self.cached,
            unavailable: self.gone.is_some(),
            starting: self.starting,
            needs_login: self.session.is_none()
                && !self.config.transport.has_authorization()
                && self.last_code == Some(ErrorCode::AuthenticationRequired),
        }
    }

    /// Opens a session, initializes it, and lists its tools.
    ///
    /// A server found to be gone is marked unavailable for the rest of the
    /// session.
    fn establish(&mut self, limits: &BudgetSet, variables: &Arc<dyn Variables>) -> Result<()> {
        self.disconnect();
        let result = self.establish_session(limits, variables);
        if let Err(error) = &result {
            if is_gone(error) {
                self.gone = Some(error.message().to_owned());
            }
            self.record_failure(error);
        }
        result
    }

    /// Reconnects for a call. The call that finds the server gone says, once,
    /// that it is unavailable; later calls fail at once with a short error.
    fn reconnect_for_call(
        &mut self,
        limits: &BudgetSet,
        variables: &Arc<dyn Variables>,
    ) -> Result<()> {
        self.establish(limits, variables).map_err(|error| {
            if self.gone.is_none() {
                return error;
            }
            let message = format!(
                "{}; MCP server {} is unavailable for the rest of this session",
                error.message(),
                self.config.name
            );
            let mut marked = RuneError::new(error.code(), message);
            if let Some(observed) = &error.detail().observed {
                marked = marked.with_observed(observed.clone());
            }
            if let Some(hint) = error.hint() {
                marked = marked.with_hint(hint);
            }
            marked
        })
    }

    fn establish_session(
        &mut self,
        limits: &BudgetSet,
        variables: &Arc<dyn Variables>,
    ) -> Result<()> {
        let (mut session, mut page, result) = match self.open_remembered(limits, variables)? {
            Some((session, page)) => (session, page, Value::Null),
            None => self.open_unknown(limits, variables)?,
        };
        let stateless = session.is_stateless();
        session.mirror(&mut page);
        let mut tools = page.tools;
        let mut warnings = page.warnings;
        // A cache that cannot be written costs the next session its head
        // start, not this session its tools.
        if let Some(directory) = &self.cache {
            let _ = cache::store(directory, &self.config, &tools);
        }
        if let Some(allow) = &self.allow {
            for wanted in allow {
                if !tools.iter().any(|tool| &tool.server_tool == wanted) {
                    warnings.push(format!(
                        "MCP server {} has no tool {wanted}",
                        self.config.name
                    ));
                }
            }
            tools.retain(|tool| allow.contains(&tool.server_tool));
        }
        self.tools = Arc::new(tools);
        // A tool may be asked for as a job only when its server says that it
        // takes such calls at all.
        let can = |what: &str| {
            result
                .pointer("/capabilities/tasks")
                .is_some_and(|jobs| jobs.pointer(what).is_some())
        };
        let jobs = self.protocol_version.as_deref() == Some(JOBS_VERSION);
        self.jobs = page.jobs;
        if !jobs || !can("/requests/tools/call") {
            self.jobs.clear();
        }
        self.ends_jobs = stateless || can("/cancel");
        self.sessions = self.sessions.saturating_add(1);
        self.cached = false;
        self.warnings = warnings;
        self.session = Some(session);
        self.last_error = None;
        self.last_code = None;
        Ok(())
    }

    /// Opens a session on which nothing was said yet.
    fn open_session(&self, variables: &Arc<dyn Variables>) -> Result<Session> {
        let mut session = Session::open(&self.config, variables, self.authorizer.clone())?;
        session.stop_on(self.stop.as_ref());
        Ok(session)
    }

    /// Opens a session with a server nothing is known of, and lists its tools.
    /// Returns them with the server's answer to the handshake.
    fn open_unknown(
        &mut self,
        limits: &BudgetSet,
        variables: &Arc<dyn Variables>,
    ) -> Result<(Session, Projection, Value)> {
        let mut session = self.open_session(variables)?;
        let startup = self.config.startup_timeout();
        let (version, result) = agree(&mut session, startup)?;
        self.protocol_version = Some(version);
        self.credential_expires_at_ms = result
            .pointer("/_meta/expires_at_ms")
            .and_then(Value::as_u64);
        if !session.is_stateless() {
            session.notify(INITIALIZED, None, startup)?;
        }
        let (page, typed) = list_tools(
            &mut session,
            limits,
            &self.config.name,
            self.config.operation_timeout(),
        )?;
        // One that leaves out what tells its answers from those of the older kind
        // is asked anew each time.
        if session.is_stateless() && typed {
            self.remember_stateless(true);
        }
        Ok((session, page, result))
    }

    /// Opens a session with a server remembered as one that takes no handshake,
    /// by asking for its tools at once. `None` when it is not remembered, or
    /// turns out to be of the other kind, which is then forgotten.
    fn open_remembered(
        &mut self,
        limits: &BudgetSet,
        variables: &Arc<dyn Variables>,
    ) -> Result<Option<(Session, Projection)>> {
        let kept = |directory: &Utf8PathBuf| cache::is_stateless(directory, &self.config);
        if !self.stateless && !self.cache.as_ref().is_some_and(kept) {
            return Ok(None);
        }
        let mut session = self.open_session(variables)?;
        session.set_stateless(true);
        // The first answer of a local server takes its start as well.
        let timeout = (self.config.operation_timeout()).max(self.config.startup_timeout());
        match list_tools(&mut session, limits, &self.config.name, timeout) {
            Ok((page, true)) => {
                self.stateless = true;
                self.protocol_version = Some(STATELESS_VERSION.to_owned());
                return Ok(Some((session, page)));
            }
            Ok(_) => {}
            // Silence can mean both. This start is over, and the next one asks.
            Err(error) if error.code() == ErrorCode::Timeout => {
                self.remember_stateless(false);
                return Err(error);
            }
            Err(error) if !session.doubts(&error) => return Err(error),
            Err(_) => {}
        }
        self.remember_stateless(false);
        session.shutdown();
        Ok(None)
    }

    /// Remembers whether the server takes no handshake. What cannot be written
    /// costs the next session a question.
    fn remember_stateless(&mut self, is: bool) {
        self.stateless = is;
        if let Some(directory) = &self.cache {
            let _ = cache::remember_stateless(directory, &self.config, is);
        }
    }

    /// Runs a tool and returns what the server answered: the result, or a job.
    fn call(
        &mut self,
        params: &Value,
        limits: &BudgetSet,
        cancelled: &dyn Fn() -> bool,
        heard: &mut Reporter<'_>,
    ) -> Result<Value> {
        let mut patience = self.patience(limits);
        let deadline = Instant::now().checked_add(patience.limit);
        let mut params = params.clone();
        self.unsent = false;
        let Some(session) = self.session.as_mut() else {
            return Err(RuneError::new(
                ErrorCode::InvalidState,
                format!("server `{}` is not connected", self.config.name),
            ));
        };
        let tool = progress::field(&params, "name").to_owned();
        if self.jobs.contains(&tool)
            && let Some(params) = params.as_object_mut()
        {
            // The job is kept for as long as it is followed.
            let kept = u64::try_from(patience.limit.min(LONGEST).as_millis());
            params.insert(
                "task".to_owned(),
                json!({ "ttl": kept.unwrap_or_default() }),
            );
        }
        let mut questions = 0_usize;
        let result = loop {
            // An id is used once in a session, so it can name the reports too.
            heard.token = session.next_id();
            if let Some(params) = params.as_object_mut() {
                params.insert("_meta".to_owned(), json!({ "progressToken": heard.token }));
            }
            let answer = session.exchange(TOOLS_CALL, &params, patience, cancelled, heard);
            let asked = match &answer {
                Ok(answer) if session.is_stateless() => answer,
                _ => break answer,
            };
            match progress::field(asked, "resultType") {
                "" | "complete" => break answer,
                "task" if !progress::field(asked, "taskId").is_empty() => break answer,
                "input_required" if questions < MOST_QUESTIONS => {}
                kind => {
                    break Err(RuneError::new(
                        ErrorCode::ProtocolViolation,
                        format!(
                            "server `{}` answered `{tool}` with `{}`, which is no result",
                            self.config.name,
                            progress::clean(kind)
                        ),
                    ));
                }
            }
            // The server runs the call once it is sent again with the answers.
            questions = questions.saturating_add(1);
            let answers = asked
                .get("inputRequests")
                .map(|asked| session.answers(asked, &tool))
                .transpose()?;
            if answers.is_none() {
                // It asks for nothing but to come back later.
                let from = Instant::now();
                while from.elapsed() < FIRST_LOOK {
                    check_cancelled(Some(cancelled))?;
                    std::thread::sleep(CANCELLATION_POLL);
                }
            }
            if let Some(params) = params.as_object_mut() {
                for (name, value) in [
                    ("inputResponses", answers),
                    ("requestState", asked.get("requestState").cloned()),
                ] {
                    params.remove(name);
                    if let Some(value) = value {
                        params.insert(name.to_owned(), value);
                    }
                }
            }
            patience.limit = remaining(deadline);
        };
        if let Err(error) = &result {
            self.unsent = session.unsent() || was_replaced(session);
            if self.unsent
                || matches!(
                    error.code(),
                    ErrorCode::Cancelled | ErrorCode::Timeout | ErrorCode::TransportFailure
                )
            {
                let stopped = error.code() == ErrorCode::Cancelled;
                // A call nobody waits for any more leaves a remote session as it
                // was. Otherwise keep discovery for dispatch of the next call, but
                // discard the dead transport.
                if !stopped || matches!(session, Session::Stdio(_)) {
                    self.session.take();
                }
                // Whoever stopped the call did, and not the server.
                if !stopped {
                    self.record_failure(error);
                }
            }
        }
        result
    }

    /// Ends the transport, retaining discovery so a later call can reconnect.
    fn disconnect(&mut self) {
        if let Some(mut session) = self.session.take() {
            session.shutdown();
        }
        self.protocol_version = None;
        self.credential_expires_at_ms = None;
    }

    /// Permanently closes this entry and removes its dispatch metadata.
    fn close(&mut self) {
        self.disconnect();
        self.tools = Arc::default();
        self.warnings.clear();
    }
}

/// Agrees with a server on a revision: in a handshake, walking down the ladder,
/// or on the one that has none. Returns it with the answer to the handshake.
///
/// The newest revision is requested first. A server that does not recognize it
/// has two ways to say so: it names the revision it will speak, which is
/// accepted when it is on the ladder, or it refuses the request outright, which
/// is retried with the next revision down. The walk is bounded by the ladder, so
/// a server that refuses every revision ends in the refusal it gave last rather
/// than in a retry loop.
///
/// A server that takes no handshake says so in its refusal, or is asked: at once
/// when the refusal hints at it, and otherwise only where nothing else is left to
/// try, so a server that knows nothing of it is not bothered.
fn agree(session: &mut Session, startup: Duration) -> Result<(String, Value)> {
    let without = || (STATELESS_VERSION.to_owned(), Value::Null);
    let mut refusal: Option<RuneError> = None;
    for version in protocol::SUPPORTED_VERSIONS {
        let params = json!({
            "protocolVersion": version,
            "capabilities": { "roots": {} },
            "clientInfo": { "name": CLIENT_NAME, "version": env!("CARGO_PKG_VERSION") },
        });
        let error = match session.request(INITIALIZE, Some(&params), startup) {
            Ok(result) => match negotiate(&result) {
                Ok(selected) => return Ok((selected, result)),
                // The server named a revision this client does not speak, so the
                // next one down is requested instead.
                Err(error) => {
                    refusal = Some(error);
                    continue;
                }
            },
            Err(error) => error,
        };
        let sign = session.refusal().map_or(Sign::None, stateless::sign);
        if sign == Sign::Certain {
            session.set_stateless(true);
            return Ok(without());
        }
        let last = !refuses_revision(&error);
        // A refusal with a reason of its own, such as a missing setting, says
        // nothing about the handshake.
        let own_reason =
            sign == Sign::None && session.refusal().is_some_and(stateless::is_about_itself);
        if last && (own_reason || !session.refused(&error)) {
            return Err(error);
        }
        if last || sign == Sign::Likely {
            let Some(error) = discover(session, startup, error)? else {
                return Ok(without());
            };
            if last {
                return Err(error);
            }
            refusal = Some(error);
        } else {
            refusal = Some(error);
        }
    }
    let refusal = refusal.unwrap_or_else(unsupported_revisions);
    match discover(session, startup, refusal)? {
        None => Ok(without()),
        Some(refusal) => Err(refusal),
    }
}

/// Asks a server that refused a handshake whether it takes none. Returns `None`
/// when that is so, and else the refusal, to go on with. It is the error when
/// there is no going on.
fn discover(
    session: &mut Session,
    startup: Duration,
    refusal: RuneError,
) -> Result<Option<RuneError>> {
    session.set_stateless(true);
    if !session.is_stateless() {
        return Ok(Some(refusal));
    }
    let answer = session.request(stateless::DISCOVER, None, startup.min(DISCOVERY));
    if answer.as_ref().is_ok_and(stateless::is_spoken) {
        return Ok(None);
    }
    session.set_stateless(false);
    match answer {
        Err(error)
            if matches!(
                error.code(),
                ErrorCode::AuthenticationRequired | ErrorCode::Cancelled
            ) =>
        {
            Err(error)
        }
        // A process that did not answer is gone.
        Err(_) if session.is_local() && session.refusal().is_none() => Err(refusal),
        _ => Ok(Some(refusal)),
    }
}

/// Whether a server that agreed on a revision with a handshake has given way to one
/// that takes none, and so refused a call unread. After a handshake the numbers of
/// such a refusal are the server's own, for whatever went wrong while it ran the
/// tool, so it is asked and not guessed.
fn was_replaced(session: &mut Session) -> bool {
    !session.is_stateless()
        && session.refusal().is_some_and(stateless::turned_away)
        && discover(session, DISCOVERY, unsupported_revisions()).is_ok_and(|left| left.is_none())
}

/// The error used when no revision on the ladder was accepted.
fn unsupported_revisions() -> RuneError {
    RuneError::new(
        ErrorCode::UnsupportedVersion,
        "the server accepted no revision this client speaks",
    )
    .with_hint(format!(
        "supported revisions are {STATELESS_VERSION}, {}",
        protocol::SUPPORTED_VERSIONS.join(", ")
    ))
}

/// Returns true when a failure is the server refusing the requested revision.
///
/// Only a refusal that names the parameters or the method counts. A transport
/// failure or a timeout is not a statement about the revision, and retrying it
/// down the ladder would turn one outage into four.
fn refuses_revision(error: &RuneError) -> bool {
    matches!(
        error.code(),
        ErrorCode::InvalidField | ErrorCode::Unsupported | ErrorCode::UnsupportedVersion
    )
}

/// Checks the revision a server selected against the ladder.
fn negotiate(result: &Value) -> Result<String> {
    let version = result
        .get("protocolVersion")
        .and_then(Value::as_str)
        .ok_or_else(|| RuneError::missing_field("protocolVersion"))?;
    if !protocol::is_supported(version) {
        return Err(RuneError::new(
            ErrorCode::UnsupportedVersion,
            format!("the server selected protocol revision `{version}`"),
        )
        .with_hint(format!(
            "supported revisions are {}",
            protocol::SUPPORTED_VERSIONS.join(", ")
        )));
    }
    Ok(version.to_owned())
}

/// Lists every tool, following `nextCursor` within the search budget. Says too
/// whether the answers name their type, which only servers without a handshake do.
fn list_tools(
    session: &mut Session,
    limits: &BudgetSet,
    server: &str,
    timeout: Duration,
) -> Result<(Projection, bool)> {
    let cap = limits.get_usize(LimitName::McpSearchResultBytes);
    let mut page = Projection::default();
    let mut cursor: Option<String> = None;
    let mut seen: Vec<String> = Vec::new();
    let mut used = 0_usize;

    loop {
        let params = cursor
            .as_ref()
            .map_or_else(|| json!({}), |cursor| json!({ "cursor": cursor }));
        let result = session.request(TOOLS_LIST, Some(&params), timeout)?;
        used = used.saturating_add(result.to_string().len());
        if used > cap {
            return Err(RuneError::new(
                ErrorCode::LimitExceeded,
                format!("the tool listing of server `{server}` exceeds {cap} bytes"),
            )
            .with_hint(format!(
                "raise {}",
                LimitName::McpSearchResultBytes.as_str()
            )));
        }
        let typed = result.get("resultType").is_some();
        let next = project_page(server, &result)?;
        page.tools.extend(next.tools);
        page.jobs.extend(next.jobs);
        page.warnings.extend(next.warnings);

        let Some(next) = result
            .get("nextCursor")
            .and_then(Value::as_str)
            // Where there is no handshake, an empty one leads on like any other.
            .filter(|cursor| !cursor.is_empty() || session.is_stateless())
        else {
            return Ok((page, typed));
        };
        if seen.iter().any(|previous| previous == next) {
            return Err(RuneError::new(
                ErrorCode::ProtocolViolation,
                format!("server `{server}` repeated the cursor `{next}`"),
            ));
        }
        seen.push(next.to_owned());
        cursor = Some(next.to_owned());
    }
}

/// Reduces a `tools/call` result to the content and its text.
fn reduce_result(server: &str, tool: &str, result: &Value, limit: usize) -> CallOutcome {
    let mut is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let content = result.get("content").cloned().unwrap_or(Value::Null);
    let mut parts: Vec<String> = Vec::new();
    let mut images = Vec::new();
    // Not of the protocol, and plain what is meant.
    parts.extend(content.as_str().map(str::to_owned));
    for block in content.as_array().into_iter().flatten() {
        match block_text(block) {
            Some(part) => parts.push(part),
            None => images.extend(block_image(block)),
        }
    }
    // A server that answers with structured data is asked to repeat it as text,
    // and one that did not is still understood.
    if parts.is_empty()
        && images.is_empty()
        && let Some(structured) = result
            .get("structuredContent")
            .filter(|value| !value.is_null())
    {
        parts.push(structured.to_string());
    }
    // An empty list says that there is nothing to tell. Anything else would be taken for
    // that, and the call for a success.
    if parts.is_empty() && images.is_empty() && !content.is_array() {
        is_error = true;
        parts.push(format!(
            "the server `{server}` answered `{tool}` in a form that is not of the protocol: \
             the result has no list of `content`, so what it did is not known"
        ));
    }
    let mut text = parts.join("\n");
    let truncated = text.len() > limit;
    if truncated {
        text = cut(&text, limit);
    }
    CallOutcome {
        server: server.to_owned(),
        tool: tool.to_owned(),
        is_error,
        content,
        text,
        truncated,
        images,
    }
}

/// What a content block says in text: its own, that of the resource it holds,
/// or, for one the model cannot be given, what was left out. `None` for an
/// image, which is kept apart.
fn block_text(block: &Value) -> Option<String> {
    let field = |pointer: &str| block.pointer(pointer).and_then(Value::as_str);
    let kind = field("/type").unwrap_or_default();
    match kind {
        "image" => None,
        "resource_link" => Some(format!(
            "[resource {}: {}]",
            field("/name").unwrap_or_default(),
            field("/uri").unwrap_or_default()
        )),
        "resource" => Some(field("/resource/text").map_or_else(
            || {
                format!(
                    "[binary resource {} left out]",
                    field("/resource/uri").unwrap_or_default()
                )
            },
            str::to_owned,
        )),
        _ => field("/text")
            .map(str::to_owned)
            .or_else(|| (!kind.is_empty()).then(|| format!("[{kind} content left out]"))),
    }
}

/// The image a content block carries, still encoded.
fn block_image(block: &Value) -> Option<ResultImage> {
    Some(ResultImage {
        media_type: block
            .get("mimeType")
            .and_then(Value::as_str)
            .unwrap_or("unknown type")
            .to_owned(),
        data: block.get("data")?.as_str()?.to_owned(),
    })
}

/// Returns the largest prefix of `text` that fits in `limit` bytes.
fn cut(text: &str, limit: usize) -> String {
    let mut end = limit.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    text[..end].to_owned()
}

/// A live connection to one server.
#[derive(Debug)]
enum Session {
    /// A child process speaking JSON-RPC on its pipes.
    Stdio(StdioSession),
    /// A streamable HTTP endpoint.
    #[cfg(not(target_family = "wasm"))]
    Http(HttpSession),
    /// The legacy event stream plus message endpoint pair.
    #[cfg(not(target_family = "wasm"))]
    Sse(SseSession),
}

impl Session {
    /// Opens a session for a configured transport.
    // The remote transports that read `variables` are absent on wasm.
    #[cfg_attr(target_family = "wasm", allow(unused_variables))]
    fn open(
        config: &ServerConfig,
        variables: &Arc<dyn Variables>,
        authorizer: Option<Arc<dyn Authorizer>>,
    ) -> Result<Self> {
        match &config.transport {
            Transport::Stdio {
                command,
                environment,
            } => StdioSession::open(
                &config.name,
                command,
                environment,
                config.directory.as_deref(),
            )
            .map(Self::Stdio),
            #[cfg(not(target_family = "wasm"))]
            Transport::Http {
                url,
                headers,
                header_env,
                bearer_token_env,
            } => HttpSession::open(
                config,
                url,
                headers,
                header_env,
                variables,
                bearer_token_env.as_deref(),
                authorizer,
            )
            .map(Self::Http),
            // A target with no socket reaches nothing over HTTP or SSE, and
            // saying so at connect time is the only honest answer.
            #[cfg(target_family = "wasm")]
            Transport::Http { .. } | Transport::Sse { .. } => {
                Err(no_socket(&config.name, config.transport.kind()))
            }
            #[cfg(not(target_family = "wasm"))]
            Transport::Sse { url } => SseSession::open(config, url).map(Self::Sse),
        }
    }

    /// Whether the server runs on this machine, as a process of ours.
    fn is_local(&self) -> bool {
        matches!(self, Self::Stdio(_))
    }

    /// Whether the server is spoken to without a handshake.
    fn is_stateless(&self) -> bool {
        match self {
            Self::Stdio(session) => session.stateless,
            #[cfg(not(target_family = "wasm"))]
            Self::Http(session) => session.stateless,
            // This transport was given up before there was such a revision.
            #[cfg(not(target_family = "wasm"))]
            Self::Sse(_) => false,
        }
    }

    /// Speaks to the server without a handshake from here on, or no longer.
    fn set_stateless(&mut self, is: bool) {
        match self {
            Self::Stdio(session) => session.stateless = is,
            #[cfg(not(target_family = "wasm"))]
            Self::Http(session) => session.set_stateless(is),
            #[cfg(not(target_family = "wasm"))]
            Self::Sse(_) => {}
        }
    }

    /// What the server refused the last request with, when it said so itself.
    fn refusal(&self) -> Option<&RpcError> {
        match self {
            Self::Stdio(session) => session.refusal.as_ref(),
            #[cfg(not(target_family = "wasm"))]
            Self::Http(session) => session.refusal.as_ref(),
            #[cfg(not(target_family = "wasm"))]
            Self::Sse(_) => None,
        }
    }

    /// Whether `error` is the server refusing what it was sent, rather than one
    /// that is out of reach, wants a login or does not answer.
    fn refused(&self, error: &RuneError) -> bool {
        error.code() != ErrorCode::AuthenticationRequired
            && (self.refusal().is_some() || answered_status(error, &["400"]))
    }

    /// Whether a server that was asked for its tools without a handshake failed
    /// in a way that says it wants one.
    fn doubts(&self, error: &RuneError) -> bool {
        if let Some(refusal) = self.refusal() {
            return !matches!(
                refusal.code,
                stateless::HEADER_MISMATCH | stateless::MISSING_CAPABILITY
            );
        }
        match error.code() {
            ErrorCode::TransportFailure | ErrorCode::IncompleteStream => self.is_local(),
            ErrorCode::InvalidField | ErrorCode::ProtocolViolation => true,
            _ => answered_status(error, &["400", "404", "405"]),
        }
    }

    /// Answers what a server asks before it goes on with `tool`. One of this
    /// machine may ask which folder it works in, and there is nothing else to be
    /// had.
    fn answers(&self, asked: &Value, tool: &str) -> Result<Value> {
        let answer = |method: &str| match self {
            Self::Stdio(session) if method == "roots/list" => {
                protocol::answer(method, session.directory.as_deref()).ok()
            }
            _ => None,
        };
        stateless::answers(asked, answer)
            .map(Value::Object)
            .map_err(|method| {
                RuneError::new(
                    ErrorCode::Unsupported,
                    format!("`{tool}` asks for `{method}`, which Rune cannot give"),
                )
            })
    }

    /// Notes which arguments go into headers too, and takes out the tools whose
    /// wishes for that are not valid.
    #[cfg_attr(target_family = "wasm", allow(unused_variables, clippy::unused_self))]
    fn mirror(&mut self, page: &mut Projection) {
        #[cfg(not(target_family = "wasm"))]
        if let Self::Http(session) = self
            && session.stateless
        {
            let mut mirrored = SortedMap::new();
            let Projection {
                tools, warnings, ..
            } = page;
            tools.retain(|tool| match stateless::mirrored(&tool.input_schema) {
                Ok(marks) => {
                    if !marks.is_empty() {
                        mirrored.insert(tool.server_tool.clone(), marks);
                    }
                    true
                }
                Err(why) => {
                    warnings.push(format!("`{}` was skipped: {why}", tool.name));
                    false
                }
            });
            session.mirrored = Arc::new(mirrored);
        }
    }

    /// Sends a request and returns its result.
    fn request(
        &mut self,
        method: &str,
        params: Option<&Value>,
        timeout: Duration,
    ) -> Result<Value> {
        let stamped;
        let params = if self.is_stateless() {
            stamped = stateless::stamp(params, self.is_local());
            Some(&stamped)
        } else {
            params
        };
        match self {
            Self::Stdio(session) => session.request(method, params, timeout),
            #[cfg(not(target_family = "wasm"))]
            Self::Http(session) => session.request(method, params, timeout),
            #[cfg(not(target_family = "wasm"))]
            Self::Sse(session) => session.request(method, params, timeout),
        }
    }

    /// The id of the next request.
    fn next_id(&self) -> u64 {
        match self {
            Self::Stdio(session) => session.next_id,
            #[cfg(not(target_family = "wasm"))]
            Self::Http(session) => session.next_id,
            #[cfg(not(target_family = "wasm"))]
            Self::Sse(session) => session.next_id,
        }
    }

    /// Sends a request for a caller that may give up, and passes on what the
    /// server says of it meanwhile.
    fn exchange(
        &mut self,
        method: &str,
        params: &Value,
        patience: Patience,
        cancelled: &dyn Fn() -> bool,
        heard: &mut Reporter<'_>,
    ) -> Result<Value> {
        let stamped;
        let params = if self.is_stateless() {
            stamped = stateless::stamp(Some(params), self.is_local());
            &stamped
        } else {
            params
        };
        match self {
            Self::Stdio(session) => {
                session.exchange(method, Some(params), patience, Some(cancelled), heard)
            }
            #[cfg(not(target_family = "wasm"))]
            _ => self.request_apart(method, params, patience, cancelled, heard),
        }
    }

    /// Sends a request to a remote server for a caller that may give up.
    ///
    /// The request cannot be ended from another thread, so it has one of its own
    /// that is not waited for once `cancelled` or out of time. It ends with its
    /// answer or once its connection has been silent for long, and its
    /// connection with it. The server is told, as the protocol asks, because a
    /// closed connection means nothing to it. To one that takes no handshake it
    /// does, and there the connection is closed instead.
    #[cfg(not(target_family = "wasm"))]
    fn request_apart(
        &mut self,
        method: &str,
        params: &Value,
        patience: Patience,
        cancelled: &dyn Fn() -> bool,
        heard: &mut Reporter<'_>,
    ) -> Result<Value> {
        check_cancelled(Some(cancelled))?;
        let Some(mut remote) = self.another() else {
            return self.request(method, Some(params), patience.limit);
        };
        // A server that floods the call with reports waits for them to be taken.
        let (sender, events) = rune_core::channel::bounded(REPORTS_HELD);
        let (asked, params) = (method.to_owned(), params.clone());
        let limit = patience.limit.saturating_add(MARGIN);
        let mut clock = Clock::start(patience);
        std::thread::Builder::new()
            .name("rune-mcp-call".to_owned())
            .spawn(move || {
                let mut report = |report| {
                    sender.send(Remote::Report(report)).map_err(|_| {
                        RuneError::new(ErrorCode::Cancelled, "nobody waits for the mcp call")
                    })
                };
                let answer = match &mut remote {
                    Self::Stdio(_) => return,
                    Self::Http(session) => session.send(&asked, Some(&params), limit, &mut report),
                    Self::Sse(session) => session
                        .send(&asked, Some(&params), limit, &mut report)
                        .map(|result| (result, None)),
                };
                let (result, rest) = match answer {
                    Ok((result, rest)) => (Ok(result), rest),
                    Err(error) => (Err(error), None),
                };
                let _ = sender.send(Remote::Answer(Box::new((remote, result))));
                finish(rest);
            })?;
        loop {
            match events.recv_timeout(CANCELLATION_POLL) {
                Ok(Remote::Answer(answer)) => {
                    let (remote, result) = *answer;
                    *self = remote;
                    return result;
                }
                Ok(Remote::Report(report)) => {
                    if heard.progress(&report) {
                        clock.heard();
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(RuneError::new(
                        ErrorCode::Internal,
                        "the mcp call ended without an answer",
                    ));
                }
            }
            heard.tick();
            if let Err(error) = check_cancelled(Some(cancelled)) {
                self.give_up_request(method, USER_STOPPED);
                return Err(error);
            }
            if clock.left().is_zero() {
                self.give_up_request(method, TOOK_TOO_LONG);
                return Err(clock.error(self.server(), method));
            }
        }
    }

    /// Name of the server, for error messages.
    #[cfg(not(target_family = "wasm"))]
    fn server(&self) -> &str {
        match self {
            Self::Stdio(session) => &session.server,
            Self::Http(session) => &session.server,
            Self::Sse(session) => &session.server,
        }
    }

    /// The same remote session, for another thread. A child process has one owner.
    #[cfg(not(target_family = "wasm"))]
    fn another(&self) -> Option<Self> {
        match self {
            Self::Stdio(_) => None,
            Self::Http(session) => Some(Self::Http(session.clone())),
            Self::Sse(session) => Some(Self::Sse(session.clone())),
        }
    }

    /// Passes over the id of the request another thread sent, since an id is used
    /// once, and tells the server, without waiting for it, that nobody wants the
    /// answer of a call any more.
    #[cfg(not(target_family = "wasm"))]
    fn give_up_request(&mut self, method: &str, reason: &str) {
        let next = match self {
            Self::Stdio(_) => return,
            Self::Http(session) if session.stateless => {
                session.next_id = session.next_id.saturating_add(1);
                session.hang_up();
                return;
            }
            Self::Http(session) => &mut session.next_id,
            Self::Sse(session) => &mut session.next_id,
        };
        let params = json!({ "requestId": *next, "reason": reason });
        *next = next.saturating_add(1);
        if method != TOOLS_CALL {
            return;
        }
        let Some(mut remote) = self.another() else {
            return;
        };
        let _ = std::thread::Builder::new()
            .name("rune-mcp-cancel".to_owned())
            .spawn(move || remote.notify(CANCELLED, Some(&params), CANCEL_NOTICE));
    }

    /// Sends a notification, which has no result.
    fn notify(&mut self, method: &str, params: Option<&Value>, timeout: Duration) -> Result<()> {
        match self {
            Self::Stdio(session) => session.notify(method, params, timeout),
            #[cfg(not(target_family = "wasm"))]
            Self::Http(session) => session.notify(method, params, timeout),
            #[cfg(not(target_family = "wasm"))]
            Self::Sse(session) => session.notify(method, params, timeout),
        }
    }

    /// Whether the last request failed before the server received it.
    fn unsent(&self) -> bool {
        match self {
            Self::Stdio(session) => session.unsent,
            #[cfg(not(target_family = "wasm"))]
            Self::Http(session) => session.unsent,
            #[cfg(not(target_family = "wasm"))]
            Self::Sse(_) => false,
        }
    }

    /// Ends requests made while the server starts once `stop` is set. A remote
    /// server holds no process to end, so its own timeouts are enough.
    fn stop_on(&mut self, stop: Option<&Arc<AtomicBool>>) {
        match self {
            Self::Stdio(session) => session.stop = stop.cloned(),
            #[cfg(not(target_family = "wasm"))]
            Self::Http(_) | Self::Sse(_) => {}
        }
    }

    /// Ends the session, terminating any child process.
    fn shutdown(&mut self) {
        match self {
            Self::Stdio(session) => session.terminate(),
            // A remote session holds no process, so there is nothing to end.
            #[cfg(not(target_family = "wasm"))]
            Self::Http(_) | Self::Sse(_) => {}
        }
    }
}

/// What the thread of a remote request passes on.
#[cfg(not(target_family = "wasm"))]
enum Remote {
    /// The server reported on a request.
    Report(Value),
    /// The request ended, with the session as it left it.
    Answer(Box<(Session, Result<Value>)>),
}

/// Reports a remote request may be ahead of the call that waits for it.
#[cfg(not(target_family = "wasm"))]
const REPORTS_HELD: usize = 16;

/// Reasons a server is given for a call that is given up.
const USER_STOPPED: &str = "the user stopped the call";
const TOOK_TOO_LONG: &str = "the call took too long";

/// A frame read by the reader thread.
#[derive(Debug)]
enum Event {
    /// One complete line, which should be a frame.
    Line(Vec<u8>),
    /// The stream ended.
    End,
    /// Reading failed.
    Failed(RuneError),
}

/// A server reached over its standard input and output.
#[derive(Debug)]
struct StdioSession {
    /// Name of the server, for error messages.
    server: String,
    /// Where frames are written.
    stdin: Option<std::process::ChildStdin>,
    /// Where frames arrive.
    frames: Receiver<Event>,
    /// The child, kept so it can be terminated.
    child: Child,
    /// Ends the server's whole tree if this process ends without closing it, and
    /// on Windows whenever it is dropped.
    tree: Option<rune_exec::TreeGuard>,
    /// Counter behind request identifiers.
    next_id: u64,
    /// Whether the last request failed before it was written.
    unsent: bool,
    /// Whether the server is spoken to without a handshake.
    stateless: bool,
    /// What it refused the last request with.
    refusal: Option<RpcError>,
    /// The end of what the server wrote to its diagnostics stream.
    stderr_tail: StderrTail,
    /// Lines on its output that were not messages.
    stray: StrayLines,
    /// Ends a request made while the server starts, when set.
    stop: Option<Arc<AtomicBool>>,
    /// Where it runs, when that is not where this process does.
    directory: Option<std::path::PathBuf>,
}

/// Lines a server printed on the stream the protocol uses, which were skipped.
#[derive(Clone, Default, Debug)]
struct StrayLines {
    count: u64,
    first: String,
}

impl StrayLines {
    /// Characters of the first line kept to show.
    const SHOWN: usize = 120;

    /// The start of a line, fit to print.
    fn shown(text: &str) -> String {
        text.trim()
            .chars()
            .filter(|character| !character.is_control())
            .take(Self::SHOWN)
            .collect()
    }

    fn note(&mut self, text: &str) {
        if self.count == 0 {
            self.first = Self::shown(text);
        }
        self.count = self.count.saturating_add(1);
    }

    fn warning(&self) -> Option<String> {
        (self.count > 0).then(|| {
            format!(
                "skipped {} line{} on its standard output that {} no MCP message, the first \
                 being: {}; a server should print such text on standard error",
                self.count,
                if self.count == 1 { "" } else { "s" },
                if self.count == 1 { "is" } else { "are" },
                self.first
            )
        })
    }
}

impl StdioSession {
    /// Spawns the child and starts reading its output.
    fn open(
        server: &str,
        command: &[String],
        environment: &SortedMap<String, String>,
        directory: Option<&Utf8Path>,
    ) -> Result<Self> {
        let program = command
            .first()
            .ok_or_else(|| RuneError::missing_field("command"))?;
        // Nothing from the parent environment is inherited: this process holds
        // the provider credential, and a server must not be able to read it back
        // out of its own environment. What the profile declares for this server
        // is added on top of the resolved set.
        let inherited = rune_exec::minimal_environment();
        let path = environment.get("PATH").or_else(|| inherited.get("PATH"));
        let mut builder = Command::new(rune_exec::session::program_file(
            program,
            path.map(AsRef::as_ref),
        ));
        builder
            .args(command.iter().skip(1))
            .env_clear()
            .envs(inherited)
            .envs(environment)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let directory = directory.map(|directory| directory.as_std_path().to_owned());
        if let Some(directory) = &directory {
            builder.current_dir(directory);
        }
        // The child leads its own process group, so a server that starts helpers
        // is ended as a tree rather than one process at a time.
        rune_exec::own_group(&mut builder);
        let mut child = builder.spawn().map_err(|err| {
            let error = RuneError::new(
                ErrorCode::TransportFailure,
                format!("could not start server `{server}`: {err}"),
            );
            if err.kind() == std::io::ErrorKind::NotFound {
                error.with_observed(COMMAND_NOT_FOUND)
            } else {
                error
            }
        })?;
        // A server that cannot be tied is still usable; a clean exit ends its
        // tree either way, and only a crash of this process would leave it.
        let tree = rune_exec::TreeGuard::tie(&child).ok();
        let stdin = child.stdin.take().ok_or_else(|| {
            RuneError::new(ErrorCode::Internal, "the child has no standard input")
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            RuneError::new(ErrorCode::Internal, "the child has no standard output")
        })?;
        let stderr_tail = StderrTail::default();
        if let Some(stderr) = child.stderr.take() {
            drain(stderr, stderr_tail.clone());
        }
        let (sender, frames) = rune_core::channel::unbounded();
        std::thread::spawn(move || read_frames(stdout, &sender));
        Ok(Self {
            server: server.to_owned(),
            stdin: Some(stdin),
            frames,
            child,
            tree,
            next_id: 1,
            unsent: false,
            stateless: false,
            refusal: None,
            stderr_tail,
            stray: StrayLines::default(),
            stop: None,
            directory,
        })
    }

    /// Adds the end of the server's diagnostics to an error, where a server
    /// usually says why it stopped: a missing credential, a bad argument.
    fn with_stderr(&self, error: RuneError) -> RuneError {
        let Some(said) = self.stderr_tail.text() else {
            return error;
        };
        let mut rebuilt = RuneError::new(
            error.code(),
            format!("{}; it wrote: {said}", error.message()),
        );
        if let Some(hint) = error.hint() {
            rebuilt = rebuilt.with_hint(hint.to_owned());
        }
        if let Some(observed) = &error.detail().observed {
            rebuilt = rebuilt.with_observed(observed.clone());
        }
        rebuilt
    }

    /// Whether the child has exited.
    fn exited(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_)))
    }

    /// Sends a request and waits for its response.
    fn request(
        &mut self,
        method: &str,
        params: Option<&Value>,
        timeout: Duration,
    ) -> Result<Value> {
        let stop = self.stop.clone();
        let stopped = || {
            stop.as_ref()
                .is_some_and(|stop| stop.load(Ordering::SeqCst))
        };
        self.request_cancellable(method, params, timeout, Some(&stopped))
    }

    fn request_cancellable(
        &mut self,
        method: &str,
        params: Option<&Value>,
        timeout: Duration,
        cancelled: Option<&dyn Fn() -> bool>,
    ) -> Result<Value> {
        let quiet = |_: &str| {};
        let mut heard = Reporter::new(&quiet);
        self.exchange(
            method,
            params,
            Patience::fixed(timeout),
            cancelled,
            &mut heard,
        )
    }

    fn exchange(
        &mut self,
        method: &str,
        params: Option<&Value>,
        patience: Patience,
        cancelled: Option<&dyn Fn() -> bool>,
        heard: &mut Reporter<'_>,
    ) -> Result<Value> {
        check_cancelled(cancelled)?;
        self.unsent = false;
        self.refusal = None;
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let timeout = patience.silence;
        let mut clock = Clock::start(patience);
        // What was printed before the request is no answer to it.
        let mut earlier: std::collections::VecDeque<Event> = self.frames.try_iter().collect();
        let mut broken: Option<(Instant, String)> = None;
        self.write(
            protocol::request(id, method, params),
            method,
            timeout,
            clock.deadline,
            cancelled,
        )?;
        loop {
            if let Err(error) = check_cancelled(cancelled) {
                self.give_up(id, method, USER_STOPPED);
                return Err(error);
            }
            heard.tick();
            let time_left = clock.left();
            if time_left.is_zero() {
                self.give_up(id, method, TOOK_TOO_LONG);
                return Err(self.with_stderr(clock.error(&self.server, method)));
            }
            let mut wait = if cancelled.is_some() {
                time_left.min(CANCELLATION_POLL)
            } else {
                time_left
            };
            if let Some((since, line)) = &broken {
                let grace = BROKEN_ANSWER.saturating_sub(since.elapsed());
                if grace.is_zero() {
                    return Err(RuneError::new(
                        ErrorCode::ProtocolViolation,
                        format!(
                            "server `{}` answered `{method}` with a line that is not JSON: {line}",
                            self.server
                        ),
                    )
                    .with_hint("its work may be done; look before running it again"));
                }
                wait = wait.min(grace);
            }
            let fresh = earlier.is_empty();
            let next = earlier
                .pop_front()
                .map_or_else(|| self.frames.recv_timeout(wait), Ok);
            let event = match next {
                Ok(event) => event,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(self.with_stderr(RuneError::new(
                        ErrorCode::TransportFailure,
                        format!("server `{}` closed its output", self.server),
                    )));
                }
            };
            match event {
                Event::Line(line) => {
                    let text = String::from_utf8_lossy(&line);
                    match protocol::parse_incoming(&text) {
                        Err(_) if !protocol::is_message(&text) => {
                            if fresh && protocol::is_broken_message(&text) {
                                broken = Some((Instant::now(), StrayLines::shown(&text)));
                            }
                            self.stray.note(&text);
                        }
                        Err(error) => return Err(error),
                        Ok(Incoming::Response { id: got, outcome }) if got == id => {
                            return outcome.map_err(|refusal| {
                                self.refusal = Some(refusal.clone());
                                // Without a handshake the code of a rejected
                                // credential has no meaning.
                                if self.stateless {
                                    refusal.to_rune()
                                } else {
                                    response_error(refusal)
                                }
                            });
                        }
                        // The server may ask something before it answers; the
                        // reply goes out under the same deadline. Without a
                        // handshake it asks in its answer, and takes no reply.
                        Ok(Incoming::Request {
                            id: asked,
                            method: asked_for,
                        }) if !self.stateless => {
                            let reply = protocol::reply(
                                &asked,
                                protocol::answer(&asked_for, self.directory.as_deref()),
                            );
                            self.write(reply, &asked_for, timeout, clock.deadline, cancelled)?;
                        }
                        Ok(Incoming::Progress(report)) => {
                            if heard.progress(&report) {
                                broken = None;
                                clock.heard();
                            }
                        }
                        Ok(_) => {}
                    }
                }
                Event::End => {
                    return Err(self.with_stderr(RuneError::new(
                        ErrorCode::TransportFailure,
                        format!(
                            "server `{}` closed its output during `{method}`",
                            self.server
                        ),
                    )));
                }
                Event::Failed(error) => return Err(error),
            }
        }
    }

    /// Tells the server that nobody waits for a call any more, and ends it: only
    /// that makes sure that nothing goes on.
    fn give_up(&mut self, id: u64, method: &str, reason: &str) {
        if method == TOOLS_CALL {
            let params = json!({ "requestId": id, "reason": reason });
            let told = self.write(
                protocol::notification(CANCELLED, Some(&params)),
                CANCELLED,
                LAST_WORD,
                Instant::now().checked_add(LAST_WORD),
                None,
            );
            // Where a server is ended by a signal, that would come before it has
            // read a word.
            if told.is_ok() && cfg!(not(windows)) {
                self.stdin = None;
                wait_for(&mut self.child, LAST_WORD);
            }
        }
        self.terminate();
    }

    /// Sends a notification under the same write deadline as a request.
    fn notify(&mut self, method: &str, params: Option<&Value>, timeout: Duration) -> Result<()> {
        self.write(
            protocol::notification(method, params),
            method,
            timeout,
            Instant::now().checked_add(timeout),
            None,
        )
    }

    /// A blocked pipe write must not block the thread supervising the child.
    fn write(
        &mut self,
        frame: String,
        method: &str,
        timeout: Duration,
        deadline: Option<Instant>,
        cancelled: Option<&dyn Fn() -> bool>,
    ) -> Result<()> {
        let Some(mut stdin) = self.stdin.take() else {
            self.unsent = true;
            return Err(RuneError::new(
                ErrorCode::TransportFailure,
                "the mcp input pipe is closed",
            ));
        };
        let (sender, written) = rune_core::channel::bounded(1);
        std::thread::Builder::new()
            .name("rune-mcp-write".to_owned())
            .spawn(move || {
                let result = stdin
                    .write_all(frame.as_bytes())
                    .and_then(|()| stdin.flush());
                let _ = sender.send((stdin, result));
            })?;
        loop {
            if let Err(error) = check_cancelled(cancelled) {
                self.terminate();
                return Err(error);
            }
            if remaining(deadline).is_zero() {
                self.terminate();
                return Err(timeout_error(&self.server, method, timeout));
            }
            match written.recv_timeout(remaining(deadline).min(CANCELLATION_POLL)) {
                Ok((stdin, result)) => {
                    self.stdin = Some(stdin);
                    // A frame the pipe refused never reached the server whole.
                    self.unsent = result.is_err();
                    // A server that exited before reading says why on its
                    // diagnostics stream, which the error quotes.
                    return result.map_err(|err| {
                        self.with_stderr(RuneError::new(
                            ErrorCode::TransportFailure,
                            format!("could not write to server `{}`: {err}", self.server),
                        ))
                    });
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    self.unsent = true;
                    return Err(RuneError::new(
                        ErrorCode::TransportFailure,
                        "the mcp input writer stopped",
                    ));
                }
            }
        }
    }

    /// Closes the server's input, which asks it to leave, and ends its whole
    /// tree when it has not after a moment.
    ///
    /// No signal can ask it here, and a program that ends another by its id takes
    /// about a second each time it runs.
    #[cfg(windows)]
    fn terminate(&mut self) {
        self.stdin = None;
        wait_for(&mut self.child, TERMINATE_GRACE);
        // Dropping the guard ends what the server started too, also when the
        // server itself has left.
        if self.tree.take().is_none() {
            signal_group(self.child.id(), "KILL");
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// Ends the child process group and closes the pipes.
    #[cfg(not(windows))]
    fn terminate(&mut self) {
        // Nothing to do for the guard here: the group is signalled.
        let _ = self.tree.take();
        signal_group(self.child.id(), "TERM");
        if !wait_for(&mut self.child, TERMINATE_GRACE) {
            signal_group(self.child.id(), "KILL");
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

impl Drop for StdioSession {
    fn drop(&mut self) {
        self.terminate();
    }
}

/// Delivers a signal to a child's process group.
///
/// This crate forbids unsafe code and the standard library exposes no signal
/// API, so the signal is delivered by running a program that can send one.
#[cfg(unix)]
fn signal_group(group: u32, name: &str) {
    let target = format!("-{group}");
    for program in KILL_PROGRAMS {
        let delivered = Command::new(program)
            .args(["-s", name, "--", target.as_str()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if delivered {
            return;
        }
    }
}

/// Delivers no signal, on a platform with no process groups to signal.
///
/// A tree is ended through the platform's own tool instead, which is the same
/// approach the signal path takes elsewhere: this crate forbids unsafe code and
/// the standard library ends one process rather than the tree it started.
#[cfg(not(unix))]
fn signal_group(pid: u32, name: &str) {
    let mut command = Command::new("taskkill");
    command.args(["/PID", &pid.to_string(), "/T"]);
    if name == "KILL" {
        command.arg("/F");
    }
    let _ = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Waits up to `limit` for a child to exit.
fn wait_for(child: &mut Child, limit: Duration) -> bool {
    let deadline = Instant::now().checked_add(limit);
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return true,
            Ok(None) => {}
        }
        if deadline.is_none_or(|deadline| Instant::now() >= deadline) {
            return false;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// Reads frames from a child's output until it ends.
fn read_frames(stdout: std::process::ChildStdout, sender: &Sender<Event>) {
    let mut reader = BufReader::with_capacity(CHUNK_BYTES, stdout);
    loop {
        match protocol::read_line(&mut reader, MAX_FRAME_BYTES) {
            Ok(Some(line)) => {
                if sender.send(Event::Line(line)).is_err() {
                    return;
                }
            }
            Ok(None) => {
                let _ = sender.send(Event::End);
                return;
            }
            Err(error) => {
                let _ = sender.send(Event::Failed(error));
                return;
            }
        }
    }
}

/// Bytes of a server's diagnostics kept for error messages.
const STDERR_TAIL_BYTES: usize = 8 * 1024;

/// Characters of those diagnostics an error message quotes.
const STDERR_QUOTED_CHARS: usize = 800;

/// The end of what a server wrote to its diagnostics stream, and whether the
/// stream has ended.
#[derive(Clone, Default, Debug)]
struct StderrTail(Arc<(Mutex<std::collections::VecDeque<u8>>, AtomicBool)>);

impl StderrTail {
    fn push(&self, bytes: &[u8]) {
        let mut tail = self.0.0.lock().unwrap_or_else(PoisonError::into_inner);
        tail.extend(bytes);
        let excess = tail.len().saturating_sub(STDERR_TAIL_BYTES);
        tail.drain(..excess);
    }

    fn close(&self) {
        self.0.1.store(true, Ordering::SeqCst);
    }

    /// The last lines written, made printable, or `None` when there were none.
    ///
    /// A server that just exited may still have bytes in flight, so this waits
    /// briefly for the stream to end before reading what it holds.
    fn text(&self) -> Option<String> {
        let waited = Instant::now();
        while !self.0.1.load(Ordering::SeqCst) && waited.elapsed() < Duration::from_millis(200) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let bytes: Vec<u8> = self
            .0
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .copied()
            .collect();
        let text = String::from_utf8_lossy(&bytes);
        let printable: String = text
            .trim()
            .chars()
            .map(|character| {
                if character.is_control() && character != '\n' {
                    ' '
                } else {
                    character
                }
            })
            .collect();
        if printable.is_empty() {
            return None;
        }
        let skip = printable
            .chars()
            .count()
            .saturating_sub(STDERR_QUOTED_CHARS);
        let quoted: String = printable.chars().skip(skip).collect();
        Some(quoted.replace('\n', " | "))
    }
}

/// Reads a child's diagnostics, keeping the end of them for error messages.
///
/// A server that writes more diagnostics than a pipe holds would block on that
/// write and stop answering, so the pipe is drained continuously.
fn drain(stderr: std::process::ChildStderr, tail: StderrTail) {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut scratch = [0_u8; CHUNK_BYTES];
        while let Ok(read) = reader.read(&mut scratch) {
            if read == 0 {
                break;
            }
            tail.push(scratch.get(..read).unwrap_or_default());
        }
        tail.close();
    });
}

/// A server reached over streamable HTTP.
///
/// Absent on a target with no socket, where the transport is refused at
/// connect time rather than compiled.
#[cfg(not(target_family = "wasm"))]
#[derive(Clone, Debug)]
struct HttpSession {
    /// Name of the server, for error messages.
    server: String,
    /// Endpoint every request is posted to.
    url: String,
    /// Agent carrying the connection pool.
    agent: ureq::Agent,
    /// Headers sent with every request.
    headers: Vec<(String, String)>,
    /// Headers whose value is read from an environment variable.
    header_env: Vec<(String, String)>,
    /// Where environment values come from.
    variables: Arc<dyn Variables>,
    /// Variable holding a bearer token, when one is configured.
    bearer_token_env: Option<String>,
    /// Stored login tokens, when the server was logged in to.
    authorizer: Option<Arc<dyn Authorizer>>,
    /// Counter behind request identifiers.
    next_id: u64,
    /// Whether the last request failed before the server took it.
    unsent: bool,
    /// The session the server assigned at initialization, sent back with
    /// every later request so a server that keeps state per session finds it.
    session_id: Option<String>,
    /// The revision negotiated at initialization, sent with every later
    /// request as the transport requires.
    protocol_version: Option<String>,
    /// Whether the server is spoken to without a handshake.
    stateless: bool,
    /// What it refused the last request with.
    refusal: Option<RpcError>,
    /// The arguments each tool wants repeated in headers.
    mirrored: Arc<SortedMap<String, Vec<stateless::Mirrored>>>,
    /// Longest a connection may stay silent.
    silence: Duration,
    /// Closes the connections of this session.
    hang_up: Arc<HangUp>,
}

#[cfg(not(target_family = "wasm"))]
impl HttpSession {
    /// Builds a session for an HTTP endpoint.
    fn open(
        config: &ServerConfig,
        url: &str,
        headers: &SortedMap<String, String>,
        header_env: &SortedMap<String, String>,
        variables: &Arc<dyn Variables>,
        bearer_token_env: Option<&str>,
        authorizer: Option<Arc<dyn Authorizer>>,
    ) -> Result<Self> {
        let (silence, hang_up) = (silence(config), Arc::default());
        Ok(Self {
            server: config.name.clone(),
            url: url.to_owned(),
            agent: session_agent(silence, &hang_up),
            headers: pairs(headers),
            header_env: pairs(header_env),
            variables: Arc::clone(variables),
            bearer_token_env: bearer_token_env.map(str::to_owned),
            authorizer,
            next_id: 1,
            unsent: false,
            session_id: None,
            protocol_version: None,
            stateless: false,
            refusal: None,
            mirrored: Arc::default(),
            silence,
            hang_up,
        })
    }

    /// Speaks to the server without a handshake from here on, or no longer.
    fn set_stateless(&mut self, is: bool) {
        self.stateless = is;
        self.session_id = None;
        self.protocol_version = is.then(|| STATELESS_VERSION.to_owned());
        self.hang_up.watched.store(is, Ordering::SeqCst);
    }

    /// Closes the connection a request still waits on, and goes on with others.
    fn hang_up(&mut self) {
        self.hang_up.now.store(true, Ordering::SeqCst);
        self.hang_up = Arc::default();
        self.hang_up.watched.store(true, Ordering::SeqCst);
        self.agent = session_agent(self.silence, &self.hang_up);
    }

    /// Notes what the server refused a request with, and returns it as an error.
    fn note_refusal(&mut self, refusal: RpcError) -> RuneError {
        self.unsent |= self.stateless && stateless::turned_away(&refusal);
        let error = refusal.to_rune();
        self.refusal = Some(refusal);
        error
    }

    /// Sends a request and returns its result.
    fn request(
        &mut self,
        method: &str,
        params: Option<&Value>,
        timeout: Duration,
    ) -> Result<Value> {
        let (result, rest) = self.send(method, params, timeout, &mut |_| Ok(()))?;
        finish(rest);
        Ok(result)
    }

    /// Sends a request and returns its result as soon as it is there, with the
    /// rest of the stream it came on. Reports that come before it go to `report`.
    fn send(
        &mut self,
        method: &str,
        params: Option<&Value>,
        timeout: Duration,
        report: &mut dyn FnMut(Value) -> Result<()>,
    ) -> Result<(Value, Option<Rest>)> {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let initializing = method == INITIALIZE;
        if initializing {
            // A new initialization opens a new session.
            self.session_id = None;
            self.protocol_version = None;
        }
        let headers = match params.filter(|_| self.stateless) {
            Some(params) => stateless::headers(method, params, &self.mirrored),
            None => Vec::new(),
        };
        let body = encode(Some(id), method, params);
        let response = self.post(&body, &headers, timeout, initializing)?;
        let (outcome, rest) = read_reply(response, id, report)?;
        let result = outcome.map_err(|refusal| self.note_refusal(refusal))?;
        if initializing {
            self.protocol_version = result
                .get("protocolVersion")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
        Ok((result, rest))
    }

    /// Sends a notification and accepts any successful reply.
    fn notify(&mut self, method: &str, params: Option<&Value>, timeout: Duration) -> Result<()> {
        let response = self.post(&encode(None, method, params), &[], timeout, false)?;
        read_body(response, MAX_FRAME_BYTES).map(|_| ())
    }

    /// Whether the endpoint answers a GET with an event stream, the sign of a
    /// server that speaks only the legacy transport.
    fn offers_legacy_stream(&self, timeout: Duration) -> bool {
        let Ok(response) = self
            .agent
            .get(&self.url)
            .config()
            .timeout_global(Some(timeout))
            .build()
            .header("accept", "text/event-stream")
            .call()
        else {
            return false;
        };
        response.status().as_u16() == 200
            && response
                .headers()
                .get("content-type")
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.starts_with("text/event-stream"))
    }

    /// Posts one frame and returns the reply, its body unread.
    fn post(
        &mut self,
        body: &str,
        headers: &[(String, String)],
        timeout: Duration,
        initializing: bool,
    ) -> Result<ureq::http::Response<ureq::Body>> {
        self.unsent = false;
        self.refusal = None;
        let mut refreshed = false;
        let response = loop {
            let mut request = self
                .agent
                .post(&self.url)
                .config()
                .timeout_global(Some(timeout.min(LONGEST)))
                .build()
                .header("content-type", "application/json")
                .header("accept", "application/json, text/event-stream");
            if let Some(session) = &self.session_id {
                request = request.header("mcp-session-id", session.as_str());
            }
            if let Some(version) = &self.protocol_version {
                request = request.header("mcp-protocol-version", version.as_str());
            }
            for (name, value) in headers {
                request = request.header(name.as_str(), value.as_str());
            }
            request = self.authorize(request)?;
            let response = match request.send(body) {
                Ok(response) => response,
                Err(err) => {
                    self.unsent = never_connected(&err);
                    return Err(transport_error(&self.server, &err));
                }
            };
            if response.status().as_u16() != 401 {
                break response;
            }
            // One refresh per rejection, then the request is sent once more.
            match &self.authorizer {
                Some(authorizer) if !refreshed && authorizer.refresh() => refreshed = true,
                Some(_) => return Err(needs_login(&self.server)),
                None => return Err(unauthorized(&self.server)),
            }
        };
        let status = response.status().as_u16();
        if initializing
            && status < 300
            && let Some(session) = response
                .headers()
                .get("mcp-session-id")
                .and_then(|value| value.to_str().ok())
                .filter(|value| !value.is_empty())
        {
            self.session_id = Some(session.to_owned());
        }
        if status >= 400 {
            let refusal = matches!(status, 400 | 404 | 405)
                .then(|| read_refusal(response))
                .flatten();
            let sign = refusal.as_ref().map_or(Sign::None, stateless::sign);
            if initializing
                && matches!(status, 404 | 405)
                && sign == Sign::None
                && self.offers_legacy_stream(timeout)
            {
                return Err(legacy_sse(&self.server));
            }
            // A server answers 404 to a request on a session it no longer
            // holds; the request did not run, and a new session takes it.
            self.unsent = !initializing && status == 404;
            let refused = refusal.map(|refusal| self.note_refusal(refusal));
            if let Some(error) = refused.filter(|_| self.stateless) {
                return Err(error);
            }
            return Err(RuneError::new(
                ErrorCode::RequestRejected,
                format!("server `{}` answered {status}", self.server),
            )
            .with_observed(status.to_string()));
        }
        Ok(response)
    }

    /// Applies the configured headers and credential.
    ///
    /// Values are read at request time rather than at connect time, so a token
    /// rotated in the environment is picked up without a reload.
    fn authorize(
        &self,
        mut request: ureq::RequestBuilder<ureq::typestate::WithBody>,
    ) -> Result<ureq::RequestBuilder<ureq::typestate::WithBody>> {
        for (name, value) in &self.headers {
            request = request.header(name.as_str(), value.as_str());
        }
        for (name, variable) in &self.header_env {
            let value = self
                .variables
                .value(variable)
                .ok_or_else(|| credential_missing(&self.server, variable))?;
            request = request.header(name.as_str(), value.as_str());
        }
        if let Some(variable) = &self.bearer_token_env {
            let token = self
                .variables
                .value(variable)
                .ok_or_else(|| credential_missing(&self.server, variable))?;
            request = request.header("authorization", format!("Bearer {token}").as_str());
        } else if let Some(token) = self
            .authorizer
            .as_ref()
            .and_then(|authorizer| authorizer.token())
        {
            request = request.header("authorization", format!("Bearer {token}").as_str());
        }
        Ok(request)
    }
}

/// A server reached the legacy way: an event stream plus a message endpoint.
///
/// The stream is opened for each request and dropped once the response has been
/// read. Reusing one stream would be cheaper, but a long-lived read cannot be
/// cancelled from another thread without unsafe code, and a hung stream would
/// then outlive the call that opened it. Opening per request keeps every
/// operation inside its own timeout.
///
/// Absent on a target with no socket, where the transport is refused at
/// connect time rather than compiled.
#[cfg(not(target_family = "wasm"))]
#[derive(Clone, Debug)]
struct SseSession {
    /// Name of the server, for error messages.
    server: String,
    /// Endpoint opened as an event stream.
    url: String,
    /// Agent carrying the connection pool.
    agent: ureq::Agent,
    /// Counter behind request identifiers.
    next_id: u64,
}

#[cfg(not(target_family = "wasm"))]
impl SseSession {
    /// Builds a session for an event stream endpoint.
    fn open(config: &ServerConfig, url: &str) -> Result<Self> {
        Ok(Self {
            server: config.name.clone(),
            url: url.to_owned(),
            agent: session_agent(silence(config), &Arc::default()),
            next_id: 1,
        })
    }

    /// Sends a request and returns its result.
    fn request(
        &mut self,
        method: &str,
        params: Option<&Value>,
        timeout: Duration,
    ) -> Result<Value> {
        self.send(method, params, timeout, &mut |_| Ok(()))
    }

    /// Sends a request and returns its result. Reports that come before it go to
    /// `report`.
    fn send(
        &mut self,
        method: &str,
        params: Option<&Value>,
        timeout: Duration,
        report: &mut dyn FnMut(Value) -> Result<()>,
    ) -> Result<Value> {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let deadline = Instant::now().checked_add(timeout);
        let (mut stream, endpoint) = self.stream(timeout)?;
        let posted = self.post(
            &endpoint,
            &encode(Some(id), method, params),
            remaining(deadline),
        )?;
        // Some servers answer a POST directly; the legacy flow answers on the
        // stream. Both are accepted, and a direct answer is authoritative.
        if let Some(body) = posted
            && !body.trim().is_empty()
            && body.trim_start().starts_with('{')
        {
            return protocol::response_from_body(&body, id);
        }
        loop {
            let Some(frame) = next_event(&mut stream)? else {
                return Err(RuneError::new(
                    ErrorCode::TransportFailure,
                    format!(
                        "server `{}` closed the event stream during `{method}`",
                        self.server
                    ),
                ));
            };
            match protocol::parse_incoming(&frame)? {
                Incoming::Response { id: got, outcome } if got == id => {
                    return outcome.map_err(response_error);
                }
                Incoming::Progress(params) => report(params)?,
                _ => {}
            }
            if remaining(deadline).is_zero() {
                return Err(timeout_error(&self.server, method, timeout));
            }
        }
    }

    /// Sends a notification.
    fn notify(&mut self, method: &str, params: Option<&Value>, timeout: Duration) -> Result<()> {
        let deadline = Instant::now().checked_add(timeout);
        let (_stream, endpoint) = self.stream(timeout)?;
        self.post(
            &endpoint,
            &encode(None, method, params),
            remaining(deadline),
        )
        .map(|_| ())
    }

    /// Opens the event stream and reads the message endpoint from it.
    fn stream(&self, timeout: Duration) -> Result<(SseStream, String)> {
        let response = self
            .agent
            .get(&self.url)
            .config()
            .timeout_global(Some(timeout.min(LONGEST)))
            .build()
            .header("accept", "text/event-stream")
            .call()
            .map_err(|err| transport_error(&self.server, &err))?;
        if response.status().as_u16() != 200 {
            return Err(RuneError::new(
                ErrorCode::RequestRejected,
                format!(
                    "the event stream of server `{}` answered {}",
                    self.server,
                    response.status().as_u16()
                ),
            ));
        }
        let mut stream = SseStream {
            reader: BufReader::new(response.into_body().into_reader()),
            event: String::new(),
            server: self.server.clone(),
        };
        loop {
            let Some((name, payload)) = stream.next_pair()? else {
                return Err(RuneError::new(
                    ErrorCode::ProtocolViolation,
                    format!(
                        "server `{}` closed the event stream before naming a message endpoint",
                        self.server
                    ),
                ));
            };
            if name == "endpoint" {
                return Ok((stream, resolve_endpoint(&self.url, &payload)));
            }
        }
    }

    /// Posts one frame to the message endpoint.
    fn post(&self, endpoint: &str, body: &str, timeout: Duration) -> Result<Option<String>> {
        let response = self
            .agent
            .post(endpoint)
            .config()
            .timeout_global(Some(timeout.min(LONGEST)))
            .build()
            .header("content-type", "application/json")
            .send(body)
            .map_err(|err| transport_error(&self.server, &err))?;
        let status = response.status().as_u16();
        if status == 401 {
            return Err(unauthorized(&self.server));
        }
        if status >= 400 {
            return Err(RuneError::new(
                ErrorCode::RequestRejected,
                format!("server `{}` answered {status}", self.server),
            ));
        }
        Ok(Some(read_body(response, MAX_FRAME_BYTES)?))
    }
}

/// An event stream, read one frame at a time.
///
/// Only the legacy SSE transport reads one, so this goes with it.
#[cfg(not(target_family = "wasm"))]
struct SseStream {
    /// Lines of the stream.
    reader: BufReader<ureq::BodyReader<'static>>,
    /// Event name of the frame being read.
    event: String,
    /// Name of the server, for error messages.
    server: String,
}

#[cfg(not(target_family = "wasm"))]
impl std::fmt::Debug for SseStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SseStream")
            .field("server", &self.server)
            .finish_non_exhaustive()
    }
}

#[cfg(not(target_family = "wasm"))]
impl SseStream {
    /// Reads the next `(event name, payload)` pair.
    fn next_pair(&mut self) -> Result<Option<(String, String)>> {
        loop {
            let Some(line) = self.line()? else {
                return Ok(None);
            };
            if line.is_empty() {
                continue;
            }
            if let Some(name) = line.strip_prefix("event:") {
                name.trim().clone_into(&mut self.event);
                continue;
            }
            if let Some(payload) = line.strip_prefix("data:") {
                let name = std::mem::take(&mut self.event);
                return Ok(Some((name, payload.trim().to_owned())));
            }
        }
    }

    /// Reads one line of the stream, without its terminator.
    ///
    /// The line is read through the same capped reader the other transports
    /// use, so a stream that never emits a newline is refused rather than
    /// buffered until memory runs out. Blank lines are skipped here; they
    /// separate events and carry nothing.
    fn line(&mut self) -> Result<Option<String>> {
        protocol::read_frame(&mut self.reader, MAX_FRAME_BYTES)
    }
}

/// Reads the next message payload from a stream, skipping bookkeeping events.
#[cfg(not(target_family = "wasm"))]
fn next_event(stream: &mut SseStream) -> Result<Option<String>> {
    loop {
        let Some((name, payload)) = stream.next_pair()? else {
            return Ok(None);
        };
        if payload.is_empty() {
            continue;
        }
        if name.is_empty() || name == "message" {
            return Ok(Some(payload));
        }
    }
}

/// Resolves an endpoint a server named relative to its stream URL.
///
/// Pure string handling with no transport dependency, and the unit tests cover
/// it on every target.
#[cfg_attr(target_family = "wasm", allow(dead_code))]
fn resolve_endpoint(base: &str, endpoint: &str) -> String {
    if endpoint.starts_with("http://") || endpoint.starts_with("https://") {
        return endpoint.to_owned();
    }
    if endpoint.starts_with('/') {
        let (scheme, rest) = base.split_once("://").unwrap_or(("http", base));
        let authority = rest.split('/').next().unwrap_or(rest);
        return format!("{scheme}://{authority}{endpoint}");
    }
    format!("{}/{}", base.trim_end_matches('/'), endpoint)
}

/// Builds the HTTP agent shared by the remote transports and OAuth exchange.
#[cfg(not(target_family = "wasm"))]
pub(super) fn http_agent() -> ureq::Agent {
    agent_with(super::http_transport::Connector::default())
}

/// The agent of one server's session. A call may last as long as its server
/// reports progress; a connection that stays silent does not.
#[cfg(not(target_family = "wasm"))]
fn session_agent(silence: Duration, hang_up: &Arc<HangUp>) -> ureq::Agent {
    agent_with(super::http_transport::Connector {
        silence: Some(silence),
        hang_up: Arc::clone(hang_up),
        ..Default::default()
    })
}

/// Longest a connection to a server may stay silent.
#[cfg(not(target_family = "wasm"))]
fn silence(config: &ServerConfig) -> Duration {
    let silence = config.operation_timeout().max(config.startup_timeout());
    silence.saturating_add(MARGIN)
}

#[cfg(not(target_family = "wasm"))]
fn agent_with(connector: super::http_transport::Connector) -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .proxy(env_proxy(&|name| std::env::var(name).ok()))
        .tls_config(extra_roots())
        .build();
    ureq::Agent::with_parts(
        config,
        connector,
        ureq::unversioned::resolver::DefaultResolver::default(),
    )
}

/// The proxy named in the environment, with loopback hosts and `NO_PROXY` exempt.
///
/// The same rules as the model transport, which this crate does not depend
/// on; the tests hold both to the same vectors.
#[cfg(not(target_family = "wasm"))]
fn env_proxy(lookup: &dyn Fn(&str) -> Option<String>) -> Option<ureq::Proxy> {
    let value = [
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "HTTP_PROXY",
        "http_proxy",
    ]
    .iter()
    .find_map(|name| lookup(name).filter(|value| !value.trim().is_empty()))?;
    let parsed = ureq::Proxy::new(value.trim()).ok()?;
    let mut builder = ureq::Proxy::builder(parsed.protocol())
        .host(parsed.host())
        .port(parsed.port());
    if let Some(username) = parsed.username() {
        builder = builder.username(username);
    }
    if let Some(password) = parsed.password() {
        builder = builder.password(password);
    }
    let listed = ["NO_PROXY", "no_proxy"]
        .iter()
        .find_map(|name| lookup(name).filter(|value| !value.trim().is_empty()))
        .unwrap_or_default();
    for host in listed
        .split(',')
        .map(str::trim)
        .filter(|host| !host.is_empty())
        .chain(["localhost", "127.0.0.1", "::1", "[::1]"])
    {
        builder = builder.no_proxy(host);
    }
    builder.build().ok()
}

/// The roots MCP requests trust: `SSL_CERT_FILE` plus the system bundle, when
/// the file holds any certificate, and the built-in roots otherwise.
#[cfg(not(target_family = "wasm"))]
fn extra_roots() -> ureq::tls::TlsConfig {
    let certificates = |pem: &[u8]| -> Vec<ureq::tls::Certificate<'static>> {
        ureq::tls::parse_pem(pem)
            .filter_map(|item| match item {
                Ok(ureq::tls::PemItem::Certificate(certificate)) => Some(certificate),
                _ => None,
            })
            .collect()
    };
    let mut roots = match rune_core::tls::extra_ca_bundle() {
        Some(Ok(bytes)) => certificates(&bytes),
        _ => Vec::new(),
    };
    let root_certs = if roots.is_empty() {
        ureq::tls::RootCerts::WebPki
    } else {
        if let Some((_, system)) = rune_core::tls::system_bundle() {
            roots.extend(certificates(&system));
        }
        ureq::tls::RootCerts::Specific(Arc::new(roots))
    };
    ureq::tls::TlsConfig::builder()
        .root_certs(root_certs)
        .build()
}

/// Copies a string map into request order.
#[cfg(not(target_family = "wasm"))]
fn pairs(map: &SortedMap<String, String>) -> Vec<(String, String)> {
    map.iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

/// Encodes a request or notification frame.
///
/// Only the remote transports build frames by hand; the stdio transport encodes
/// each one where it writes it. The unit tests cover it on every target.
#[cfg_attr(target_family = "wasm", allow(dead_code))]
fn encode(id: Option<u64>, method: &str, params: Option<&Value>) -> String {
    match id {
        Some(id) => protocol::request(id, method, params),
        None => protocol::notification(method, params),
    }
}

/// Returns the time left against a deadline.
fn remaining(deadline: Option<Instant>) -> Duration {
    deadline.map_or(Duration::MAX, |deadline| {
        deadline.saturating_duration_since(Instant::now())
    })
}

/// Reads a reply body, refusing one past the frame cap.
#[cfg(not(target_family = "wasm"))]
fn read_body(response: ureq::http::Response<ureq::Body>, cap: usize) -> Result<String> {
    let limit = u64::try_from(cap.saturating_add(1)).unwrap_or(u64::MAX);
    let mut reader = response.into_body().into_reader().take(limit);
    let mut buffer: Vec<u8> = Vec::new();
    reader.read_to_end(&mut buffer).map_err(RuneError::from)?;
    if buffer.len() > cap {
        return Err(RuneError::too_large("frame", buffer.len(), cap)
            .with_hint("the server sent one reply larger than the frame cap"));
    }
    String::from_utf8(buffer).map_err(|err| {
        RuneError::new(
            ErrorCode::ProtocolViolation,
            format!("a reply is not valid UTF-8: {err}"),
        )
    })
}

/// What follows the answer on the stream it came on.
#[cfg(not(target_family = "wasm"))]
type Rest = BufReader<ureq::BodyReader<'static>>;

/// Reads a stream to its end, which its server closes after the answer, so that
/// the connection serves the next request too.
#[cfg(not(target_family = "wasm"))]
fn finish(rest: Option<Rest>) {
    if let Some(rest) = rest {
        let most = u64::try_from(MAX_FRAME_BYTES).unwrap_or(u64::MAX);
        let _ = std::io::copy(&mut rest.take(most), &mut std::io::sink());
    }
}

/// Longest body of a refused request that is read for what it says.
#[cfg(not(target_family = "wasm"))]
const REFUSAL_BYTES: usize = 64 * 1024;

/// What a server says in the body of a refused request, when that is a message
/// of the protocol.
#[cfg(not(target_family = "wasm"))]
fn read_refusal(response: ureq::http::Response<ureq::Body>) -> Option<RpcError> {
    let kind = response.headers().get("content-type")?;
    if !kind.as_bytes().starts_with(b"application/json") {
        return None;
    }
    protocol::refusal(&read_body(response, REFUSAL_BYTES).ok()?)
}

/// Reads the answer to request `id` from a reply: one document, or a stream on
/// which reports can come before it.
#[cfg(not(target_family = "wasm"))]
fn read_reply(
    response: ureq::http::Response<ureq::Body>,
    id: u64,
    report: &mut dyn FnMut(Value) -> Result<()>,
) -> Result<(std::result::Result<Value, RpcError>, Option<Rest>)> {
    let streamed = response
        .headers()
        .get("content-type")
        .is_some_and(|kind| kind.as_bytes().starts_with(b"text/event-stream"));
    if !streamed {
        let body = read_body(response, MAX_FRAME_BYTES)?;
        return Ok((protocol::outcome_from_body(&body, id)?, None));
    }
    let mut stream = BufReader::new(response.into_body().into_reader());
    while let Some(line) = protocol::read_line(&mut stream, MAX_FRAME_BYTES)? {
        let line = String::from_utf8_lossy(&line);
        match protocol::data_line(&line).map(protocol::parse_incoming) {
            Some(Ok(Incoming::Response { id: got, outcome })) if got == id => {
                return Ok((outcome, Some(stream)));
            }
            Some(Ok(Incoming::Progress(params))) => report(params)?,
            _ => {}
        }
    }
    Err(protocol::unmatched(id))
}

/// Maps a server-reported failure onto the taxonomy.
fn response_error(error: RpcError) -> RuneError {
    if error.code == UNAUTHORIZED_CODE {
        return RuneError::new(ErrorCode::AuthenticationRequired, error.message);
    }
    error.to_rune()
}

/// Maps a transport failure onto the taxonomy.
#[cfg(not(target_family = "wasm"))]
fn transport_error(server: &str, err: &ureq::Error) -> RuneError {
    let code = match err {
        ureq::Error::Timeout(_) => ErrorCode::Timeout,
        _ => ErrorCode::TransportFailure,
    };
    RuneError::new(code, format!("server `{server}`: {err}"))
}

/// Whether a transport failure happened before a connection was made, so the
/// server cannot have received the request.
#[cfg(not(target_family = "wasm"))]
fn never_connected(err: &ureq::Error) -> bool {
    match err {
        ureq::Error::HostNotFound
        | ureq::Error::ConnectionFailed
        | ureq::Error::ConnectProxyFailed(_) => true,
        ureq::Error::Io(error) => matches!(
            error.kind(),
            std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::AddrNotAvailable
        ),
        _ => false,
    }
}

/// Whether a remote server answered a request with one of these statuses.
fn answered_status(error: &RuneError, statuses: &[&str]) -> bool {
    error.code() == ErrorCode::RequestRejected
        && (error.detail().observed.as_deref()).is_some_and(|status| statuses.contains(&status))
}

/// Whether a failure to connect says the server is gone rather than down: its
/// command does not exist, or its URL answers 404 or 410.
fn is_gone(error: &RuneError) -> bool {
    let observed = error.detail().observed.as_deref();
    match error.code() {
        ErrorCode::TransportFailure => observed == Some(COMMAND_NOT_FOUND),
        ErrorCode::RequestRejected => matches!(observed, Some("404" | "410")),
        _ => false,
    }
}

/// The error a call to a server that is gone fails with.
fn unavailable(server: &str) -> RuneError {
    RuneError::new(
        ErrorCode::InvalidState,
        format!("MCP server {server} is unavailable for this session"),
    )
    .with_hint(format!(
        "fix its declaration, then reconnect it with /mcp reconnect {server}"
    ))
}

/// The error used when a credential is rejected.
#[cfg(not(target_family = "wasm"))]
fn unauthorized(server: &str) -> RuneError {
    RuneError::new(
        ErrorCode::AuthenticationRequired,
        format!("server `{server}` rejected the credential"),
    )
    .with_hint("check the token the configured environment variable holds")
}

/// The error used when a logged-in server rejects its tokens for good.
#[cfg(not(target_family = "wasm"))]
fn needs_login(server: &str) -> RuneError {
    RuneError::new(
        ErrorCode::AuthenticationRequired,
        format!("MCP server {server} needs login"),
    )
    .with_hint(format!("run rune mcp login {server}"))
}

/// The error used for a server that speaks only the legacy SSE transport.
#[must_use]
pub fn legacy_sse(server: &str) -> RuneError {
    RuneError::new(
        ErrorCode::Unsupported,
        format!(
            "MCP server {server} offers only the legacy SSE transport, which is not supported; use its Streamable HTTP endpoint"
        ),
    )
}

/// The error used when a configured credential variable is unset.
#[cfg(not(target_family = "wasm"))]
fn credential_missing(server: &str, variable: &str) -> RuneError {
    RuneError::new(
        ErrorCode::AuthenticationRequired,
        format!("`{variable}` is not set for server `{server}`"),
    )
    .with_hint("export the variable before starting Rune")
}

/// The error used when a transport needs a socket the target does not have.
///
/// Returned at connect time so the server lands in the failure report with a
/// reason rather than appearing connected and then failing on first use.
#[cfg(target_family = "wasm")]
fn no_socket(server: &str, kind: &str) -> RuneError {
    RuneError::new(
        ErrorCode::Unsupported,
        format!("server `{server}` uses the `{kind}` transport, which this build cannot reach"),
    )
    .with_hint("use a stdio transport, or run a build with a socket")
}

/// The error used when an operation outlives its timeout.
fn timeout_error(server: &str, method: &str, timeout: Duration) -> RuneError {
    RuneError::new(
        ErrorCode::Timeout,
        format!(
            "server `{server}` did not answer `{method}` within {} ms",
            timeout.as_millis()
        ),
    )
    .with_hint("raise mcp_operation_timeout_ms for a slow server")
}

/// The error used when a call outlives the limit for one call.
fn too_long(what: &str, limit: Duration) -> RuneError {
    RuneError::new(
        ErrorCode::Timeout,
        format!(
            "{what} after {} ms, the most one call may take",
            limit.as_millis()
        ),
    )
    .with_hint("raise mcp_call_limit_ms for longer calls")
}

/// Whether a request failed in a way that may not last: no connection, no
/// answer in time, or an error of the server or something in front of it.
fn is_passing(error: &RuneError) -> bool {
    let observed = error.detail().observed.as_deref();
    match error.code() {
        ErrorCode::TransportFailure | ErrorCode::Timeout => true,
        // Asked again too soon is no answer about what was asked.
        ErrorCode::RequestRejected => observed
            .is_some_and(|status| status.starts_with('5') || matches!(status, "408" | "429")),
        _ => false,
    }
}

/// Returns the wall clock in milliseconds since the Unix epoch.
#[must_use]
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// What a credential's reported lifetime says about using it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Expiry {
    /// The server reported no expiry, so only a rejection can say the credential
    /// is no longer accepted.
    Unknown,
    /// The reported expiry has passed.
    Passed,
    /// The reported expiry is still ahead.
    Ahead,
}

/// A credential's reported lifetime.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Credential {
    /// Expiry the server reported, in milliseconds since the Unix epoch.
    pub expires_at_ms: Option<u64>,
}

impl Credential {
    /// Classifies the credential against a clock reading.
    ///
    /// An unreported expiry is [`Expiry::Unknown`], and an unknown expiry is
    /// treated as usable. Refusing a credential because its lifetime is
    /// unstated latches a healthy server into a failed state for the rest of the
    /// session, which is worse than one rejected request that recovers.
    #[must_use]
    pub const fn state(&self, now_ms: u64) -> Expiry {
        match self.expires_at_ms {
            None => Expiry::Unknown,
            Some(expiry) if now_ms >= expiry => Expiry::Passed,
            Some(_) => Expiry::Ahead,
        }
    }

    /// Returns true when the credential may be used as it stands.
    #[must_use]
    pub const fn is_usable(&self, now_ms: u64) -> bool {
        !matches!(self.state(now_ms), Expiry::Passed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Environment, target URL, and whether the request is proxied.
    #[cfg(not(target_family = "wasm"))]
    type ProxyVector = (&'static [(&'static str, &'static str)], &'static str, bool);

    /// The vectors the model transport's proxy rules are checked against.
    #[cfg(not(target_family = "wasm"))]
    const PROXY_VECTORS: &[ProxyVector] = &[
        (
            &[("HTTPS_PROXY", "http://127.0.0.1:3128")],
            "https://api.example.test/v1",
            true,
        ),
        (
            &[("HTTPS_PROXY", "http://127.0.0.1:3128")],
            "http://127.0.0.1:11434/v1",
            false,
        ),
        (
            &[
                ("HTTPS_PROXY", "http://127.0.0.1:3128"),
                ("NO_PROXY", "other.test, api.example.test"),
            ],
            "https://api.example.test/v1",
            false,
        ),
        (
            &[("HTTP_PROXY", "http://127.0.0.1:3128")],
            "https://api.example.test/v1",
            true,
        ),
        (
            &[("ALL_PROXY", "socks5://127.0.0.1:1080")],
            "https://api.example.test/v1",
            true,
        ),
    ];

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn mcp_proxy_choice_matches_the_model_transport() {
        for (env, url, expected) in PROXY_VECTORS {
            let lookup = |name: &str| {
                env.iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
            };
            let uri: ureq::http::Uri = url.parse().expect("uri");
            let proxied = env_proxy(&lookup).is_some_and(|proxy| !proxy.is_no_proxy(&uri));
            assert_eq!(proxied, *expected, "{env:?} {url}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn blocked_writes_obey_deadlines_and_cancellation() {
        for mode in ["request", "notification", "cancel"] {
            let mut session = StdioSession::open(
                "blocked",
                &["/bin/sh".to_owned(), "-c".to_owned(), "sleep 3".to_owned()],
                &SortedMap::new(),
                None,
            )
            .expect("server");
            let params = json!({"padding": "x".repeat(1024 * 1024)});
            let started = Instant::now();
            let timeout = Duration::from_millis(100);
            let result = match mode {
                "notification" => session.notify(INITIALIZED, Some(&params), timeout),
                "cancel" => session
                    .request_cancellable(
                        TOOLS_CALL,
                        Some(&params),
                        Duration::from_secs(10),
                        Some(&|| started.elapsed() >= timeout),
                    )
                    .map(|_| ()),
                _ => session
                    .request(TOOLS_CALL, Some(&params), timeout)
                    .map(|_| ()),
            };
            assert_eq!(
                result.expect_err("blocked pipe").code(),
                if mode == "cancel" {
                    ErrorCode::Cancelled
                } else {
                    ErrorCode::Timeout
                }
            );
            assert!(started.elapsed() < Duration::from_secs(2), "{mode}");
            assert!(session.child.try_wait().expect("reaped").is_some());
        }
    }

    #[test]
    fn a_credential_without_a_reported_expiry_is_usable() {
        let credential = Credential {
            expires_at_ms: None,
        };
        assert_eq!(credential.state(0), Expiry::Unknown);
        assert!(credential.is_usable(0));
        assert!(credential.is_usable(u64::MAX / 2));
    }

    #[test]
    fn a_credential_expiry_is_compared_against_the_clock() {
        let credential = Credential {
            expires_at_ms: Some(1_000),
        };
        assert_eq!(credential.state(999), Expiry::Ahead);
        assert!(credential.is_usable(999));
        assert_eq!(credential.state(1_000), Expiry::Passed);
        assert!(!credential.is_usable(1_000));
    }

    #[test]
    fn a_result_carries_the_text_of_its_content_blocks() {
        let result = json!({
            "content": [
                { "type": "text", "text": "first" },
                { "type": "image", "data": "AA==" },
                { "type": "text", "text": "second" }
            ]
        });
        let outcome = reduce_result("s", "t", &result, 1024);
        assert_eq!(outcome.text, "first\nsecond");
        assert!(!outcome.is_error);
        assert!(!outcome.truncated);
    }

    #[test]
    fn every_kind_of_content_reaches_the_text_or_the_images() {
        let result = json!({ "content": [
            { "type": "image", "data": "AA==", "mimeType": "image/png" },
            { "type": "resource", "resource": { "uri": "file:///a", "text": "inside" } },
            { "type": "resource", "resource": { "uri": "file:///b", "blob": "AA==" } },
            { "type": "resource_link", "uri": "file:///c", "name": "notes" },
            { "type": "audio", "data": "AA==", "mimeType": "audio/wav" }
        ] });
        let outcome = reduce_result("s", "t", &result, 1024);
        assert_eq!(
            outcome.text,
            "inside\n[binary resource file:///b left out]\n[resource notes: file:///c]\n\
             [audio content left out]"
        );
        assert_eq!(outcome.images.len(), 1);
        assert_eq!(outcome.images[0].media_type, "image/png");
        // Structured data speaks for itself only where nothing else does.
        let structured = json!({ "content": [], "structuredContent": { "total": 3 } });
        assert_eq!(
            reduce_result("s", "t", &structured, 1024).text,
            r#"{"total":3}"#
        );
    }

    /// It reached the model as nothing at all, which looks like a success.
    #[test]
    fn a_result_in_another_form_is_read_or_refused() {
        let plain = json!({ "content": "just text" });
        let outcome = reduce_result("s", "t", &plain, 1024);
        assert_eq!(
            (outcome.text.as_str(), outcome.is_error),
            ("just text", false)
        );
        for result in [json!({}), json!({ "content": { "text": "x" } }), json!(7)] {
            let outcome = reduce_result("notes", "add", &result, 1024);
            assert!(outcome.is_error, "{result}");
            assert!(
                outcome.text.contains("`notes` answered `add` in a form"),
                "{}",
                outcome.text
            );
        }
        let nothing = reduce_result("s", "t", &json!({ "content": [] }), 1024);
        assert_eq!((nothing.text.as_str(), nothing.is_error), ("", false));
    }

    #[test]
    fn a_result_reports_the_server_marking_it_failed() {
        let result = json!({ "content": [], "isError": true });
        assert!(reduce_result("s", "t", &result, 1024).is_error);
    }

    #[test]
    fn a_result_text_is_cut_at_the_limit_and_marked() {
        let text = "x".repeat(64);
        let result = json!({ "content": [{ "type": "text", "text": text }] });
        let outcome = reduce_result("s", "t", &result, 16);
        assert_eq!(outcome.text.len(), 16);
        assert!(outcome.truncated);
    }

    #[test]
    fn a_timeout_error_names_the_server_and_the_method() {
        let error = timeout_error("slow", "tools/list", Duration::from_millis(50));
        assert_eq!(error.code(), ErrorCode::Timeout);
        assert!(error.message().contains("slow"), "{}", error.message());
        assert!(
            error.message().contains("tools/list"),
            "{}",
            error.message()
        );
    }

    #[test]
    fn a_revision_outside_the_ladder_is_refused() {
        let error = negotiate(&json!({ "protocolVersion": "2026-07-28" })).expect_err("refused");
        assert_eq!(error.code(), ErrorCode::UnsupportedVersion);
        assert_eq!(
            negotiate(&json!({ "protocolVersion": "2024-11-05" })).expect("accepted"),
            "2024-11-05"
        );
        assert_eq!(
            negotiate(&json!({})).expect_err("refused").code(),
            ErrorCode::MissingField
        );
    }

    #[test]
    fn a_client_without_servers_exposes_nothing() {
        let client = Client::new(&BudgetSet::new());
        assert!(client.tools().is_empty());
        assert!(client.status().is_empty());
        assert_eq!(client.server_count(), (0, 0));
        assert_eq!(
            client
                .call("mcp_x_y", &json!({}))
                .expect_err("refused")
                .code(),
            ErrorCode::NotFound
        );
    }

    #[test]
    fn a_shut_down_client_refuses_further_work() {
        let client = Client::new(&BudgetSet::new());
        client.connect_all(&[]).expect("connected");
        client.shutdown();
        assert_eq!(
            client.reload().expect_err("refused").code(),
            ErrorCode::InvalidState
        );
    }

    #[test]
    fn a_relative_endpoint_resolves_against_the_stream_url() {
        assert_eq!(
            resolve_endpoint("http://127.0.0.1:8000/sse", "/messages"),
            "http://127.0.0.1:8000/messages"
        );
        assert_eq!(
            resolve_endpoint("http://127.0.0.1:8000/sse", "messages"),
            "http://127.0.0.1:8000/sse/messages"
        );
        assert_eq!(
            resolve_endpoint("http://127.0.0.1:8000/sse", "https://other.test/m"),
            "https://other.test/m"
        );
    }

    #[test]
    fn a_notification_frame_carries_no_id() {
        let frame: Value = serde_json::from_str(&encode(None, INITIALIZED, None)).expect("parsed");
        assert!(frame.get("id").is_none());
    }

    #[test]
    fn the_clock_reading_is_nonzero() {
        assert!(now_ms() > 1_600_000_000_000);
    }
}

//! The tool contract.
//!
//! A tool declares its schema, decodes arguments, and executes. It never checks
//! permissions: the agent consults the policy engine before calling, and hands
//! the tool an execution context that already carries the decision. That split
//! is what keeps a tool implementation from being able to widen its own
//! authority.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use camino::{Utf8Path, Utf8PathBuf};
use rune_core::error::Result;
use rune_core::tool::ToolSpec;
use serde::{Deserialize, Serialize};

/// What a tool does, used for presentation and for choosing a permission target.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Activity {
    /// Reading a file or listing entries.
    Read,
    /// Listing or matching names.
    List,
    /// Writing or replacing a file.
    Write,
    /// Editing part of a file.
    Edit,
    /// Running a command.
    Execute,
    /// Searching content.
    Search,
    /// Reaching the network.
    Network,
    /// Delegating to another agent.
    Delegate,
    /// Asking the user something.
    Interact,
    /// Updating the live in-memory plan.
    Plan,
}

impl Activity {
    /// Returns the wire representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::List => "list",
            Self::Write => "write",
            Self::Edit => "edit",
            Self::Execute => "execute",
            Self::Search => "search",
            Self::Network => "network",
            Self::Delegate => "delegate",
            Self::Interact => "interact",
            Self::Plan => "plan",
        }
    }

    /// Returns true when the activity cannot change anything outside the process.
    #[must_use]
    pub const fn is_read_only(self) -> bool {
        matches!(self, Self::Read | Self::List | Self::Search)
    }

    /// Returns the present-participle label used while the tool runs.
    #[must_use]
    pub const fn running_label(self) -> &'static str {
        match self {
            Self::Read => "Reading",
            Self::List => "Matching",
            Self::Write => "Writing",
            Self::Edit => "Editing",
            Self::Execute => "Running",
            Self::Search => "Searching",
            Self::Network => "Fetching",
            Self::Delegate => "Delegating",
            Self::Interact => "Asking",
            Self::Plan => "Updating plan",
        }
    }

    /// Returns the past-tense label used once the tool finishes.
    #[must_use]
    pub const fn completed_label(self) -> &'static str {
        match self {
            Self::Read => "Read",
            Self::List => "Matched",
            Self::Write => "Wrote",
            Self::Edit => "Edited",
            Self::Execute => "Ran",
            Self::Search => "Searched",
            Self::Network => "Fetched",
            Self::Delegate => "Delegated",
            Self::Interact => "Asked",
            Self::Plan => "Updated plan",
        }
    }
}

/// The result of one tool call.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ToolOutput {
    /// Text returned to the model.
    pub text: String,
    /// Whether the tool reported a failure.
    pub is_error: bool,
    /// Bytes the tool produced before any truncation, for the retained-result
    /// accounting.
    pub produced_bytes: u64,
    /// Changed plan snapshot for the host to report as a status event.
    pub plan_update: Option<crate::update_plan::PlanUpdate>,
    /// The complete text when `text` is a shortened view of it. The turn loop
    /// retains it and names its handle, so nothing left out is out of reach.
    pub full_text: Option<String>,
    /// The change as `- ` and `+ ` lines, for a person to see under the
    /// call's row. It is never sent to the model, which already knows what it
    /// asked to change.
    pub diff: Option<String>,
    /// An image for the model to see, attached to the result by the host.
    pub image: Option<ToolImage>,
    /// What a command reported when the call saw it end.
    pub check: Option<CheckRun>,
    /// What the call did to the workspace's files, for a call that names none.
    /// The turn loop fills it in once the files have been compared, which may
    /// be after the result was reported.
    pub changes: Option<Box<crate::changes::Changes>>,
}

/// What a finished command reported, for the turn's verification state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckRun {
    /// Exit status; `None` when killed by a signal or unknown.
    pub exit_code: Option<i32>,
    /// Failed test count from a parsed report, when one was found.
    pub failed_tests: Option<u64>,
    /// Failing test names, in order, at most ten.
    pub failing: Vec<String>,
    /// The sorted failing names joined by newlines, or, when none parse, the first 16 hex
    /// digits of the SHA-256 of the output's last 20 lines.
    pub signature: String,
    /// When it printed something, where that is known.
    pub printed: Option<Printed>,
}

/// When a finished command printed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Printed {
    /// When its first output came.
    pub first: std::time::SystemTime,
    /// When a report of tests that all passed came, or the last of them.
    pub passed: Option<std::time::SystemTime>,
}

/// Encodes bytes as standard base64 with padding.
///
/// Shared by clipboard output and images sent to a model.
#[must_use]
pub fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3).saturating_mul(4));
    for chunk in bytes.chunks(3) {
        let b0 = chunk.first().copied().unwrap_or(0);
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        let triple = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
        let indexes = [
            (triple >> 18) & 0x3f,
            (triple >> 12) & 0x3f,
            (triple >> 6) & 0x3f,
            triple & 0x3f,
        ];
        for (position, index) in indexes.iter().enumerate() {
            // A short final chunk emits padding instead of the bytes it does
            // not have, which is what makes the encoding decodable.
            if position > chunk.len() {
                out.push('=');
            } else {
                out.push(char::from(ALPHABET[*index as usize]));
            }
        }
    }
    out
}

/// An image a tool returns for the model to see.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ToolImage {
    pub media_type: &'static str,
    pub bytes: Vec<u8>,
}

impl ToolOutput {
    /// Builds a successful result.
    #[must_use]
    pub fn success(text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            produced_bytes: text.len() as u64,
            text,
            is_error: false,
            plan_update: None,
            full_text: None,
            diff: None,
            image: None,
            check: None,
            changes: None,
        }
    }

    /// Builds a failed result.
    ///
    /// A tool failure is returned to the model rather than ending the turn, so
    /// the model can adapt. Only a policy denial or a cancellation stops the
    /// call outright.
    #[must_use]
    pub fn failure(text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            produced_bytes: text.len() as u64,
            text,
            is_error: true,
            plan_update: None,
            full_text: None,
            diff: None,
            image: None,
            check: None,
            changes: None,
        }
    }

    /// Builds a failed result preserving the stable code, message, and detail.
    ///
    /// The diagnostic is JSON in the result text, so model requests and saved
    /// session results carry the same repair hints and observed values without
    /// requiring a separate event schema.
    #[must_use]
    pub fn from_error(error: &rune_core::error::RuneError) -> Self {
        Self::failure(
            serde_json::json!({
                "code": error.code(),
                "message": error.message(),
                "detail": error.detail(),
            })
            .to_string(),
        )
    }

    /// Returns the result as a model-visible string.
    #[must_use]
    pub fn render(&self) -> String {
        self.text.clone()
    }
}

/// Told what a running call says of its progress, one short line at a time.
#[derive(Clone)]
pub struct OnProgress(pub Arc<dyn Fn(&str) + Send + Sync>);

impl std::fmt::Debug for OnProgress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OnProgress")
    }
}

/// What a tool may do while executing.
///
/// Carries the resolved decision rather than the rules, so a tool cannot
/// re-evaluate policy and reach a different answer.
#[derive(Clone, Debug)]
pub struct ExecutionContext {
    /// Primary workspace root.
    pub workspace: Utf8PathBuf,
    /// Additional roots the tool may reach.
    pub additional_roots: Vec<Utf8PathBuf>,
    /// Whether the tool was permitted to reach outside the roots.
    pub external_access: bool,
    /// Whether a separate user decision allowed private-network web access.
    pub private_network_access: bool,
    /// Whether the user approved running this one command outside the sandbox
    /// they chose. Nothing but that answer may set it.
    pub outside_sandbox: bool,
    /// Whether shell network access is disabled, even with external access.
    pub offline: bool,
    /// Whether a command may run without a sandbox.
    ///
    /// Separate from reaching outside the workspace: a host with no usable
    /// sandbox backend can still run a command that stays inside the workspace,
    /// and conflating the two means such a host can run nothing at all. This is
    /// the fallback a host needs when it has no backend; it does not disable a
    /// backend the host does have.
    pub allow_unsandboxed: bool,
    /// Whether commands run under the host sandbox.
    ///
    /// Internal to this crate. Production contexts leave it on. The shell tests
    /// turn it off because the sandbox runs a command through a wrapper that
    /// builds a PID namespace and a new session, which changes the process-group
    /// and signal observations those tests are about. Nothing on the
    /// model-facing path can reach it.
    pub(crate) sandboxed: bool,
    /// Per-call byte budget for produced output.
    pub max_output_bytes: usize,
    /// Retained output from the live conversation, supplied by its owner.
    result_store: Option<Arc<crate::result_store::Store>>,
    /// In-memory plan for this conversation, shared by per-call contexts.
    live_plan: Arc<std::sync::Mutex<crate::update_plan::PlanUpdate>>,
    /// Composite cancellation flag, checked between steps of long work.
    cancelled: Arc<AtomicBool>,
    /// Another flag that also cancels, for work that can be stopped on its own.
    also_cancelled: Option<Arc<AtomicBool>>,
    /// Folders outside every root that commands may read, where the sandbox
    /// grants reading folder by folder.
    pub read_roots: Vec<Utf8PathBuf>,
    /// The conversation the calls belong to, where one tool serves several.
    owner: Option<Arc<str>>,
    /// What shell commands receive beyond the minimal environment.
    pub environment: Arc<rune_exec::EnvironmentPolicy>,
    /// Whether sandboxed shell commands may use the network.
    ///
    /// Separate from `external_access`, which also lets file tools reach
    /// outside the workspace: granting network must not grant that.
    pub network: bool,
    /// The hosts sandboxed commands may reach when they may not use the whole
    /// network, for a user who named some.
    pub hosts: Option<Arc<crate::hosts::CallHosts>>,
    /// Tool cache directories sandboxed commands may write.
    pub cache_roots: Vec<Utf8PathBuf>,
    /// Whether a tool may quote file contents in an error, such as the lines
    /// closest to a missed edit. False when reading that file would need an
    /// approval the model has not been given.
    pub quote_files: bool,
    /// Whether an edit's result says that a file no longer parses.
    pub check_edits: bool,
    /// Whether the model can see an image a tool attaches to its result.
    pub accepts_images: bool,
    /// The newest output lines of a running command, for a host to show.
    pub live_tail: Option<Arc<std::sync::Mutex<Vec<String>>>>,
    /// Told what a call to another program says of its progress, for a host that
    /// passes it on.
    pub on_progress: Option<OnProgress>,
}

impl ExecutionContext {
    /// Builds a context.
    #[must_use]
    pub fn new(workspace: Utf8PathBuf) -> Self {
        Self {
            workspace,
            additional_roots: Vec::new(),
            external_access: false,
            private_network_access: false,
            outside_sandbox: false,
            offline: false,
            allow_unsandboxed: false,
            sandboxed: true,
            max_output_bytes: 64 * 1024,
            result_store: None,
            live_plan: Arc::default(),
            cancelled: Arc::new(AtomicBool::new(false)),
            also_cancelled: None,
            read_roots: Vec::new(),
            owner: None,
            environment: Arc::default(),
            network: false,
            hosts: None,
            cache_roots: Vec::new(),
            quote_files: true,
            check_edits: false,
            accepts_images: false,
            live_tail: None,
            on_progress: None,
        }
    }

    /// Supplies where a running command's newest output lines are stored.
    #[must_use]
    pub fn with_live_tail(mut self, tail: Arc<std::sync::Mutex<Vec<String>>>) -> Self {
        self.live_tail = Some(tail);
        self
    }

    /// Has `told` hear what a running call says of its progress.
    #[must_use]
    pub fn telling(&self, told: impl Fn(&str) + Send + Sync + 'static) -> Self {
        Self {
            on_progress: Some(OnProgress(Arc::new(told))),
            ..self.fork()
        }
    }

    /// Shows a line about a running call to whoever watches it. It is not part
    /// of the result, so the model does not see it.
    pub fn progress(&self, line: &str) {
        if let Some(tail) = &self.live_tail
            && let Ok(mut tail) = tail.lock()
        {
            *tail = vec![line.to_owned()];
        }
        if let Some(OnProgress(told)) = &self.on_progress {
            told(line);
        }
    }

    /// Sets whether the model can see an image a tool attaches.
    #[must_use]
    pub const fn with_accepts_images(mut self, accepts: bool) -> Self {
        self.accepts_images = accepts;
        self
    }

    /// Has the result of an edit say when a file it wrote no longer parses.
    #[must_use]
    pub const fn with_edit_checks(mut self) -> Self {
        self.check_edits = true;
        self
    }

    /// Sets whether a tool may quote file contents in an error.
    #[must_use]
    pub const fn with_quote_files(mut self, allowed: bool) -> Self {
        self.quote_files = allowed;
        self
    }

    /// Sets the tool cache directories sandboxed commands may write.
    #[must_use]
    pub fn with_cache_roots(mut self, roots: Vec<Utf8PathBuf>) -> Self {
        self.cache_roots = roots;
        self
    }

    /// Sets whether sandboxed shell commands may use the network.
    #[must_use]
    pub const fn with_network(mut self, network: bool) -> Self {
        self.network = network;
        self
    }

    /// Lets sandboxed shell commands reach the hosts a session allows.
    #[must_use]
    pub fn with_hosts(mut self, hosts: Option<Arc<rune_exec::network::Hosts>>) -> Self {
        self.hosts = hosts.map(|hosts| {
            Arc::new(crate::hosts::CallHosts::new(
                hosts,
                rune_core::hosts::HostList::default(),
            ))
        });
        self
    }

    /// Whether commands are held to the hosts the user named. Offline mode
    /// allows none of them, and the whole network makes a list pointless.
    #[must_use]
    pub const fn holds_to_hosts(&self) -> bool {
        self.hosts.is_some() && !self.offline && !self.network && !self.external_access
    }

    /// Sets what shell commands receive beyond the minimal environment.
    #[must_use]
    pub fn with_environment(mut self, environment: Arc<rune_exec::EnvironmentPolicy>) -> Self {
        self.environment = environment;
        self
    }

    /// Adds an additional root.
    #[must_use]
    pub fn with_root(mut self, root: Utf8PathBuf) -> Self {
        self.additional_roots.push(root);
        self
    }

    /// Sets the external-access flag.
    #[must_use]
    pub const fn with_external_access(mut self, allowed: bool) -> Self {
        self.external_access = allowed;
        self
    }

    /// Carries the resolved private-network decision for this call.
    #[must_use]
    pub const fn with_private_network_access(mut self, allowed: bool) -> Self {
        self.private_network_access = allowed;
        self
    }

    /// Carries the user's answer about running this command outside the sandbox.
    #[must_use]
    pub const fn with_outside_sandbox(mut self, approved: bool) -> Self {
        self.outside_sandbox = approved;
        self
    }

    /// Sets offline mode for shell network policy.
    #[must_use]
    pub const fn with_offline(mut self, offline: bool) -> Self {
        self.offline = offline;
        self
    }

    /// Allows a command to run where no sandbox backend is available.
    #[must_use]
    pub const fn with_allow_unsandboxed(mut self, allowed: bool) -> Self {
        self.allow_unsandboxed = allowed;
        self
    }

    /// Runs commands without the host sandbox.
    ///
    /// Crate-internal and test-only. The shell tests use it to observe process
    /// groups and signals on the host rather than through a namespace wrapper;
    /// no model-facing path can turn the sandbox off.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn unconfined(mut self) -> Self {
        self.sandboxed = false;
        self
    }

    /// Sets the output byte cap.
    #[must_use]
    pub const fn with_output_cap(mut self, bytes: usize) -> Self {
        self.max_output_bytes = bytes;
        self
    }

    /// Names the conversation these calls belong to.
    ///
    /// A tool shared by several conversations, as one editor connection shares
    /// its tools between sessions, keeps what one conversation started, such
    /// as a running command, out of the others' reach.
    #[must_use]
    pub fn with_owner(mut self, owner: &str) -> Self {
        self.owner = Some(Arc::from(owner));
        self
    }

    /// The conversation these calls belong to, when one was named.
    #[must_use]
    pub fn owner(&self) -> Option<&str> {
        self.owner.as_deref()
    }

    /// Supplies the conversation's retained output for `read_tool_result`.
    #[must_use]
    pub fn with_result_store(mut self, store: Arc<crate::result_store::Store>) -> Self {
        self.result_store = Some(store);
        self
    }

    /// Supplies the conversation-owned live plan for this call.
    #[must_use]
    pub fn with_live_plan(
        mut self,
        plan: Arc<std::sync::Mutex<crate::update_plan::PlanUpdate>>,
    ) -> Self {
        self.live_plan = plan;
        self
    }

    /// A copy of the plan this context carries.
    #[must_use]
    pub fn plan_snapshot(&self) -> crate::update_plan::PlanUpdate {
        self.live_plan
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn live_plan(&self) -> &std::sync::Mutex<crate::update_plan::PlanUpdate> {
        &self.live_plan
    }

    /// Returns the retained output this call may read.
    #[must_use]
    pub fn result_store(&self) -> Option<&crate::result_store::Store> {
        self.result_store.as_deref()
    }

    /// Returns a copy sharing this context's cancellation flag.
    ///
    /// Used where a host must hand a fresh context to each call while keeping a
    /// single cancellation signal across the whole turn.
    #[must_use]
    pub fn fork(&self) -> Self {
        Self {
            workspace: self.workspace.clone(),
            additional_roots: self.additional_roots.clone(),
            external_access: self.external_access,
            private_network_access: self.private_network_access,
            outside_sandbox: self.outside_sandbox,
            offline: self.offline,
            allow_unsandboxed: self.allow_unsandboxed,
            sandboxed: self.sandboxed,
            max_output_bytes: self.max_output_bytes,
            result_store: self.result_store.clone(),
            live_plan: Arc::clone(&self.live_plan),
            cancelled: Arc::clone(&self.cancelled),
            also_cancelled: self.also_cancelled.clone(),
            read_roots: self.read_roots.clone(),
            owner: self.owner.clone(),
            environment: Arc::clone(&self.environment),
            network: self.network,
            hosts: self.hosts.clone(),
            cache_roots: self.cache_roots.clone(),
            quote_files: self.quote_files,
            check_edits: self.check_edits,
            accepts_images: self.accepts_images,
            live_tail: self.live_tail.clone(),
            on_progress: self.on_progress.clone(),
        }
    }

    /// Returns a copy with its own cancellation flag, not yet cancelled.
    ///
    /// Used at the start of a turn, so cancelling that turn reaches its tools
    /// without leaving later turns cancelled.
    #[must_use]
    pub fn with_fresh_cancellation(&self) -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
            ..self.fork()
        }
    }

    /// Has calls stop when `flag` is set as well, for a part of a turn that can
    /// be stopped while the rest goes on.
    #[must_use]
    pub fn also_cancelled_by(mut self, flag: Arc<AtomicBool>) -> Self {
        self.also_cancelled = Some(flag);
        self
    }

    /// Returns a cancellation handle for this context.
    #[must_use]
    pub fn cancellation(&self) -> Cancellation {
        Cancellation {
            flag: Arc::clone(&self.cancelled),
        }
    }

    /// Returns true when the call has been cancelled.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
            || self
                .also_cancelled
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }

    /// Returns every root a tool may reach, with the primary root first.
    #[must_use]
    pub fn roots(&self) -> Vec<&Utf8Path> {
        let mut roots = vec![self.workspace.as_path()];
        roots.extend(self.additional_roots.iter().map(Utf8PathBuf::as_path));
        roots
    }

    /// Returns the primary workspace root.
    #[must_use]
    pub fn workspace(&self) -> &Utf8Path {
        self.workspace.as_path()
    }

    /// Returns an error when the call has been cancelled.
    pub fn check_cancelled(&self) -> Result<()> {
        if self.is_cancelled() {
            return Err(rune_core::error::RuneError::new(
                rune_core::error::ErrorCode::Cancelled,
                "the tool call was cancelled",
            ));
        }
        Ok(())
    }
}

/// A handle that can cancel a running tool call.
#[derive(Clone, Debug)]
pub struct Cancellation {
    flag: Arc<AtomicBool>,
}

impl Cancellation {
    /// Requests cancellation.
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::Relaxed);
    }

    /// Returns true when cancellation was requested.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Relaxed)
    }
}

/// A command a tool keeps running between calls.
#[derive(Clone, Debug)]
pub struct BackgroundTask {
    /// The id a later call names it by.
    pub id: String,
    /// The command it runs.
    pub command: String,
    /// When it started.
    pub started: Instant,
    /// The newest non-empty line it printed, or empty.
    pub last_line: String,
}

/// A command a tool kept running, once it has ended by itself.
#[derive(Clone, Debug)]
pub struct EndedTask {
    /// The id it ran under.
    pub id: String,
    /// The command it ran.
    pub command: String,
    /// How it ended, as in `exited with status 1`.
    pub how: String,
    /// How long it ran.
    pub ran: std::time::Duration,
    /// The newest lines it printed that are not empty, oldest first.
    pub tail: Vec<String>,
}

/// One tool.
///
/// Implementations are pure with respect to policy: they receive a context and
/// return an output, and they decide nothing about whether they may run.
pub trait Tool: Send + Sync {
    /// Tool name, as advertised to the model.
    fn name(&self) -> &str;

    /// Description, bounded to 1024 bytes.
    fn description(&self) -> &str;

    /// JSON Schema for the arguments object.
    fn input_schema(&self) -> serde_json::Value;

    /// What the tool does.
    fn activity(&self) -> Activity;

    /// Returns the permission target for a set of arguments, when the tool
    /// operates on one named thing.
    ///
    /// This is what a rule pattern is matched against. A tool with no single
    /// target returns `None`, and the rule is matched against the tool name.
    fn permission_target(&self, _arguments: &serde_json::Value) -> Option<String> {
        None
    }

    /// Returns false when this run cannot execute the tool.
    ///
    /// Such a tool stays registered but is left out of the advertisement, so its
    /// schema costs nothing per request. A call to it is answered like a call to
    /// any tool that was never offered.
    fn is_advertised(&self) -> bool {
        true
    }

    /// Returns true when the tool cannot change anything.
    fn is_read_only(&self) -> bool {
        self.activity().is_read_only()
    }

    /// Executes the tool.
    fn call(&self, arguments: &serde_json::Value, context: &ExecutionContext)
    -> Result<ToolOutput>;

    /// Validates arguments before execution.
    ///
    /// A failure here is returned to the model as a tool error, so a malformed
    /// call teaches the model rather than ending the turn. Checks required
    /// names and closed objects; argument types are decoded by the tool.
    /// Ends any work the tool keeps running between calls.
    ///
    /// Called once when the run that owns the tool stops, so nothing it
    /// started outlives the run.
    fn shutdown(&self) {}

    /// Returns the commands this tool keeps running, oldest first.
    ///
    /// Reading them consumes no output a later call would return.
    fn background(&self) -> Vec<BackgroundTask> {
        Vec::new()
    }

    /// Returns the commands kept running that have ended since this was last
    /// asked, each with up to `lines` of what it printed last.
    ///
    /// This is for the user and changes nothing for the model.
    fn ended(&self, _lines: usize) -> Vec<EndedTask> {
        Vec::new()
    }

    /// Returns true when `id` names a command this tool started, for the
    /// conversation `context` belongs to, and still holds.
    fn started(&self, _id: &str, _context: &ExecutionContext) -> bool {
        false
    }

    /// Returns true when `process` is the id of a command this tool started, or
    /// of a process that command started, for the conversation `context`
    /// belongs to.
    fn owns_process(&self, _process: u32, _context: &ExecutionContext) -> bool {
        false
    }

    /// Returns up to `lines` of the newest output of one running command,
    /// without consuming it.
    fn background_tail(&self, _id: &str, _lines: usize) -> Option<String> {
        None
    }

    /// Returns lines about things this tool started that the model has not
    /// heard about yet, such as a command left running that has since ended.
    ///
    /// Each line is returned once, and only to the conversation `context`
    /// belongs to.
    fn notices(&self, _context: &ExecutionContext) -> Vec<String> {
        Vec::new()
    }

    fn validate(&self, arguments: &serde_json::Value) -> Result<()> {
        let schema = self.input_schema();
        validate_closed_arguments(arguments, &schema)?;
        let Some(required) = schema.get("required").and_then(serde_json::Value::as_array) else {
            return Ok(());
        };
        for name in required {
            let Some(name) = name.as_str() else { continue };
            if arguments.get(name).is_none() {
                return Err(rune_core::error::RuneError::missing_field(format!(
                    "{} arguments.{name}",
                    self.name()
                )));
            }
        }
        Ok(())
    }
}

/// Checks closed objects using the advertised fields, including nested objects
/// and array items. Built-ins also call this before decoding so direct calls
/// enforce the same contract as registry calls.
pub(crate) fn validate_closed_arguments(
    arguments: &serde_json::Value,
    schema: &serde_json::Value,
) -> Result<()> {
    validate_closed_fields(arguments, schema, "")
}

fn validate_closed_fields(
    arguments: &serde_json::Value,
    schema: &serde_json::Value,
    path: &str,
) -> Result<()> {
    let properties = schema
        .get("properties")
        .and_then(serde_json::Value::as_object);
    if schema
        .get("additionalProperties")
        .and_then(serde_json::Value::as_bool)
        == Some(false)
    {
        let object = arguments.as_object().ok_or_else(|| {
            rune_core::error::RuneError::invalid_field(
                if path.is_empty() { "arguments" } else { path },
                "the tool expects an object",
            )
        })?;
        for key in object.keys() {
            if !properties.is_some_and(|fields| fields.contains_key(key)) {
                let field = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                let accepted = properties
                    .map(|fields| {
                        fields
                            .keys()
                            .map(String::as_str)
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_default();
                return Err(rune_core::error::RuneError::invalid_field(
                    &field,
                    format!("`{field}` is not an argument this tool accepts"),
                )
                .with_hint(format!("accepted arguments: {accepted}")));
            }
        }
    }
    if let Some(object) = arguments.as_object() {
        for (key, value) in object {
            if let Some(property) = properties.and_then(|fields| fields.get(key)) {
                let field = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                validate_closed_fields(value, property, &field)?;
            }
        }
    } else if let Some(array) = arguments.as_array()
        && let Some(items) = schema.get("items")
    {
        for (index, value) in array.iter().enumerate() {
            validate_closed_fields(value, items, &format!("{path}[{index}]"))?;
        }
    }
    Ok(())
}

/// Returns true when a value fits an argument schema.
///
/// Checks `type`, `enum`, `required`, `properties` with
/// `additionalProperties: false`, and `items`, recursively. Other keywords,
/// such as `oneOf`, `anyOf`, `not`, `minimum` and `maximum`, are not checked;
/// the tool's own validation still runs.
pub fn conforms(schema: &serde_json::Value, value: &serde_json::Value) -> bool {
    let fits = |name: &str| match name {
        "string" => value.is_string(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "null" => value.is_null(),
        _ => true,
    };
    let typed = match schema.get("type") {
        Some(serde_json::Value::String(name)) => fits(name),
        Some(serde_json::Value::Array(names)) => {
            names.iter().filter_map(serde_json::Value::as_str).any(fits)
        }
        _ => true,
    };
    if !typed {
        return false;
    }
    if let Some(options) = schema.get("enum").and_then(serde_json::Value::as_array)
        && !options.contains(value)
    {
        return false;
    }
    if let Some(object) = value.as_object() {
        let mut required = schema
            .get("required")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str);
        if required.any(|key| !object.contains_key(key)) {
            return false;
        }
        let properties = schema
            .get("properties")
            .and_then(serde_json::Value::as_object);
        let closed = schema
            .get("additionalProperties")
            .and_then(serde_json::Value::as_bool)
            == Some(false);
        for (key, field) in object {
            match properties.and_then(|fields| fields.get(key)) {
                Some(field_schema) if !conforms(field_schema, field) => return false,
                None if closed => return false,
                _ => {}
            }
        }
    }
    if let Some(items) = schema.get("items")
        && let Some(array) = value.as_array()
    {
        return array.iter().all(|item| conforms(items, item));
    }
    true
}

/// Largest description a tool may advertise.
pub const MAX_DESCRIPTION_BYTES: usize = 1024;

/// Describes a tool for the model.
#[must_use]
pub fn model_spec(tool: &dyn Tool) -> ToolSpec {
    ToolSpec {
        name: tool.name().to_owned(),
        description: bounded_description(tool.description()),
        input_schema: tool.input_schema(),
    }
}

/// A tool description cut to [`MAX_DESCRIPTION_BYTES`].
#[must_use]
pub fn bounded_description(text: &str) -> String {
    let mut description = text.to_owned();
    if description.len() > MAX_DESCRIPTION_BYTES {
        // Truncation is explicit rather than silent, because a description cut
        // mid-sentence without a marker looks like a bug in the tool.
        let end = description.floor_char_boundary(MAX_DESCRIPTION_BYTES.saturating_sub(16));
        description.truncate(end);
        description.push_str("... [truncated]");
    }
    description
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Echo;

    impl Tool for Echo {
        fn name(&self) -> &'static str {
            "echo"
        }

        fn description(&self) -> &'static str {
            "Returns its input unchanged."
        }

        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": { "text": { "type": "string" } },
                "required": ["text"],
            })
        }

        fn activity(&self) -> Activity {
            Activity::Read
        }

        fn permission_target(&self, arguments: &serde_json::Value) -> Option<String> {
            arguments
                .get("text")
                .and_then(|v| v.as_str())
                .map(str::to_owned)
        }

        fn call(
            &self,
            arguments: &serde_json::Value,
            _context: &ExecutionContext,
        ) -> Result<ToolOutput> {
            let text = arguments
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            Ok(ToolOutput::success(text))
        }
    }

    fn context() -> ExecutionContext {
        ExecutionContext::new(Utf8PathBuf::from("/tmp/workspace"))
    }

    #[test]
    fn read_only_activities_are_identified() {
        assert!(Activity::Read.is_read_only());
        assert!(Activity::List.is_read_only());
        assert!(Activity::Search.is_read_only());
        assert!(!Activity::Write.is_read_only());
        assert!(!Activity::Edit.is_read_only());
        assert!(!Activity::Execute.is_read_only());
        assert!(!Activity::Network.is_read_only());
    }

    #[test]
    fn an_activity_that_reads_is_treated_as_read_only_by_default() {
        assert!(Echo.is_read_only());
    }

    #[test]
    fn every_activity_has_both_labels() {
        let activities = [
            Activity::Read,
            Activity::List,
            Activity::Write,
            Activity::Edit,
            Activity::Execute,
            Activity::Search,
            Activity::Network,
            Activity::Delegate,
            Activity::Interact,
            Activity::Plan,
        ];
        for activity in activities {
            assert!(!activity.running_label().is_empty(), "{activity:?}");
            assert!(!activity.completed_label().is_empty(), "{activity:?}");
            assert!(!activity.as_str().is_empty(), "{activity:?}");
        }
    }

    #[test]
    fn a_tool_executes_through_the_context() {
        let output = Echo
            .call(&serde_json::json!({ "text": "hello" }), &context())
            .expect("call");
        assert_eq!(output.text, "hello");
        assert!(!output.is_error);
    }

    #[test]
    fn a_tool_failure_is_a_result_not_an_error() {
        // The model must be able to see and react to a tool failure, so the
        // failure travels as an output rather than aborting the turn.
        let output = ToolOutput::failure("file not found");
        assert!(output.is_error);
        assert_eq!(output.text, "file not found");
    }

    #[test]
    fn validation_reports_a_missing_required_argument() {
        let err = Echo.validate(&serde_json::json!({})).expect_err("rejected");
        assert_eq!(err.code(), rune_core::error::ErrorCode::MissingField);
        assert!(err.message().contains("echo arguments.text"));
    }

    #[test]
    fn validation_passes_when_every_required_argument_is_present() {
        Echo.validate(&serde_json::json!({ "text": "x" }))
            .expect("valid");
    }

    #[test]
    fn open_schemas_continue_to_accept_extra_arguments() {
        let arguments = serde_json::json!({"text": "x", "extra": true});
        Echo.validate(&arguments).expect("open by default");
        for additional in [
            serde_json::json!(true),
            serde_json::json!({"type": "boolean"}),
        ] {
            let mut schema = Echo.input_schema();
            schema["additionalProperties"] = additional;
            validate_closed_arguments(&arguments, &schema).expect("extra fields permitted");
        }
    }

    #[test]
    fn closed_schemas_without_required_fields_still_reject_unknown_arguments() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {"optional": {"type": "string"}},
            "additionalProperties": false
        });
        validate_closed_arguments(&serde_json::json!({}), &schema).expect("optional omitted");
        validate_closed_arguments(&serde_json::json!({"optional": "value"}), &schema)
            .expect("known optional field");
        let err = validate_closed_arguments(&serde_json::json!({"optoinal": "value"}), &schema)
            .expect_err("unknown optional field");
        assert_eq!(err.code(), rune_core::error::ErrorCode::InvalidField);
        assert_eq!(err.detail().field.as_deref(), Some("optoinal"));
        assert_eq!(err.hint(), Some("accepted arguments: optional"));
    }

    #[test]
    fn closed_schemas_without_properties_accept_only_empty_objects() {
        let schema = serde_json::json!({"type": "object", "additionalProperties": false});
        validate_closed_arguments(&serde_json::json!({}), &schema).expect("empty object");
        let err = validate_closed_arguments(&serde_json::json!({"extra": 1}), &schema)
            .expect_err("no declared properties");
        assert_eq!(err.detail().field.as_deref(), Some("extra"));
        for arguments in [
            serde_json::json!(null),
            serde_json::json!([]),
            serde_json::json!(1),
        ] {
            let err = validate_closed_arguments(&arguments, &schema).expect_err("object expected");
            assert_eq!(err.code(), rune_core::error::ErrorCode::InvalidField);
            assert_eq!(err.detail().field.as_deref(), Some("arguments"));
        }
    }

    #[test]
    fn nested_closed_objects_report_the_unknown_property_path() {
        let schema = crate::ask_user::AskUserQuestion::unavailable().input_schema();
        let arguments = serde_json::json!({"questions": [{
            "question": "Which?",
            "options": [{"label": "One", "descriptoin": "First"}, {"label": "Two"}]
        }]});
        let err = validate_closed_arguments(&arguments, &schema).expect_err("nested typo refused");
        assert_eq!(
            err.detail().field.as_deref(),
            Some("questions[0].options[0].descriptoin")
        );
        assert!(err.message().contains("descriptoin"));
    }

    #[test]
    fn a_tool_declares_the_target_a_rule_matches_against() {
        let target = Echo.permission_target(&serde_json::json!({ "text": "docs/readme.md" }));
        assert_eq!(target.as_deref(), Some("docs/readme.md"));
    }

    #[test]
    fn a_tool_without_a_target_declares_none() {
        struct Untargeted;
        impl Tool for Untargeted {
            fn name(&self) -> &'static str {
                "untargeted"
            }
            fn description(&self) -> &'static str {
                "Does something with no single target."
            }
            fn input_schema(&self) -> serde_json::Value {
                serde_json::json!({ "type": "object" })
            }
            fn activity(&self) -> Activity {
                Activity::Interact
            }
            fn call(
                &self,
                _arguments: &serde_json::Value,
                _context: &ExecutionContext,
            ) -> Result<ToolOutput> {
                Ok(ToolOutput::success("ok"))
            }
        }
        assert!(
            Untargeted
                .permission_target(&serde_json::json!({}))
                .is_none()
        );
    }

    #[test]
    fn the_context_exposes_the_workspace_first_among_its_roots() {
        let context = context().with_root(Utf8PathBuf::from("/tmp/shared"));
        let roots = context.roots();
        assert_eq!(roots.len(), 2);
        assert_eq!(roots[0], Utf8Path::new("/tmp/workspace"));
        assert_eq!(roots[1], Utf8Path::new("/tmp/shared"));
    }

    #[test]
    fn a_context_starts_without_external_access() {
        let context = context();
        assert!(!context.external_access);
        assert_eq!(context.roots().len(), 1);
    }

    #[test]
    fn cancellation_propagates_from_the_handle_to_the_context() {
        let context = context();
        assert!(!context.is_cancelled());
        let handle = context.cancellation();
        handle.cancel();
        assert!(context.is_cancelled());
        assert!(handle.is_cancelled());
    }

    #[test]
    fn a_part_of_a_turn_can_be_cancelled_alone() {
        let turn = ExecutionContext::new(Utf8PathBuf::from("/w"));
        let flag = Arc::new(AtomicBool::new(false));
        let part = turn.fork().also_cancelled_by(Arc::clone(&flag));
        flag.store(true, Ordering::Relaxed);
        assert!(part.fork().is_cancelled());
        assert!(!turn.is_cancelled());
        flag.store(false, Ordering::Relaxed);
        turn.cancellation().cancel();
        assert!(part.is_cancelled());
    }

    #[test]
    fn a_cancelled_context_refuses_further_work() {
        let context = context();
        context.cancellation().cancel();
        let err = context.check_cancelled().expect_err("cancelled");
        assert_eq!(err.code(), rune_core::error::ErrorCode::Cancelled);
    }

    #[test]
    fn cancellation_is_shared_across_clones_of_the_handle() {
        let context = context();
        let first = context.cancellation();
        let second = first.clone();
        first.cancel();
        assert!(second.is_cancelled(), "a cloned handle lost the signal");
    }

    #[test]
    fn the_model_spec_carries_the_name_description_and_schema() {
        let spec = model_spec(&Echo);
        assert_eq!(spec.name, "echo");
        assert_eq!(spec.description, "Returns its input unchanged.");
        assert_eq!(spec.input_schema["required"][0], "text");
    }

    #[test]
    fn an_oversized_description_is_truncated_with_a_marker() {
        // The trait returns a static string, so the long description lives for
        // the process lifetime and the test can borrow it.
        struct Verbose {
            text: &'static str,
        }
        impl Tool for Verbose {
            fn name(&self) -> &'static str {
                "verbose"
            }
            fn description(&self) -> &'static str {
                self.text
            }
            fn input_schema(&self) -> serde_json::Value {
                serde_json::json!({ "type": "object" })
            }
            fn activity(&self) -> Activity {
                Activity::Read
            }
            fn call(
                &self,
                _arguments: &serde_json::Value,
                _context: &ExecutionContext,
            ) -> Result<ToolOutput> {
                Ok(ToolOutput::success("ok"))
            }
        }

        let long: &'static str = Box::leak("x".repeat(4000).into_boxed_str());
        let spec = model_spec(&Verbose { text: long });
        assert!(
            spec.description.len() <= MAX_DESCRIPTION_BYTES,
            "description was {} bytes",
            spec.description.len()
        );
        assert!(
            spec.description.ends_with("[truncated]"),
            "truncation was not marked"
        );
    }

    #[test]
    fn unicode_descriptions_register_and_serialize_at_character_boundaries() {
        struct UnicodeTool {
            text: &'static str,
        }
        impl Tool for UnicodeTool {
            fn name(&self) -> &'static str {
                "unicode"
            }
            fn description(&self) -> &'static str {
                self.text
            }
            fn input_schema(&self) -> serde_json::Value {
                serde_json::json!({ "type": "object" })
            }
            fn activity(&self) -> Activity {
                Activity::Read
            }
            fn call(
                &self,
                _arguments: &serde_json::Value,
                _context: &ExecutionContext,
            ) -> Result<ToolOutput> {
                Ok(ToolOutput::success("ok"))
            }
        }

        for (character, retained) in [("é", 503), ("€", 335), ("🦀", 251)] {
            let text = Box::leak(format!("a{}", character.repeat(600)).into_boxed_str());
            let mut registry = crate::registry::Registry::new();
            registry
                .insert(Box::new(UnicodeTool { text }))
                .expect("register Unicode description without panicking");
            let specs = registry.all_schemas();
            let spec = &specs[0];
            assert_eq!(
                spec.description,
                format!("a{}... [truncated]", character.repeat(retained))
            );
            assert!(spec.description.len() <= MAX_DESCRIPTION_BYTES);
            rune_core::tool::validate_tool_spec(spec).expect("valid tool schema");

            let bytes = serde_json::to_vec(&specs).expect("serialize tool schemas");
            std::str::from_utf8(&bytes).expect("valid UTF-8 JSON");
            let decoded: Vec<ToolSpec> =
                serde_json::from_slice(&bytes).expect("deserialize tool schemas");
            assert_eq!(decoded, specs);
        }
    }

    #[test]
    fn the_output_records_how_many_bytes_it_produced() {
        let output = ToolOutput::success("abcd");
        assert_eq!(output.produced_bytes, 4);
        assert_eq!(output.render(), "abcd");
    }

    #[test]
    fn conforms_checks_types_required_and_closed_objects() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "count": { "type": "integer", "minimum": 1 },
                "ratio": { "type": "number" },
                "all": { "type": "boolean" },
                "mode": { "type": "string", "enum": ["a", "b"] },
                "steps": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": { "step": { "type": "string" } },
                        "required": ["step"],
                        "additionalProperties": false
                    }
                }
            },
            "required": ["path"],
            "additionalProperties": false
        });
        let fits = |value: serde_json::Value| conforms(&schema, &value);
        assert!(fits(serde_json::json!({ "path": "a" })));
        assert!(fits(serde_json::json!({
            "path": "a", "count": 2, "ratio": 1.5, "all": true, "mode": "b",
            "steps": [{ "step": "one" }]
        })));
        // The tool's own validation checks bounds.
        assert!(fits(serde_json::json!({ "path": "a", "count": 0 })));
        assert!(!fits(serde_json::json!({ "count": 2 })), "missing required");
        assert!(!fits(serde_json::json!({ "path": 1 })), "wrong type");
        assert!(!fits(serde_json::json!({ "path": "a", "count": "2" })));
        assert!(!fits(serde_json::json!({ "path": "a", "count": 1.5 })));
        assert!(!fits(serde_json::json!({ "path": "a", "all": "true" })));
        assert!(
            !fits(serde_json::json!({ "path": "a", "mode": "c" })),
            "enum"
        );
        assert!(
            !fits(serde_json::json!({ "path": "a", "extra": 1 })),
            "closed"
        );
        assert!(!fits(serde_json::json!({ "path": "a", "steps": [{}] })));
        assert!(!fits(
            serde_json::json!({ "path": "a", "steps": [{ "step": "x", "id": 1 }] })
        ));
        assert!(!fits(serde_json::json!(["path"])), "not an object");
        let open = serde_json::json!({ "type": "object", "properties": {} });
        assert!(conforms(&open, &serde_json::json!({ "anything": 1 })));
    }

    #[test]
    fn a_plan_snapshot_copies_the_carried_plan() {
        let plan = Arc::new(std::sync::Mutex::new(crate::update_plan::PlanUpdate {
            version: 2,
            explanation: None,
            plan: Vec::new(),
        }));
        let context = ExecutionContext::new(Utf8PathBuf::from("/workspace")).with_live_plan(plan);
        assert_eq!(context.plan_snapshot().version, 2);
        assert_eq!(
            ExecutionContext::new(Utf8PathBuf::from("/w"))
                .plan_snapshot()
                .version,
            0
        );
    }
}

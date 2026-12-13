//! Session state for one connection.
//!
//! A session is one durable conversation: an event log on disk plus the history
//! rebuilt from it. The log is the authority, so closing a session and loading it
//! again reaches the same conversation, and a client that reconnects can be sent
//! the whole transcript again as updates.
//!
//! Each session is rooted at the workspace requested by the client. The launch
//! workspace is the default when no working directory was supplied, including
//! for older stored sessions that have no recorded workspace.

use std::collections::BTreeMap;
use std::sync::Arc;

use camino::{Utf8Path, Utf8PathBuf};
use rune_agent::history::History;
use rune_agent::steering::SteeringQueue;
use rune_context::mcp::Client;
use rune_core::budget::{BudgetSet, LimitName};
use rune_core::config::{Effort, PermissionMode};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::id::{SessionId, ToolCallId};
use rune_core::paths::Paths;
use rune_net::message::{ContentPart, Role};
use rune_policy::decision::Layer;
use rune_policy::rules::{Rule, RuleSet};
use rune_session::event::{EventFrame, SessionEvent};
use rune_session::store::{SessionStore, load_read_only};
use rune_tools::contract::ExecutionContext;
use serde_json::{Value, json};

use crate::jsonrpc::Notification;
use crate::prompt::SessionImages;

/// Longest accepted model identifier.
pub const MAX_MODEL_BYTES: usize = 256;

/// Everything about a session a client can change.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SessionConfig {
    /// Model identifier used for the next turn.
    pub model: String,
    /// Reasoning effort requested from the model.
    pub effort: Effort,
    /// Permission mode in force.
    pub mode: PermissionMode,
    /// Whether the session is planning: only reads and plan updates run.
    pub planning: bool,
}

impl SessionConfig {
    /// Builds a configuration.
    #[must_use]
    pub fn new(model: impl Into<String>, effort: Effort, mode: PermissionMode) -> Self {
        Self {
            model: model.into(),
            effort,
            mode,
            planning: false,
        }
    }

    /// Returns the mode a client sees: `plan` while planning, else the
    /// permission mode.
    #[must_use]
    pub fn mode_id(&self) -> &'static str {
        if self.planning {
            PLAN_MODE
        } else {
            self.mode.as_str()
        }
    }

    /// Records model settings together so changing one preserves the other.
    fn model_event(&self) -> SessionEvent {
        SessionEvent::ModelSet {
            model: self.model.clone(),
            effort: self.effort,
        }
    }
}

/// The mode that turns planning on.
pub const PLAN_MODE: &str = "plan";

/// What `session/list` reports about one stored session.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SessionSummary {
    /// Session identifier.
    pub id: String,
    /// Working directory the session belongs to.
    pub cwd: String,
    /// Display title, when one was set.
    pub title: Option<String>,
    /// ISO 8601 timestamp of the last recorded event.
    pub updated_at: Option<String>,
}

/// A tool the client defines and runs, offered to the model beside the built-in ones.
#[derive(Clone, PartialEq, Debug)]
pub struct HostTool {
    /// The name the model calls it by.
    pub name: String,
    /// What it does, as the model reads it.
    pub description: String,
    /// The JSON schema of its arguments.
    pub input_schema: Value,
    /// Whether it only reads: it then runs in plan mode and beside other reads.
    pub read_only: bool,
    /// Whether each call needs the client's approval through
    /// `session/request_permission`; without it the client's own definition
    /// stands as its approval.
    pub requires_approval: bool,
}

/// One active session.
#[derive(Debug)]
pub struct Session {
    id: String,
    config: SessionConfig,
    workspace: Utf8PathBuf,
    history: History,
    /// Rules granted by an approval for this session only.
    grants: RuleSet,
    /// Additional roots this session's tools may reach.
    additional_roots: Vec<Utf8PathBuf>,
    /// Connections owned by this session, retained by an in-flight turn.
    mcp: Option<Arc<Client>>,
    /// Tools the client runs for this session.
    host_tools: Arc<Vec<HostTool>>,
    /// Images its prompts attached, kept in memory for the session's life.
    images: Arc<SessionImages>,
    store: SessionStore,
}

impl Session {
    /// Returns the directory the session works in.
    #[must_use]
    pub fn workspace(&self) -> &Utf8Path {
        &self.workspace
    }

    /// Returns the configuration in force.
    #[must_use]
    pub const fn config(&self) -> &SessionConfig {
        &self.config
    }

    /// Returns the directories this session's tools may reach beyond the
    /// workspace.
    #[must_use]
    pub fn additional_roots(&self) -> &[Utf8PathBuf] {
        &self.additional_roots
    }

    /// Returns how many messages the conversation holds.
    #[must_use]
    pub fn message_count(&self) -> usize {
        self.history.len()
    }

    /// Returns the tokens the session has used, from its saved record.
    #[must_use]
    pub fn usage_report(&self) -> Value {
        match self.store.read() {
            Ok(state) => serde_json::json!({
                "inputTokens": state.usage.input_tokens,
                "outputTokens": state.usage.output_tokens,
            }),
            Err(_) => Value::Null,
        }
    }
}

/// Everything a turn needs, taken before the turn starts.
///
/// Holding a snapshot rather than the session is what lets a turn run while the
/// connection keeps answering: the session map is free to serve another request
/// while the model is streaming.
#[derive(Debug)]
pub struct Snapshot {
    /// A copy of the conversation, replaced once the turn finishes.
    pub history: History,
    /// Configuration in force at the start of the turn.
    pub config: SessionConfig,
    /// Rules, including approvals granted earlier in the session.
    pub rules: RuleSet,
    /// Execution context for the turn's tool calls.
    pub context: ExecutionContext,
    /// Steering queue for the turn, shared so a request can reach it while
    /// the turn runs.
    pub steering: Arc<SteeringQueue>,
    /// Session-local MCP connections, kept alive for this turn.
    pub mcp: Option<Arc<Client>>,
    /// Tools the client runs for this session.
    pub host_tools: Arc<Vec<HostTool>>,
    /// The session's attached images, shared with the turn.
    pub(crate) images: Arc<SessionImages>,
}

/// The sessions held by one connection.
#[derive(Debug)]
pub struct Sessions {
    entries: BTreeMap<String, Session>,
    paths: Paths,
    workspace: Utf8PathBuf,
    defaults: SessionConfig,
    /// Directories every created or reopened session may reach.
    default_roots: Vec<Utf8PathBuf>,
    limits: BudgetSet,
    cap: usize,
}

impl Sessions {
    /// Builds an empty session map.
    #[must_use]
    pub fn new(
        paths: Paths,
        workspace: Utf8PathBuf,
        defaults: SessionConfig,
        limits: &BudgetSet,
        default_roots: Vec<Utf8PathBuf>,
    ) -> Self {
        let cap = limits.get_usize(LimitName::ListEntries).max(1);
        Self {
            entries: BTreeMap::new(),
            paths,
            workspace,
            defaults,
            default_roots,
            limits: limits.clone(),
            cap,
        }
    }

    /// Returns the largest number of sessions this connection may hold.
    #[must_use]
    pub const fn cap(&self) -> usize {
        self.cap
    }

    /// Creates a session and returns its identifier.
    ///
    /// Fails once the map holds the configured bound rather than growing without
    /// limit, because a client that opens sessions in a loop would otherwise hold
    /// one writer lock per iteration.
    pub fn create(&mut self, additional_roots: Vec<Utf8PathBuf>) -> Result<String> {
        self.create_in(self.workspace.clone(), additional_roots)
    }

    /// Creates a session rooted at the client-requested workspace.
    pub fn create_in(
        &mut self,
        workspace: Utf8PathBuf,
        additional_roots: Vec<Utf8PathBuf>,
    ) -> Result<String> {
        let additional_roots = self.effective_roots(additional_roots);
        if self.entries.len() >= self.cap {
            return Err(RuneError::new(
                ErrorCode::LimitExceeded,
                format!(
                    "this connection holds {} sessions, the limit is {}",
                    self.entries.len(),
                    self.cap
                ),
            )
            .with_hint("close a session before opening another"));
        }
        // A collision on a generated identifier is possible, so creation retries
        // within a small bound instead of failing the request.
        let mut last: Option<RuneError> = None;
        let mut attempts: Vec<String> = Vec::new();
        for _ in 0..8_u8 {
            let id = SessionId::generate();
            if self.entries.contains_key(id.as_str()) {
                attempts.push(format!("{id} collided"));
                continue;
            }
            match SessionStore::create(&self.paths, &id) {
                Ok(store) => {
                    store.append(SessionEvent::WorkspaceSet {
                        workspace: workspace.to_string(),
                    })?;
                    store.append(self.defaults.model_event())?;
                    let name = id.to_string();
                    self.entries.insert(
                        name.clone(),
                        Session {
                            id: name.clone(),
                            config: self.defaults.clone(),
                            workspace,
                            history: History::new(),
                            grants: RuleSet::new(),
                            additional_roots,
                            mcp: None,
                            host_tools: Arc::default(),
                            images: Arc::default(),
                            store,
                        },
                    );
                    return Ok(name);
                }
                Err(err) => {
                    attempts.push(format!("{id}: {}", err.message()));
                    last = Some(err);
                }
            }
        }
        Err(last.unwrap_or_else(|| {
            RuneError::new(
                ErrorCode::AlreadyExists,
                "no unused session identifier was available",
            )
            .with_hint("remove stale session directories")
            .with_observed(attempts.join("; "))
        }))
    }

    /// Copies a session's saved conversation, through its latest event, into a
    /// new session and opens it with the same roots and client tools. The
    /// original is left as it is.
    pub fn fork(&mut self, id: &str) -> Result<String> {
        let key = Self::key(id)?;
        let session = self.entries.get(&key).ok_or_else(|| unknown_session(id))?;
        if self.entries.len() >= self.cap {
            return Err(RuneError::new(
                ErrorCode::LimitExceeded,
                format!(
                    "this connection holds {} sessions, the limit is {}",
                    self.entries.len(),
                    self.cap
                ),
            )
            .with_hint("close a session before forking another"));
        }
        let last = session
            .store
            .read()?
            .events
            .last()
            .map(|frame| frame.seq)
            .ok_or_else(|| {
                RuneError::new(ErrorCode::NotFound, "the session has nothing to fork yet")
            })?;
        let roots = session.additional_roots.clone();
        let host_tools = Arc::clone(&session.host_tools);
        let mcp = session.mcp.clone();
        let source = session.store.id();
        let destination = SessionId::generate();
        rune_session::fork::fork(&self.paths, &source, &destination, last)?;
        let name = destination.to_string();
        self.open(&name, roots)?;
        if let Some(forked) = self.entries.get_mut(&name) {
            forked.host_tools = host_tools;
            forked.mcp = mcp;
        }
        Ok(name)
    }

    /// Loads a saved session, returning the updates that replay its history.
    ///
    /// Replaying is the difference between loading and resuming: a client that
    /// loads a conversation shows the transcript it missed, and a client that
    /// resumes already has one on screen.
    pub fn load(&mut self, id: &str) -> Result<Vec<Notification>> {
        self.load_with_roots(id, Vec::new())
    }

    /// Loads a saved session with the current request's additional roots.
    ///
    /// Configured roots remain available; roots from earlier requests are
    /// replaced, including when the current request supplies none.
    pub fn load_with_roots(
        &mut self,
        id: &str,
        additional_roots: Vec<Utf8PathBuf>,
    ) -> Result<Vec<Notification>> {
        self.open(id, additional_roots)?;
        let session = self.get(id)?;
        Ok(replay_updates(&session.id, &session.history))
    }

    /// Reconnects to a saved session without replaying its history.
    pub fn resume(&mut self, id: &str) -> Result<()> {
        self.resume_with_roots(id, Vec::new())
    }

    /// Resumes with configured roots and only the current request's roots.
    pub fn resume_with_roots(
        &mut self,
        id: &str,
        additional_roots: Vec<Utf8PathBuf>,
    ) -> Result<()> {
        self.open(id, additional_roots)
    }

    /// Merges configured and requested roots in the same order for every
    /// lifecycle request, retaining shared roots only once.
    fn effective_roots(&self, additional_roots: Vec<Utf8PathBuf>) -> Vec<Utf8PathBuf> {
        let mut roots = self.default_roots.clone();
        for root in additional_roots {
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
        roots
    }

    /// Opens a stored session, replacing any entry already held for it.
    ///
    /// The previous entry holds the writer lock for the same directory, so it is
    /// dropped before the store is opened again.
    fn open(&mut self, id: &str, additional_roots: Vec<Utf8PathBuf>) -> Result<()> {
        let key: SessionId = id.parse()?;
        let additional_roots = self.effective_roots(additional_roots);
        self.entries.remove(key.as_str());
        let store = SessionStore::open(&self.paths.session_dir(&key))?;
        let state = store.read()?;
        let mut config = self.defaults.clone();
        if let Some((model, effort)) = state.events.iter().rev().find_map(|frame| {
            if let SessionEvent::ModelSet { model, effort } = &frame.event {
                Some((model, effort))
            } else {
                None
            }
        }) {
            config.model.clone_from(model);
            config.effort = *effort;
        }
        let history = history_from_events(&state.events);
        history.validate().map_err(|err| {
            RuneError::invariant(
                "session_history",
                format!("session `{key}` does not replay into a valid conversation: {err}"),
            )
            .with_hint("recover the session into a new one")
        })?;
        let name = key.to_string();
        self.entries.insert(
            name.clone(),
            Session {
                id: name,
                config,
                workspace: state
                    .workspace
                    .map_or_else(|| self.workspace.clone(), Utf8PathBuf::from),
                history,
                grants: RuleSet::new(),
                additional_roots,
                mcp: None,
                host_tools: Arc::default(),
                images: Arc::default(),
                store,
            },
        );
        Ok(())
    }

    /// Lists stored sessions for this workspace, most recently active first.
    ///
    /// Sessions without a recorded workspace are omitted because their scope
    /// cannot be determined from storage.
    ///
    /// Reads all stored sessions to determine recency, then limits the returned
    /// summaries to the configured listing bound.
    #[must_use]
    pub fn list(&self) -> Vec<SessionSummary> {
        let Ok(entries) = std::fs::read_dir(self.paths.sessions_dir()) else {
            return Vec::new();
        };
        let mut out: Vec<SessionSummary> = Vec::new();
        for entry in entries.flatten() {
            let Ok(path) = Utf8PathBuf::from_path_buf(entry.path()) else {
                continue;
            };
            let Ok(state) = load_read_only(&path) else {
                continue;
            };
            let Some(workspace) = state.workspace else {
                continue;
            };
            if workspace != self.workspace.as_str() {
                continue;
            }
            out.push(SessionSummary {
                id: state.id.to_string(),
                cwd: workspace,
                title: state.title,
                updated_at: state
                    .events
                    .last()
                    .and_then(|frame| format_timestamp(frame.timestamp_ms)),
            });
        }
        out.sort_by(|left, right| right.updated_at.cmp(&left.updated_at));
        out.truncate(self.cap);
        out
    }

    /// Closes a session, releasing its writer lock.
    pub fn close(&mut self, id: &str) -> Result<()> {
        let key = Self::key(id)?;
        if self.entries.remove(&key).is_none() {
            return Err(unknown_session(id));
        }
        Ok(())
    }

    /// Returns one session.
    pub fn get(&self, id: &str) -> Result<&Session> {
        let key = Self::key(id)?;
        self.entries.get(&key).ok_or_else(|| unknown_session(id))
    }

    /// Resolves a client-supplied identifier to the key sessions are stored
    /// under, so a malformed one is reported as a bad field rather than as a
    /// session that does not exist.
    fn key(id: &str) -> Result<String> {
        let parsed: SessionId = id.parse()?;
        Ok(parsed.to_string())
    }

    /// Saves a configuration option before applying it to subsequent turns.
    pub fn set_config_option(&mut self, id: &str, option: &str, value: &str) -> Result<()> {
        let session = self
            .entries
            .get_mut(id)
            .ok_or_else(|| unknown_session(id))?;
        let mut config = session.config.clone();
        match option {
            "model" => {
                let model = value.trim();
                if model.is_empty() {
                    return Err(RuneError::invalid_field("model", "must not be empty")
                        .with_hint("pass a model identifier"));
                }
                if model.len() > MAX_MODEL_BYTES {
                    return Err(RuneError::too_large("model", model.len(), MAX_MODEL_BYTES));
                }
                model.clone_into(&mut config.model);
            }
            "effort" => {
                let effort = parse_effort(value).ok_or_else(|| {
                    RuneError::invalid_field(
                        "effort",
                        format!("`{value}` is not a reasoning effort"),
                    )
                    .with_hint("use auto, none, minimal, low, medium, high, xhigh, or max")
                })?;
                config.effort = effort;
            }
            other => {
                return Err(RuneError::new(
                    ErrorCode::NotFound,
                    format!("no configuration option named `{other}`"),
                )
                .with_hint("this server offers `model` and `effort`"));
            }
        }
        session.store.append(config.model_event())?;
        session.config = config;
        Ok(())
    }

    /// Changes the permission mode, or turns planning on with `plan`.
    ///
    /// Planning keeps the permission mode, so leaving it for a permission
    /// mode both ends planning and sets that mode.
    pub fn set_mode(&mut self, id: &str, mode: &str) -> Result<()> {
        let session = self
            .entries
            .get_mut(id)
            .ok_or_else(|| unknown_session(id))?;
        if mode == PLAN_MODE {
            session.config.planning = true;
            return Ok(());
        }
        let mode = PermissionMode::from_name(mode).ok_or_else(|| {
            RuneError::invalid_field("modeId", format!("`{mode}` is not a permission mode"))
                .with_hint("use ask, auto, full_access, or plan")
        })?;
        session.config.mode = mode;
        session.config.planning = false;
        Ok(())
    }

    /// Takes everything a turn needs.
    pub fn snapshot(&self, id: &str) -> Result<Snapshot> {
        let key = Self::key(id)?;
        let Some(session) = self.entries.get(&key) else {
            return Err(unknown_session(id));
        };
        // The connection's tools serve every session, so each call names its
        // session: a command one session left running is out of another's
        // reach, and only its own session hears that it ended.
        let mut context = ExecutionContext::new(session.workspace.clone())
            .with_output_cap(self.limits.get_usize(LimitName::MaxToolResultBytes))
            .with_owner(&session.id);
        for root in &session.additional_roots {
            context = context.with_root(root.clone());
        }
        Ok(Snapshot {
            history: session.history.clone(),
            config: session.config.clone(),
            rules: session.grants.clone(),
            context,
            steering: Arc::new(SteeringQueue::from_limits(&self.limits)),
            mcp: session.mcp.clone(),
            host_tools: Arc::clone(&session.host_tools),
            images: Arc::clone(&session.images),
        })
    }

    /// Replaces the tools the client runs for a session.
    pub(crate) fn set_host_tools(&mut self, id: &str, tools: Vec<HostTool>) -> Result<()> {
        let session = self
            .entries
            .get_mut(id)
            .ok_or_else(|| unknown_session(id))?;
        session.host_tools = Arc::new(tools);
        Ok(())
    }

    /// Attaches the connections supplied by the current lifecycle request.
    pub(crate) fn set_mcp(&mut self, id: &str, client: Option<Arc<Client>>) -> Result<()> {
        let session = self
            .entries
            .get_mut(id)
            .ok_or_else(|| unknown_session(id))?;
        session.mcp = client;
        Ok(())
    }

    /// Replaces a session's conversation and approvals with what a turn produced.
    pub fn absorb(&mut self, id: &str, history: History, rules: RuleSet) -> Result<()> {
        let key = Self::key(id)?;
        let session = self
            .entries
            .get_mut(&key)
            .ok_or_else(|| unknown_session(id))?;
        session.history = history;
        session.grants = rules;
        Ok(())
    }

    /// Appends one event to a session's log.
    pub fn record(&mut self, id: &str, event: SessionEvent) -> Result<rune_session::AppendReport> {
        let session = self
            .entries
            .get_mut(id)
            .ok_or_else(|| unknown_session(id))?;
        session.store.append(event)
    }
}

/// Builds the error for a session this connection does not hold.
#[must_use]
pub fn unknown_session(id: &str) -> RuneError {
    RuneError::new(ErrorCode::NotFound, format!("no session named `{id}`"))
        .with_hint("create one with session/new, or list the stored ones with session/list")
        .with_observed(id.to_owned())
}

/// Parses a reasoning effort written by a client.
#[must_use]
pub fn parse_effort(raw: &str) -> Option<Effort> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => Some(Effort::Auto),
        "none" => Some(Effort::None),
        "minimal" => Some(Effort::Minimal),
        "low" => Some(Effort::Low),
        "medium" => Some(Effort::Medium),
        "high" => Some(Effort::High),
        "xhigh" => Some(Effort::Xhigh),
        "max" => Some(Effort::Max),
        _ => None,
    }
}

/// Returns the tool call kind reported for a tool.
#[must_use]
pub fn kind_for_name(name: &str) -> &'static str {
    match name {
        "read_file" => "read",
        "glob_files" | "grep_files" => "search",
        "write_file" | "edit_file" => "edit",
        "shell" => "execute",
        "web_fetch" | "web_search" => "fetch",
        _ => "other",
    }
}

/// Returns the human title reported for a tool call.
#[must_use]
pub fn tool_title(name: &str, target: Option<&str>) -> String {
    let verb = match kind_for_name(name) {
        "read" => "Reading",
        "search" => "Searching",
        "edit" => "Editing",
        "execute" => "Running",
        "fetch" => "Fetching",
        _ => "Running",
    };
    match target {
        Some(target) => format!("{verb} {target}"),
        None => format!("{verb} {name}"),
    }
}

/// Builds a text content block.
#[must_use]
pub fn text_block(text: &str) -> Value {
    json!({ "type": "text", "text": text })
}

/// Builds a message chunk notification.
#[must_use]
pub fn message_chunk(session: &str, kind: &str, text: &str) -> Notification {
    Notification::new(
        "session/update",
        json!({
            "sessionId": session,
            "update": { "sessionUpdate": kind, "content": text_block(text) },
        }),
    )
}

/// Builds a tool call notification.
#[must_use]
pub fn tool_call(
    session: &str,
    id: &str,
    name: &str,
    target: Option<&str>,
    status: &str,
    raw_input: &Value,
) -> Notification {
    Notification::new(
        "session/update",
        json!({
            "sessionId": session,
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": id,
                "title": tool_title(name, target),
                "name": name,
                "kind": kind_for_name(name),
                "status": status,
                "rawInput": raw_input,
            },
        }),
    )
}

/// Builds a tool call update notification.
#[must_use]
pub fn tool_call_update(
    session: &str,
    id: &str,
    status: &str,
    output: Option<&str>,
) -> Notification {
    let mut update = json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": id,
        "status": status,
    });
    if let Some(output) = output {
        update["content"] = json!([{ "type": "content", "content": text_block(output) }]);
    }
    Notification::new(
        "session/update",
        json!({ "sessionId": session, "update": update }),
    )
}

/// Builds a context usage notification.
#[must_use]
pub fn usage_update(session: &str, used: u64, size: u64) -> Notification {
    Notification::new(
        "session/update",
        json!({
            "sessionId": session,
            "update": { "sessionUpdate": "usage_update", "used": used, "size": size },
        }),
    )
}

/// Builds the updates that replay a stored conversation.
///
/// The sequence is the conversation itself: what the user said, what the model
/// answered, and every tool call followed by the result that answered it.
#[must_use]
pub fn replay_updates(session: &str, history: &History) -> Vec<Notification> {
    let mut out = Vec::new();
    for turn in history.turns() {
        for part in &turn.parts {
            match part {
                ContentPart::Text { text } => {
                    let kind = if turn.role == Role::User {
                        "user_message_chunk"
                    } else {
                        "agent_message_chunk"
                    };
                    out.push(message_chunk(session, kind, text));
                }
                ContentPart::ToolCall {
                    id,
                    name,
                    arguments,
                    ..
                } => {
                    let raw = serde_json::from_str(arguments).unwrap_or(Value::Null);
                    out.push(tool_call(
                        session,
                        id.as_str(),
                        name,
                        None,
                        "in_progress",
                        &raw,
                    ));
                }
                ContentPart::ToolResult {
                    id,
                    content,
                    is_error,
                    ..
                } => {
                    let status = if *is_error { "failed" } else { "completed" };
                    out.push(tool_call_update(
                        session,
                        id.as_str(),
                        status,
                        Some(content),
                    ));
                }
                ContentPart::Reasoning { .. } | ContentPart::Image { .. } => {}
            }
        }
    }
    out
}

/// Rebuilds a conversation from a stored event log.
#[must_use]
pub fn history_from_events(frames: &[EventFrame]) -> History {
    let mut history = History::new();
    let mut calls: Vec<ContentPart> = Vec::new();
    let mut results: Vec<ContentPart> = Vec::new();
    let mut native_assistant = false;
    let mut queue = rune_agent::history::JournalQueue::default();

    for frame in rune_session::replay::replay_events(frames) {
        if let Some(entry) = journal_entry(&frame.event) {
            queue.push(entry);
            queue.apply_ready(&mut history);
            continue;
        }
        match &frame.event {
            // Model settings are metadata, not conversation boundaries. A
            // client may change them while a tool batch is still being saved.
            SessionEvent::ModelSet { .. } => {}
            // A workspace snapshot can be written while a tool batch runs.
            SessionEvent::WorkspaceCheckpoint { .. } | SessionEvent::Restored { .. } => {}
            // The call it describes is already recorded as it ran.
            SessionEvent::ToolCallRepaired { .. } => {}
            SessionEvent::AssistantContent { message } => {
                flush_calls(&mut history, &mut calls, &mut queue);
                flush_results(&mut history, &mut results, &mut queue);
                if let Ok(message) = serde_json::from_str::<rune_net::message::Message>(message) {
                    history.push_assistant_with_replay(
                        message.parts,
                        message.replay,
                        message.origin,
                    );
                    queue.apply_ready(&mut history);
                    native_assistant = true;
                }
            }
            SessionEvent::ToolCall { .. } | SessionEvent::AssistantMessage { .. }
                if native_assistant => {}
            SessionEvent::ConstraintPinned { text } => {
                let _ = history.pin_constraint(text.clone());
            }
            SessionEvent::ToolCall {
                call_id,
                name,
                arguments,
            } => {
                // A result run always follows the calls it answers, so a new
                // call closes the previous result group.
                flush_results(&mut history, &mut results, &mut queue);
                if let Ok(id) = ToolCallId::new(call_id.clone()) {
                    calls.push(ContentPart::ToolCall {
                        id,
                        name: name.clone(),
                        arguments: arguments.clone(),
                    });
                }
            }
            SessionEvent::ToolResult {
                call_id,
                ok,
                output,
            } => {
                flush_calls(&mut history, &mut calls, &mut queue);
                if let Ok(id) = ToolCallId::new(call_id.clone()) {
                    results.push(ContentPart::ToolResult {
                        id,
                        name: history
                            .turns()
                            .iter()
                            .rev()
                            .flat_map(rune_agent::history::Turn::tool_calls)
                            .find(|(called, _, _)| called.as_str() == call_id)
                            .map_or_else(String::new, |(_, name, _)| name.to_owned()),
                        content: output.clone(),
                        is_error: !ok,
                    });
                }
            }
            SessionEvent::UserMessage { text } => {
                native_assistant = false;
                flush_calls(&mut history, &mut calls, &mut queue);
                flush_results(&mut history, &mut results, &mut queue);
                history.push_user(text.clone());
                queue.apply_ready(&mut history);
            }
            SessionEvent::AssistantMessage { text, .. } => {
                flush_calls(&mut history, &mut calls, &mut queue);
                flush_results(&mut history, &mut results, &mut queue);
                if !text.is_empty() {
                    history.push_assistant(vec![ContentPart::Text { text: text.clone() }]);
                    queue.apply_ready(&mut history);
                }
            }
            SessionEvent::HarnessNote { .. }
            | SessionEvent::Checkpoint { .. }
            | SessionEvent::ResultReplaced { .. } => {}
            SessionEvent::AssistantDelta { .. }
            | SessionEvent::AssistantReset { .. }
            | SessionEvent::TurnInterrupted { .. }
            | SessionEvent::TurnStarted { .. }
            | SessionEvent::TurnFinished { .. }
            | SessionEvent::TurnCancelled { .. }
            | SessionEvent::TurnFailed { .. }
            | SessionEvent::Compaction { .. }
            | SessionEvent::UsageRecorded { .. }
            | SessionEvent::TitleSet { .. }
            | SessionEvent::ObjectiveSet { .. }
            | SessionEvent::ObjectiveBudgetSet { .. }
            | SessionEvent::ObjectiveTokensRecorded { .. }
            | SessionEvent::WorkspaceSet { .. }
            | SessionEvent::ForkedFrom { .. }
            | SessionEvent::ChildOf { .. } => {
                flush_calls(&mut history, &mut calls, &mut queue);
                flush_results(&mut history, &mut results, &mut queue);
            }
        }
    }
    flush_calls(&mut history, &mut calls, &mut queue);
    flush_results(&mut history, &mut results, &mut queue);
    queue.apply_ready(&mut history);
    history
}

/// Decodes a journaled history change; `None` for any other event.
fn journal_entry(event: &SessionEvent) -> Option<rune_agent::turn::JournalEntry> {
    use rune_agent::turn::{JournalEntry, NotePlacement};
    match event.clone() {
        SessionEvent::HarnessNote {
            at,
            placement,
            text,
        } => Some(JournalEntry::Note {
            at,
            placement: match placement {
                rune_session::NotePlacement::PromptPrefix => NotePlacement::PromptPrefix,
                rune_session::NotePlacement::PromptSuffix => NotePlacement::PromptSuffix,
                rune_session::NotePlacement::UserPart => NotePlacement::UserPart,
                rune_session::NotePlacement::UserTurn => NotePlacement::UserTurn,
                rune_session::NotePlacement::AssistantTurn => NotePlacement::AssistantTurn,
            },
            text,
        }),
        SessionEvent::Checkpoint {
            at,
            through,
            message,
        } => Some(JournalEntry::Checkpoint {
            at,
            through,
            message,
        }),
        SessionEvent::ResultReplaced {
            at,
            call_id,
            content,
        } => Some(JournalEntry::ResultReplaced {
            at,
            call_id,
            content,
        }),
        _ => None,
    }
}

/// Appends the collected assistant turn, when there is one.
fn flush_calls(
    history: &mut History,
    calls: &mut Vec<ContentPart>,
    queue: &mut rune_agent::history::JournalQueue,
) {
    if calls.is_empty() {
        return;
    }
    history.push_assistant(std::mem::take(calls));
    queue.apply_ready(history);
}

/// Appends the collected tool results, when there are any.
fn flush_results(
    history: &mut History,
    results: &mut Vec<ContentPart>,
    queue: &mut rune_agent::history::JournalQueue,
) {
    if results.is_empty() {
        return;
    }
    history.push_tool_results(std::mem::take(results));
    queue.apply_ready(history);
}

/// Formats milliseconds since the epoch as an ISO 8601 timestamp.
#[must_use]
pub fn format_timestamp(millis: u64) -> Option<String> {
    let millis = i64::try_from(millis).ok()?;
    jiff::Timestamp::from_millisecond(millis)
        .ok()
        .map(|at| at.strftime("%Y-%m-%dT%H:%M:%SZ").to_string())
}

/// Adds a session approval for a tool and target.
pub fn grant(rules: &mut RuleSet, tool: &str, target: Option<&str>) {
    let pattern = target.unwrap_or("*");
    let already = rules
        .rules()
        .iter()
        .any(|rule| rule.tool == tool && rule.pattern == pattern);
    if !already {
        rules.push(Rule::allow(tool, pattern, Layer::Session));
    }
}

/// Renders the session modes a client may choose.
#[must_use]
pub fn modes(config: &SessionConfig) -> Value {
    json!({
        "availableModes": [
            {"id": "ask", "name": "Ask", "description": "Request approval for unresolved tool calls."},
            {"id": "auto", "name": "Auto", "description": "Review unresolved tool calls automatically."},
            {"id": "full_access", "name": "Full access", "description": "Run every tool call without approval."},
            {"id": PLAN_MODE, "name": "Plan", "description": "Read and plan only; changes and commands are refused."},
        ],
        "currentModeId": config.mode_id(),
    })
}

/// Builds the update announcing the session's mode.
#[must_use]
pub fn current_mode_update(session: &str, config: &SessionConfig) -> Notification {
    Notification::new(
        "session/update",
        json!({
            "sessionId": session,
            "update": {"sessionUpdate": "current_mode_update", "currentModeId": config.mode_id()},
        }),
    )
}

/// Builds the update carrying the whole plan, as `update_plan` last set it.
#[must_use]
pub fn plan_update(session: &str, update: &rune_tools::PlanUpdate) -> Notification {
    use rune_tools::update_plan::Status;
    let entries: Vec<Value> = update
        .plan
        .iter()
        .map(|step| {
            let status = match step.status {
                Status::Pending => "pending",
                Status::InProgress => "in_progress",
                Status::Completed => "completed",
            };
            json!({"content": step.step, "priority": "medium", "status": status})
        })
        .collect();
    Notification::new(
        "session/update",
        json!({
            "sessionId": session,
            "update": {"sessionUpdate": "plan", "entries": entries},
        }),
    )
}

/// Builds the update listing the commands a prompt can start with.
#[must_use]
pub fn available_commands_update(
    session: &str,
    commands: &[rune_context::commands::Command],
) -> Notification {
    let listed: Vec<Value> = commands
        .iter()
        .map(|command| {
            let mut entry = json!({"name": command.name, "description": command.description});
            if let Some(hint) = &command.argument_hint {
                entry["input"] = json!({"hint": hint});
            }
            entry
        })
        .collect();
    Notification::new(
        "session/update",
        json!({
            "sessionId": session,
            "update": {"sessionUpdate": "available_commands_update", "availableCommands": listed},
        }),
    )
}

/// Renders the configuration options a client may change.
#[must_use]
pub fn config_options(config: &SessionConfig) -> Value {
    let efforts: Vec<Value> = [
        Effort::Auto,
        Effort::None,
        Effort::Minimal,
        Effort::Low,
        Effort::Medium,
        Effort::High,
        Effort::Xhigh,
        Effort::Max,
    ]
    .into_iter()
    .map(|effort| json!({"value": effort.as_str(), "name": effort_label(effort)}))
    .collect();

    json!([
        {
            "id": "model",
            "name": "Model",
            "description": "Model used for the next turn.",
            "category": "model",
            "type": "select",
            "currentValue": config.model,
            "options": [{"value": config.model, "name": config.model}],
        },
        {
            "id": "effort",
            "name": "Reasoning effort",
            "category": "thought_level",
            "type": "select",
            "currentValue": config.effort.as_str(),
            "options": efforts,
        },
    ])
}

/// Returns the label for a reasoning effort.
fn effort_label(effort: Effort) -> &'static str {
    match effort {
        Effort::Auto => "Auto",
        Effort::None => "None",
        Effort::Minimal => "Minimal",
        Effort::Low => "Low",
        Effort::Medium => "Medium",
        Effort::High => "High",
        Effort::Xhigh => "Very high",
        Effort::Max => "Maximum",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune_core::config::Layer as ConfigLayer;
    use rune_core::id::EventSeq;
    use rune_session::event::EventFrame;

    /// Returns a path inside a temporary directory as a UTF-8 path.
    fn utf8_path(root: &tempfile::TempDir, name: &str) -> Utf8PathBuf {
        Utf8PathBuf::from_path_buf(root.path().join(name)).expect("utf8 path")
    }

    fn paths_for(root: &tempfile::TempDir) -> Paths {
        let base =
            |name: &str| Utf8PathBuf::from_path_buf(root.path().join(name)).expect("utf8 path");
        Paths {
            config_root: base("config"),
            state_root: base("state"),
            data_root: base("data"),
        }
    }

    fn sessions(root: &tempfile::TempDir) -> Sessions {
        let limits = BudgetSet::new();
        Sessions::new(
            paths_for(root),
            Utf8PathBuf::from("/tmp/work"),
            SessionConfig::new("test/model", Effort::Auto, PermissionMode::Auto),
            &limits,
            Vec::new(),
        )
    }

    #[test]
    fn a_new_session_reaches_the_configured_directories() {
        let root = tempfile::tempdir().expect("temp");
        let configured = utf8_path(&root, "shared");
        std::fs::create_dir(&configured).expect("create");
        let mut sessions = Sessions::new(
            paths_for(&root),
            utf8_path(&root, "work"),
            SessionConfig::new("m", Effort::default(), PermissionMode::default()),
            &BudgetSet::new(),
            vec![configured.clone()],
        );

        let id = sessions.create(Vec::new()).expect("created");
        let session = sessions.get(&id).expect("present");
        assert_eq!(session.additional_roots(), [configured]);
    }

    #[test]
    fn a_root_the_client_names_as_well_is_kept_once() {
        let root = tempfile::tempdir().expect("temp");
        let configured = utf8_path(&root, "shared");
        std::fs::create_dir(&configured).expect("create");
        let mut sessions = Sessions::new(
            paths_for(&root),
            utf8_path(&root, "work"),
            SessionConfig::new("m", Effort::default(), PermissionMode::default()),
            &BudgetSet::new(),
            vec![configured.clone()],
        );

        let id = sessions.create(vec![configured.clone()]).expect("created");
        let session = sessions.get(&id).expect("present");
        // The same directory twice would put it in the context twice, which a
        // resolve would then report as two roots.
        assert_eq!(session.additional_roots().len(), 1);
    }

    #[test]
    fn a_client_root_is_added_alongside_the_configured_ones() {
        let root = tempfile::tempdir().expect("temp");
        let configured = utf8_path(&root, "shared");
        let requested = utf8_path(&root, "extra");
        std::fs::create_dir(&configured).expect("create");
        std::fs::create_dir(&requested).expect("create");
        let mut sessions = Sessions::new(
            paths_for(&root),
            utf8_path(&root, "work"),
            SessionConfig::new("m", Effort::default(), PermissionMode::default()),
            &BudgetSet::new(),
            vec![configured.clone()],
        );

        let id = sessions.create(vec![requested.clone()]).expect("created");
        let session = sessions.get(&id).expect("present");
        assert_eq!(session.additional_roots().len(), 2);
        assert!(session.additional_roots().contains(&requested));
    }

    #[test]
    fn a_new_session_is_held_and_can_be_snapshotted() {
        let root = tempfile::tempdir().expect("tempdir");
        let mut sessions = sessions(&root);
        let id = sessions.create(Vec::new()).expect("create");
        assert!(sessions.get(&id).is_ok());
        let snapshot = sessions.snapshot(&id).expect("snapshot");
        assert!(snapshot.history.is_empty());
        assert_eq!(snapshot.config.model, "test/model");
        // The connection's tools are shared, so each session's calls carry its
        // id and a command one session runs stays out of another's reach.
        assert_eq!(snapshot.context.owner(), Some(id.as_str()));
        let other = sessions.create(Vec::new()).expect("a second session");
        assert_eq!(
            sessions.snapshot(&other).expect("snapshot").context.owner(),
            Some(other.as_str())
        );
    }

    #[test]
    fn session_workspaces_are_independent_and_survive_reopening() {
        let root = tempfile::tempdir().expect("tempdir");
        let mut sessions = sessions(&root);
        let requested = utf8_path(&root, "workspace-b");
        let first = sessions.create(Vec::new()).expect("default session");
        let second = sessions
            .create_in(requested.clone(), Vec::new())
            .expect("client session");
        assert_eq!(
            sessions
                .snapshot(&first)
                .expect("snapshot")
                .context
                .workspace(),
            "/tmp/work"
        );
        assert_eq!(
            sessions
                .snapshot(&second)
                .expect("snapshot")
                .context
                .workspace(),
            requested
        );

        sessions.close(&second).expect("close");
        let listed = sessions.list();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, first);
        assert_eq!(listed[0].cwd, "/tmp/work");
        sessions.load(&second).expect("load");
        assert_eq!(
            sessions
                .snapshot(&second)
                .expect("snapshot")
                .context
                .workspace(),
            requested
        );
        sessions.close(&second).expect("close");
        sessions.resume(&second).expect("resume");
        assert_eq!(
            sessions
                .snapshot(&second)
                .expect("snapshot")
                .context
                .workspace(),
            requested
        );
    }

    #[test]
    fn older_sessions_without_a_recorded_workspace_use_the_launch_workspace() {
        let root = tempfile::tempdir().expect("tempdir");
        let mut sessions = sessions(&root);
        let key = SessionId::generate();
        drop(SessionStore::create(&paths_for(&root), &key).expect("legacy session"));
        sessions.load(key.as_str()).expect("load");
        assert_eq!(
            sessions
                .snapshot(key.as_str())
                .expect("snapshot")
                .context
                .workspace(),
            "/tmp/work"
        );
        assert!(sessions.list().is_empty());
    }

    #[test]
    fn an_unknown_session_is_a_not_found_error() {
        let root = tempfile::tempdir().expect("tempdir");
        let sessions = sessions(&root);
        let error = sessions.snapshot("aaaaaaaaaaaa").expect_err("missing");
        assert_eq!(error.code(), ErrorCode::NotFound);
    }

    #[test]
    fn a_malformed_session_identifier_is_rejected() {
        let root = tempfile::tempdir().expect("tempdir");
        let sessions = sessions(&root);
        let error = sessions.snapshot("not-an-id").expect_err("rejected");
        assert_eq!(error.code(), ErrorCode::InvalidField);
    }

    #[test]
    fn closing_a_session_releases_it() {
        let root = tempfile::tempdir().expect("tempdir");
        let mut sessions = sessions(&root);
        let id = sessions.create(Vec::new()).expect("create");
        sessions.close(&id).expect("close");
        assert!(sessions.get(&id).is_err());
        assert!(sessions.close(&id).is_err());
    }

    #[test]
    fn closing_releases_the_writer_lock_so_it_can_be_loaded_again() {
        let root = tempfile::tempdir().expect("tempdir");
        let mut sessions = sessions(&root);
        let id = sessions.create(Vec::new()).expect("create");
        sessions
            .record(
                &id,
                SessionEvent::UserMessage {
                    text: "hi".to_owned(),
                },
            )
            .expect("record");
        sessions.close(&id).expect("close");
        sessions.load(&id).expect("load");
        let session = sessions.get(&id).expect("held");
        assert_eq!(session.history.turns().len(), 1);
    }

    #[test]
    fn recording_reports_projection_failure_as_a_durable_event_with_a_warning() {
        let root = tempfile::tempdir().expect("tempdir");
        let mut sessions = sessions(&root);
        let id = sessions.create(Vec::new()).expect("create");
        let store = &sessions.get(&id).expect("held").store;
        let seq = store.next_seq();
        let metadata = store.metadata_path();
        let dir = store.dir().to_owned();
        std::fs::remove_file(&metadata).expect("remove projection");
        std::fs::create_dir(&metadata).expect("block projection writes");

        let report = sessions
            .record(
                &id,
                SessionEvent::UserMessage {
                    text: "durable".to_owned(),
                },
            )
            .expect("recorded");
        assert_eq!(report.seq, seq);
        assert!(
            report
                .metadata_warning
                .expect("warning")
                .message()
                .contains("is durable")
        );
        let state = load_read_only(&dir).expect("read authority");
        assert_eq!(state.last_seq(), Some(seq));
        assert!(matches!(
            &state.events.last().expect("event").event,
            SessionEvent::UserMessage { text } if text == "durable"
        ));
    }

    #[test]
    fn loading_a_cli_stream_journal_replays_its_partial_answer_once() {
        let root = tempfile::tempdir().expect("tempdir");
        let mut sessions = sessions(&root);
        let id = sessions.create(Vec::new()).expect("create");
        for event in [
            SessionEvent::UserMessage {
                text: "slow".to_owned(),
            },
            SessionEvent::TurnStarted { turn: 1 },
            SessionEvent::AssistantDelta {
                turn: 1,
                text: "STREAM-01\n".to_owned(),
            },
            SessionEvent::AssistantDelta {
                turn: 1,
                text: "STREAM-02\nSTREAM-03\n".to_owned(),
            },
        ] {
            sessions.record(&id, event).expect("record");
        }
        sessions.close(&id).expect("close");
        let updates = sessions.load(&id).expect("load");
        assert_eq!(updates.len(), 2);
        assert_eq!(
            updates[1].params["update"]["content"]["text"],
            "STREAM-01\nSTREAM-02\nSTREAM-03\n"
        );
        assert_eq!(sessions.get(&id).expect("held").history.len(), 2);
    }

    #[test]
    fn loading_replays_history_while_resuming_does_not() {
        let root = tempfile::tempdir().expect("tempdir");
        let mut sessions = sessions(&root);
        let id = sessions.create(Vec::new()).expect("create");
        sessions
            .record(
                &id,
                SessionEvent::UserMessage {
                    text: "hello".to_owned(),
                },
            )
            .expect("record");
        sessions
            .record(
                &id,
                SessionEvent::AssistantMessage {
                    turn: 1,
                    text: "hi there".to_owned(),
                },
            )
            .expect("record");
        sessions.close(&id).expect("close");

        let updates = sessions.load(&id).expect("load");
        assert_eq!(updates.len(), 2);
        let first = updates[0].params["update"]["content"]["text"].clone();
        assert_eq!(first, "hello");
        assert_eq!(
            updates[0].params["update"]["sessionUpdate"],
            "user_message_chunk"
        );
        assert_eq!(
            updates[1].params["update"]["sessionUpdate"],
            "agent_message_chunk"
        );
        sessions.close(&id).expect("close");

        sessions.resume(&id).expect("resume");
        let session = sessions.get(&id).expect("held");
        assert_eq!(session.history.turns().len(), 2);
    }

    #[test]
    fn a_tool_call_replays_as_a_call_and_its_result() {
        let root = tempfile::tempdir().expect("tempdir");
        let mut sessions = sessions(&root);
        let id = sessions.create(Vec::new()).expect("create");
        sessions
            .record(
                &id,
                SessionEvent::ToolCall {
                    call_id: "c1".to_owned(),
                    name: "read_file".to_owned(),
                    arguments: "{\"path\":\"a.rs\"}".to_owned(),
                },
            )
            .expect("record");
        sessions
            .record(
                &id,
                SessionEvent::ToolResult {
                    call_id: "c1".to_owned(),
                    ok: true,
                    output: "contents".to_owned(),
                },
            )
            .expect("record");
        sessions.close(&id).expect("close");

        let updates = sessions.load(&id).expect("load");
        let kinds: Vec<String> = updates
            .iter()
            .map(|update| update.params["update"]["sessionUpdate"].to_string())
            .collect();
        assert_eq!(kinds, vec!["\"tool_call\"", "\"tool_call_update\""]);
        assert_eq!(updates[0].params["update"]["kind"], "read");
        assert_eq!(updates[1].params["update"]["status"], "completed");
    }

    #[test]
    fn a_config_option_changes_only_the_named_field() {
        let root = tempfile::tempdir().expect("tempdir");
        let mut sessions = sessions(&root);
        let id = sessions.create(Vec::new()).expect("create");
        sessions
            .set_config_option(&id, "model", "other/model")
            .expect("model");
        sessions
            .set_config_option(&id, "effort", "high")
            .expect("effort");
        let session = sessions.get(&id).expect("held");
        assert_eq!(session.config.model, "other/model");
        assert_eq!(session.config.effort, Effort::High);
        assert_eq!(session.config.mode, PermissionMode::Auto);
    }

    #[test]
    fn saved_model_settings_survive_a_new_connection_with_different_defaults() {
        let root = tempfile::tempdir().expect("tempdir");
        let mut original = sessions(&root);
        let untouched = original.create(Vec::new()).expect("untouched session");
        let model_only = original.create(Vec::new()).expect("model session");
        original
            .set_config_option(&model_only, "model", "chosen/model")
            .expect("model");
        let effort_only = original.create(Vec::new()).expect("effort session");
        original
            .set_config_option(&effort_only, "effort", "max")
            .expect("effort");
        drop(original);

        let mut reconnected = Sessions::new(
            paths_for(&root),
            Utf8PathBuf::from("/tmp/work"),
            SessionConfig::new("new/default", Effort::Low, PermissionMode::Ask),
            &BudgetSet::new(),
            Vec::new(),
        );
        for (id, model, effort) in [
            (untouched, "test/model", Effort::Auto),
            (model_only, "chosen/model", Effort::Auto),
            (effort_only, "test/model", Effort::Max),
        ] {
            assert!(reconnected.load(&id).expect("load").is_empty());
            let snapshot = reconnected.snapshot(&id).expect("snapshot");
            assert_eq!(snapshot.config.model, model);
            assert_eq!(snapshot.config.effort, effort);
            assert_eq!(snapshot.config.mode, PermissionMode::Ask);
        }
    }

    #[test]
    fn sessions_without_saved_model_settings_use_connection_defaults() {
        let root = tempfile::tempdir().expect("tempdir");
        let id = SessionId::generate();
        drop(SessionStore::create(&paths_for(&root), &id).expect("legacy session"));
        let mut sessions = sessions(&root);
        assert!(sessions.load(id.as_str()).expect("load").is_empty());
        assert_eq!(
            sessions.get(id.as_str()).expect("session").config,
            sessions.defaults
        );
    }

    #[test]
    fn invalid_config_changes_leave_saved_model_settings_intact() {
        let root = tempfile::tempdir().expect("tempdir");
        let mut sessions = sessions(&root);
        let id = sessions.create(Vec::new()).expect("create");
        sessions
            .set_config_option(&id, "model", "chosen/model")
            .expect("model");
        sessions
            .set_config_option(&id, "effort", "high")
            .expect("effort");
        let saved = sessions
            .get(&id)
            .expect("session")
            .store
            .read()
            .expect("saved log");
        for (option, value) in [
            ("model", " "),
            ("model", &"a".repeat(MAX_MODEL_BYTES + 1)),
            ("effort", "bogus"),
            ("temperature", "1"),
        ] {
            assert!(sessions.set_config_option(&id, option, value).is_err());
        }
        assert_eq!(
            sessions
                .get(&id)
                .expect("session")
                .store
                .read()
                .expect("unchanged log")
                .events,
            saved.events
        );
        sessions.close(&id).expect("close");
        sessions.load(&id).expect("load");
        let config = sessions.get(&id).expect("session").config();
        assert_eq!(config.model, "chosen/model");
        assert_eq!(config.effort, Effort::High);
    }

    #[test]
    fn an_unknown_config_option_is_reported() {
        let root = tempfile::tempdir().expect("tempdir");
        let mut sessions = sessions(&root);
        let id = sessions.create(Vec::new()).expect("create");
        let error = sessions
            .set_config_option(&id, "temperature", "1")
            .expect_err("rejected");
        assert_eq!(error.code(), ErrorCode::NotFound);
    }

    #[test]
    fn a_mode_change_is_applied() {
        let root = tempfile::tempdir().expect("tempdir");
        let mut sessions = sessions(&root);
        let id = sessions.create(Vec::new()).expect("create");
        sessions.set_mode(&id, "full-access").expect("mode");
        let session = sessions.get(&id).expect("held");
        assert_eq!(session.config.mode, PermissionMode::FullAccess);
        assert!(sessions.set_mode(&id, "bogus").is_err());
    }

    #[test]
    fn the_session_map_is_bounded() {
        let root = tempfile::tempdir().expect("tempdir");
        let mut limits = BudgetSet::new();
        limits
            .set(
                LimitName::ListEntries,
                rune_core::budget::Budget::Bounded(2),
                ConfigLayer::User,
            )
            .expect("set");
        let mut sessions = Sessions::new(
            paths_for(&root),
            utf8_path(&root, "work"),
            SessionConfig::new("test/model", Effort::Auto, PermissionMode::Auto),
            &limits,
            Vec::new(),
        );
        assert_eq!(sessions.cap(), 2);
        sessions.create(Vec::new()).expect("first");
        // The store refuses a session directory it cannot create, so the
        // failure is reported with what the store said rather than with the
        // identifier-collision message that follows it.
        if let Err(err) = sessions.create(Vec::new()) {
            panic!(
                "second: {err} (code {:?}, observed {:?})",
                err.code(),
                err.detail().observed
            );
        }
        let error = sessions.create(Vec::new()).expect_err("third");
        assert_eq!(error.code(), ErrorCode::LimitExceeded);
    }

    #[test]
    fn a_grant_is_recorded_once_per_target() {
        let mut rules = RuleSet::new();
        grant(&mut rules, "shell", Some("ls"));
        grant(&mut rules, "shell", Some("ls"));
        grant(&mut rules, "shell", Some("rm"));
        assert_eq!(rules.len(), 2);
    }

    #[test]
    fn a_grant_adds_one_exact_allow_and_leaves_every_written_rule_in_force() {
        use rune_policy::decision::Outcome;
        let mut rules = RuleSet::new();
        rules.push(Rule::deny("shell", "rm *", Layer::User));
        rules.push(Rule::ask("write_file", "migrations/*", Layer::Project));
        let before: Vec<String> = rules.rules().iter().map(Rule::render).collect();
        grant(&mut rules, "shell", Some("ls -la"));
        let after: Vec<String> = rules.rules().iter().map(Rule::render).collect();
        // The written rules keep their place and outcome; one rule is added.
        assert_eq!(after.len(), before.len() + 1);
        assert_eq!(after[..before.len()], before[..]);
        let added = rules.rules().last().expect("the grant");
        assert_eq!(added.layer, Layer::Session);
        assert_eq!(added.outcome, Outcome::Allow);
        assert_eq!(added.pattern, "ls -la");
        assert_eq!(
            rules
                .evaluate("shell", "rm -rf build", Outcome::Ask)
                .outcome,
            Outcome::Deny
        );
        assert_eq!(
            rules.evaluate("shell", "ls -la src", Outcome::Ask).outcome,
            Outcome::Ask,
            "the grant covers the exact command only"
        );
    }

    #[test]
    fn model_changes_during_a_tool_batch_do_not_split_the_conversation() {
        let frames: Vec<_> = [
            SessionEvent::ToolCall {
                call_id: "c1".to_owned(),
                name: "read_file".to_owned(),
                arguments: "{}".to_owned(),
            },
            SessionEvent::ModelSet {
                model: "other/model".to_owned(),
                effort: Effort::High,
            },
            SessionEvent::ToolCall {
                call_id: "c2".to_owned(),
                name: "read_file".to_owned(),
                arguments: "{}".to_owned(),
            },
            SessionEvent::ToolResult {
                call_id: "c1".to_owned(),
                ok: true,
                output: "first".to_owned(),
            },
            SessionEvent::ToolResult {
                call_id: "c2".to_owned(),
                ok: true,
                output: "second".to_owned(),
            },
        ]
        .into_iter()
        .enumerate()
        .map(|(index, event)| EventFrame::new(EventSeq(index as u64 + 1), 0, event))
        .collect();
        let history = history_from_events(&frames);
        history.validate().expect("valid tool batch");
        assert_eq!(history.turns().len(), 2);
        assert_eq!(history.turns()[0].parts.len(), 2);
        assert_eq!(history.turns()[1].parts.len(), 2);
    }

    #[test]
    fn history_rebuilt_from_events_pairs_calls_with_results() {
        let frames = vec![
            EventFrame::new(
                EventSeq(1),
                0,
                SessionEvent::UserMessage {
                    text: "run".to_owned(),
                },
            ),
            EventFrame::new(
                EventSeq(2),
                0,
                SessionEvent::ToolCall {
                    call_id: "c1".to_owned(),
                    name: "shell".to_owned(),
                    arguments: "{\"command\":\"ls\"}".to_owned(),
                },
            ),
            EventFrame::new(
                EventSeq(3),
                0,
                SessionEvent::ToolResult {
                    call_id: "c1".to_owned(),
                    ok: true,
                    output: "ok".to_owned(),
                },
            ),
            EventFrame::new(
                EventSeq(4),
                0,
                SessionEvent::AssistantMessage {
                    turn: 1,
                    text: "done".to_owned(),
                },
            ),
        ];
        let history = history_from_events(&frames);
        history.validate().expect("valid");
        assert_eq!(history.turns().len(), 4);
    }

    #[test]
    fn history_rebuild_preserves_explicit_pins_outside_turns() {
        let text = "  Preserve café and 日本語.\nNever commit.  ";
        let frames = vec![
            EventFrame::new(
                EventSeq(1),
                0,
                SessionEvent::ConstraintPinned {
                    text: text.to_owned(),
                },
            ),
            EventFrame::new(
                EventSeq(2),
                0,
                SessionEvent::UserMessage {
                    text: "continue".to_owned(),
                },
            ),
        ];
        let history = history_from_events(&frames);
        assert_eq!(history.pinned_constraints(), [text]);
        assert_eq!(history.len(), 1);
        assert!(history.to_messages()[0].text().contains(text));
        history.validate().expect("valid pinned history");
    }

    #[test]
    fn acp_history_applies_checkpoints() {
        let text = |text: &str| SessionEvent::UserMessage {
            text: text.to_owned(),
        };
        let answer = |text: &str| SessionEvent::AssistantMessage {
            turn: 1,
            text: text.to_owned(),
        };
        let frames: Vec<_> = [
            text("first"),
            SessionEvent::HarnessNote {
                at: 0,
                placement: rune_session::NotePlacement::PromptSuffix,
                text: "NOTE".to_owned(),
            },
            answer("one"),
            text("second"),
            answer("two"),
            SessionEvent::Checkpoint {
                at: 4,
                through: 2,
                message: "<conversation-checkpoint>".to_owned(),
            },
            text("third"),
            answer("three"),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, event)| EventFrame::new(EventSeq(index as u64 + 1), 0, event))
        .collect();
        let history = history_from_events(&frames);
        history.validate().expect("valid");
        let texts: Vec<String> = history
            .turns()
            .iter()
            .map(rune_agent::history::Turn::text)
            .collect();
        assert_eq!(
            texts,
            [
                "<conversation-checkpoint>",
                "second",
                "two",
                "third",
                "three"
            ]
        );

        // Without the checkpoint record the note still applies and every turn stays.
        let old: Vec<_> = frames
            .into_iter()
            .filter(|frame| !matches!(frame.event, SessionEvent::Checkpoint { .. }))
            .collect();
        let history = history_from_events(&old);
        assert_eq!(history.len(), 6);
        assert_eq!(history.turns()[0].text(), "first\n\nNOTE");
    }

    #[test]
    fn an_empty_log_rebuilds_to_an_empty_conversation() {
        assert!(history_from_events(&[]).is_empty());
    }

    #[test]
    fn the_summary_list_is_empty_before_any_session_exists() {
        let root = tempfile::tempdir().expect("tempdir");
        let sessions = sessions(&root);
        assert!(sessions.list().is_empty());
    }

    #[test]
    fn a_created_session_appears_in_the_list() {
        let root = tempfile::tempdir().expect("tempdir");
        let mut sessions = sessions(&root);
        let id = sessions.create(Vec::new()).expect("create");
        let listed = sessions.list();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, id);
        assert_eq!(listed[0].cwd, "/tmp/work");
    }

    #[test]
    fn the_listing_cap_keeps_the_newest_sessions_in_shuffled_directory_order() {
        use rune_session::store::write_log_atomic;

        let root = tempfile::tempdir().expect("tempdir");
        let paths = paths_for(&root);
        let mut limits = BudgetSet::new();
        limits
            .set(
                LimitName::ListEntries,
                rune_core::budget::Budget::Bounded(3),
                ConfigLayer::User,
            )
            .expect("set cap");
        let workspace = utf8_path(&root, "workspace");
        let sessions = Sessions::new(
            paths.clone(),
            workspace.clone(),
            SessionConfig::new("test/model", Effort::Auto, PermissionMode::Auto),
            &limits,
            Vec::new(),
        );
        for _ in 0..6 {
            let id = SessionId::generate();
            drop(SessionStore::create(&paths, &id).expect("fixture session"));
        }
        let dirs: Vec<Utf8PathBuf> = std::fs::read_dir(paths.sessions_dir())
            .expect("session directories")
            .map(|entry| Utf8PathBuf::from_path_buf(entry.expect("entry").path()).expect("UTF-8"))
            .collect();

        // Assign timestamps in the observed directory order so the newest
        // sessions lie beyond the cap regardless of the filesystem's ordering.
        // A second shuffle checks that updating activity changes the selection.
        for (timestamps, newest) in [
            ([3_000, 1_000, 5_000, 2_000, 6_000, 4_000], [4, 2, 5]),
            ([6_000, 2_000, 1_000, 5_000, 3_000, 4_000], [0, 3, 5]),
        ] {
            for (dir, timestamp) in dirs.iter().zip(timestamps) {
                let frames = [
                    EventFrame::new(
                        EventSeq(1),
                        0,
                        SessionEvent::WorkspaceSet {
                            workspace: workspace.to_string(),
                        },
                    ),
                    EventFrame::new(
                        EventSeq(2),
                        timestamp,
                        SessionEvent::TitleSet {
                            title: format!("activity {timestamp}"),
                        },
                    ),
                ];
                write_log_atomic(dir, &frames).expect("fixture timestamps");
            }
            let expected = newest.map(|index| {
                dirs[index]
                    .file_name()
                    .expect("session identifier")
                    .to_owned()
            });
            for _ in 0..3 {
                let listed = sessions.list();
                let ids: Vec<&str> = listed.iter().map(|session| session.id.as_str()).collect();
                assert_eq!(ids, expected);
                assert!(listed.iter().all(|session| session.cwd == workspace));
            }
        }
    }

    #[test]
    fn foreign_sessions_do_not_consume_the_listing_cap() {
        let root = tempfile::tempdir().expect("tempdir");
        let mut limits = BudgetSet::new();
        limits
            .set(
                LimitName::ListEntries,
                rune_core::budget::Budget::Bounded(1),
                ConfigLayer::User,
            )
            .expect("set cap");
        let workspace = utf8_path(&root, "workspace-a");
        let mut sessions = Sessions::new(
            paths_for(&root),
            workspace.clone(),
            SessionConfig::new("test/model", Effort::Auto, PermissionMode::Auto),
            &limits,
            Vec::new(),
        );
        let foreign = sessions
            .create_in(utf8_path(&root, "workspace-b"), Vec::new())
            .expect("foreign session");
        sessions.close(&foreign).expect("close foreign session");
        let id = sessions.create(Vec::new()).expect("matching session");
        sessions.close(&id).expect("close matching session");
        let listed = sessions.list();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, id);
        assert_eq!(listed[0].cwd, workspace);
    }

    #[test]
    fn a_timestamp_renders_as_iso_8601() {
        assert_eq!(format_timestamp(0).as_deref(), Some("1970-01-01T00:00:00Z"));
    }

    #[test]
    fn mode_and_config_option_payloads_name_their_members() {
        let config = SessionConfig::new("m", Effort::Low, PermissionMode::Ask);
        let modes = modes(&config);
        assert_eq!(modes["currentModeId"], "ask");
        let ids: Vec<&str> = modes["availableModes"]
            .as_array()
            .expect("array")
            .iter()
            .filter_map(|mode| mode["id"].as_str())
            .collect();
        assert_eq!(ids, ["ask", "auto", "full_access", "plan"]);
        let options = config_options(&config);
        assert_eq!(options[0]["id"], "model");
        assert_eq!(options[1]["currentValue"], "low");
    }

    #[test]
    fn an_empty_conversation_replays_nothing() {
        assert!(replay_updates("s", &History::new()).is_empty());
    }
}

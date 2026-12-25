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

use std::sync::{Arc, Mutex, OnceLock};

use camino::{Utf8Path, Utf8PathBuf};
use rune_agent::earlier::Earlier;
use rune_agent::history::History;
use rune_agent::steering::SteeringQueue;
use rune_context::mcp::Client;
use rune_core::SortedMap;
use rune_core::budget::{BudgetSet, LimitName};
use rune_core::config::{Effort, MODEL_SEPARATOR, PermissionMode};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::id::SessionId;
use rune_core::paths::Paths;
use rune_net::cost::Tally;
use rune_net::message::{ContentPart, Role};
use rune_policy::decision::Layer;
use rune_policy::rules::{Rule, RuleSet};
use rune_session::conversation::history_from_events;
use rune_session::event::{Choice, SessionEvent, for_each_session};
use rune_session::live::{State, look};
use rune_session::store::{SessionState, SessionStore, load_read_only};
use rune_tools::contract::ExecutionContext;
use serde_json::{Value, json};

use crate::extras::ModelChoice;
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
    /// Whether the mode was chosen for the session, by a flag, a variable or the
    /// client; otherwise it is the one every session starts in.
    pub mode_chosen: bool,
    /// Whether the session is planning: only reads and plan updates run.
    pub planning: bool,
    /// The spending limit that was set in the session at a terminal, in millionths of
    /// a dollar, and zero for none; absent where the settings say it.
    pub spend_limit: Option<u64>,
    /// The provider that serves the model, when the server knows several.
    pub provider: Option<String>,
}

impl SessionConfig {
    /// Builds a configuration.
    #[must_use]
    pub fn new(model: impl Into<String>, effort: Effort, mode: PermissionMode) -> Self {
        Self {
            model: model.into(),
            effort,
            mode,
            mode_chosen: false,
            planning: false,
            spend_limit: None,
            provider: None,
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
        SessionEvent::ModelSet(Choice {
            model: self.model.clone(),
            effort: self.effort,
            provider: self.provider.clone(),
            mode: self.mode_chosen.then(|| self.mode.as_str().to_owned()),
            planning: self.planning,
            spend_limit: self.spend_limit,
        })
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
    /// Rules granted by an approval for this session only, shared with the turn
    /// that runs.
    grants: Arc<Mutex<RuleSet>>,
    /// Additional roots this session's tools may reach.
    additional_roots: Vec<Utf8PathBuf>,
    /// Connections owned by this session, retained by an in-flight turn.
    mcp: Option<Arc<Client>>,
    /// Tools the client runs for this session.
    host_tools: Arc<Vec<HostTool>>,
    /// Images its prompts attached, kept in memory for the session's life.
    images: Arc<SessionImages>,
    /// The number of the latest turn begun, zero before the first.
    turn: u64,
    /// What its requests on this connection cost.
    pub(crate) spent: Arc<Mutex<Tally>>,
    /// Its own name and those of the sessions it was branched from, whose cost counts
    /// against its limit.
    pub(crate) counted: Vec<String>,
    /// Whether it was reopened: its log does not say what came before cost.
    reopened: bool,
    /// Taken from the first request, and kept while the conversation goes on.
    cache_key: Arc<OnceLock<String>>,
    /// The model that held the conversation until another was chosen, until the
    /// next request.
    earlier: Arc<Mutex<Option<Earlier>>>,
    /// What plan mode left when it moved the session to its own model.
    left: Option<LeftToPlan>,
    /// What to tell the user once the session is open.
    notices: Vec<String>,
    /// Why the log takes no more. What came after a failed write would be read as all
    /// that happened, so nothing is written until the session is loaded again.
    refused: Option<RuneError>,
    store: SessionStore,
}

/// A model with the provider that serves it, when the server knows several.
pub(crate) type At = (Option<String>, String);

/// What a session left when it moved to the model of plan mode.
#[derive(Debug)]
pub(crate) struct LeftToPlan {
    /// Where to go back to.
    pub(crate) back: At,
    /// Where it went. A model chosen by hand since is another one, and is kept.
    pub(crate) planned_on: Option<At>,
}

impl Session {
    /// Appends one event, unless one before it could not be written.
    fn write(&mut self, event: SessionEvent) -> Result<rune_session::AppendReport> {
        if let Some(error) = &self.refused {
            return Err(error.clone());
        }
        self.store.append(event).map_err(|error| {
            let error = RuneError::new(
                error.code(),
                format!(
                    "stopped, as this conversation cannot be saved: {} takes no more ({})",
                    self.store.dir(),
                    error.message()
                ),
            )
            .with_hint(
                "make room on that disk, or allow writing there, and open the session again",
            );
            self.refused = Some(error.clone());
            error
        })
    }

    /// The record of `config`. While plan mode has lent the session another model,
    /// the one the user chose is recorded: a reopened session is on that.
    fn model_event(&self, config: &SessionConfig) -> SessionEvent {
        let mut recorded = config.clone();
        if let Some(left) = &self.left
            && let Some((provider, model)) = &left.planned_on
            && (provider, model) == (&config.provider, &config.model)
        {
            (recorded.provider, recorded.model) = left.back.clone();
        }
        recorded.model_event()
    }

    /// Notes that the user chose the model in use, whichever it is: plan mode
    /// neither replaces it nor is left for another one.
    fn chose_model(&mut self) {
        self.left = self.config.planning.then(|| LeftToPlan {
            back: (self.config.provider.clone(), self.config.model.clone()),
            planned_on: None,
        });
    }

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

    /// Returns the tokens the session has used, from its saved record, and what
    /// it cost when that is known.
    #[must_use]
    pub fn usage_report(&self) -> Value {
        match self.store.read() {
            Ok(state) => {
                let mut usage = serde_json::json!({
                    "inputTokens": state.usage.input_tokens,
                    "outputTokens": state.usage.output_tokens,
                });
                if let Some(cost) = self.cost() {
                    usage["costUsd"] = rune_net::models_dev::dollars(cost).into();
                }
                usage
            }
            Err(_) => Value::Null,
        }
    }

    /// Returns what the whole session cost, in millionths of a dollar.
    ///
    /// Absent while any part of it is unknown: a client shows the figure as the
    /// total, with no way to say that something is missing from it.
    #[must_use]
    pub fn cost(&self) -> Option<u64> {
        let cost = self.spent.lock().ok()?.cost();
        cost.whole().filter(|_| !self.reopened)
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
    /// What was approved for the session, shared with it.
    pub rules: Arc<Mutex<RuleSet>>,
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
    /// What the session has cost, shared with the turn.
    pub(crate) spent: Arc<Mutex<Tally>>,
    /// The key that routes the session's requests to the same cache.
    pub(crate) cache_key: Arc<OnceLock<String>>,
    /// The model that held the conversation until another was chosen.
    pub(crate) earlier: Arc<Mutex<Option<Earlier>>>,
}

/// What a session starts from before the client changes anything.
#[derive(Clone, Debug)]
pub(crate) struct Defaults {
    pub(crate) config: SessionConfig,
    /// Directories it may reach whatever the client asks for.
    pub(crate) roots: Vec<Utf8PathBuf>,
    /// The folder the rest was read for, as the client names it.
    pub(crate) workspace: Utf8PathBuf,
}

/// What a saved session is opened with.
#[derive(Debug, Default)]
pub(crate) struct Opening<'a> {
    /// Directories the client named besides the configured ones.
    pub(crate) roots: Vec<Utf8PathBuf>,
    /// Where it works from now on; without one, in the folder it was recorded in.
    pub(crate) folder: Option<&'a Utf8Path>,
    /// Its log, when that was opened already.
    pub(crate) log: Option<(SessionStore, SessionState)>,
}

/// Whether two names are those of one folder.
///
/// A folder has several names: a link to it, a mapped drive, the short form of a
/// long name on Windows.
pub(crate) fn same_folder(one: &Utf8Path, other: &Utf8Path) -> bool {
    let resolve = rune_policy::trust::canonical_workspace;
    resolve(one) == resolve(other)
}

/// The sessions held by one connection.
#[derive(Debug)]
pub struct Sessions {
    entries: SortedMap<String, Session>,
    paths: Paths,
    workspace: Utf8PathBuf,
    defaults: Defaults,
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
            entries: SortedMap::new(),
            paths,
            defaults: Defaults {
                config: defaults,
                roots: default_roots,
                workspace: workspace.clone(),
            },
            workspace,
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
        self.create_from(&self.defaults.clone(), workspace, additional_roots)
    }

    /// Creates a session that starts from `defaults` instead of the
    /// connection's own.
    pub(crate) fn create_from(
        &mut self,
        defaults: &Defaults,
        workspace: Utf8PathBuf,
        additional_roots: Vec<Utf8PathBuf>,
    ) -> Result<String> {
        let additional_roots = effective_roots(defaults, additional_roots);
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
                    // The form every host records, so each lists the others'.
                    store.append(SessionEvent::WorkspaceSet {
                        workspace: rune_policy::trust::canonical_workspace(&workspace).to_string(),
                    })?;
                    store.append(defaults.config.model_event())?;
                    let name = id.to_string();
                    self.entries.insert(
                        name.clone(),
                        Session {
                            id: name.clone(),
                            config: defaults.config.clone(),
                            workspace,
                            history: History::new(),
                            grants: Arc::default(),
                            additional_roots,
                            mcp: None,
                            host_tools: Arc::default(),
                            images: Arc::default(),
                            turn: 0,
                            spent: Arc::default(),
                            counted: vec![id.to_string()],
                            reopened: false,
                            cache_key: Arc::default(),
                            earlier: Arc::default(),
                            left: None,
                            notices: Vec::new(),
                            refused: None,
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
        self.fork_from(&self.defaults.clone(), id)
    }

    /// Forks a session over `defaults`.
    pub(crate) fn fork_from(&mut self, defaults: &Defaults, id: &str) -> Result<String> {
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
        rune_session::fork::fork_at_rest(&self.paths, &source, &destination, last)?;
        let name = destination.to_string();
        let opening = Opening {
            roots,
            folder: Some(&defaults.workspace),
            log: None,
        };
        self.open(defaults, &name, opening)?;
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
        let opening = Opening {
            roots: additional_roots,
            ..Opening::default()
        };
        self.load_from(&self.defaults.clone(), id, opening)
    }

    /// Loads a saved session over `defaults`.
    pub(crate) fn load_from(
        &mut self,
        defaults: &Defaults,
        id: &str,
        opening: Opening<'_>,
    ) -> Result<Vec<Notification>> {
        self.open(defaults, id, opening)?;
        let session = self.get(id)?;
        // As it was seen: what the loop, a hook or a file told the model beside
        // the user's words is not shown as theirs.
        let events = load_read_only(session.store.dir())?.events;
        Ok(replay_updates(
            &session.id,
            &rune_session::conversation::history_as_written(events),
            &session.workspace,
        ))
    }

    /// Returns the workspace a saved session was recorded in, and the provider
    /// it was on last. A session without a log is gone: opened, it would be a new
    /// one under the old identifier.
    pub(crate) fn stored(&self, id: &str) -> Result<(Option<Utf8PathBuf>, Option<String>)> {
        let dir = self.dir_of(id)?;
        // Opening it says what is wrong with a damaged one.
        let Ok(state) = load_read_only(&dir) else {
            return Ok((None, None));
        };
        let provider = last_choice(&state.events).and_then(|choice| choice.provider.clone());
        let workspace = state
            .workspace
            .map(|stored| Utf8PathBuf::from(rune_core::paths::display_path(&stored)));
        Ok((workspace, provider))
    }

    /// Returns what a saved session would start with over `defaults`, without
    /// opening it.
    pub(crate) fn would_start_with(&self, defaults: &Defaults, id: &str) -> Result<SessionConfig> {
        let state = load_read_only(&self.dir_of(id)?)?;
        Ok(goes_on_with(defaults, &state))
    }

    /// The directory of a saved session, when there is one.
    pub(crate) fn dir_of(&self, id: &str) -> Result<Utf8PathBuf> {
        let dir = self.paths.session_dir(&id.parse()?);
        if dir.join(rune_session::store::EVENTS_FILE).exists() {
            Ok(dir)
        } else {
            Err(gone_session(id))
        }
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
        let opening = Opening {
            roots: additional_roots,
            ..Opening::default()
        };
        self.open(&self.defaults.clone(), id, opening)
    }

    /// Opens a stored session, replacing any entry already held for it.
    ///
    /// The previous entry holds the writer lock for the same directory, so it is
    /// dropped before the store is opened again.
    pub(crate) fn open(
        &mut self,
        defaults: &Defaults,
        id: &str,
        opening: Opening<'_>,
    ) -> Result<()> {
        let key: SessionId = id.parse()?;
        let dir = self.dir_of(id)?;
        let Opening { roots, folder, log } = opening;
        let additional_roots = effective_roots(defaults, roots);
        // What it has cost here still counts against the limit.
        let held = self.entries.remove(key.as_str());
        let spent = held.map(|held| held.spent).unwrap_or_default();
        let (store, state) = match log {
            Some(log) => log,
            None => SessionStore::open_and_read(&dir)?,
        };
        let config = goes_on_with(defaults, &state);
        let counted = state.with_origins();
        let mut history = history_from_events(&state.events);
        history.name_answers(&rune_session::origin::of_unnamed(store.dir()));
        history.validate().map_err(|err| {
            RuneError::invariant(
                "session_history",
                format!("session `{key}` does not replay into a valid conversation: {err}"),
            )
            .with_hint("recover the session into a new one")
        })?;
        let recorded = state
            .workspace
            .map(|stored| Utf8PathBuf::from(rune_core::paths::display_path(&stored)));
        let mut notices = Vec::new();
        let workspace = match (folder, recorded) {
            // Under the name the client gave: the conversation opens with it, so
            // another one would change its first bytes, which costs the provider's
            // cache, and might not work for the client's own tools.
            (Some(folder), Some(recorded)) if same_folder(folder, &recorded) => folder.to_owned(),
            (Some(folder), recorded) => {
                store.append(SessionEvent::WorkspaceSet {
                    workspace: rune_policy::trust::canonical_workspace(folder).to_string(),
                })?;
                notices.extend(recorded.map(|recorded| moved_words(&recorded, folder)));
                folder.to_owned()
            }
            (None, Some(recorded)) => recorded,
            (None, None) => self.workspace.clone(),
        };
        let name = key.to_string();
        self.entries.insert(
            name.clone(),
            Session {
                id: name,
                config,
                workspace,
                history,
                grants: Arc::default(),
                additional_roots,
                mcp: None,
                host_tools: Arc::default(),
                images: Arc::default(),
                turn: latest_turn(&state.events),
                spent,
                counted,
                reopened: latest_turn(&state.events) > 0,
                cache_key: Arc::default(),
                earlier: Arc::default(),
                left: None,
                notices,
                refused: None,
                store,
            },
        );
        Ok(())
    }

    /// Takes what to tell the user about a session that was just opened.
    pub(crate) fn take_notices(&mut self, id: &str) -> Vec<String> {
        self.entries
            .get_mut(id)
            .map(|session| std::mem::take(&mut session.notices))
            .unwrap_or_default()
    }

    /// Lists stored sessions for this workspace, most recently active first.
    #[must_use]
    pub fn list(&self) -> Vec<SessionSummary> {
        self.list_in(Some(&self.workspace), 0).0
    }

    /// Lists the sessions stored for `workspace`, or without one those of every
    /// folder, whichever host ran them.
    ///
    /// Sessions without a recorded workspace are omitted because their scope
    /// cannot be determined from storage, and those in which nothing was said,
    /// unless something has them open.
    ///
    /// Looks at all stored sessions to determine recency, then limits the returned
    /// summaries to the configured listing bound. They start after the first `skip`,
    /// and the number to skip for the rest is returned when there is more.
    #[must_use]
    pub fn list_in(
        &self,
        workspace: Option<&Utf8Path>,
        skip: usize,
    ) -> (Vec<SessionSummary>, Option<usize>) {
        let wanted = workspace.map(rune_policy::trust::canonical_workspace);
        let Ok(entries) = std::fs::read_dir(self.paths.sessions_dir()) else {
            return (Vec::new(), None);
        };
        let dirs: Vec<Utf8PathBuf> = entries
            .flatten()
            .filter_map(|entry| Utf8PathBuf::from_path_buf(entry.path()).ok())
            .collect();
        let logs = for_each_session(&dirs, |dir| look(dir).ok());
        let mut out: Vec<SessionSummary> = Vec::new();
        for (log, glance, status) in logs.into_iter().flatten() {
            // Opened and left again without a word, there is nothing to go back to.
            // One that is open may get its first message any moment.
            if log.first_prompt.is_none() && !glance.open && status.state != State::Damaged {
                continue;
            }
            // Older editor sessions hold the folder as the client wrote it. A
            // child belongs to its parent's turn and is no conversation.
            let Some(stored) = log.workspace.filter(|_| log.parent.is_none()) else {
                continue;
            };
            let here = |folder: &Utf8Path| stored == folder.as_str();
            let elsewhere = wanted.as_deref().is_some_and(|wanted| !here(wanted))
                && workspace.is_some_and(|named| !here(named));
            if elsewhere {
                continue;
            }
            let title = if status.state == State::Damaged {
                Some(format!(
                    "{} (damaged)",
                    log.title.as_deref().unwrap_or("Untitled")
                ))
            } else {
                log.title
            };
            out.push(SessionSummary {
                id: log.id.to_string(),
                cwd: workspace.map_or(stored, Utf8Path::to_string),
                title,
                updated_at: (log.events > 0)
                    .then(|| format_timestamp(log.last_ms))
                    .flatten(),
            });
        }
        rune_core::sort::by(&mut out, |left, right| {
            right.updated_at.cmp(&left.updated_at)
        });
        let end = skip.saturating_add(self.cap);
        let more = (out.len() > end).then_some(end);
        out.truncate(end);
        (out.split_off(skip.min(out.len())), more)
    }

    /// Closes a session, releasing its writer lock.
    pub fn close(&mut self, id: &str) -> Result<()> {
        let key = Self::key(id)?;
        if self.entries.remove(&key).is_none() {
            return Err(unknown_session(id));
        }
        Ok(())
    }

    /// Whether an open session has a name.
    pub(crate) fn is_named(&self, id: &str) -> bool {
        self.get(id)
            .is_ok_and(|session| session.store.title().is_some())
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
                .with_hint("this server offers `model`, `effort` and `mode`"));
            }
        }
        if option == "model" {
            session.store.append(config.model_event())?;
            session.config = config;
            session.chose_model();
        } else {
            session.store.append(session.model_event(&config))?;
            session.config = config;
        }
        Ok(())
    }

    /// What plan mode left, for the caller to keep or to go back to.
    pub(crate) fn left_to_plan(&mut self, id: &str) -> Result<&mut Option<LeftToPlan>> {
        self.entries
            .get_mut(id)
            .map(|session| &mut session.left)
            .ok_or_else(|| unknown_session(id))
    }

    /// Puts a session on another model of its provider for the turns to come. The
    /// log keeps the one the user chose, which a reopened session starts on.
    pub(crate) fn lend_model(&mut self, id: &str, model: &str) -> Result<()> {
        let session = self
            .entries
            .get_mut(id)
            .ok_or_else(|| unknown_session(id))?;
        model.clone_into(&mut session.config.model);
        Ok(())
    }

    /// Puts a session on a model of another provider. `chosen` says that the user
    /// chose it, and a reopened session goes on with it.
    pub(crate) fn move_model(
        &mut self,
        id: &str,
        provider: &str,
        model: &str,
        chosen: bool,
    ) -> Result<()> {
        let session = self
            .entries
            .get_mut(id)
            .ok_or_else(|| unknown_session(id))?;
        let mut config = session.config.clone();
        model.clone_into(&mut config.model);
        config.provider = Some(provider.to_owned());
        if chosen {
            session.store.append(config.model_event())?;
        }
        session.config = config;
        if chosen {
            session.chose_model();
        }
        // Nothing the last provider cached can be reached there.
        session.cache_key = Arc::default();
        Ok(())
    }

    /// Remembers the model a session is about to leave. Of several chosen in a
    /// row, the one that held the conversation is kept.
    pub(crate) fn leave_model(
        &self,
        id: &str,
        earlier: impl FnOnce(&SessionConfig, &Arc<SessionImages>) -> Earlier,
    ) {
        if let Ok(session) = self.get(id)
            && !session.history.is_empty()
            && let Ok(mut slot) = session.earlier.lock()
        {
            slot.get_or_insert_with(|| earlier(&session.config, &session.images));
        }
    }

    /// Changes the permission mode, or turns planning on with `plan`. A turn
    /// that runs is held to it from its next call.
    ///
    /// Planning keeps the permission mode, so leaving it for a permission
    /// mode both ends planning and sets that mode. A mode that allows less
    /// forgets what was approved for the session, as in the terminal.
    pub fn set_mode(&mut self, id: &str, mode: &str) -> Result<()> {
        let session = self
            .entries
            .get_mut(id)
            .ok_or_else(|| unknown_session(id))?;
        let mut config = session.config.clone();
        if mode == PLAN_MODE {
            config.planning = true;
            session.store.append(session.model_event(&config))?;
            session.config = config;
            return Ok(());
        }
        let mode = PermissionMode::from_name(mode).ok_or_else(|| {
            RuneError::invalid_field("modeId", format!("`{mode}` is not a permission mode"))
                .with_hint("use ask, auto, full_access, or plan")
        })?;
        if mode < session.config.mode
            && let Ok(mut grants) = session.grants.lock()
        {
            *grants = RuleSet::new();
        }
        config.mode = mode;
        config.mode_chosen = true;
        config.planning = false;
        session.store.append(session.model_event(&config))?;
        session.config = config;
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
            .with_owner(&session.id)
            .with_edit_checks();
        for root in &session.additional_roots {
            context = context.with_root(root.clone());
        }
        Ok(Snapshot {
            history: session.history.clone(),
            config: session.config.clone(),
            rules: Arc::clone(&session.grants),
            context,
            steering: Arc::new(SteeringQueue::from_limits(&self.limits)),
            mcp: session.mcp.clone(),
            host_tools: Arc::clone(&session.host_tools),
            images: Arc::clone(&session.images),
            spent: Arc::clone(&session.spent),
            cache_key: Arc::clone(&session.cache_key),
            earlier: Arc::clone(&session.earlier),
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

    /// Replaces a session's conversation with what a turn produced.
    pub fn absorb(&mut self, id: &str, history: History) -> Result<()> {
        let key = Self::key(id)?;
        let session = self
            .entries
            .get_mut(&key)
            .ok_or_else(|| unknown_session(id))?;
        session.history = history;
        Ok(())
    }

    /// Starts a turn in a session's log and returns its number.
    pub(crate) fn begin_turn(&mut self, id: &str) -> Result<u64> {
        let session = self
            .entries
            .get_mut(id)
            .ok_or_else(|| unknown_session(id))?;
        let turn = session.turn.saturating_add(1);
        session.write(SessionEvent::TurnStarted { turn })?;
        session.turn = turn;
        Ok(turn)
    }

    /// Why the log of a session takes no more, when it does not.
    pub(crate) fn refusal(&self, id: &str) -> Option<RuneError> {
        self.get(id).ok()?.refused.clone()
    }

    /// The handle that says when a session waits for the user.
    pub(crate) fn activity(&self, id: &str) -> Option<rune_session::live::Activity> {
        Some(self.get(id).ok()?.store.activity())
    }

    /// Appends one event to a session's log.
    pub fn record(&mut self, id: &str, event: SessionEvent) -> Result<rune_session::AppendReport> {
        let session = self
            .entries
            .get_mut(id)
            .ok_or_else(|| unknown_session(id))?;
        session.write(event)
    }
}

/// Merges configured and requested roots in the same order for every
/// lifecycle request, retaining shared roots only once.
fn effective_roots(defaults: &Defaults, additional_roots: Vec<Utf8PathBuf>) -> Vec<Utf8PathBuf> {
    let mut roots = defaults.roots.clone();
    for root in additional_roots {
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    roots
}

/// What a saved session goes on with: what it was left on, over `defaults`.
fn goes_on_with(defaults: &Defaults, state: &SessionState) -> SessionConfig {
    let mut config = defaults.config.clone();
    if let Some(choice) = last_choice(&state.events) {
        config.effort = choice.effort;
        // Another provider does not serve it.
        if choice.provider.is_none() || choice.provider == config.provider {
            config.model.clone_from(&choice.model);
        }
        let (mode, _) = config.mode.go_on(choice.mode.as_deref());
        // One given for this run is not loosened by what was saved.
        config.mode = if config.mode_chosen {
            mode.min(config.mode)
        } else {
            mode
        };
        config.mode_chosen |= choice.mode.is_some();
        config.planning = choice.planning;
        config.spend_limit = choice.spend_limit;
    }
    config
}

/// Returns what a log says the session was left on.
fn last_choice(frames: &[rune_session::event::EventFrame]) -> Option<&Choice> {
    frames.iter().rev().find_map(|frame| match &frame.event {
        SessionEvent::ModelSet(choice) => Some(choice),
        _ => None,
    })
}

/// Returns the number of the last turn a log started, zero when it has none.
fn latest_turn(frames: &[rune_session::event::EventFrame]) -> u64 {
    frames
        .iter()
        .filter_map(|frame| match frame.event {
            SessionEvent::TurnStarted { turn } => Some(turn),
            _ => None,
        })
        .max()
        .unwrap_or(0)
}

/// What does not hold when a request names a session that is not there.
pub(crate) const KNOWN_SESSION: &str = "known_session";

/// Builds the error for a session this connection does not hold.
#[must_use]
pub fn unknown_session(id: &str) -> RuneError {
    RuneError::new(ErrorCode::NotFound, format!("no session named `{id}`"))
        .with_hint("create one with session/new, or list the stored ones with session/list")
        .with_observed(id.to_owned())
        .with_invariant(KNOWN_SESSION)
}

/// Builds the error for a session that is not saved here, for a user to read.
fn gone_session(id: &str) -> RuneError {
    RuneError::new(
        ErrorCode::NotFound,
        format!(
            "this conversation is not here any more: session `{id}` was deleted, or is saved on \
             another computer or in another state folder"
        ),
    )
    .with_hint("start a new one, or list the saved ones with session/list")
    .with_observed(id.to_owned())
    .with_invariant(KNOWN_SESSION)
}

/// Says that a session goes on in another folder than before. The client may have
/// named a wrong one, and nothing else would show it.
fn moved_words(before: &Utf8Path, now: &Utf8Path) -> String {
    if before.is_dir() {
        format!(
            "this conversation was in {before} and goes on in {now}, the folder it was opened \
             with; open it with {before} to go on there"
        )
    } else {
        format!(
            "this conversation was in {before}, which is not there any more; it goes on in {now}"
        )
    }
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
        "write_file" | "edit_file" | "apply_patch" | "create_directory" => "edit",
        "rename_file" => "move",
        "shell" => "execute",
        "web_fetch" | "web_fetch_private" | "web_search" => "fetch",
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
        "move" => "Moving",
        "execute" => "Running",
        "fetch" => "Fetching",
        _ => "Running",
    };
    match target {
        // It names one only to ask where the work may go.
        Some(model) if name == "subagent" => format!("Running a subagent on {model}"),
        Some(target) => format!("{verb} {target}"),
        None => format!("{verb} {name}"),
    }
}

/// Builds a notice to the user. Its first line stands alone as the title.
#[must_use]
pub fn notice(session: &str, text: &str) -> Notification {
    let (severity, text) = match text.trim().strip_prefix("warning: ") {
        Some(rest) => ("warning", rest),
        None => ("info", text.trim()),
    };
    let (title, rest) = text.split_once('\n').unwrap_or((text, ""));
    let mut update = json!({
        "sessionUpdate": "notice",
        "severity": severity,
        "title": title.trim_end(),
    });
    if !rest.trim().is_empty() {
        update["description"] = rest.trim().into();
    }
    Notification::new(
        "session/update",
        json!({ "sessionId": session, "update": update }),
    )
}

/// Builds the update that names a session.
#[must_use]
pub fn title_update(session: &str, title: &str) -> Notification {
    Notification::new(
        "session/update",
        json!({
            "sessionId": session,
            "update": { "sessionUpdate": "session_info_update", "title": title },
        }),
    )
}

/// Returns the files a call is about, as the protocol wants them: absolute, so
/// that a client can open them, follow the work, and decide by the folder they are
/// in. A change names every file it touches.
#[must_use]
pub fn locations(name: &str, arguments: &Value, workspace: &Utf8Path) -> Vec<Value> {
    if !matches!(kind_for_name(name), "read" | "search" | "edit" | "move") {
        return Vec::new();
    }
    let line = arguments
        .get("start_line")
        .filter(|line| line.is_u64() && name == "read_file");
    rune_agent::verify::paths_in(name, arguments)
        .into_iter()
        .map(|path| {
            let mut location = json!({ "path": workspace.join(path) });
            if let Some(line) = line {
                location["line"] = line.clone();
            }
            location
        })
        .collect()
}

/// Builds a text content block.
#[must_use]
pub fn text_block(text: &str) -> Value {
    json!({ "type": "text", "text": text })
}

/// Builds a message chunk notification.
#[must_use]
pub fn message_chunk(session: &str, kind: &str, text: &str) -> Notification {
    content_chunk(session, kind, &text_block(text))
}

/// Builds a message chunk notification of any content.
#[must_use]
pub fn content_chunk(session: &str, kind: &str, content: &Value) -> Notification {
    Notification::new(
        "session/update",
        json!({
            "sessionId": session,
            "update": { "sessionUpdate": kind, "content": content },
        }),
    )
}

/// Builds a tool call notification. `content` is what there is to show before it
/// has run, such as the change it makes.
#[must_use]
pub fn tool_call(
    session: &str,
    id: &str,
    name: &str,
    target: Option<&str>,
    raw_input: &Value,
    workspace: &Utf8Path,
    content: &[Value],
) -> Notification {
    let mut update = json!({
        "sessionUpdate": "tool_call",
        "toolCallId": id,
        "title": tool_title(name, target),
        "name": name,
        "kind": kind_for_name(name),
        "status": "in_progress",
        "rawInput": raw_input,
    });
    let locations = locations(name, raw_input, workspace);
    if !locations.is_empty() {
        update["locations"] = locations.into();
    }
    if !content.is_empty() {
        update["content"] = content.into();
    }
    Notification::new(
        "session/update",
        json!({ "sessionId": session, "update": update }),
    )
}

/// Builds the diffs a client shows of a proposed change.
#[must_use]
pub fn diffs(changes: &[rune_tools::preview::ProposedChange], workspace: &Utf8Path) -> Vec<Value> {
    changes
        .iter()
        .map(|change| {
            json!({
                "type": "diff",
                "path": workspace.join(&change.path),
                "oldText": change.old_text,
                "newText": change.new_text,
            })
        })
        .collect()
}

/// Builds the update that ends a tool call with its output, or says how one that
/// runs is getting on. It replaces what the client shows of the call, so
/// `content` is what stays beside the output.
#[must_use]
pub fn tool_call_update(
    session: &str,
    id: &str,
    status: &str,
    mut content: Vec<Value>,
    output: &str,
) -> Notification {
    content.push(json!({ "type": "content", "content": text_block(output) }));
    let update = json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": id,
        "status": status,
        "content": content,
    });
    Notification::new(
        "session/update",
        json!({ "sessionId": session, "update": update }),
    )
}

/// Builds a context usage notification. `cost` is what the session has cost, in
/// millionths of a dollar, left out when it is not known.
#[must_use]
pub fn usage_update(session: &str, used: u64, size: u64, cost: Option<u64>) -> Notification {
    let mut update = json!({ "sessionUpdate": "usage_update", "used": used, "size": size });
    if let Some(cost) = cost {
        update["cost"] = json!({ "amount": cost as f64 / 1e6, "currency": "USD" });
    }
    Notification::new(
        "session/update",
        json!({ "sessionId": session, "update": update }),
    )
}

/// Builds the update that says how a summary of the conversation stands.
#[must_use]
pub fn compaction_update(session: &str, id: &str, status: &str) -> Notification {
    Notification::new(
        "session/update",
        json!({
            "sessionId": session,
            "update": {
                "sessionUpdate": "compaction_update",
                "compactionId": id,
                "status": status,
            },
        }),
    )
}

/// Builds the updates that replay a stored conversation.
///
/// The sequence is the conversation itself: what the user said, what the model
/// thought and answered, and every tool call followed by the result that answered
/// it. An edit shows its change as far as the call holds it, and the plan comes last,
/// as it was left.
#[must_use]
pub fn replay_updates(session: &str, history: &History, workspace: &Utf8Path) -> Vec<Notification> {
    let mut out = Vec::new();
    let mut changes: SortedMap<String, Vec<Value>> = SortedMap::new();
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
                    let change = past_change(name, &raw, workspace);
                    out.push(tool_call(
                        session,
                        id.as_str(),
                        name,
                        rune_agent::turn::infer_target(name, &raw).as_deref(),
                        &raw,
                        workspace,
                        &change,
                    ));
                    changes.insert(id.to_string(), change);
                }
                ContentPart::ToolResult {
                    id,
                    content,
                    is_error,
                    ..
                } => {
                    let change = changes.remove(id.as_str()).unwrap_or_default();
                    // As when it ran: a call that failed changed nothing.
                    let (status, change) = if *is_error {
                        ("failed", Vec::new())
                    } else {
                        ("completed", change)
                    };
                    out.push(tool_call_update(
                        session,
                        id.as_str(),
                        status,
                        change,
                        content,
                    ));
                }
                ContentPart::Reasoning { text } if !text.is_empty() => {
                    out.push(message_chunk(session, "agent_thought_chunk", text));
                }
                ContentPart::Reasoning { .. } | ContentPart::Image { .. } => {}
            }
        }
    }
    let plan = history.plan();
    if !plan.plan.is_empty() {
        out.push(plan_update(session, &plan));
    }
    out
}

/// The change an edit or a write of the past made, by its arguments: the parts it
/// replaced, or the text it wrote. What a written file held before is not kept.
fn past_change(name: &str, arguments: &Value, workspace: &Utf8Path) -> Vec<Value> {
    let Some(path) = arguments.get("path").and_then(Value::as_str) else {
        return Vec::new();
    };
    let change = |old_text, new_text| rune_tools::preview::ProposedChange {
        path: path.to_owned(),
        old_text,
        new_text,
    };
    let changes: Vec<_> = match name {
        "edit_file" => rune_tools::preview::edit_pairs(arguments)
            .into_iter()
            .map(|(old, new)| change(Some(old), new))
            .collect(),
        "write_file" => arguments
            .get("content")
            .and_then(Value::as_str)
            .map(|text| change(None, text.to_owned()))
            .into_iter()
            .collect(),
        _ => Vec::new(),
    };
    diffs(&changes, workspace)
}

/// Formats milliseconds since the epoch as an ISO 8601 timestamp.
#[must_use]
pub fn format_timestamp(millis: u64) -> Option<String> {
    rune_core::time::second(millis)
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

/// The modes a client may choose: identifier, name and what it does.
const MODES: [(&str, &str, &str); 4] = [
    ("ask", "Ask", "Request approval for unresolved tool calls."),
    ("auto", "Auto", "Run what is safe and ask about the rest."),
    (
        "full_access",
        "Full access",
        "Run every tool call without approval.",
    ),
    (
        PLAN_MODE,
        "Plan",
        "Read and plan only; changes and commands are refused.",
    ),
];

/// Renders the session modes a client may choose.
#[must_use]
pub fn modes(config: &SessionConfig) -> Value {
    let modes: Vec<Value> = MODES
        .iter()
        .map(|(id, name, what)| json!({"id": id, "name": name, "description": what}))
        .collect();
    json!({
        "availableModes": modes,
        "currentModeId": config.mode_id(),
    })
}

/// Builds the update carrying every configuration option of the session.
#[must_use]
pub fn config_option_update(session: &str, options: &Value) -> Notification {
    Notification::new(
        "session/update",
        json!({
            "sessionId": session,
            "update": {"sessionUpdate": "config_option_update", "configOptions": options},
        }),
    )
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
    own: &[crate::extras::OwnCommand],
    commands: &[rune_context::commands::Command],
) -> Notification {
    let mut listed: Vec<Value> = own
        .iter()
        .map(|command| {
            let mut entry = json!({"name": command.name, "description": command.description});
            if let Some(hint) = command.hint {
                entry["input"] = json!({"hint": hint});
            }
            entry
        })
        .collect();
    let custom = commands
        .iter()
        .filter(|command| own.iter().all(|own| own.name != command.name));
    listed.extend(custom.map(|command| {
        let mut entry = json!({"name": command.name, "description": command.description});
        if let Some(hint) = &command.argument_hint {
            entry["input"] = json!({"hint": hint});
        }
        entry
    }));
    Notification::new(
        "session/update",
        json!({
            "sessionId": session,
            "update": {"sessionUpdate": "available_commands_update", "availableCommands": listed},
        }),
    )
}

/// Splits a value of the model option into the provider it names, when
/// `choices` has it, and the model.
#[must_use]
pub fn split_model<'a>(value: &'a str, choices: &[ModelChoice]) -> (Option<&'a str>, &'a str) {
    match rune_core::config::split_model(value) {
        (Some(provider), model) if choices.iter().any(|choice| choice.provider == provider) => {
            (Some(provider), model)
        }
        _ => (None, value.trim()),
    }
}

/// Renders the configuration options a client may change. `choices` are the
/// models of every connected provider; with more than one provider a value names
/// its own. The modes are here too: a client that knows options shows these and
/// not the list of modes beside them.
#[must_use]
pub fn config_options(config: &SessionConfig, choices: &[ModelChoice]) -> Value {
    let several = choices
        .iter()
        .any(|choice| Some(&choice.provider) != config.provider.as_ref());
    let value = |provider: Option<&String>, model: &str| match provider {
        Some(provider) if several => format!("{provider}{MODEL_SEPARATOR}{model}"),
        _ => model.to_owned(),
    };
    let current = value(config.provider.as_ref(), &config.model);
    let mut models = vec![json!({"value": current, "name": config.model})];
    for choice in choices {
        let value = value(Some(&choice.provider), &choice.id);
        let what: Vec<&str> = several
            .then_some(choice.provider.as_str())
            .into_iter()
            .chain(choice.description.as_deref())
            .collect();
        let mut entry = json!({"value": value, "name": choice.id});
        if !what.is_empty() {
            entry["description"] = json!(what.join(", "));
        }
        if value == current {
            models[0] = entry;
        } else {
            models.push(entry);
        }
    }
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
    let modes: Vec<Value> = MODES
        .iter()
        .map(|(id, name, what)| json!({"value": id, "name": name, "description": what}))
        .collect();

    json!([
        {
            "id": "model",
            "name": "Model",
            "description": "Model used for the next turn.",
            "category": "model",
            "type": "select",
            "currentValue": current,
            "options": models,
        },
        {
            "id": "effort",
            "name": "Reasoning effort",
            "category": "thought_level",
            "type": "select",
            "currentValue": config.effort.as_str(),
            "options": efforts,
        },
        {
            "id": "mode",
            "name": "Mode",
            "description": "What runs without asking.",
            "category": "mode",
            "type": "select",
            "currentValue": config.mode_id(),
            "options": modes,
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
                .contains("is saved up to event")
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
    fn a_loaded_session_shows_only_the_users_own_words_as_theirs() {
        use rune_session::NotePlacement::{PromptSuffix, UserTurn};
        let root = tempfile::tempdir().expect("tempdir");
        let mut sessions = sessions(&root);
        let id = sessions.create(Vec::new()).expect("create");
        let note = |placement, text: &str, at| SessionEvent::HarnessNote {
            at,
            placement,
            text: text.to_owned(),
        };
        for event in [
            SessionEvent::UserMessage {
                text: "hello".to_owned(),
            },
            note(PromptSuffix, "<context-update>\nnew\n</context-update>", 0),
            SessionEvent::AssistantMessage {
                turn: 1,
                text: "hi".to_owned(),
            },
            note(UserTurn, "<harness_check>Check it.</harness_check>", 2),
        ] {
            sessions.record(&id, event).expect("record");
        }
        sessions.close(&id).expect("close");
        let updates = sessions.load(&id).expect("load");
        let texts: Vec<_> = updates
            .iter()
            .map(|update| update.params["update"]["content"]["text"].clone())
            .collect();
        assert_eq!(texts, ["hello", "hi"]);
        // The model is still told all of it.
        let history = &sessions.get(&id).expect("held").history;
        assert_eq!(history.len(), 3);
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
    fn nothing_is_written_after_a_write_that_failed() {
        let root = tempfile::tempdir().expect("tempdir");
        let mut sessions = sessions(&root);
        let id = sessions.create(Vec::new()).expect("session");
        assert!(sessions.refusal(&id).is_none());
        let why = RuneError::new(ErrorCode::IoFailure, "no space left");
        sessions.entries.get_mut(&id).expect("held").refused = Some(why);
        let text = "lost".to_owned();
        let refused = sessions.record(&id, SessionEvent::UserMessage { text });
        assert_eq!(refused.expect_err("refused").message(), "no space left");
        assert!(sessions.begin_turn(&id).is_err());
        assert!(sessions.refusal(&id).is_some());
        // Opened again it is read from what was written.
        assert!(sessions.load(&id).expect("load").is_empty());
        assert_eq!(sessions.begin_turn(&id).expect("a turn"), 1);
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
        original.set_mode(&effort_only, "auto").expect("mode");
        drop(original);

        let mut reconnected = Sessions::new(
            paths_for(&root),
            Utf8PathBuf::from("/tmp/work"),
            SessionConfig::new("new/default", Effort::Low, PermissionMode::Ask),
            &BudgetSet::new(),
            Vec::new(),
        );
        // The mode is the session's only where it was chosen for it.
        for (id, model, effort, mode) in [
            (untouched, "test/model", Effort::Auto, PermissionMode::Ask),
            (
                model_only,
                "chosen/model",
                Effort::Auto,
                PermissionMode::Ask,
            ),
            (effort_only, "test/model", Effort::Max, PermissionMode::Auto),
        ] {
            assert!(reconnected.load(&id).expect("load").is_empty());
            let snapshot = reconnected.snapshot(&id).expect("snapshot");
            assert_eq!(snapshot.config.model, model);
            assert_eq!(snapshot.config.effort, effort);
            assert_eq!(snapshot.config.mode, mode);
        }
        // A stricter one holds against a looser default, and full access is not
        // taken over.
        for (mode, default, expected) in [
            ("ask", PermissionMode::FullAccess, PermissionMode::Ask),
            ("full-access", PermissionMode::Auto, PermissionMode::Auto),
            ("plan", PermissionMode::Auto, PermissionMode::Auto),
        ] {
            let id = reconnected.create(Vec::new()).expect("create");
            reconnected.set_mode(&id, mode).expect("mode");
            reconnected.close(&id).expect("close");
            reconnected.defaults.config.mode = default;
            reconnected.load(&id).expect("load");
            let config = reconnected.snapshot(&id).expect("snapshot").config;
            assert_eq!((config.mode, config.planning), (expected, mode == "plan"));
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
            sessions.defaults.config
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
            SessionEvent::ModelSet(Choice {
                model: "other/model".to_owned(),
                effort: Effort::High,
                provider: None,
                mode: None,
                planning: false,
                spend_limit: None,
            }),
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
                        SessionEvent::UserMessage {
                            text: format!("activity {timestamp}"),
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
        let say_and_close = |sessions: &mut Sessions, id: &str| {
            let text = "work".to_owned();
            let said = SessionEvent::UserMessage { text };
            sessions.record(id, said).expect("a message");
            sessions.close(id).expect("close session");
        };
        let foreign = sessions
            .create_in(utf8_path(&root, "workspace-b"), Vec::new())
            .expect("foreign session");
        say_and_close(&mut sessions, &foreign);
        let id = sessions.create(Vec::new()).expect("matching session");
        say_and_close(&mut sessions, &id);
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
        let options = config_options(&config, &[]);
        assert_eq!(options[0]["id"], "model");
        assert_eq!(options[1]["currentValue"], "low");
    }

    #[test]
    fn an_empty_conversation_replays_nothing() {
        assert!(replay_updates("s", &History::new(), Utf8Path::new("/w")).is_empty());
    }
}

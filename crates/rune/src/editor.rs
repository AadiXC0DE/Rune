//! What an editor session runs with: the settings, tools and rules the terminal
//! would have in the same folder, and the parts of a session the protocol
//! server knows nothing about.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use camino::{Utf8Path, Utf8PathBuf};
use rune_acp::ServerConfig;
use rune_acp::extras::{
    Abilities, AskedCall, Extras, ModelChoice, OwnCommand, PlanModel, Proof, Record, Settled,
    Submitted, TurnScope,
};
use rune_agent::History;
use rune_agent::turn::{
    Appendix, Arrival, CallResult, Event, Host, PostToolEffect, PreToolOutcome, PreparedCall,
    TurnOutcome,
};
use rune_context::mcp::Client;
use rune_core::budget::LimitName;
use rune_core::config::{HookEvent, PermissionMode, Settings, provider_key};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::paths::Paths;
use rune_net::message::ToolSpec;
use rune_policy::decision::Outcome;
use rune_tools::ask_user::{Answer, Answerer, Question, Unavailable};
use rune_tools::contract::{ExecutionContext, ToolOutput};
use serde_json::Value;

use crate::auto_review::{AutoReview, Keeper, Left, OpenCall};
use crate::checkpoint::{Change, Checkpoints, RestoreAsk};
use crate::connect_flow::selection;
use crate::connections::Connections;
use crate::hooks::{self, Detached, Envelope, EventHooks, PromptOutcome, ToolHooks};
use crate::live_prompt::LivePrompt;
use crate::parts::{self, Parts, Place};
use crate::provider_setup::{CompatSource, Selection};

/// Loads the settings of a folder: as they are written, or on the connection
/// that was chosen.
pub type Load = Arc<dyn Fn(&Utf8Path, Option<&Selection>) -> Result<Settings> + Send + Sync>;

/// What a configuration is for.
pub enum Start<'a> {
    /// The connection itself, which calls nothing and so starts no server.
    Connection,
    /// A session, with what loads the settings of another connection and what the
    /// client can show.
    Session(&'a Load, Abilities),
    /// The same session on another connection, with what it has now.
    Moved(&'a EditorSession),
}

/// Builds what a session in `workspace` runs with, on `provider` when the session
/// was there before and it is still connected.
pub fn open(
    load: &Load,
    paths: &Paths,
    workspace: &Utf8Path,
    provider: Option<&str>,
    client: Abilities,
) -> Result<ServerConfig> {
    let start = Start::Session(load, client);
    begin(load, paths, workspace, provider, &start)
}

/// Builds the same for a look at its models and modes. It starts no server.
pub fn preview(
    load: &Load,
    paths: &Paths,
    workspace: &Utf8Path,
    provider: Option<&str>,
) -> Result<ServerConfig> {
    begin(load, paths, workspace, provider, &Start::Connection)
}

fn begin(
    load: &Load,
    paths: &Paths,
    workspace: &Utf8Path,
    provider: Option<&str>,
    start: &Start<'_>,
) -> Result<ServerConfig> {
    let mut settings = load(workspace, None)?;
    let mut missing = None;
    if let Some(provider) = provider.filter(|name| *name != provider_key(&settings.provider)) {
        match connected(&settings, paths, provider) {
            Some(target) => {
                let model = Some(target.model.clone()).filter(|model| !model.is_empty());
                settings = load(workspace, Some(&selection(&target, model)))?;
            }
            None => missing = Some(provider),
        }
    }
    let config = configure(&settings, paths, workspace, start)?;
    if let (Some(provider), Some(extras)) = (missing, &config.extras) {
        extras.add_notice(format!(
            "this session was on {provider}, which is not connected now; it goes on with {} on {}",
            settings.model,
            provider_key(&settings.provider)
        ));
    }
    Ok(config)
}

/// The settings of another provider that can be used now.
fn connected(settings: &Settings, paths: &Paths, name: &str) -> Option<Settings> {
    Connections::load(paths)
        .others(settings, paths)
        .into_iter()
        .find(|target| provider_key(&target.provider) == name)
}

/// Builds a configuration from settings loaded for `workspace`.
pub fn configure(
    settings: &Settings,
    paths: &Paths,
    workspace: &Utf8Path,
    start: &Start<'_>,
) -> Result<ServerConfig> {
    // Those of a session's own folder, which the start of the server did not see.
    crate::provider_setup::validate_controls(settings)?;
    let endpoint = crate::provider_setup::configured_endpoint(settings, paths)?;
    let dialect = match settings.provider.dialect() {
        "anthropic" => rune_acp::Dialect::Anthropic,
        "responses" if rune_net::chatgpt::is_plan(settings.provider.as_str()) => {
            rune_acp::Dialect::ChatGpt
        }
        "responses" => rune_acp::Dialect::Responses,
        "gemini" => rune_acp::Dialect::Gemini,
        _ => rune_acp::Dialect::ChatCompletions,
    };
    // A server that fails once the session runs is told of at the next turn.
    let late: Arc<Mutex<Vec<String>>> = match start {
        Start::Moved(from) => Arc::clone(&from.late),
        _ => Arc::default(),
    };
    let (load, begins) = match start {
        Start::Connection => (None, parts::Start::Idle),
        Start::Session(load, _) => {
            let late = Arc::clone(&late);
            let tell = Box::new(move |warning| lock(&late).push(warning));
            (Some(Arc::clone(load)), parts::Start::Fresh(tell))
        }
        Start::Moved(from) => (
            from.load.clone(),
            parts::Start::Moved {
                hooks: from.settings.hooks.clone(),
                client: from.servers.clone(),
            },
        ),
    };
    let questions = match start {
        Start::Connection => false,
        Start::Session(_, client) => client.questions,
        Start::Moved(from) => from.questions,
    };
    let answerer = questions.then(|| -> Arc<dyn Answerer> { Arc::new(ByTheServer) });
    let place = Place {
        host: &crate::hosts::EDITOR,
        paths,
        workspace,
        questions: answerer,
        cancellation: rune_agent::Cancellation::new(),
    };
    let Parts {
        settings,
        endpoint,
        compat,
        prices,
        helper_usage,
        // Read again for each mode, which the client can change.
        rules: _,
        registry,
        mut tools,
        subagent,
        servers,
        direct,
        review,
        context,
        notices,
    } = parts::ready(&place, settings, endpoint, begins)?;
    let subagent = subagent.ok_or_else(|| {
        RuneError::new(
            ErrorCode::Internal,
            "an editor session came without subagents",
        )
    })?;
    let mode_settings = settings.clone();
    let prompt = LivePrompt::new(
        &settings,
        paths,
        workspace,
        tools.iter().map(|tool| tool.name.clone()).collect(),
        compat.resolve(&settings.model).1.prompt_overlay,
    );
    let profile = settings.agent.as_ref();
    crate::agent_profiles::filter_tools(
        &mut tools,
        profile.and_then(|profile| profile.tools.as_deref()),
    );
    let (checkpoints, news) = match start {
        Start::Moved(from) => (from.checkpoints(), std::mem::take(&mut *lock(&from.news))),
        _ => (None, Vec::new()),
    };
    // Last, since nothing below fails and leaves the session where it was.
    if let Start::Moved(from) = start {
        subagent.go_on_from(&from.subagent);
    }
    let session = EditorSession {
        load,
        questions,
        prompt,
        tools,
        compat: compat.clone(),
        review,
        checkpoints: Mutex::new(checkpoints),
        waited: AtomicU64::default(),
        own: Mutex::default(),
        news: Mutex::new(news),
        paths: paths.clone(),
        settings: settings.clone(),
        credential: endpoint.credential.clone(),
        workspace: workspace.to_owned(),
        max_result_bytes: settings.limits.get_usize(LimitName::MaxToolResultBytes),
        subagent,
        servers: servers.client(),
        direct,
        late,
        notices: Mutex::new(notices),
        profile: profile.and_then(crate::agent_profiles::instructions_block),
    };

    Ok(ServerConfig {
        paths: paths.clone(),
        workspace: workspace.to_owned(),
        endpoint,
        dialect,
        model: settings.model.clone(),
        provider: Some(provider_key(&settings.provider)),
        instructions: String::new(),
        instruction_loader: None,
        registry,
        rules: Arc::new(move |mode| {
            let mut settings = mode_settings.clone();
            settings.permission_mode = mode;
            crate::permissions::rules_for(&settings, &rune_policy::rules::RuleSet::new())
        }),
        mode: settings.permission_mode,
        mode_chosen: crate::goes_on::is_chosen(&settings),
        effort: settings.effort,
        limits: settings.limits.clone(),
        log_file: None,
        context_window: rune_net::catalog::DEFAULT_CONTEXT_WINDOW,
        models: Some(Arc::new(crate::acp_models::ConfiguredModels::new(
            &settings,
            paths,
            compat.clone(),
            prices,
            helper_usage,
        ))),
        requests: rune_acp::models::RequestSettings {
            provider_order: settings.provider_order.clone(),
            provider_strict: settings.provider_strict,
            fast_mode: settings.fast_mode,
            temperature: settings.temperature,
            head_timeout_ms: crate::provider_setup::provider_head_timeout_ms(&settings),
            compaction_model: settings.compaction_model.clone(),
        },
        additional_roots: context.additional_roots,
        environment: context.environment,
        network: context.network,
        hosts: context.hosts.map(|hosts| hosts.of_the_session()),
        allow_unsandboxed: context.allow_unsandboxed,
        cache_roots: context.cache_roots,
        session_setup: None,
        session_preview: None,
        extras: Some(Arc::new(session)),
        login: true,
    })
}

/// Says that a question can be asked. The server, which has the connection to the
/// client, asks it before a call gets here.
struct ByTheServer;

impl Answerer for ByTheServer {
    fn ask(&self, questions: &[Question], context: &ExecutionContext) -> Result<Answer> {
        Unavailable.ask(questions, context)
    }
}

/// The parts of one editor session that come from the terminal's own code.
pub struct EditorSession {
    /// Whether the client can show a question of the model.
    questions: bool,
    /// Loads the settings of another connection; the connection's own
    /// configuration has none.
    load: Option<Load>,
    /// Runs `subagent` calls.
    subagent: Arc<crate::subagent::Bridge>,
    /// The configured MCP servers of the session.
    servers: Option<Arc<Client>>,
    /// The same, when their tools are offered one by one.
    direct: Option<Arc<Client>>,
    /// What went wrong meanwhile and was not said yet.
    late: Arc<Mutex<Vec<String>>>,
    /// What is said when the session opens or moves.
    notices: Mutex<Vec<String>>,
    /// What every request opens with.
    prompt: LivePrompt,
    tools: Vec<ToolSpec>,
    compat: CompatSource,
    /// The text of the agent profile the server was started with.
    profile: Option<String>,
    /// Settles calls no rule decides, in `auto` mode.
    review: AutoReview,
    /// The snapshots `/undo` goes back to, once the session is open, in a
    /// folder that has a repository.
    checkpoints: Mutex<Option<Arc<Checkpoints>>>,
    /// Who changed files during the turn that ran last.
    own: Mutex<Option<crate::checkpoint::Own>>,
    /// The turn whose first snapshot a changing call has waited for.
    waited: AtomicU64,
    /// What the model should hear of with the next prompt.
    news: Mutex<Vec<String>>,
    paths: Paths,
    settings: Settings,
    /// The provider's key, which no hook is shown.
    credential: String,
    workspace: Utf8PathBuf,
    /// Longest text a hook may put in place of a result.
    max_result_bytes: usize,
}

/// Models of one provider offered in an editor's list. A gateway has several
/// hundred; the ones used last come first whatever their place in the list.
const OFFERED_MODELS: usize = 200;

/// Longest a command that destroys files waits for the snapshot that keeps them.
const HOLD_WAIT: Duration = Duration::from_secs(10);

/// How a user who is asked too often about reviewed actions decides them all.
const ASK_MODE_HINT: &str = "the mode `ask` asks you about each one instead";

/// Keeps files for `/undo` before a command of this turn destroys them.
struct Kept<'a> {
    checkpoints: Option<Arc<Checkpoints>>,
    turn: &'a TurnScope<'a>,
}

impl Keeper for Kept<'_> {
    fn keep(&self, files: &[String], command: &str) -> std::result::Result<(), String> {
        let checkpoints = self
            .checkpoints
            .as_ref()
            .ok_or("this session has no checkpoints")?;
        let held = checkpoints.hold(checkpoints.turn(), files, command, false, None, HOLD_WAIT)?;
        if let crate::checkpoint::Held::Now(commit) = held {
            self.turn.host.emit(Event::Notice {
                text: crate::checkpoint::taken_notice(&commit, command, self.turn.session),
            });
        }
        Ok(())
    }
}

/// What a turn of an editor session gives a child that changes files.
struct ChildHome<'a> {
    session: &'a EditorSession,
    turn: &'a TurnScope<'a>,
}

impl crate::subagent::Home for ChildHome<'_> {
    fn run_in_copy(
        &self,
        tools: &rune_tools::Registry,
        name: &str,
        arguments: &Value,
        context: &ExecutionContext,
    ) -> Result<ToolOutput> {
        if name == "shell" {
            self.session.note_unsandboxed(self.turn.host);
        }
        let confined = self.session.review.confine(name, arguments, context);
        tools.call(name, arguments, confined.as_ref().unwrap_or(context))
    }

    fn before_changes(&self, by: &str, existing: &[String], files: &[String]) {
        let Some(checkpoints) = self.session.checkpoints() else {
            return;
        };
        self.session
            .wait_for_checkpoint(&checkpoints, self.turn.host, Change::of(files.to_vec()));
        let kept = Kept {
            checkpoints: Some(checkpoints),
            turn: self.turn,
        };
        if !existing.is_empty()
            && let Err(why) = kept.keep(existing, &format!("the changes of {by}"))
        {
            self.turn.host.emit(Event::Notice {
                text: format!("undo may not take back all {by} changed: {why}"),
            });
        }
    }
}

impl EditorSession {
    /// Waits once in a turn for the snapshot it started with, before a change.
    fn wait_for_checkpoint(&self, checkpoints: &Checkpoints, host: &dyn Host, change: Change) {
        let first = self.waited.swap(checkpoints.turn(), Ordering::SeqCst) != checkpoints.turn();
        checkpoints.before_change(first, &self.workspace, change, &|text| {
            host.emit(Event::Notice { text });
        });
    }

    /// Says once that commands run without a sandbox on Windows.
    fn note_unsandboxed(&self, host: &dyn Host) {
        if let Some(notice) = crate::sandbox::windows_notice(&self.settings, &self.paths.state_root)
        {
            host.emit(Event::Notice {
                text: notice.to_owned(),
            });
        }
    }

    fn checkpoints(&self) -> Option<Arc<Checkpoints>> {
        lock(&self.checkpoints).clone()
    }

    /// Tells the user what went wrong beside the turn.
    fn tell_late(&self, host: &dyn Host) {
        for text in std::mem::take(&mut *lock(&self.late)) {
            host.emit(Event::Notice { text });
        }
    }

    /// Runs `body` with what the hooks of a session event need.
    fn with_event_hooks<T>(
        &self,
        turn: &TurnScope<'_>,
        body: impl FnOnce(&EventHooks<'_>) -> T,
    ) -> T {
        body(&EventHooks {
            hooks: &self.settings.hooks,
            envelope: self.envelope(turn),
            cancellation: &turn.host.cancellation(),
            warn: &|message| warn(turn, message),
            credential: &self.credential,
        })
    }

    /// Runs `body` with what the hooks of a tool call need.
    fn with_tool_hooks<T>(
        &self,
        turn: &TurnScope<'_>,
        body: impl FnOnce(&ToolHooks<'_>) -> T,
    ) -> T {
        let context = turn.host.context();
        let workspace = rune_agent::acting::workspace(&self.workspace);
        body(&ToolHooks {
            hooks: &self.settings.hooks,
            envelope: Envelope {
                cwd: &workspace,
                ..self.envelope(turn)
            },
            cancellation: &turn.host.cancellation(),
            check: &|| context.check_cancelled(),
            warn: &|message| warn(turn, message),
            credential: &self.credential,
            max_result_bytes: self.max_result_bytes,
        })
    }

    fn envelope<'a>(&'a self, turn: &TurnScope<'a>) -> Envelope<'a> {
        Envelope {
            session_id: turn.session,
            cwd: &self.workspace,
            turn: turn.number,
        }
    }

    /// The hooks, for an event outside a turn or one nobody waits for.
    fn detached(&self, session: &str, turn: u64) -> Detached {
        Detached {
            hooks: self.settings.hooks.clone(),
            session_id: session.to_owned(),
            cwd: self.workspace.clone(),
            turn,
            credential: self.credential.clone(),
        }
    }
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

fn warn(turn: &TurnScope<'_>, message: &str) {
    turn.host.emit(Event::Notice {
        text: format!("warning: {message}"),
    });
}

/// Standard output carries the protocol.
fn warn_on_stderr(message: &str) {
    eprintln!("rune: warning: {message}");
}

impl Extras for EditorSession {
    fn notices(&self) -> Vec<String> {
        std::mem::take(&mut *lock(&self.notices))
    }

    fn add_notice(&self, notice: String) {
        lock(&self.notices).push(notice);
    }

    fn models(&self) -> Vec<ModelChoice> {
        let connections = Connections::load(&self.paths);
        let connected: Vec<String> = std::iter::once(&self.settings)
            .chain(&connections.others(&self.settings, &self.paths))
            .map(|settings| provider_key(&settings.provider))
            .collect();
        let used = connections
            .used()
            .iter()
            .filter(|used| connected.contains(&used.provider))
            .map(|used| (used.provider.clone(), used.model.clone()));
        let listed = connected.iter().flat_map(|provider| {
            let models = connections.models(provider).iter().take(OFFERED_MODELS);
            models.map(move |model| (provider.clone(), model.id.clone()))
        });
        let mut choices: Vec<ModelChoice> = Vec::new();
        for (provider, id) in used.chain(listed) {
            if choices
                .iter()
                .any(|known| known.provider == provider && known.id == id)
            {
                continue;
            }
            let description = connections
                .models(&provider)
                .iter()
                .find(|model| model.id == id)
                .and_then(|model| model.context_window)
                .map(|window| format!("{} context", rune_term::footer::format_tokens(window)));
            choices.push(ModelChoice {
                provider,
                id,
                description,
            });
        }
        choices
    }

    fn plan_model(&self, in_use: &str) -> Option<std::result::Result<PlanModel, String>> {
        let there = crate::other_provider::to_plan(&self.settings, &self.paths, in_use)?;
        Some(
            there.map(|(target, model)| {
                (target.map(|target| provider_key(&target.provider)), model)
            }),
        )
    }

    fn move_to(
        &self,
        provider: &str,
        model: &str,
        from: &mut ServerConfig,
    ) -> Result<ServerConfig> {
        let (Some(load), Some(target)) =
            (&self.load, connected(&self.settings, &self.paths, provider))
        else {
            return Err(RuneError::new(
                ErrorCode::NotFound,
                format!("{provider} is not connected"),
            )
            .with_hint(format!("run rune connect {provider}")));
        };
        let settings = load(
            &self.workspace,
            Some(&selection(&target, Some(model.to_owned()))),
        )?;
        let mut next = configure(&settings, &self.paths, &self.workspace, &Start::Moved(self))?;
        // The shell holds the commands still running.
        if let Some(shell) = from.registry.take("shell") {
            next.registry.replace(shell);
        }
        // The key left behind is as secret as before, and commands may still
        // print it.
        rune_net::redact::remember_secret(&from.endpoint.credential);
        Ok(next)
    }

    fn tools(&self) -> Vec<ToolSpec> {
        self.tools.clone()
    }

    fn opened(&self, session: &str, resumed: bool, record: Record) {
        if self.settings.checkpoints {
            let late = Arc::clone(&self.late);
            let (checkpoints, _) = crate::checkpoint::open(
                &self.paths,
                &self.workspace,
                session,
                record,
                Arc::new(move |line| lock(&late).push(line)),
            );
            if let Some(checkpoints) = &checkpoints
                && resumed
                && let Ok(id) = session.parse()
            {
                let said = checkpoints.follow_log(&self.paths, &id, false);
                lock(&self.late).extend(said.map(str::to_owned));
            }
            // Stored while the user reads and types, as a session does.
            if let Some(checkpoints) = &checkpoints {
                checkpoints.prepare();
            }
            *lock(&self.checkpoints) = checkpoints.map(Arc::new);
        }
        if resumed && let Ok(id) = session.parse() {
            let mut settings = self.settings.clone();
            let line = crate::goes_on::settle(&mut settings, &self.paths, &id).line;
            let unlisted = crate::goes_on::unlisted(&settings, &self.paths, &settings.model);
            lock(&self.notices).extend(line.into_iter().chain(unlisted));
        }
        self.detached(session, 0).observe(
            HookEvent::SessionStart,
            &hooks::payload("resumed", resumed),
            &warn_on_stderr,
        );
    }

    fn closed(&self, session: &str) {
        self.detached(session, 0).observe(
            HookEvent::SessionEnd,
            &hooks::payload("reason", "exit"),
            &warn_on_stderr,
        );
        if let Some(client) = &self.servers {
            client.shutdown();
        }
        // Waits for the snapshot of the last turn's end.
        drop(lock(&self.checkpoints).take());
    }

    fn user_prompt(&self, turn: &TurnScope<'_>, prompt: &str) -> Submitted {
        match self.with_event_hooks(turn, |hooks| hooks.user_prompt(prompt)) {
            PromptOutcome::Send(context) => Submitted::Send {
                prompt: None,
                context,
            },
            PromptOutcome::Rewritten {
                prompt,
                by,
                context,
            } => {
                turn.host.emit(Event::Notice {
                    text: format!("hook {by} rewrote the prompt"),
                });
                Submitted::Send {
                    prompt: Some(prompt),
                    context,
                }
            }
            PromptOutcome::Blocked { hook, reason } => {
                Submitted::Blocked(format!("prompt blocked by hook {hook}: {reason}"))
            }
        }
    }

    fn title(&self, prompt: &str) -> Option<String> {
        self.settings
            .session_titles
            .then(|| crate::session_log::derive_title(prompt))
    }

    fn commands(&self) -> Vec<OwnCommand> {
        if self.checkpoints().is_none() {
            return Vec::new();
        }
        vec![
            OwnCommand {
                name: "undo",
                description: "Put the project's files back to before the last turn",
                hint: Some("preview, or confirm to go over changes made outside"),
            },
            OwnCommand {
                name: "redo",
                description: "Bring back what the last undo took away",
                hint: Some("confirm to go over changes made outside"),
            },
        ]
    }

    fn command(&self, text: &str) -> Option<String> {
        let checkpoints = self.checkpoints()?;
        let (ask, preview) = match text.split_whitespace().collect::<Vec<_>>().as_slice() {
            ["undo"] => (RestoreAsk::Undo, false),
            ["undo", "preview"] => (RestoreAsk::Undo, true),
            ["undo", "confirm"] => (RestoreAsk::UndoConfirm, false),
            ["redo"] => (RestoreAsk::Redo, false),
            ["redo", "confirm"] => (RestoreAsk::RedoConfirm, false),
            [name @ ("undo" | "redo"), ..] => {
                return Some(crate::checkpoint::usage(*name == "redo").to_owned());
            }
            _ => return None,
        };
        let (lines, update) = crate::checkpoint::undo_or_redo(&checkpoints, ask, preview);
        lock(&self.news).extend(update);
        Some(lines.join("\n"))
    }

    fn turn_begins(&self, turn: &TurnScope<'_>, typed: &str) {
        self.review.begin_turn(typed);
        if let Some(checkpoints) = self.checkpoints() {
            checkpoints.turn_started(turn.number);
        }
        self.tell_late(turn.host);
        let model = turn.host.model();
        self.prompt
            .write_for(self.compat.resolve(&model).1.prompt_overlay);
    }

    fn steered(&self, text: &str) {
        self.review.add_message(text);
    }

    fn proof(&self, outcome: &TurnOutcome) -> Option<Proof> {
        let facts = crate::proof::VerificationFacts::of(&outcome.checks, &self.workspace);
        Some(Proof {
            line: crate::proof::line(outcome.verification, &facts)?,
            facts: serde_json::json!({
                "verification": outcome.verification.as_str(),
                "verification_facts": facts,
            }),
        })
    }

    fn around_turn(&self, turn: &TurnScope<'_>, setup: &ServerConfig, run: &mut dyn FnMut()) {
        let home = ChildHome {
            session: self,
            turn,
        };
        self.subagent
            .with_background(turn.host, &home, &setup.registry, run);
    }

    fn late_ready(&self) -> bool {
        self.subagent.has_arrivals()
    }

    fn late_take(&self, turn: &TurnScope<'_>, setup: &ServerConfig) -> Vec<Arrival> {
        let home = ChildHome {
            session: self,
            turn,
        };
        self.subagent.arrivals(turn.host, &home, &setup.registry)
    }

    fn late_wait(&self, turn: &TurnScope<'_>) -> bool {
        self.subagent.wait_for_arrival(turn.host)
    }

    fn turn_ran(&self, turn: &TurnScope<'_>, outcome: &TurnOutcome) {
        let (hooks, context) = (&self.settings.hooks, turn.host.context());
        let checkpoints = self.checkpoints();
        let own = checkpoints.as_deref();
        let own = crate::checkpoint::own_changes(own, &context, hooks, outcome);
        *lock(&self.own) = Some(own);
    }

    fn turn_ended(&self, turn: &TurnScope<'_>, outcome: Result<&TurnOutcome, &RuneError>) {
        if let Some(checkpoints) = self.checkpoints() {
            let missed = checkpoints.turn_finished(turn.number, lock(&self.own).take());
            if let Some(text) = crate::checkpoint::not_covered(&missed) {
                turn.host.emit(Event::Notice { text });
            }
        }
        self.tell_late(turn.host);
        match outcome.err().map(RuneError::message) {
            None => self.notify(turn, "turn_finished", "turn finished"),
            Some(failure) => self.notify(turn, "turn_failed", &format!("turn failed: {failure}")),
        }
    }

    fn settle(&self, turn: &TurnScope<'_>, setup: &ServerConfig, call: &AskedCall<'_>) -> Settled {
        let (outcome, reason) = crate::mcp::decide_call(
            call.rules,
            call.mode,
            call.name,
            call.target,
            &self.workspace,
        );
        match outcome {
            Outcome::Allow => return Settled::Allow(reason),
            Outcome::Deny => return Settled::Deny(reason),
            Outcome::Ask if call.mode != PermissionMode::Auto => return Settled::Ask(None),
            Outcome::Ask => {}
        }
        let keeper = Kept {
            checkpoints: self.checkpoints(),
            turn,
        };
        let copy = rune_agent::acting::context();
        let keeper: std::result::Result<&dyn Keeper, &str> =
            if copy.is_some() && keeper.checkpoints.is_some() {
                Ok(&crate::subagent::InCopy)
            } else {
                Ok(&keeper)
            };
        let context = copy.unwrap_or_else(|| turn.host.context());
        let open = OpenCall {
            tool: call.name,
            target: call.target,
            arguments: call.arguments,
            rules: call.rules,
            registry: &setup.registry,
            context: &context,
            paths: Some(&self.paths),
            keeper,
        };
        let tell = |text: &str| {
            turn.host.emit(Event::Notice {
                text: text.to_owned(),
            });
        };
        match self
            .review
            .settle_with_user(&open, reason, ASK_MODE_HINT, &tell)
        {
            Left::Run(why) => Settled::Allow(why),
            Left::Ask { why, .. } => Settled::Ask(Some(why)),
        }
    }

    fn pre_tool(&self, turn: &TurnScope<'_>, call: &PreparedCall) -> Result<PreToolOutcome> {
        self.with_tool_hooks(turn, |hooks| hooks.pre_tool(call))
    }

    fn before_replacing(&self, turn: &TurnScope<'_>, raw: &str, path: &Utf8Path, mixed: bool) {
        let told = crate::checkpoint::keep_replaced(
            self.checkpoints().as_deref(),
            &self.paths.sessions_dir(),
            turn.session,
            &self.workspace,
            &crate::checkpoint::Replaced { raw, path, mixed },
        );
        if let Some(text) = told {
            turn.host.emit(Event::Notice { text });
        }
    }

    fn post_tool(&self, turn: &TurnScope<'_>, result: &CallResult) -> Option<PostToolEffect> {
        self.with_tool_hooks(turn, |hooks| hooks.post_tool(result))
    }

    fn turn_end(
        &self,
        turn: &TurnScope<'_>,
        text: &str,
        continues: u32,
    ) -> Option<(String, String)> {
        self.with_event_hooks(turn, |hooks| hooks.turn_end(text, continues))
    }

    fn pre_compact(&self, turn: &TurnScope<'_>, automatic: bool) {
        self.with_event_hooks(turn, |hooks| {
            hooks.observe(
                HookEvent::PreCompact,
                &hooks::payload("automatic", automatic),
            );
        });
    }

    fn notify(&self, turn: &TurnScope<'_>, kind: &str, message: &str) {
        self.detached(turn.session, turn.number)
            .notify(kind, message, warn_on_stderr);
    }

    fn instructions(&self) -> String {
        let mut instructions = self.prompt.instructions();
        if let Some(profile) = &self.profile {
            instructions.push_str("\n\n");
            instructions.push_str(profile);
        }
        instructions
    }

    fn stable_instructions_len(&self) -> usize {
        self.prompt.stable_len()
    }

    fn news(&self) -> Vec<String> {
        let mut news = std::mem::take(&mut *lock(&self.news));
        news.extend(self.prompt.news());
        news
    }

    fn step_appendix(&self, history: &History, results: &[CallResult]) -> Option<Appendix> {
        self.prompt
            .appendix(history, results, &self.prompt.file_changes())
    }

    fn context_replaced(&self) {
        self.prompt.rebuild();
    }

    fn execute(
        &self,
        turn: &TurnScope<'_>,
        setup: &ServerConfig,
        name: &str,
        arguments: &Value,
        context: &ExecutionContext,
    ) -> Option<Result<ToolOutput>> {
        let host = turn.host;
        if let Some(client) = &self.direct
            && client.tools().iter().any(|tool| tool.name == name)
        {
            let cancellation = host.cancellation();
            return Some(crate::mcp::call_tool(
                client,
                name,
                arguments,
                &cancellation,
                context,
            ));
        }
        if name == "subagent" {
            let home = ChildHome {
                session: self,
                turn,
            };
            return Some(
                self.subagent
                    .call(host, &home, &setup.registry, arguments, context),
            );
        }
        if let Some(checkpoints) = self.checkpoints()
            && setup
                .registry
                .get(name)
                .is_some_and(|tool| !tool.is_read_only())
        {
            let hooks = &self.settings.hooks;
            let change = crate::checkpoint::changes_of(context, hooks, name, arguments);
            self.wait_for_checkpoint(&checkpoints, host, change);
        }
        if name == "shell" {
            self.note_unsandboxed(host);
        }
        let confined = self.review.confine(name, arguments, context)?;
        Some(setup.registry.call(name, arguments, &confined))
    }
}

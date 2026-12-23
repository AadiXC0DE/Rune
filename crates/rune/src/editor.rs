//! What an editor session runs with: the settings, tools and rules the terminal
//! would have in the same folder, and the parts of a session the protocol
//! server knows nothing about.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use camino::{Utf8Path, Utf8PathBuf};
use rune_acp::ServerConfig;
use rune_acp::extras::{Extras, Submitted, TurnScope};
use rune_agent::History;
use rune_agent::turn::{
    Appendix, CallResult, Event, Host, PostToolEffect, PreToolOutcome, PreparedCall,
};
use rune_context::mcp::Client;
use rune_core::budget::LimitName;
use rune_core::config::{Hook, HookEvent, Settings};
use rune_core::error::Result;
use rune_core::paths::Paths;
use rune_net::message::ToolSpec;
use rune_tools::contract::{ExecutionContext, ToolOutput};
use serde_json::Value;

use crate::hooks::{self, Detached, Envelope, EventHooks, PromptOutcome, ToolHooks};
use crate::live_prompt::LivePrompt;
use crate::provider_setup::CompatSource;

/// Builds what a session in `workspace` runs with, from settings loaded there.
///
/// Without `starts_servers` no MCP server is started: the connection itself
/// needs a configuration too, and calls nothing.
pub fn configure(
    settings: &Settings,
    paths: &Paths,
    workspace: &Utf8Path,
    starts_servers: bool,
) -> Result<ServerConfig> {
    let endpoint = crate::provider_setup::configured_endpoint(settings, paths)?;
    let dialect = match settings.provider.dialect() {
        "anthropic" => rune_acp::Dialect::Anthropic,
        "responses" => rune_acp::Dialect::Responses,
        "gemini" => rune_acp::Dialect::Gemini,
        _ => rune_acp::Dialect::ChatCompletions,
    };
    let helper_usage = crate::helper_usage::HelperUsage::default();
    let mut command_tools = crate::command_tools::load(settings, paths, workspace);
    let mut settings = settings.clone();
    settings.read_only_tools = command_tools.read_only_names();
    // Checked here, so a bad rule stops the session from opening, not a turn.
    let rules = crate::permissions::validated(&settings)?;
    let (mut registry, subagent, catalog) = crate::session::session_registry(
        &settings,
        paths,
        workspace,
        &rules,
        Arc::new(rune_tools::ask_user::Unavailable),
        &helper_usage,
        &mut command_tools,
    )?;
    let mut notices = command_tools.notices();
    notices.extend(crate::session::unapproved_project_rules(&settings));
    // Approved project hooks run after the user's hooks of the same event.
    let project_hooks = crate::project_trust::session_hooks(paths, workspace)?;
    notices.extend(project_hooks.warnings());
    let mut hooks = settings.hooks.clone();
    hooks.extend(project_hooks.hooks);
    let mode_settings = settings.clone();
    let compat = CompatSource::from_settings(&settings);
    // A server that fails once the session runs is told of at the next turn.
    let late: Arc<Mutex<Vec<String>>> = Arc::default();
    let connection = if starts_servers {
        let late = Arc::clone(&late);
        crate::mcp::connect_interactive(
            &settings,
            paths,
            workspace,
            Box::new(move |warning| lock(&late).push(warning)),
        )?
    } else {
        None
    };
    let mut servers = None;
    let mut direct = None;
    if let Some(connection) = connection {
        notices.extend(connection.warnings);
        servers = Some(Arc::clone(&connection.client));
        direct = crate::mcp::attach(
            connection.client,
            &settings,
            &mut registry,
            catalog,
            rune_agent::Cancellation::new(),
        )?;
    }
    let mut tools = rune_tools::inventory::advertisement(&registry);
    if let Some(client) = &direct {
        crate::mcp::append_tools(&mut tools, client)?;
    }
    let prompt = LivePrompt::new(
        &settings,
        paths,
        workspace,
        &settings.limits,
        tools.iter().map(|tool| tool.name.clone()).collect(),
        compat.resolve(&settings.model).1.prompt_overlay,
    );
    let profile = settings.agent.as_ref();
    crate::agent_profiles::filter_tools(
        &mut tools,
        profile.and_then(|profile| profile.tools.as_deref()),
    );
    let session = EditorSession {
        prompt,
        tools,
        compat,
        hooks,
        credential: endpoint.credential.clone(),
        workspace: workspace.to_owned(),
        max_result_bytes: settings.limits.get_usize(LimitName::MaxToolResultBytes),
        subagent,
        servers,
        direct,
        late,
        notices,
        profile: profile.and_then(crate::agent_profiles::instructions_block),
    };

    Ok(ServerConfig {
        paths: paths.clone(),
        workspace: workspace.to_owned(),
        endpoint,
        dialect,
        model: settings.model.clone(),
        instructions: String::new(),
        instruction_loader: None,
        registry,
        rules: Arc::new(move |mode| {
            let mut settings = mode_settings.clone();
            settings.permission_mode = mode;
            crate::permissions::rules_for(&settings, &rune_policy::rules::RuleSet::new())
        }),
        mode: settings.permission_mode,
        effort: settings.effort,
        limits: settings.limits.clone(),
        log_file: None,
        context_window: rune_net::catalog::DEFAULT_CONTEXT_WINDOW,
        models: Some(Arc::new(crate::acp_models::ConfiguredModels::new(
            &settings,
            paths,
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
        additional_roots: settings.additional_directories.clone(),
        environment: crate::provider_setup::command_environment(&settings),
        network: settings.shell_network,
        allow_unsandboxed: settings.allow_unsandboxed,
        cache_roots: crate::sandbox::cache_paths(&settings),
        session_setup: None,
        extras: Some(Arc::new(session)),
    })
}

/// The parts of one editor session that come from the terminal's own code.
struct EditorSession {
    /// Runs `subagent` calls.
    subagent: Arc<crate::subagent::Bridge>,
    /// The configured MCP servers of the session.
    servers: Option<Arc<Client>>,
    /// The same, when their tools are offered one by one.
    direct: Option<Arc<Client>>,
    /// What went wrong meanwhile and was not said yet.
    late: Arc<Mutex<Vec<String>>>,
    /// What is said when the session opens.
    notices: Vec<String>,
    /// What every request opens with.
    prompt: LivePrompt,
    tools: Vec<ToolSpec>,
    compat: CompatSource,
    /// The text of the agent profile the server was started with.
    profile: Option<String>,
    /// Every hook that applies here, in the order they run.
    hooks: Vec<Hook>,
    /// The provider's key, which no hook is shown.
    credential: String,
    workspace: Utf8PathBuf,
    /// Longest text a hook may put in place of a result.
    max_result_bytes: usize,
}

impl EditorSession {
    /// Runs `body` with what the hooks of a session event need.
    fn with_event_hooks<T>(
        &self,
        turn: &TurnScope<'_>,
        body: impl FnOnce(&EventHooks<'_>) -> T,
    ) -> T {
        body(&EventHooks {
            hooks: &self.hooks,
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
        body(&ToolHooks {
            hooks: &self.hooks,
            envelope: self.envelope(turn),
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
            hooks: self.hooks.clone(),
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
        self.notices.clone()
    }

    fn tools(&self) -> Vec<ToolSpec> {
        self.tools.clone()
    }

    fn opened(&self, session: &str, resumed: bool) {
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

    fn turn_begins(&self, turn: &TurnScope<'_>, _prompt: &str) {
        for text in std::mem::take(&mut *lock(&self.late)) {
            turn.host.emit(Event::Notice { text });
        }
        let model = turn.host.model();
        self.prompt
            .write_for(self.compat.resolve(&model).1.prompt_overlay);
    }

    fn pre_tool(&self, turn: &TurnScope<'_>, call: &PreparedCall) -> Result<PreToolOutcome> {
        self.with_tool_hooks(turn, |hooks| hooks.pre_tool(call))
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
        self.prompt.news()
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
        host: &(dyn Host + Sync),
        setup: &ServerConfig,
        name: &str,
        arguments: &Value,
        context: &ExecutionContext,
    ) -> Option<Result<ToolOutput>> {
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
        (name == "subagent").then(|| {
            self.subagent
                .call(host, &setup.registry, arguments, context)
        })
    }
}

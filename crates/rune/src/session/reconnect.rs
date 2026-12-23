//! Moving a session to another connection, between two turns.
//!
//! [`destination`] builds everything that can fail while the old connection is
//! still in use, and [`arrive`] then swaps it in, so a connection that does not
//! work out costs nothing. The conversation goes on: it is the same history in
//! the same log.

use rune_net::catalog::ModelMetadata;

use super::*;
use crate::provider_setup::Selection;

/// Where a request to connect led.
pub(super) enum After {
    /// Nothing changed, for these reasons.
    Stay(Vec<String>),
    /// Back to the list of providers, with what went wrong.
    Card(Option<String>),
    /// On to another connection.
    Move(Box<Destination>),
}

/// A connection a session can move to.
pub(super) struct Destination {
    config: SessionConfig,
    /// The client whose tools are advertised one by one, when they are.
    mcp: Option<Arc<McpClient>>,
    tools: Vec<ToolSpec>,
    review: AutoReview,
    /// The model as the provider listed it.
    listed: Option<ModelMetadata>,
    /// What to say on arrival.
    lines: Vec<String>,
}

impl Destination {
    /// The model the session goes on with, and where.
    pub(super) fn name(&self) -> String {
        let settings = &self.config.settings;
        format!(
            "{} on {}",
            settings.model,
            rune_core::config::provider_key(&settings.provider)
        )
    }

    /// Adds a line to what is said on arrival.
    pub(super) fn say(&mut self, line: String) {
        self.lines.push(line);
    }
}

/// Builds the way to a connection that is saved, or says why it cannot be used.
pub(super) fn move_to(
    host: &SessionHost,
    config: &Standing,
    chosen: &Selection,
    listed: Option<ModelMetadata>,
    effort: Option<Effort>,
    lines: Vec<String>,
) -> After {
    match destination(host, config, chosen, listed, effort, lines) {
        Ok(to) => After::Move(Box::new(to)),
        Err(err) => After::Stay(vec![error_note(&err)]),
    }
}

/// Builds the connection `chosen` names for the session as it is now: its
/// permission mode, rules, network switch, agent profile and effort go along.
pub(super) fn destination(
    host: &SessionHost,
    config: &Standing,
    chosen: &Selection,
    listed: Option<ModelMetadata>,
    effort: Option<Effort>,
    lines: Vec<String>,
) -> Result<Destination> {
    let mut settings = match &config.reload {
        Some(reload) => reload(chosen)?,
        None => reload_from_files(&config.paths, &config.workspace, chosen),
    };
    let mut lines = lines;
    lines.extend(crate::connections::keep_served_helpers(
        &mut settings,
        &config.paths,
        true,
    ));
    settings.permission_mode = host.mode();
    settings.shell_network = host.network.load(std::sync::atomic::Ordering::Relaxed);
    settings
        .user_rules
        .clone_from(&lock_value(&host.user_rules));
    settings.agent.clone_from(&lock_value(&host.agent));
    let effort = effort.or_else(|| {
        host.effort_set
            .load(std::sync::atomic::Ordering::Relaxed)
            .then(|| *lock_value(&host.effort))
    });
    if let Some(effort) = effort {
        settings.effort = effort;
        settings
            .sources
            .record("effort", rune_core::config::Layer::CommandLine);
    }
    let mut next = prepare(&settings, &config.paths, &config.workspace, None)?;
    // The servers stay as they are; only the registry they are offered through
    // is new.
    let client = lock_value(&host.mcp_panel).client();
    let mcp = match client {
        Some(client) => crate::mcp::attach(
            client,
            &next.settings,
            &mut next.registry,
            Arc::clone(&next.catalog),
            next.questions.cancellation.clone(),
        )?,
        None => None,
    };
    let mut tools = inventory::advertisement(&next.registry);
    if let Some(client) = &mcp {
        crate::mcp::append_tools(&mut tools, client)?;
    }
    let review = AutoReview::new(
        crate::auto_review::build(&next.settings, &config.paths, next.helper_usage.clone())?,
        &host.limits,
    );
    Ok(Destination {
        config: next,
        mcp,
        tools,
        review,
        listed,
        lines,
    })
}

/// The settings for a connection when the session was not told how to load them.
fn reload_from_files(paths: &Paths, workspace: &Utf8Path, chosen: &Selection) -> Settings {
    let env = rune_core::config::EnvironmentOverrides {
        provider: Some(chosen.provider.clone()),
        model: chosen.model.clone(),
        base_url: chosen.base_url.clone(),
        api_key_env: chosen.api_key_env.clone(),
        ..rune_core::config::EnvironmentOverrides::from_process()
    };
    let mut settings = rune_core::config::load(
        Some(&workspace.join(".rune.toml")),
        Some(&paths.config_file(std::env::var("RUNE_CONFIG").ok().as_deref())),
        &env,
    );
    settings.api_key_env.clone_from(&chosen.api_key_env);
    settings.anonymous = chosen.anonymous;
    settings
}

/// Puts a session on another connection.
///
/// The conversation, its log, what can be undone, approvals already given,
/// running commands and MCP servers all stay. What depends on the provider is
/// replaced: where and how requests go, the tools and instructions they open
/// with, the reviewer and the window. Reasoning another model wrote
/// is left out of requests where they are built.
pub(super) fn arrive(live: &mut Live, to: Destination) -> Result<()> {
    use std::sync::atomic::Ordering;

    let Destination {
        config: next,
        mcp,
        tools,
        review,
        listed,
        lines,
    } = to;
    let host = &mut live.host;
    host.leave_model();
    let settings = next.settings;
    let mut registry = next.registry;
    // The shell holds the commands still running.
    if let Some(shell) = host.registry.take("shell") {
        registry.replace(shell);
    }
    host.registry = registry;
    host.mcp = mcp;
    host.tools = tools;
    if let (Some(before), Some(after)) = (&host.subagent, &next.subagent) {
        after.go_on_from(before);
    }
    host.subagent = next.subagent;
    if let Some(board) = host.agent_board() {
        board.set_announce(host.accessible);
    }
    host.cancellation = next.questions.cancellation.clone();
    host.questions = next.questions;
    // The key left behind is as secret as before, and commands may still print it.
    let left = std::mem::replace(&mut *lock_value(&host.endpoint), next.endpoint);
    rune_net::redact::remember_secret(&left.credential);
    host.dialect = Box::new(crate::attachments::SharedImages {
        dialect: next.dialect,
        data: Arc::clone(&host.images),
    });
    host.compat = crate::provider_setup::CompatSource::from_settings(&settings);
    host.cache_key = std::sync::OnceLock::new();
    host.review = review;
    host.helper_usage = next.helper_usage;
    host.rules = Mutex::new(next.rules);
    host.fast_mode = settings.fast_mode;
    host.provider_order.clone_from(&settings.provider_order);
    host.provider_strict = settings.provider_strict;
    // A command never sees the key of the provider in use.
    let context = std::mem::replace(
        &mut host.context,
        ExecutionContext::new(live.config.workspace.clone()),
    );
    host.context = context.with_environment(crate::provider_setup::command_environment(&settings));
    host.turn_context = Mutex::new(host.context.fork());

    let model = settings.model.clone();
    let paths = &live.config.paths;
    let limits = crate::model_limits::resolve(&settings, paths, &model, listed.as_ref());
    host.context_limit
        .store(limits.context_window.unwrap_or_default(), Ordering::Relaxed);
    host.output_limit
        .store(limits.max_output.unwrap_or_default(), Ordering::Relaxed);
    *lock_value(&host.model_vision) = known_vision(listed.as_ref());
    host.vision.store(
        listed
            .as_ref()
            .is_some_and(|listed| listed.capabilities.vision),
        Ordering::Relaxed,
    );
    model.clone_into(&mut lock_model(&host.model));
    // The model key steps through models this provider serves.
    *lock_value(&host.recent_models) = vec![model];
    *lock_value(&host.model_ids) = crate::connections::Connections::load(paths)
        .models(&rune_core::config::provider_key(&settings.provider))
        .iter()
        .map(|model| model.id.clone())
        .collect();
    *lock_value(&host.effort) = settings.effort;
    host.effort_set.store(
        settings.source_of("effort") != rune_core::config::Layer::Default,
        Ordering::Relaxed,
    );
    lock_value(&host.effort_noticed).clear();
    lock_value(&host.pending_model).take();
    lock_value(&host.last_plan).take();
    host.permission_settings = settings.clone();
    host.setup.connected();

    // The next request opens with instructions and tools written for this
    // model, and nothing the last provider counted applies to it.
    host.rebuild_prefix();
    live.history.freeze_pins();
    live.history.clear_anchor();
    host.forget_context();
    host.estimate_context(&live.history)?;

    crate::connections::remember(paths, &settings);
    crate::provider_setup::refresh_catalog_in_background(&settings, paths);
    live.config.settings = settings;
    live.config.connected = true;
    live.looks_for_upgrades = false;
    let mut sink = LockedSink {
        stream: Arc::clone(&live.out),
    };
    flush_lines(host, &mut sink, &lines)
}

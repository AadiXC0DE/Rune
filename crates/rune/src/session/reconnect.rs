//! Moving a session to another connection, between two turns.
//!
//! [`destination`] builds everything that can fail while the old connection is
//! still in use, and [`arrive`] then swaps it in, so a connection that does not
//! work out costs nothing. The conversation goes on: it is the same history in
//! the same log.

use std::sync::{Arc, Mutex};

use camino::Utf8Path;
use rune_core::config::{Effort, Settings};
use rune_core::error::Result;
use rune_core::paths::Paths;
use rune_net::catalog::ModelMetadata;
use rune_net::provider::Provider;
use rune_tools::contract::ExecutionContext;

use super::models::lock_model;
use super::screen::{LockedSink, flush_lines};
use super::text::error_note;
use super::{Live, SessionConfig, SessionHost, Standing, assemble, lock_value};
use crate::model_limits::ModelLimits;
use crate::other_provider::Connection;
use crate::parts::{self, Parts};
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
    dialect: Box<dyn Provider>,
    limits: ModelLimits,
    /// Whether the model takes images, when the provider said.
    vision: Option<bool>,
    /// What to say on arrival.
    lines: Vec<String>,
    /// The model the command waiting to be sent asks for.
    command_model: Option<String>,
    /// Whether the connection left behind is forgotten, its key with it.
    forgets: bool,
}

impl Destination {
    /// Lets nothing be asked of the connection left behind any more.
    pub(super) const fn leaves_nothing(&mut self) {
        self.forgets = true;
    }

    /// Takes along the model a command asks for its own message.
    pub(super) fn with_command_model(&mut self, model: Option<String>) {
        self.command_model = model;
    }

    /// The model the session goes on with, and where.
    pub(super) fn name(&self) -> String {
        let settings = &self.config.parts.settings;
        format!(
            "{} on {}",
            settings.model,
            rune_core::config::provider_key(&settings.provider)
        )
    }

    /// The provider the session goes on with.
    pub(super) const fn provider(&self) -> &rune_core::config::Provider {
        &self.config.parts.settings.provider
    }

    /// The same as `provider::model`.
    pub(super) fn place(&self) -> String {
        let settings = &self.config.parts.settings;
        format!(
            "{}::{}",
            rune_core::config::provider_key(&settings.provider),
            settings.model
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
    listed: Option<&ModelMetadata>,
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
    listed: Option<&ModelMetadata>,
    effort: Option<Effort>,
    lines: Vec<String>,
) -> Result<Destination> {
    let mut settings = match &config.reload {
        Some(reload) => reload(chosen)?,
        None => reload_from_files(&config.paths, &config.workspace, chosen),
    };
    let mut lines = lines;
    take_along(host, &mut settings);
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
    let Connection {
        settings,
        endpoint,
        dialect,
        // The session's parts have their own.
        compat: _,
        limits,
        vision,
    } = Connection::open(settings, &config.paths, listed)?;
    let mut next = assemble(
        &settings,
        &config.paths,
        &config.workspace,
        endpoint,
        Some(as_it_is(host)),
    )?;
    lines.append(&mut next.parts.notices);
    Ok(Destination {
        config: next,
        dialect,
        limits,
        vision,
        lines,
        command_model: None,
        forgets: false,
    })
}

/// What was chosen in the session goes along to another connection.
fn take_along(host: &SessionHost, settings: &mut Settings) {
    settings.permission_mode = host.mode();
    settings.shell_network = host.network.load(std::sync::atomic::Ordering::Relaxed);
    settings
        .user_rules
        .clone_from(&lock_value(&host.user_rules));
    settings.agent.clone_from(&lock_value(&host.agent));
}

/// The servers stay as they are; only the registry they are offered through is new.
fn as_it_is(host: &SessionHost) -> parts::Start {
    parts::Start::Moved {
        hooks: host.hooks.clone(),
        client: lock_value(&host.mcp_panel).client(),
    }
}

/// The way to no connection at all, for a session whose only one is taken away.
pub(super) fn nowhere(host: &SessionHost, config: &Standing) -> Result<Destination> {
    let mut settings = super::setup::unconnected(&config.settings);
    take_along(host, &mut settings);
    let mut next = assemble(
        &settings,
        &config.paths,
        &config.workspace,
        super::setup::no_endpoint(),
        Some(as_it_is(host)),
    )?;
    next.connected = false;
    Ok(Destination {
        dialect: crate::provider_setup::dialect_for(&settings.provider),
        limits: crate::model_limits::resolve(&settings, &config.paths, "", None),
        config: next,
        vision: None,
        lines: Vec::new(),
        command_model: None,
        forgets: true,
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
        dialect,
        limits,
        vision,
        lines,
        command_model,
        forgets,
    } = to;
    let host = &mut live.host;
    if !forgets {
        host.leave_model();
    }
    let connected = next.connected;
    let Parts {
        settings,
        endpoint,
        compat,
        prices,
        helper_usage,
        rules,
        mut registry,
        tools,
        subagent,
        // The servers the session has, with what is known of each.
        servers: _,
        direct,
        review,
        context,
        // Said on arrival.
        notices: _,
    } = next.parts;
    // The shell holds the commands still running.
    if let Some(shell) = host.registry.take("shell") {
        registry.replace(shell);
    }
    host.registry = registry;
    host.mcp = direct;
    host.tools = tools;
    if let (Some(before), Some(after)) = (&host.subagent, &subagent) {
        after.go_on_from(before);
    }
    host.subagent = subagent;
    if let Some(board) = host.agent_board() {
        board.set_announce(host.accessible);
    }
    host.cancellation = next.questions.cancellation.clone();
    host.questions = next.questions;
    // The key left behind is as secret as before, and commands may still print it.
    let left = std::mem::replace(&mut *lock_value(&host.endpoint), endpoint);
    rune_net::redact::remember_secret(&left.credential);
    host.dialect = Box::new(crate::attachments::SharedImages {
        dialect,
        data: Arc::clone(&host.images),
    });
    host.compat = compat;
    host.prices = prices;
    host.prefix.cache_key = Mutex::default();
    host.review = review;
    host.helper_usage = helper_usage;
    host.rules = Mutex::new(rules);
    host.fast_mode = settings.fast_mode;
    host.provider_order.clone_from(&settings.provider_order);
    host.provider_strict = settings.provider_strict;
    // A command never sees the key of the provider in use. The rest of what
    // commands may do is as it was, hosts the user allowed meanwhile included.
    let before = std::mem::replace(
        &mut host.context,
        ExecutionContext::new(live.config.workspace.clone()),
    );
    host.context = before.with_environment(context.environment);
    host.turn_context = Mutex::new(host.context.fork());

    let model = settings.model.clone();
    let paths = &live.config.paths;
    host.meter
        .limit
        .store(limits.context_window.unwrap_or_default(), Ordering::Relaxed);
    host.output_limit
        .store(limits.max_output.unwrap_or_default(), Ordering::Relaxed);
    *lock_value(&host.model_vision) = vision;
    host.vision.store(vision == Some(true), Ordering::Relaxed);
    model.clone_into(&mut lock_model(&host.model));
    // The model key steps through models this provider serves.
    *lock_value(&host.recent_models) = if connected { vec![model] } else { Vec::new() };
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
    *lock_value(&host.pending_model) = command_model;
    lock_value(&host.warming.last_plan).take();
    host.permission_settings = settings.clone();
    host.setup.connected(connected);

    // The next request opens with instructions and tools written for this
    // model, and nothing the last provider counted applies to it.
    host.rebuild_prefix();
    live.history.freeze_pins();
    live.history.clear_anchor();
    host.forget_context();
    host.estimate_context(&live.history)?;

    live.config.settings = settings;
    live.config.connected = connected;
    live.config.wanted = None;
    live.looks_for_upgrades = false;
    let mut sink = LockedSink {
        stream: Arc::clone(&live.out),
    };
    flush_lines(host, &mut sink, &lines)
}

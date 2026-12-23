//! What an editor session runs with: the settings, tools and rules the terminal
//! would have in the same folder, and the parts of a session the protocol
//! server knows nothing about.

use std::sync::Arc;

use camino::Utf8Path;
use rune_acp::ServerConfig;
use rune_acp::extras::Extras;
use rune_agent::turn::Host;
use rune_core::config::Settings;
use rune_core::error::Result;
use rune_core::paths::Paths;
use rune_tools::contract::{ExecutionContext, ToolOutput};
use serde_json::Value;

/// Builds what a session in `workspace` runs with, from settings loaded there.
pub fn configure(settings: &Settings, paths: &Paths, workspace: &Utf8Path) -> Result<ServerConfig> {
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
    let (registry, subagent, _) = crate::session::session_registry(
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
    let mode_settings = settings.clone();

    Ok(ServerConfig {
        paths: paths.clone(),
        workspace: workspace.to_owned(),
        endpoint,
        dialect,
        model: settings.model.clone(),
        instructions: String::new(),
        instruction_loader: Some(if settings.context {
            rune_context::prompt::instructions_for
        } else {
            |workspace, config_root, limits| {
                rune_context::prompt::instructions_with(
                    workspace,
                    config_root,
                    limits,
                    &rune_context::prompt::PromptOptions {
                        without_instruction_files: true,
                        ..rune_context::prompt::PromptOptions::default()
                    },
                )
            }
        }),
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
        extras: Some(Arc::new(EditorSession { subagent, notices })),
    })
}

/// The parts of one editor session that come from the terminal's own code.
struct EditorSession {
    /// Runs `subagent` calls.
    subagent: Arc<crate::subagent::Bridge>,
    /// What is said when the session opens.
    notices: Vec<String>,
}

impl Extras for EditorSession {
    fn notices(&self) -> Vec<String> {
        self.notices.clone()
    }

    fn execute(
        &self,
        host: &(dyn Host + Sync),
        setup: &ServerConfig,
        name: &str,
        arguments: &Value,
        context: &ExecutionContext,
    ) -> Option<Result<ToolOutput>> {
        (name == "subagent").then(|| {
            self.subagent
                .call(host, &setup.registry, arguments, context)
        })
    }
}

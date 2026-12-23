//! What an editor session runs with: the settings, tools and rules the terminal
//! would have in the same folder, and the parts of a session the protocol
//! server knows nothing about.

use std::sync::Arc;

use camino::Utf8Path;
use rune_acp::ServerConfig;
use rune_acp::extras::Extras;
use rune_agent::History;
use rune_agent::turn::{Appendix, CallResult, Host};
use rune_core::config::Settings;
use rune_core::error::Result;
use rune_core::paths::Paths;
use rune_net::message::ToolSpec;
use rune_tools::contract::{ExecutionContext, ToolOutput};
use serde_json::Value;

use crate::live_prompt::LivePrompt;
use crate::provider_setup::CompatSource;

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
    let compat = CompatSource::from_settings(&settings);
    let mut tools = rune_tools::inventory::advertisement(&registry);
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
        subagent,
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
    /// What is said when the session opens.
    notices: Vec<String>,
    /// What every request opens with.
    prompt: LivePrompt,
    tools: Vec<ToolSpec>,
    compat: CompatSource,
    /// The text of the agent profile the server was started with.
    profile: Option<String>,
}

impl Extras for EditorSession {
    fn notices(&self) -> Vec<String> {
        self.notices.clone()
    }

    fn tools(&self) -> Vec<ToolSpec> {
        self.tools.clone()
    }

    fn turn_begins(&self, model: &str) {
        self.prompt
            .write_for(self.compat.resolve(model).1.prompt_overlay);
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
        (name == "subagent").then(|| {
            self.subagent
                .call(host, &setup.registry, arguments, context)
        })
    }
}

//! The settings `rune_open` accepts, as one JSON object.

use rune_core::SortedMap;

use camino::Utf8PathBuf;
use rune_acp::{Dialect, ServerConfig};
use rune_core::budget::{BudgetSet, LimitName};
use rune_core::config::{Effort, Layer, PermissionMode, apply_limit_string};
use rune_core::paths::Paths;
use rune_net::transport::{AuthStyle, Endpoint};
use serde::Deserialize;

/// Provider and workspace settings for one handle.
///
/// Unknown fields are refused so a misspelled setting fails at open rather
/// than being silently ignored.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Options {
    /// Base URL of the model endpoint, such as `https://host/v1`.
    pub base_url: String,
    /// Credential sent to the endpoint; empty for none.
    #[serde(default)]
    pub api_key: String,
    /// Model requested unless a session overrides it.
    pub model: String,
    /// Absolute path of an existing directory sessions run in by default.
    pub workspace: Utf8PathBuf,
    /// `ask`, `auto` or `full_access`; the server's default when absent.
    #[serde(default)]
    pub mode: Option<PermissionMode>,
    /// `chat_completions`, `responses`, `anthropic` or `gemini`.
    #[serde(default)]
    pub dialect: Option<String>,
    /// Reasoning effort requested from the model.
    #[serde(default)]
    pub effort: Option<Effort>,
    /// Directory holding `config`, `state` and `data`; the user's own Rune
    /// directories when absent.
    #[serde(default)]
    pub state_dir: Option<Utf8PathBuf>,
    /// File diagnostics are appended to; standard error when absent.
    #[serde(default)]
    pub log_file: Option<Utf8PathBuf>,
    /// Host instructions added to every turn.
    #[serde(default)]
    pub instructions: Option<String>,
    /// Usable context size of the model, reported in usage updates.
    #[serde(default)]
    pub context_window: Option<u64>,
    /// Whether commands may run where the machine has no sandbox; the server's
    /// default when absent.
    #[serde(default)]
    pub allow_unsandboxed: Option<bool>,
    /// Limits by name, as `rune limits` lists them: a number, or `"off"`.
    #[serde(default)]
    pub limits: SortedMap<String, serde_json::Value>,
}

impl Options {
    /// Reads options from JSON.
    pub fn parse(json: &str) -> Result<Self, String> {
        serde_json::from_str(json).map_err(|err| format!("options_json is not valid: {err}"))
    }

    /// Builds the server configuration these options describe.
    pub fn into_config(self) -> Result<ServerConfig, String> {
        if self.base_url.trim().is_empty() {
            return Err("options_json: baseUrl is empty".to_owned());
        }
        if self.model.trim().is_empty() {
            return Err("options_json: model is empty".to_owned());
        }
        if !self.workspace.is_absolute() || !self.workspace.is_dir() {
            return Err(format!(
                "options_json: workspace `{}` must be the absolute path of an existing directory",
                self.workspace
            ));
        }
        let dialect = match self.dialect.as_deref() {
            None => Dialect::default(),
            Some(raw) => Dialect::from_name(raw).ok_or_else(|| {
                format!(
                    "options_json: dialect `{raw}` is not one of chat_completions, responses, \
                     anthropic, gemini"
                )
            })?,
        };
        let paths = match &self.state_dir {
            Some(root) => Paths {
                config_root: root.join("config"),
                state_root: root.join("state"),
                data_root: root.join("data"),
            },
            None => Paths::from_process(),
        };
        let auth = match dialect {
            Dialect::Anthropic => AuthStyle::ApiKeyHeader,
            Dialect::Gemini => AuthStyle::GoogleApiKeyHeader,
            Dialect::ChatCompletions | Dialect::Responses | Dialect::ChatGpt => AuthStyle::Bearer,
        };
        let endpoint = Endpoint::new(self.base_url, self.api_key).with_auth(auth);
        let mut config = ServerConfig::new(paths, self.workspace, endpoint, self.model)
            .map_err(|err| format!("could not build the tool set: {err}"))?
            .with_dialect(dialect)
            .with_instructions(self.instructions.unwrap_or_default())
            .with_instruction_loader(rune_context::prompt::instructions_for)
            .with_log_file(self.log_file);
        if let Some(mode) = self.mode {
            config = config.with_mode(mode);
        }
        if let Some(effort) = self.effort {
            config = config.with_effort(effort);
        }
        if let Some(tokens) = self.context_window {
            config = config.with_context_window(tokens);
        }
        if let Some(allowed) = self.allow_unsandboxed {
            config.allow_unsandboxed = allowed;
        }
        if !self.limits.is_empty() {
            let limits = limits(&self.limits)?;
            config = config
                .with_limits(limits)
                .map_err(|err| format!("options_json: {err}"))?;
        }
        leaves_out(&config);
        Ok(config)
    }
}

/// Reads limits by name.
fn limits(given: &SortedMap<String, serde_json::Value>) -> Result<BudgetSet, String> {
    let mut limits = BudgetSet::new();
    for (name, value) in given {
        if name == LimitName::SessionSpendCents.as_str() {
            return Err(format!(
                "options_json: `{name}` needs prices, which the library does not have"
            ));
        }
        let text = value
            .as_str()
            .map_or_else(|| value.to_string(), str::to_owned);
        let mut problems = Vec::new();
        apply_limit_string(&mut limits, name, &text, Layer::CommandLine, &mut problems);
        if let Some(problem) = problems.first() {
            return Err(format!("options_json: limits: {}", problem.message));
        }
    }
    Ok(limits)
}

/// Says what a program that embeds the library goes without. Every part is
/// named, so one added to the server is an error here until it is offered above
/// or said to be left out.
const fn leaves_out(config: &ServerConfig) {
    let ServerConfig {
        // From the options.
        paths: _,
        workspace: _,
        endpoint: _,
        dialect: _,
        model: _,
        instructions: _,
        instruction_loader: _,
        mode: _,
        mode_chosen: _,
        effort: _,
        limits: _,
        log_file: _,
        context_window: _,
        allow_unsandboxed: _,
        // Built in. The program adds its own with `_meta.rune.tools`.
        registry: _,
        // The library reads no configuration file, so there are no rules, hooks,
        // skills, servers or reviewer of the user's: the program is asked about
        // each action, and decides.
        rules: _,
        extras: _,
        // One provider, whose prices and models only the program knows.
        provider: _,
        models: _,
        requests: _,
        // Every session has the settings the library was opened with.
        session_setup: _,
        session_preview: _,
        // The program starts no command that could sign in.
        login: _,
        // Commands keep to the workspace, the minimal environment and no network.
        additional_roots: _,
        environment: _,
        network: _,
        hosts: _,
        cache_roots: _,
    } = config;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace() -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap().replace('\\', "/");
        (dir, path)
    }

    #[test]
    fn every_setting_reaches_the_configuration() {
        let (_dir, path) = workspace();
        let json = serde_json::json!({
            "baseUrl": "http://127.0.0.1:9/v1",
            "apiKey": "k",
            "model": "m",
            "workspace": path,
            "mode": "full-access",
            "dialect": "responses",
            "effort": "high",
            "stateDir": path,
            "instructions": "be brief",
            "contextWindow": 1234,
            "allowUnsandboxed": !cfg!(windows),
            "limits": {"max_agent_steps": 7, "list_entries": "off"},
        });
        let config = Options::parse(&json.to_string())
            .unwrap()
            .into_config()
            .unwrap();
        assert_eq!(config.mode, PermissionMode::FullAccess);
        assert_eq!(config.dialect, Dialect::Responses);
        assert_eq!(config.effort, Effort::High);
        assert_eq!(config.model, "m");
        assert_eq!(config.instructions, "be brief");
        assert_eq!(config.context_window, 1234);
        assert_eq!(config.allow_unsandboxed, !cfg!(windows));
        let limit = |name| config.limits.get(name).value();
        assert_eq!(limit(LimitName::MaxAgentSteps), Some(7));
        assert_eq!(limit(LimitName::ListEntries), None);
        assert_eq!(
            config.paths.state_root,
            Utf8PathBuf::from(&path).join("state")
        );
    }

    #[test]
    fn the_key_goes_in_the_header_its_dialect_reads() {
        let (_dir, path) = workspace();
        for (dialect, auth) in [
            (None, AuthStyle::Bearer),
            (Some("responses"), AuthStyle::Bearer),
            (Some("anthropic"), AuthStyle::ApiKeyHeader),
            (Some("gemini"), AuthStyle::GoogleApiKeyHeader),
        ] {
            let json = serde_json::json!({
                "baseUrl": "http://127.0.0.1:9/v1",
                "model": "m",
                "workspace": path,
                "dialect": dialect,
            });
            let config = Options::parse(&json.to_string())
                .and_then(Options::into_config)
                .unwrap();
            assert_eq!(config.endpoint.auth, auth, "{dialect:?}");
        }
    }

    #[test]
    fn bad_settings_are_named() {
        let (_dir, path) = workspace();
        let cases = [
            (
                serde_json::json!({"model": "m", "workspace": path}),
                "baseUrl",
            ),
            (
                serde_json::json!({"baseUrl": "u", "model": "m", "workspace": path, "modle": 1}),
                "modle",
            ),
            (
                serde_json::json!({"baseUrl": "u", "model": "m", "workspace": path, "dialect": "x"}),
                "dialect `x`",
            ),
            (
                serde_json::json!({"baseUrl": "u", "model": "m", "workspace": path, "mode": "x"}),
                "unknown variant",
            ),
            (
                serde_json::json!({"baseUrl": "u", "model": "m", "workspace": "relative"}),
                "workspace `relative`",
            ),
            (
                serde_json::json!({"baseUrl": "u", "model": "m", "workspace": path, "limits": {"steps": 1}}),
                "`steps` is not a known limit",
            ),
            (
                serde_json::json!({"baseUrl": "u", "model": "m", "workspace": path, "limits": {"session_spend_cents": 1}}),
                "needs prices",
            ),
            (
                serde_json::json!({"baseUrl": " ", "model": "m", "workspace": path}),
                "baseUrl is empty",
            ),
        ];
        for (json, expected) in cases {
            let error = Options::parse(&json.to_string())
                .and_then(Options::into_config)
                .expect_err("refused");
            assert!(error.contains(expected), "{error} lacks {expected}");
        }
    }
}

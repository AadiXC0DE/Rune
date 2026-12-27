//! Layered configuration.
//!
//! Configuration resolves from five layers, highest wins:
//!
//! 1. a command-line flag for this process
//! 2. a `RUNE_*` environment variable
//! 3. the project file `.rune.toml`
//! 4. the user file `config.toml`
//! 5. the compiled default
//!
//! Project files are committed to version control, so they accept only keys that
//! are safe for a repository to set. A profile-owned key found in a project file
//! is ignored and reported, never applied. A limit in a project file applies
//! only where the user file sets none, so a repository cannot lift a cap the
//! user chose. Every resolution records which layer supplied the value so
//! `rune config --explain` can show it.

mod reader;

use std::borrow::Cow;
use std::fmt;

use camino::{Utf8Path, Utf8PathBuf};
use serde::{Deserialize, Serialize};
use toml::Spanned;
use toml::de::{DeArray, DeTable, DeValue};

use crate::SortedMap;
use crate::budget::{Budget, BudgetSet, LimitName};
use crate::error::{ErrorCode, Result, RuneError};

pub use reader::from_text;

/// Largest accepted configuration file.
pub const MAX_CONFIG_BYTES: u64 = 64 * 1024;

/// Source of a configuration value, ordered from lowest to highest precedence.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Layer {
    /// Compiled default.
    Default,
    /// The user configuration file.
    User,
    /// The project configuration file.
    Project,
    /// A process environment variable.
    Environment,
    /// A command-line flag.
    CommandLine,
}

impl Layer {
    /// Returns the wire representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::User => "user",
            Self::Project => "project",
            Self::Environment => "environment",
            Self::CommandLine => "command_line",
        }
    }
}

impl fmt::Display for Layer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Effective permission mode, from the one that allows least to the one that
/// allows most.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    /// Prompt before unresolved sensitive calls.
    Ask,
    /// Apply rules, then automatically review unresolved calls.
    #[default]
    Auto,
    /// Disable permission checks.
    #[serde(rename = "full_access", alias = "full-access", alias = "yolo")]
    FullAccess,
}

impl PermissionMode {
    /// Returns the wire representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Auto => "auto",
            Self::FullAccess => "full_access",
        }
    }

    /// Returns the label shown in the interface.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Auto => "auto",
            Self::FullAccess => "full access",
        }
    }

    /// The mode a session goes on in that was left in the mode `saved`, where this is
    /// the one new sessions start in, and whether it had full access and lost it:
    /// that is never taken over from a file.
    #[must_use]
    pub fn go_on(self, saved: Option<&str>) -> (Self, bool) {
        match saved.and_then(Self::from_name) {
            None => (self, false),
            Some(Self::FullAccess) => (self, self != Self::FullAccess),
            Some(saved) => (saved, false),
        }
    }

    /// Parses a mode written by a user.
    ///
    /// Accepts the canonical spelling, the hyphenated form, and the legacy
    /// name, because all three appear in existing configuration.
    #[must_use]
    pub fn from_name(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ask" => Some(Self::Ask),
            "auto" => Some(Self::Auto),
            "full-access" | "full_access" | "fullaccess" | "yolo" => Some(Self::FullAccess),
            _ => None,
        }
    }
}

impl fmt::Display for PermissionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Reasoning effort requested from the model.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effort {
    /// Let the provider decide.
    #[default]
    Auto,
    /// No extended reasoning.
    None,
    /// Smallest reasoning budget.
    Minimal,
    /// Low reasoning budget.
    Low,
    /// Medium reasoning budget.
    Medium,
    /// High reasoning budget.
    High,
    /// Very high reasoning budget.
    Xhigh,
    /// Largest reasoning budget.
    Max,
}

impl Effort {
    /// Returns the wire representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }

    /// Parses an effort written by a user, ignoring case.
    #[must_use]
    pub fn from_name(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "none" => Some(Self::None),
            "minimal" => Some(Self::Minimal),
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" => Some(Self::Xhigh),
            "max" => Some(Self::Max),
            _ => None,
        }
    }
}

impl fmt::Display for Effort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Which file-edit tool a model is offered.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditTool {
    /// `edit_file`: exact text replacement.
    Replace,
    /// `apply_patch`: the file patch format.
    Patch,
}

/// The `edit_tool` setting.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditToolSetting {
    /// The tool the model family is trained on.
    #[default]
    Auto,
    /// Always `edit_file`.
    Replace,
    /// Always `apply_patch`.
    Patch,
}

impl EditToolSetting {
    /// Returns the configuration spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Replace => "replace",
            Self::Patch => "patch",
        }
    }
}

/// How the tools of connected MCP servers reach the model.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpTools {
    /// Eager while the combined schemas are small, deferred otherwise.
    #[default]
    Auto,
    /// Every tool is advertised with its schema.
    Eager,
    /// Tools are found with `capability_search` and called through `mcp_call`.
    Deferred,
}

impl fmt::Display for EditToolSetting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Provider identity.
///
/// A fresh install has no provider. Every command that needs one fails with
/// `authentication_required` naming how to connect one, rather than silently
/// selecting an endpoint and implying an account the product does not require.
/// Serialized as a bare name, and read back from any name.
///
/// The named variant holds a string, so the derived representation would be a
/// table that no hand-written configuration uses and that a provider connected
/// by name could not be read back from. This is a plain string in both
/// directions: a name that is not one of the built-ins is the named variant,
/// which is what connecting a provider by name writes.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub enum Provider {
    /// No provider has been connected.
    #[default]
    Unconfigured,
    /// An OpenAI-compatible Chat Completions endpoint.
    ChatCompletions,
    /// An OpenAI Responses endpoint.
    Responses,
    /// An Anthropic Messages endpoint.
    Anthropic,
    /// A native Gemini Generate Content endpoint.
    Gemini,
    /// A named endpoint declared in the user configuration.
    Named(String),
}

impl Serialize for Provider {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Provider {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        // Every name is accepted, because a provider the user named themselves
        // is a legitimate value. Refusing an unknown name here would mean a
        // connection could be written and never read back.
        let raw = String::deserialize(deserializer)?;
        Ok(parse_provider(&raw))
    }
}

/// The preset for OpenAI's own endpoint, which speaks the Responses dialect.
pub const OPENAI_PRESET: &str = "openai";

/// The preset for the same endpoint paid by a ChatGPT plan.
pub const CHATGPT_PRESET: &str = "chatgpt";

/// Between a provider's name and the name the user gave one of their accounts
/// there, as in `anthropic@work`.
///
/// The provider is part of the name, so whoever reads it, in a log or on another
/// machine, knows whose account it is without a table of the user's accounts.
pub const ACCOUNT_SEPARATOR: char = '@';

/// Which provider a name is an account of: `anthropic` for `anthropic@work`.
/// Any other name is its own.
///
/// Everything that depends on who the provider is asks this, and everything
/// that depends on who pays, such as a key or a total, goes by the whole name.
#[must_use]
pub fn account_of(name: &str) -> &str {
    match name.split_once(ACCOUNT_SEPARATOR) {
        Some((provider, account)) if !provider.is_empty() && !account.is_empty() => provider,
        _ => name,
    }
}

/// Whether a name is that of a named account, and not of the provider itself.
#[must_use]
pub fn is_account(name: &str) -> bool {
    account_of(name).len() != name.len()
}

impl Provider {
    /// Returns true when a provider has been connected.
    #[must_use]
    pub const fn is_configured(&self) -> bool {
        !matches!(self, Self::Unconfigured)
    }

    /// Returns the wire dialect the provider speaks: `anthropic`,
    /// `responses`, `gemini` or `chat_completions`.
    ///
    /// OpenAI's own presets speak Responses, the only dialect in which its
    /// reasoning models keep their reasoning between tool calls. Every other
    /// named endpoint speaks Chat Completions, the format compatible servers
    /// share.
    #[must_use]
    pub fn dialect(&self) -> &'static str {
        match account_of(self.as_str()) {
            "anthropic" => "anthropic",
            "gemini" => "gemini",
            "responses" | OPENAI_PRESET | CHATGPT_PRESET => "responses",
            _ => "chat_completions",
        }
    }

    /// Returns the wire representation.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Unconfigured => "unconfigured",
            Self::ChatCompletions => "chat_completions",
            Self::Responses => "responses",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
            Self::Named(name) => name.as_str(),
        }
    }
}

impl fmt::Display for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A configuration file as parsed, before merging.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectConfig {
    /// Sandbox policy applied to command execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<String>,
    /// Maximum model tool-loop steps; zero means unlimited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_agent_steps: Option<u64>,
    /// Bytes retained from one tool result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tool_result_bytes: Option<u64>,
    /// Whether project instructions and workspace context are loaded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<bool>,
    /// Preferred upstream providers, in order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_order: Option<Vec<String>>,
    /// Whether to restrict requests to the listed providers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_strict: Option<bool>,
    /// Limit overrides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<SortedMap<String, Budget>>,
    /// Hosts its commands need, as in the user's `network_hosts`. Only told to
    /// the user: a repository cannot open the network for its own commands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_hosts: Option<Vec<String>>,
    /// The connection its sessions start on, by the user's name for it. Only
    /// asked for: the user has to have made it, and to agree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// Permission rules; `allow` rules apply only after the user approves them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission: Option<PermissionTable>,
}

/// The permission table of a configuration file.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionTable {
    /// Rules in file order.
    #[serde(default)]
    pub rules: Vec<ConfiguredRule>,
}

/// One rule as written in a file.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ConfiguredRule {
    /// Tool name, `shell` for commands, or `*`.
    pub tool: String,
    /// Command pattern for `shell`, path glob for file tools, `*` for any.
    #[serde(rename = "match")]
    pub pattern: String,
    /// What the rule decides.
    pub decision: RuleDecision,
    /// Only in this workspace, when set (canonical path).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<Utf8PathBuf>,
    /// Date the rule was saved from an approval prompt, `YYYY-MM-DD`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved: Option<String>,
}

/// What a configured rule decides.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleDecision {
    /// Run without asking.
    Allow,
    /// Ask first.
    Ask,
    /// Refuse.
    Deny,
}

impl RuleDecision {
    /// Returns the name used in files.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Ask => "ask",
            Self::Deny => "deny",
        }
    }
}

/// Input capacity assumed when a model does not declare one.
///
/// Deliberately modest: an underestimated window triggers compaction early,
/// which costs a summary request, while an overestimated one produces a
/// rejected request that costs the whole turn. A model with a larger window
/// declares it in the `models` table rather than relying on this.
pub const DEFAULT_CONTEXT_WINDOW: u64 = 128_000;

/// One entry in the `models` table.
///
/// Accepts either a bare identifier, which is what most configurations need, or
/// a table naming the identifier and what the model accepts. The endpoint's own
/// listing carries no capacity for most compatible servers, so the window a
/// session budgets against has to be stated somewhere, and a configuration file
/// is the only place that knows it.
#[derive(Clone, PartialEq, Eq, Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub enum ModelEntry {
    /// Just the identifier.
    Id(String),
    /// The identifier with what the model accepts.
    Detailed(Box<ModelSettings>),
}

impl ModelEntry {
    /// Returns the model identifier.
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            Self::Id(id) => id.as_str(),
            Self::Detailed(settings) => settings.id.as_str(),
        }
    }

    /// Returns the declared input capacity, when one is stated.
    #[must_use]
    pub fn context_window(&self) -> Option<u64> {
        match self {
            Self::Id(_) => None,
            Self::Detailed(settings) => settings.context_window,
        }
    }

    /// Returns the declared largest answer, when one is stated.
    #[must_use]
    pub fn max_output_tokens(&self) -> Option<u64> {
        match self {
            Self::Id(_) => None,
            Self::Detailed(settings) => settings.max_output_tokens,
        }
    }

    /// Returns the declared prices, when they are stated.
    #[must_use]
    pub fn prices(&self) -> Option<ModelPrices> {
        match self {
            Self::Id(_) => None,
            Self::Detailed(settings) => settings.prices,
        }
    }
}

/// Prices of one model in millionths of a dollar per million tokens, the unit
/// of the models.dev catalog: $0.28 per million tokens is 280,000.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelPrices {
    /// Uncached input.
    pub input: u64,
    /// Output, reasoning included.
    pub output: u64,
    /// Input read from a prompt cache; the input price when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<u64>,
    /// Input written to a prompt cache; the input price when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<u64>,
}

/// What a model accepts, as declared in a configuration file.
#[derive(Clone, PartialEq, Eq, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelSettings {
    /// Identifier sent to the endpoint.
    pub id: String,
    /// Input capacity in tokens.
    ///
    /// Declared rather than assumed: a wrong window either truncates a
    /// conversation that would have fit or lets one grow past what the model
    /// accepts, and both are worse than being told.
    /// Zero is rejected during loading with a field diagnostic and ignored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// Largest answer the model will produce.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    /// Prices in millionths of a dollar per million tokens, for endpoints the catalog does not price.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prices: Option<ModelPrices>,
}

/// A user-authorized command that may veto an otherwise allowed tool call.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PreToolHook {
    /// Name reported with a veto or hook failure.
    pub name: String,
    /// Explicit program and arguments, without implicit shell interpretation.
    pub argv: Vec<String>,
    /// Deadline in milliseconds, from 1 to 60,000.
    #[serde(default = "default_hook_timeout")]
    pub timeout_ms: u64,
}

/// A user-authorized command observing a redacted, completed tool result.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PostToolHook {
    /// Name reported with a hook failure.
    pub name: String,
    /// Explicit program and arguments, without implicit shell interpretation.
    pub argv: Vec<String>,
    /// Deadline in milliseconds, from 1 to 60,000.
    #[serde(default = "default_hook_timeout")]
    pub timeout_ms: u64,
}

const fn default_hook_timeout() -> u64 {
    5_000
}

/// The points of a session a hook can run at.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HookEvent {
    /// After the session is built, before the first prompt.
    SessionStart,
    /// Before a prompt is sent.
    UserPrompt,
    /// Before a tool call runs.
    PreTool,
    /// After a tool call completed.
    PostTool,
    /// When the model ends a turn.
    TurnEnd,
    /// Before history is compacted.
    PreCompact,
    /// When the session wants the user's attention.
    Notification,
    /// On the way out of a session.
    SessionEnd,
}

impl HookEvent {
    /// The snake case name used in configuration and payloads.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::SessionStart => "session_start",
            Self::UserPrompt => "user_prompt",
            Self::PreTool => "pre_tool",
            Self::PostTool => "post_tool",
            Self::TurnEnd => "turn_end",
            Self::PreCompact => "pre_compact",
            Self::Notification => "notification",
            Self::SessionEnd => "session_end",
        }
    }
}

/// What a failing hook means.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OnError {
    /// The guarded action is refused.
    Deny,
    /// The hook has no effect.
    Allow,
}

/// One configured hook.
#[derive(Clone, PartialEq, Eq, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Hook {
    /// Point of the session the hook runs at.
    pub event: HookEvent,
    /// Name reported with a decision or failure.
    pub name: String,
    /// Explicit program and arguments, without implicit shell interpretation.
    pub argv: Vec<String>,
    /// Deadline in milliseconds, from 1 to 60,000.
    #[serde(default = "default_hook_timeout")]
    pub timeout_ms: u64,
    /// What a failure means; see `Hook::on_error`.
    #[serde(default)]
    pub on_error: Option<OnError>,
    /// Tool names this hook applies to (pre_tool and post_tool only); absent means all.
    #[serde(default)]
    pub tools: Option<Vec<String>>,
    /// Set for hooks read from a project file.
    #[serde(skip)]
    pub project: bool,
    /// Set for hooks converted from `pre_tool_hook` or `post_tool_hook`.
    #[serde(skip)]
    pub legacy: bool,
}

impl Hook {
    /// The configured failure meaning, else deny for `pre_tool` and `user_prompt`.
    #[must_use]
    pub fn on_error(&self) -> OnError {
        self.on_error.unwrap_or(match self.event {
            HookEvent::PreTool | HookEvent::UserPrompt => OnError::Deny,
            _ => OnError::Allow,
        })
    }

    /// Whether the hook applies to a call of `tool`.
    #[must_use]
    pub fn applies_to(&self, tool: &str) -> bool {
        self.tools
            .as_ref()
            .is_none_or(|tools| tools.iter().any(|name| name == tool))
    }

    fn validation_error(&self) -> Option<&'static str> {
        if self.name.trim().is_empty() {
            Some("a hook needs a nonempty `name`")
        } else if self
            .argv
            .first()
            .is_none_or(|program| program.trim().is_empty())
        {
            Some("a hook needs a nonempty `argv` program")
        } else if !(1..=60_000).contains(&self.timeout_ms) {
            Some("`timeout_ms` must be from 1 to 60000")
        } else if self.tools.is_some()
            && !matches!(self.event, HookEvent::PreTool | HookEvent::PostTool)
        {
            Some("`tools` applies only to pre_tool and post_tool hooks")
        } else {
            None
        }
    }
}

impl From<&PreToolHook> for Hook {
    fn from(hook: &PreToolHook) -> Self {
        Self {
            event: HookEvent::PreTool,
            name: hook.name.clone(),
            argv: hook.argv.clone(),
            timeout_ms: hook.timeout_ms,
            on_error: Some(OnError::Deny),
            tools: None,
            project: false,
            legacy: true,
        }
    }
}

impl From<&PostToolHook> for Hook {
    fn from(hook: &PostToolHook) -> Self {
        Self {
            event: HookEvent::PostTool,
            name: hook.name.clone(),
            argv: hook.argv.clone(),
            timeout_ms: hook.timeout_ms,
            on_error: Some(OnError::Allow),
            tools: None,
            project: false,
            legacy: true,
        }
    }
}

/// A user configuration file as parsed.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UserConfig {
    /// Pre-tool veto command. Only the user configuration may set this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_tool_hook: Option<PreToolHook>,
    /// Post-tool result command. Only the user configuration may set this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_tool_hook: Option<PostToolHook>,
    /// Programs run at points of a session; see the hooks section of the README.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hooks: Option<Vec<Hook>>,

    /// Active provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<Provider>,

    /// Whether provider requests are refused, web backends disabled, remote MCP
    /// checks skipped and sandboxed shell networking denied. Local MCP children
    /// and unsandboxed shell fallback require separate network isolation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offline: Option<bool>,

    /// Whether the web tools may reach the network.
    ///
    /// On by default: `web_search` runs without asking and `web_fetch` asks
    /// before it reaches a new domain. Set `web_tools = false` or
    /// `RUNE_WEB_TOOLS=false` to withdraw both. `offline = true` disables both
    /// web backends and overrules this setting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_tools: Option<bool>,

    /// Which file-edit tool models are offered: `auto` (the one the model
    /// family is trained on), `replace` (`edit_file`) or `patch`
    /// (`apply_patch`). An interactive session keeps the choice made at its
    /// start, also after `/model`, so the request prefix stays stable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edit_tool: Option<EditToolSetting>,

    /// How MCP tools are offered: `auto` (advertised while their combined
    /// schemas are small, otherwise found by search), `eager` or `deferred`.
    /// Decided once when a session starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_tools: Option<McpTools>,

    /// MCP servers connected in every workspace, keyed by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_servers: Option<SortedMap<String, UserMcpServer>>,

    /// Command tools offered in every workspace, keyed by name: programs that
    /// read JSON arguments on stdin and print their result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<SortedMap<String, toml::Value>>,

    /// Whether sandboxed shell commands may use the network. Off by default; offline mode overrules it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell_network: Option<bool>,

    /// The only hosts sandboxed commands may reach while `shell_network` is off: names, `*.` and a name, addresses, each with or without a port, and npm, cargo, pip and go for their registries. An empty list has every host asked about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_hosts: Option<Vec<String>>,

    /// Which sandbox holds commands: auto (the system's own on macOS and Linux, none on Windows) or windows (the process container of a recent Windows 11; a command it cannot hold is refused).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<String>,

    /// Directories commands may write besides the workspace, replacing the default cache list; an empty list allows none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_cache_roots: Option<Vec<String>>,

    /// Files and folders that are private besides the built-in list of credential locations: paths under ~, absolute, or in the project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_files: Option<Vec<String>>,

    /// Whether secrets are replaced by a mark in what is sent to a model and in the session log. On by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mask_secrets: Option<bool>,

    /// Service sockets sandboxed commands on Linux may reach after all, such as /run/docker.sock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_expose: Option<Vec<String>>,

    /// Run commands without a sandbox when no sandbox backend works on this machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_unsandboxed: Option<bool>,

    /// Model per provider, either a bare identifier or a table describing it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models: Option<SortedMap<String, ModelEntry>>,

    /// Per-provider settings, keyed by provider name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub providers: Option<SortedMap<String, ProviderEntry>>,

    /// Endpoint for the active provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,

    /// Environment variable holding the credential, if not the platform default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,

    /// Connect to a loopback model endpoint without resolving a credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anonymous: Option<bool>,

    /// Effective permission mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<PermissionMode>,

    /// Reasoning effort.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,

    /// Sampling temperature, 0 to 2, sent to models that accept one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,

    /// Whether fast mode is requested where supported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fast_mode: Option<bool>,

    /// Theme name or a light or dark pin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,

    /// Color depth: `auto`, `truecolor`, `256`, `16`, or `none`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,

    /// Spinner motion: `full` or `reduced`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub motion: Option<String>,

    /// How reasoning is shown: `collapsed`, `tail` or `full`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    /// Whether file targets are written as terminal hyperlinks: `auto`, `on`, or `off`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hyperlinks: Option<String>,
    /// How the user is told a turn ended or input is needed while the
    /// terminal is unfocused: `auto`, `bell`, or `off`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify: Option<String>,

    /// Whether the window title shows the session and its state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_title: Option<bool>,
    /// Whether the terminal and a program around it are told what a session does.
    pub terminal_status: Option<bool>,

    /// Status row fields to show, highest priority first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub statusline: Option<Vec<String>>,

    /// Whether terminal decorations use only ASCII.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ascii: Option<bool>,

    /// Whether a newer release is looked for, and installed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_upgrade: Option<AutoUpgrade>,

    /// Whether tool call groups are collapsed in the transcript.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collapse_tool_calls: Option<bool>,

    /// Whether a session opens with the version line and a tip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub banner: Option<bool>,

    /// Columns an East Asian ambiguous character occupies, 1 or 2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ambiguous_width: Option<i64>,

    /// Whether session titles are generated from the first prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_titles: Option<bool>,

    /// Whether each turn snapshots the workspace so changes, including those made by
    /// commands, can be undone. Interactive sessions only; rune ask takes --checkpoints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoints: Option<bool>,

    /// Whether project context is loaded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<bool>,

    /// Additional workspace roots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub additional_directories: Option<Vec<Utf8PathBuf>>,

    /// Limit overrides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<SortedMap<String, Budget>>,

    /// Permission rules.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission: Option<PermissionTable>,

    /// Image analysis model on the active provider and endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vision_model: Option<String>,

    /// Model used for automatic permission review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_model: Option<String>,
    /// Model that summarizes a conversation too large for its own model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_model: Option<String>,
    /// Model subagents run on, as `model` or `provider::model`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_model: Option<String>,
    /// Reasoning effort of subagents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_effort: Option<Effort>,
    /// Model a session plans on, as `model` or `provider::model`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_model: Option<String>,
    /// Keep Claude's prompt cache warm while idle (up to 27 minutes; costs a
    /// cache read each 4.5 minutes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_warming: Option<bool>,

    /// Whether the published model catalog (prices and context windows) is
    /// downloaded when Rune needs it: in the background when the cached copy
    /// is a day old, and when nothing is cached. On by default; `false` keeps
    /// whatever is cached, and only `rune models --refresh` downloads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_catalog: Option<bool>,

    /// Preferred upstream providers, in order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_order: Option<Vec<String>>,

    /// Whether to restrict requests to the listed providers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_strict: Option<bool>,

    /// Extra variables passed to shell commands: exact names, PREFIX_* patterns, or * for the whole environment. Names containing KEY, TOKEN, SECRET, PASSWORD, PASSWD or CREDENTIAL pass only when listed exactly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell_env: Option<Vec<String>>,

    /// The shell commands run in on Windows: auto (bash when Git for Windows is installed, else PowerShell), powershell, cmd, or an absolute path to a shell program.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,

    /// Models the model key steps through in a session, in order. Empty means the models used most recently.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_cycle: Option<Vec<String>>,
}

/// Longest MCP server name, in bytes.
pub const MAX_MCP_SERVER_NAME_BYTES: usize = 32;

/// One MCP server declared in the user configuration.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct UserMcpServer {
    /// Program and arguments of a stdio server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    /// Endpoint of a Streamable HTTP server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Variables for a stdio server; values may use `${VAR}` and `${VAR:-default}`.
    #[serde(default)]
    pub env: SortedMap<String, String>,
    /// Headers for an HTTP server; values may use `${VAR}` and `${VAR:-default}`.
    #[serde(default)]
    pub headers: SortedMap<String, String>,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default)]
    pub required: bool,
    /// Tool names to expose; absent exposes every tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_scope: Option<String>,
}

const fn yes() -> bool {
    true
}

impl UserMcpServer {
    /// Why the declaration named `name` cannot be used, if it cannot.
    #[must_use]
    pub fn validation_error(&self, name: &str) -> Option<String> {
        if self.command.is_some() == self.url.is_some() {
            return Some(format!("mcp server {name}: set command or url, not both"));
        }
        if name.is_empty()
            || name.len() > MAX_MCP_SERVER_NAME_BYTES
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        {
            return Some(format!(
                "mcp server {name}: a name has 1 to {MAX_MCP_SERVER_NAME_BYTES} letters, digits, `_` or `-`"
            ));
        }
        None
    }
}

/// One `[providers.<name>]` table as written.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderEntry {
    /// Request shape settings that replace the built-in ones for this provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compat: Option<SortedMap<String, toml::Value>>,
    /// Time to wait for the first byte of a reply, in milliseconds, over the
    /// `provider_head_timeout_ms` limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_timeout_ms: Option<u64>,
    /// Headers added to every request to this provider, after the ones it requires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<SortedMap<String, String>>,
    /// The private address the user agreed to reach over plain HTTP, where the
    /// key and the code travel unencrypted. No other address is meant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plain_http: Option<String>,
    /// What the providers behind a gateway may do with a request: `any`,
    /// `no-training` or `no-retention`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_policy: Option<String>,
}

/// The resolved settings of one provider.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct ProviderSettings {
    /// Request shape settings by name, each value as written.
    pub compat: SortedMap<String, String>,
    /// Time to wait for the first byte of a reply, in milliseconds.
    pub head_timeout_ms: Option<u64>,
    /// Headers added to every request, in name order.
    pub headers: Vec<(String, String)>,
    /// The private address that may be reached over plain HTTP.
    pub plain_http: Option<String>,
    /// What the providers behind a gateway may do with a request, as written.
    pub data_policy: Option<String>,
}

impl ProviderSettings {
    /// What an account goes by: its own table, when this is it, over the
    /// `shared` one of its provider.
    ///
    /// What was said about one account alone stays with it: the address it may
    /// reach over plain HTTP, and the headers that say who is asking.
    fn for_account(&self, own: bool, shared: Option<&Self>) -> Self {
        let mut found = if own { self.clone() } else { Self::default() };
        let Some(shared) = shared.or((!own).then_some(self)) else {
            return found;
        };
        for (key, value) in &shared.compat {
            let entry = found.compat.entry(key.clone());
            entry.or_insert_with(|| value.clone());
        }
        found.head_timeout_ms = found.head_timeout_ms.or(shared.head_timeout_ms);
        found.data_policy = found.data_policy.or_else(|| shared.data_policy.clone());
        let mut headers: Vec<_> = shared
            .headers
            .iter()
            .filter(|(name, _)| {
                !names_account(name)
                    && !found
                        .headers
                        .iter()
                        .any(|(own, _)| own.eq_ignore_ascii_case(name))
            })
            .cloned()
            .collect();
        headers.append(&mut found.headers);
        found.headers = headers;
        found
    }
}

/// Whether a header says who is asking or who pays, such as a key, an
/// organization or a project.
fn names_account(header: &str) -> bool {
    let header = header.to_ascii_lowercase();
    [
        "auth", "key", "token", "secret", "cookie", "org", "project", "account", "user-id",
    ]
    .iter()
    .any(|part| header.contains(part))
}

/// A diagnostic produced while loading configuration.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Diagnostic {
    /// Layer the diagnostic applies to.
    pub layer: Layer,
    /// Path of the file, when the diagnostic concerns a file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<Utf8PathBuf>,
    /// Stable code.
    pub code: ErrorCode,
    /// Key at fault, when one applies.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Human-readable explanation.
    pub message: String,
    /// Repair hint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

impl Diagnostic {
    fn new(layer: Layer, code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            layer,
            path: None,
            code,
            key: None,
            message: message.into(),
            hint: None,
        }
    }

    fn with_key(mut self, key: impl Into<String>) -> Self {
        self.key = Some(key.into());
        self
    }

    fn with_path(mut self, path: &Utf8Path) -> Self {
        self.path = Some(path.to_owned());
        self
    }

    fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }
}

/// Where each effective value came from.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MergeReport {
    /// Layer supplying each key, keyed by configuration key.
    pub sources: SortedMap<String, Layer>,
}

impl MergeReport {
    /// Records that a key came from a layer.
    pub fn record(&mut self, key: impl Into<String>, layer: Layer) {
        self.sources.insert(key.into(), layer);
    }

    /// Returns the layer for a key, defaulting to the compiled default.
    #[must_use]
    pub fn source(&self, key: &str) -> Layer {
        self.sources.get(key).copied().unwrap_or(Layer::Default)
    }
}

/// Fully resolved configuration.
#[derive(Clone, Debug)]
pub struct Settings {
    /// User-authorized pre-tool veto command, absent by default.
    pub pre_tool_hook: Option<PreToolHook>,
    /// User-authorized post-tool result command, absent by default.
    pub post_tool_hook: Option<PostToolHook>,
    /// Every valid hook: the legacy pre-tool and post-tool hooks first, then `[[hooks]]`.
    pub hooks: Vec<Hook>,
    /// Active provider.
    pub provider: Provider,
    /// Effective model identifier for the active provider.
    pub model: String,
    /// User-configured models retained for environment and command-line provider selection.
    pub configured_models: SortedMap<String, ModelEntry>,
    /// Per-provider settings from the user configuration, keyed by provider name.
    pub providers: SortedMap<String, ProviderSettings>,
    /// Whether the web tools may reach the network.
    pub web_tools: bool,
    /// Which file-edit tool models are offered.
    pub edit_tool: EditToolSetting,
    /// How MCP tools are offered.
    pub mcp_tools: McpTools,
    /// Valid MCP servers from the user configuration.
    pub mcp_servers: SortedMap<String, UserMcpServer>,
    /// Command tool definitions from the user configuration, as written; the
    /// tools crate checks each one.
    pub command_tools: SortedMap<String, toml::Value>,
    /// Command tools that only read, allowed without asking like the built-in
    /// readers. Filled by the host after it loads command tools, never from a
    /// file.
    pub read_only_tools: Vec<String>,
    /// Switches for behaviour under measurement, from `RUNE_EXPERIMENT`.
    pub experiments: crate::experiment::Experiments,
    /// Whether sandboxed shell commands may use the network.
    pub shell_network: bool,
    /// The hosts sandboxed commands may reach without it, when the user named
    /// any, as written.
    pub network_hosts: Option<Vec<String>>,
    /// The hosts the project file asks for, which grants none.
    pub project_network_hosts: Vec<String>,
    /// The connection the project asks to be worked on with, as it is written.
    pub project_account: Option<String>,
    /// Whether the environment chose another provider or account than the file,
    /// whose address and key variable still have to be found.
    pub other_provider: bool,
    /// What a session says of these settings when it starts.
    pub notices: Vec<String>,
    /// Which sandbox holds commands, as the `sandbox` setting names it.
    pub sandbox: String,
    /// The configured cache directory list, replacing the defaults when set.
    pub sandbox_cache_roots: Option<Vec<String>>,
    /// The user's additions to the list of private files.
    pub private_files: Vec<String>,
    /// Whether secrets are replaced by a mark before they leave.
    pub mask_secrets: bool,
    /// Service sockets the sandbox leaves reachable.
    pub sandbox_expose: Vec<String>,
    /// Input capacity the configured model accepts, when one is declared.
    ///
    /// Held here rather than looked up at the point it is needed, because the
    /// only place that knows it is the configuration file, and the session that
    /// budgets against it has no access to the raw file.
    pub context_window: Option<u64>,
    /// `RUNE_CONTEXT_WINDOW`: a window that wins over every other source.
    pub context_window_override: Option<u64>,
    /// `RUNE_MAX_OUTPUT_TOKENS`: an output ceiling that wins over every other source.
    pub max_output_override: Option<u64>,
    /// Endpoint base URL.
    pub base_url: Option<String>,
    /// Environment variable holding the credential.
    pub api_key_env: Option<String>,
    /// Whether the loopback model endpoint is explicitly anonymous.
    pub anonymous: bool,
    /// Effective permission mode.
    pub permission_mode: PermissionMode,
    /// Whether a command may run without a sandbox.
    ///
    /// Off by default, except on Windows, which has no backend: there commands
    /// run under the permission mode alone unless the user file turns it off. A
    /// host with no usable backend refuses commands rather than running them
    /// unrestricted, so turning this off removes the only way to run anything
    /// on such a host.
    pub allow_unsandboxed: bool,
    /// Reasoning effort.
    pub effort: Effort,
    /// Sampling temperature chosen by the user, over the model's default.
    pub temperature: Option<f64>,
    /// Whether fast mode is requested.
    pub fast_mode: bool,
    /// Theme selection.
    pub theme: Option<String>,
    /// Color depth, `auto` to detect it from the terminal.
    pub color: String,
    /// Spinner motion, `full` or `reduced`.
    pub motion: String,
    /// How reasoning is shown, `collapsed`, `tail` or `full`.
    pub reasoning: String,
    /// Terminal hyperlinks, `auto`, `on`, or `off`.
    pub hyperlinks: String,
    /// Notifications while unfocused, `auto`, `bell`, or `off`.
    pub notify: String,
    /// Whether the window title shows the session and its state.
    pub terminal_title: bool,
    /// Whether the terminal and a program around it are told what a session does.
    pub terminal_status: bool,
    /// Status row fields to show, highest priority first.
    pub statusline: Vec<String>,
    /// Whether terminal decorations use only ASCII.
    pub ascii: bool,
    /// Whether a newer release is looked for, and installed.
    pub auto_upgrade: AutoUpgrade,
    /// Whether provider requests are refused, web backends disabled, remote MCP
    /// checks skipped and sandboxed shell networking denied. This is not a
    /// process-wide network filter; hosts must enforce each path's policy.
    pub offline: bool,
    /// Whether tool call groups are collapsed.
    pub collapse_tool_calls: bool,
    /// Whether a session opens with the version line and a tip.
    pub banner: bool,
    /// Columns an East Asian ambiguous character occupies, 1 or 2.
    pub ambiguous_width: u8,
    /// Whether session titles are generated.
    pub session_titles: bool,
    /// Whether each turn snapshots the workspace.
    pub checkpoints: bool,
    /// Whether project context is loaded.
    pub context: bool,
    /// Additional workspace roots.
    pub additional_directories: Vec<Utf8PathBuf>,
    /// Effective limits.
    pub limits: BudgetSet,
    /// Preferred upstream providers.
    pub provider_order: Vec<String>,
    /// Whether to restrict requests to the listed providers.
    pub provider_strict: bool,
    /// Extra variables passed to shell commands, by name or pattern.
    pub shell_env: Vec<String>,
    /// The shell commands run in on Windows, as the `shell` setting names it.
    pub shell: String,
    /// Models the model key steps through; empty means the recent ones.
    pub model_cycle: Vec<String>,
    /// Image analysis model on the active provider and endpoint.
    pub vision_model: Option<String>,
    /// Model used for automatic permission review.
    pub review_model: Option<String>,
    /// Model that summarizes a conversation too large for its own model.
    pub compaction_model: Option<String>,
    /// Model subagents run on, as `model` or `provider::model`.
    pub child_model: Option<String>,
    /// Reasoning effort of subagents, when it is not the session's.
    pub child_effort: Option<Effort>,
    /// Model a session plans on, as `model` or `provider::model`.
    pub plan_model: Option<String>,
    /// Whether an idle Claude session keeps its prompt cache warm.
    pub cache_warming: bool,
    /// Whether the model catalog is refreshed in the background.
    pub model_catalog: bool,
    /// Directory provider requests and responses are traced to, when set.
    pub trace_dir: Option<Utf8PathBuf>,
    /// Permission rules from the user file, in file order.
    pub user_rules: Vec<ConfiguredRule>,
    /// Permission rules from the project file, in file order.
    pub project_rules: Vec<ConfiguredRule>,
    /// The file the user layer was read from.
    pub user_config_path: Option<Utf8PathBuf>,
    /// The canonical workspace the project file belongs to.
    pub workspace: Option<Utf8PathBuf>,
    /// Whether the user approved the project file's `allow` rules.
    pub project_allow_approved: bool,
    /// The agent profile chosen for this process, whose tool allow list and
    /// instructions the session applies. Never read from a file layer.
    pub agent: Option<crate::agent_profile::AgentProfile>,
    /// Where each value came from.
    pub sources: MergeReport,
    /// Diagnostics produced while loading.
    pub diagnostics: Vec<Diagnostic>,
}

/// Bytes of one tool result or command output kept under `output_cap=on`.
pub const EXPERIMENT_OUTPUT_CAP_BYTES: u64 = 8 * 1024;

impl Settings {
    /// Applies the limit changes an experiment makes, below any limit that was
    /// set explicitly, so a configured value always wins over the experiment.
    pub fn apply_experiment_limits(&mut self) {
        if !self.experiments.output_cap {
            return;
        }
        for name in [LimitName::MaxToolResultBytes, LimitName::CommandOutputBytes] {
            if self.limits.source(name).is_none() {
                // The experiment comes from an environment variable, so that is
                // the layer the value is reported under.
                let _ = self.limits.set(
                    name,
                    Budget::Bounded(EXPERIMENT_OUTPUT_CAP_BYTES),
                    Layer::Environment,
                );
            }
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            provider: Provider::default(),
            model: String::new(),
            configured_models: SortedMap::new(),
            providers: SortedMap::new(),
            pre_tool_hook: None,
            post_tool_hook: None,
            hooks: Vec::new(),
            web_tools: true,
            edit_tool: EditToolSetting::Auto,
            mcp_tools: McpTools::Auto,
            mcp_servers: SortedMap::new(),
            command_tools: SortedMap::new(),
            read_only_tools: Vec::new(),
            experiments: crate::experiment::Experiments::default(),
            shell_network: false,
            network_hosts: None,
            project_network_hosts: Vec::new(),
            project_account: None,
            other_provider: false,
            notices: Vec::new(),
            sandbox: "auto".to_owned(),
            sandbox_cache_roots: None,
            private_files: Vec::new(),
            mask_secrets: true,
            sandbox_expose: Vec::new(),
            context_window: None,
            context_window_override: None,
            max_output_override: None,
            base_url: None,
            api_key_env: None,
            anonymous: false,
            permission_mode: PermissionMode::default(),
            allow_unsandboxed: cfg!(windows),
            effort: Effort::default(),
            temperature: None,
            fast_mode: false,
            theme: None,
            color: COLOR_VALUES[0].to_owned(),
            motion: MOTION_VALUES[0].to_owned(),
            reasoning: REASONING_VALUES[0].to_owned(),
            hyperlinks: HYPERLINK_VALUES[0].to_owned(),
            notify: NOTIFY_VALUES[0].to_owned(),
            terminal_title: true,
            terminal_status: true,
            // The folder and the session are named elsewhere.
            statusline: STATUSLINE_FIELDS
                .into_iter()
                .filter(|field| !matches!(*field, "workspace" | "session"))
                .map(str::to_owned)
                .collect(),
            ascii: false,
            auto_upgrade: AutoUpgrade::Notify,
            offline: false,
            collapse_tool_calls: true,
            banner: true,
            ambiguous_width: 1,
            session_titles: true,
            checkpoints: true,
            context: true,
            additional_directories: Vec::new(),
            limits: BudgetSet::new(),
            provider_order: Vec::new(),
            provider_strict: false,
            shell_env: Vec::new(),
            shell: "auto".to_owned(),
            model_cycle: Vec::new(),
            vision_model: None,
            review_model: None,
            compaction_model: None,
            child_model: None,
            child_effort: None,
            plan_model: None,
            cache_warming: false,
            model_catalog: true,
            trace_dir: None,
            user_rules: Vec::new(),
            project_rules: Vec::new(),
            user_config_path: None,
            workspace: None,
            project_allow_approved: false,
            agent: None,
            sources: MergeReport::default(),
            diagnostics: Vec::new(),
        }
    }
}

impl Settings {
    /// Selects a provider with the model and window declared for it. What was
    /// said of the one before goes, and with `whole` its address and key too.
    pub fn go_to(&mut self, provider: Provider, layer: Layer, whole: bool) {
        if self.provider != provider {
            self.model.clear();
            self.context_window = None;
            let mut gone = &["model", "context_window"][..];
            if whole {
                self.base_url = None;
                self.api_key_env = None;
                self.anonymous = false;
                gone = &[
                    "model",
                    "context_window",
                    "base_url",
                    "api_key_env",
                    "anonymous",
                ];
            }
            for key in gone {
                self.sources.sources.remove(*key);
            }
            if let Some(model) = configured_model(&self.configured_models, &provider) {
                model.id().clone_into(&mut self.model);
                self.sources.record("model", Layer::User);
                self.context_window = model.context_window();
                if self.context_window.is_some() {
                    self.sources.record("context_window", Layer::User);
                }
            }
        }
        self.provider = provider;
        self.sources.record("provider", layer);
    }

    /// Returns the largest answer declared for the active model, if any.
    #[must_use]
    pub fn model_output_limit(&self) -> Option<u64> {
        self.configured_models
            .values()
            .filter(|entry| entry.id() == self.model)
            .find_map(ModelEntry::max_output_tokens)
    }

    /// Returns the prices declared for the selected model, when any are.
    #[must_use]
    pub fn model_prices(&self) -> Option<ModelPrices> {
        self.prices_declared_for(&self.model)
    }

    /// Returns the prices declared for a model, when any are.
    #[must_use]
    pub fn prices_declared_for(&self, model: &str) -> Option<ModelPrices> {
        self.configured_models
            .values()
            .filter(|entry| entry.id() == model)
            .find_map(ModelEntry::prices)
    }

    /// Returns the active provider's settings and the name they are stored under.
    ///
    /// The provider's own name is looked up first, then `canonical`, the
    /// preset name it is an alias of, so `[providers.zai]` also applies when
    /// the provider is written `glm`.
    ///
    /// A named account has the settings of its provider too, under its own.
    #[must_use]
    pub fn provider_settings(&self, canonical: &str) -> Option<(&str, Cow<'_, ProviderSettings>)> {
        let own = self.provider.as_str();
        let (name, entry) = [own, canonical]
            .into_iter()
            .find_map(|name| self.providers.get_key_value(name))?;
        let entry = if is_account(own) {
            let shared = self.providers.get(canonical).filter(|_| name == own);
            Cow::Owned(entry.for_account(name == own, shared))
        } else {
            Cow::Borrowed(entry)
        };
        Some((name.as_str(), entry))
    }

    /// Returns true when any layer produced a diagnostic.
    #[must_use]
    pub fn has_diagnostics(&self) -> bool {
        !self.diagnostics.is_empty()
    }

    /// Returns the layer that supplied a key.
    #[must_use]
    pub fn source_of(&self, key: &str) -> Layer {
        self.sources.source(key)
    }

    /// Returns an error when a model request could not be built.
    ///
    /// Checked before any network call so the failure is immediate and names
    /// exactly what is missing, rather than surfacing as a transport error.
    pub fn require_model(&self) -> Result<()> {
        self.require_provider()?;
        if self.model.trim().is_empty() {
            return Err(RuneError::new(
                ErrorCode::InvalidConfiguration,
                format!("no model is selected for provider `{}`", self.provider),
            )
            .with_hint(format!(
                "`rune connect {}` chooses one, or pass `--model <id>`",
                self.provider
            )));
        }
        Ok(())
    }

    /// Refuses a run with no provider connected.
    ///
    /// Split from [`Settings::require_model`] because a session with a terminal
    /// can ask for a model before its first turn, while a caller that cannot be
    /// asked still has to refuse rather than send an empty identifier.
    pub fn require_provider(&self) -> Result<()> {
        self.require_valid_user_config()?;
        if !self.provider.is_configured() {
            return Err(unconfigured_provider_error());
        }
        Ok(())
    }

    /// Surfaces a rejected user layer before a command relies on its provider.
    pub fn require_valid_user_config(&self) -> Result<()> {
        // A diagnostic naming a key cost only that key; the rest of the file loaded.
        if let Some(diagnostic) = self.diagnostics.iter().find(|diagnostic| {
            diagnostic.layer == Layer::User
                && diagnostic.code == ErrorCode::InvalidConfiguration
                && diagnostic.key.is_none()
        }) {
            let location = diagnostic.path.as_ref().map_or_else(
                || "user configuration".to_owned(),
                |path| format!("user configuration `{path}`"),
            );
            return Err(RuneError::new(
                ErrorCode::InvalidConfiguration,
                format!("{location} failed to load: {}", diagnostic.message),
            )
            .with_hint(
                "run `rune doctor` for the configuration diagnostic, then repair the user config",
            ));
        }
        Ok(())
    }

    /// Returns whether a model has been selected.
    #[must_use]
    pub fn has_model(&self) -> bool {
        !self.model.trim().is_empty()
    }

    /// Returns every key with its effective value and source, for `--explain`.
    #[must_use]
    pub fn explain(&self) -> Vec<Explained> {
        let rows = vec![
            ("provider", self.provider.to_string()),
            ("model", self.model.clone()),
            (
                "context_window",
                self.context_window
                    .unwrap_or(DEFAULT_CONTEXT_WINDOW)
                    .to_string(),
            ),
            (
                "base_url",
                self.base_url
                    .clone()
                    .unwrap_or_else(|| "default".to_owned()),
            ),
            (
                "api_key_env",
                self.api_key_env
                    .clone()
                    .unwrap_or_else(|| "default".to_owned()),
            ),
            ("permission_mode", self.permission_mode.to_string()),
            ("anonymous", self.anonymous.to_string()),
            ("offline", self.offline.to_string()),
            ("effort", self.effort.to_string()),
            (
                "temperature",
                self.temperature
                    .map_or_else(|| "model default".to_owned(), |value| value.to_string()),
            ),
            ("fast_mode", self.fast_mode.to_string()),
            (
                "theme",
                self.theme.clone().unwrap_or_else(|| "auto".to_owned()),
            ),
            ("color", self.color.clone()),
            ("motion", self.motion.clone()),
            ("reasoning", self.reasoning.clone()),
            ("hyperlinks", self.hyperlinks.clone()),
            ("notify", self.notify.clone()),
            ("terminal_title", self.terminal_title.to_string()),
            ("terminal_status", self.terminal_status.to_string()),
            ("statusline", listed(&self.statusline)),
            ("ascii", self.ascii.to_string()),
            ("web_tools", self.web_tools.to_string()),
            ("edit_tool", self.edit_tool.to_string()),
            (
                "mcp_tools",
                match self.mcp_tools {
                    McpTools::Auto => "auto",
                    McpTools::Eager => "eager",
                    McpTools::Deferred => "deferred",
                }
                .to_owned(),
            ),
            ("shell_network", self.shell_network.to_string()),
            (
                "network_hosts",
                self.network_hosts
                    .as_ref()
                    .map_or_else(|| "off".to_owned(), |hosts| listed(hosts)),
            ),
            ("sandbox", self.sandbox.clone()),
            ("allow_unsandboxed", self.allow_unsandboxed.to_string()),
            (
                "sandbox_cache_roots",
                self.sandbox_cache_roots
                    .as_ref()
                    .map_or_else(|| "default".to_owned(), |roots| listed(roots)),
            ),
            ("private_files", listed(&self.private_files)),
            ("mask_secrets", self.mask_secrets.to_string()),
            ("sandbox_expose", listed(&self.sandbox_expose)),
            (
                "post_tool_hook",
                self.post_tool_hook
                    .as_ref()
                    .map_or_else(|| "disabled".to_owned(), |hook| hook.name.clone()),
            ),
            (
                "pre_tool_hook",
                self.pre_tool_hook
                    .as_ref()
                    .map_or_else(|| "disabled".to_owned(), |hook| hook.name.clone()),
            ),
            (
                "hooks",
                if self.hooks.is_empty() {
                    "none".to_owned()
                } else {
                    format!("{} configured", self.hooks.len())
                },
            ),
            (
                "mcp_servers",
                listed(&self.mcp_servers.keys().cloned().collect::<Vec<_>>()),
            ),
            (
                "tools",
                listed(&self.command_tools.keys().cloned().collect::<Vec<_>>()),
            ),
            (
                "vision_model",
                self.vision_model
                    .clone()
                    .unwrap_or_else(|| "unavailable".to_owned()),
            ),
            (
                "review_model",
                self.review_model
                    .clone()
                    .unwrap_or_else(|| "default".to_owned()),
            ),
            (
                "compaction_model",
                self.compaction_model
                    .clone()
                    .unwrap_or_else(|| "default".to_owned()),
            ),
            (
                "child_model",
                self.child_model
                    .clone()
                    .unwrap_or_else(|| "default".to_owned()),
            ),
            (
                "child_effort",
                self.child_effort
                    .map_or_else(|| "default".to_owned(), |effort| effort.to_string()),
            ),
            (
                "plan_model",
                self.plan_model
                    .clone()
                    .unwrap_or_else(|| "default".to_owned()),
            ),
            ("auto_upgrade", self.auto_upgrade.as_str().to_owned()),
            ("collapse_tool_calls", self.collapse_tool_calls.to_string()),
            ("banner", self.banner.to_string()),
            ("ambiguous_width", self.ambiguous_width.to_string()),
            ("session_titles", self.session_titles.to_string()),
            ("checkpoints", self.checkpoints.to_string()),
            ("cache_warming", self.cache_warming.to_string()),
            ("model_catalog", self.model_catalog.to_string()),
            ("context", self.context.to_string()),
            (
                "additional_directories",
                listed(
                    &self
                        .additional_directories
                        .iter()
                        .map(|path| path.as_str().to_owned())
                        .collect::<Vec<_>>(),
                ),
            ),
            ("provider_order", listed(&self.provider_order)),
            ("provider_strict", self.provider_strict.to_string()),
            ("shell_env", listed(&self.shell_env)),
            ("shell", self.shell.clone()),
            ("model_cycle", listed(&self.model_cycle)),
        ];

        let mut out: Vec<Explained> = rows
            .into_iter()
            .map(|(key, value)| Explained {
                key: key.to_owned(),
                value,
                source: self.sources.source(key),
                help: setting_help(key),
            })
            .collect();

        for name in LimitName::all() {
            out.push(Explained {
                key: name.as_str().to_owned(),
                value: self.limits.get(*name).to_string(),
                source: self.limits.source(*name).unwrap_or(Layer::Default),
                help: name.description(),
            });
        }

        out
    }
}

/// One row of `rune config --explain`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Explained {
    /// Configuration key.
    pub key: String,
    /// Effective value, rendered for display.
    pub value: String,
    /// Layer that supplied it.
    pub source: Layer,
    /// One line describing the setting.
    #[serde(skip_deserializing)]
    pub help: &'static str,
}

/// Renders a list for `--explain`: `none` when empty, else comma separated.
fn listed(items: &[String]) -> String {
    if items.is_empty() {
        "none".to_owned()
    } else {
        items.join(",")
    }
}

/// Environment overrides read for this process.
#[derive(Clone, Debug, Default)]
pub struct EnvironmentOverrides {
    /// Provider selection.
    pub provider: Option<String>,
    /// Model selection.
    pub model: Option<String>,
    /// Endpoint base URL.
    pub base_url: Option<String>,
    /// Credential environment variable.
    pub api_key_env: Option<String>,
    /// Permission mode.
    pub permission_mode: Option<String>,
    /// Reasoning effort.
    pub effort: Option<String>,
    /// `RUNE_TEMPERATURE`, as written.
    pub temperature: Option<String>,
    /// Fast mode.
    pub fast_mode: Option<bool>,
    /// Theme.
    pub theme: Option<String>,
    /// ASCII terminal decorations.
    pub ascii: Option<bool>,
    /// Automatic updates.
    pub auto_upgrade: Option<AutoUpgrade>,
    /// Additional directories.
    pub additional_directories: Vec<Utf8PathBuf>,
    /// Limit overrides in `name=value` form.
    pub limits: Vec<String>,
    /// Provider order.
    pub provider_order: Option<String>,
    /// Whether to restrict to the listed providers.
    pub provider_strict: Option<bool>,
    /// `RUNE_SHELL_ENV`: variables passed to shell commands, comma separated.
    pub shell_env: Option<String>,
    /// `RUNE_SHELL`: the shell commands run in on Windows.
    pub shell: Option<String>,
    /// Review model.
    pub review_model: Option<String>,
    /// `RUNE_COMPACTION_MODEL`: model for a standalone summary.
    pub compaction_model: Option<String>,
    /// `RUNE_CHILD_MODEL`: model for subagents.
    pub child_model: Option<String>,
    /// `RUNE_CHILD_EFFORT`, as written.
    pub child_effort: Option<String>,
    /// `RUNE_PLAN_MODEL`: model for plan mode.
    pub plan_model: Option<String>,
    /// Offline mode.
    pub offline: Option<bool>,
    /// Whether the web tools may reach the network.
    pub web_tools: Option<bool>,
    /// `RUNE_NETWORK`: whether sandboxed shell commands may use the network.
    pub network: Option<bool>,
    /// `RUNE_SANDBOX`: which sandbox holds commands.
    pub sandbox: Option<String>,
    /// `RUNE_ALLOW_UNSANDBOXED`: the environment form of `--allow-unsandboxed`.
    pub allow_unsandboxed: Option<bool>,
    /// `RUNE_TRACE`: the environment form of `--trace`.
    pub trace: Option<String>,
    /// `RUNE_EDIT_TOOL`: `auto`, `replace` or `patch`.
    pub edit_tool: Option<String>,
    /// `RUNE_CONTEXT_WINDOW`, as written.
    pub context_window: Option<String>,
    /// `RUNE_MAX_OUTPUT_TOKENS`, as written.
    pub max_output_tokens: Option<String>,
    /// Boolean variables whose value was not a boolean, with that value.
    ///
    /// Kept so the value is reported rather than silently ignored: an
    /// unreadable `RUNE_OFFLINE` would otherwise leave the network on with
    /// nothing to say so.
    pub invalid_booleans: Vec<(&'static str, String)>,
}

impl EnvironmentOverrides {
    /// Reads the supported variables from the process environment.
    #[must_use]
    pub fn from_process() -> Self {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// Reads the supported variables from an arbitrary lookup.
    ///
    /// Exists so tests can exercise the mapping without touching the process
    /// environment, which is not thread safe to mutate.
    ///
    /// A variable set to nothing, or to only whitespace, is read as unset, which
    /// is how a shell user clears one with `NAME=`. Read as a value, an empty
    /// `RUNE_PROVIDER` would select a provider with no name that counts as
    /// connected.
    #[must_use]
    pub fn from_lookup(mut lookup: impl FnMut(&str) -> Option<String>) -> Self {
        Self::from_dyn_lookup(&mut lookup)
    }

    /// [`EnvironmentOverrides::from_lookup`] without the generic parameter, so
    /// the body is compiled once however many callers pass a closure.
    fn from_dyn_lookup(lookup: &mut dyn FnMut(&str) -> Option<String>) -> Self {
        let mut lookup = move |key: &str| lookup(key).filter(|value| !value.trim().is_empty());
        let mut invalid_booleans = Vec::new();
        let auto_upgrade = lookup("RUNE_AUTO_UPGRADE").and_then(|raw| {
            let parsed = AutoUpgrade::parse(&raw);
            if parsed.is_none() {
                invalid_booleans.push(("RUNE_AUTO_UPGRADE", raw));
            }
            parsed
        });
        let mut boolean = |lookup: &mut dyn FnMut(&str) -> Option<String>, key: &'static str| {
            let raw = lookup(key)?;
            let parsed = parse_bool(&raw);
            if parsed.is_none() {
                invalid_booleans.push((key, raw));
            }
            parsed
        };

        let mut out = Self {
            provider: lookup("RUNE_PROVIDER"),
            model: lookup("RUNE_MODEL"),
            base_url: lookup("RUNE_BASE_URL"),
            api_key_env: lookup("RUNE_API_KEY_ENV"),
            permission_mode: lookup("RUNE_PERMISSION_MODE"),
            effort: lookup("RUNE_EFFORT"),
            temperature: lookup("RUNE_TEMPERATURE"),
            fast_mode: boolean(&mut lookup, "RUNE_FAST_MODE"),
            theme: lookup("RUNE_THEME"),
            ascii: boolean(&mut lookup, "RUNE_ASCII"),
            auto_upgrade,
            additional_directories: Vec::new(),
            limits: Vec::new(),
            provider_order: lookup("RUNE_PROVIDER_ORDER"),
            provider_strict: boolean(&mut lookup, "RUNE_PROVIDER_STRICT"),
            shell_env: lookup("RUNE_SHELL_ENV"),
            shell: lookup("RUNE_SHELL"),
            review_model: lookup("RUNE_REVIEW_MODEL"),
            compaction_model: lookup("RUNE_COMPACTION_MODEL"),
            child_model: lookup("RUNE_CHILD_MODEL"),
            child_effort: lookup("RUNE_CHILD_EFFORT"),
            plan_model: lookup("RUNE_PLAN_MODEL"),
            offline: boolean(&mut lookup, "RUNE_OFFLINE"),
            web_tools: boolean(&mut lookup, "RUNE_WEB_TOOLS"),
            network: boolean(&mut lookup, "RUNE_NETWORK"),
            sandbox: lookup("RUNE_SANDBOX"),
            allow_unsandboxed: boolean(&mut lookup, "RUNE_ALLOW_UNSANDBOXED"),
            trace: lookup("RUNE_TRACE"),
            edit_tool: lookup("RUNE_EDIT_TOOL"),
            context_window: lookup("RUNE_CONTEXT_WINDOW"),
            max_output_tokens: lookup("RUNE_MAX_OUTPUT_TOKENS"),
            invalid_booleans: Vec::new(),
        };
        out.invalid_booleans = invalid_booleans;

        // The list is split the way the platform writes a search path, because a
        // colon is part of every absolute path on Windows.
        if let Some(list) = lookup("RUNE_ADDITIONAL_DIRS") {
            out.additional_directories = std::env::split_paths(&list)
                .filter_map(|part| part.to_str().map(str::trim).map(Utf8PathBuf::from))
                .filter(|part| !part.as_str().is_empty())
                .collect();
        }

        if let Some(list) = lookup("RUNE_LIMITS") {
            out.limits = list
                .split(',')
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(str::to_owned)
                .collect();
        }

        out
    }
}

/// The spellings [`parse_bool`] accepts, as a hint lists them.
const BOOLEAN_SPELLINGS: &str = "1, true, on, yes, 0, false, off, and no";

/// Interpretations accepted for a boolean environment variable.
fn parse_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => Some(true),
        "0" | "false" | "off" | "no" => Some(false),
        _ => None,
    }
}

/// Keys accepted in a project configuration file, every `ProjectConfig` field
/// in declaration order.
///
/// Any other known key found in a project file is ignored with a diagnostic,
/// because a repository can be changed by anyone who can open a pull request.
pub const PROJECT_KEYS: &[&str] = &[
    "sandbox",
    "max_agent_steps",
    "max_tool_result_bytes",
    "context",
    "provider_order",
    "provider_strict",
    "limits",
    "network_hosts",
    "account",
    "permission",
];

/// Values the `color` setting accepts, the default first.
pub const COLOR_VALUES: [&str; 5] = ["auto", "truecolor", "256", "16", "none"];

/// The accepted `motion` values, the default first.
pub const MOTION_VALUES: [&str; 2] = ["full", "reduced"];

/// The accepted `reasoning` values, the default first.
pub const REASONING_VALUES: [&str; 3] = ["collapsed", "tail", "full"];
/// The accepted `auto_upgrade` values, the default first.
pub const AUTO_UPGRADE_VALUES: [&str; 3] = ["notify", "off", "install"];

/// Whether a newer release is looked for, and what happens when one exists.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoUpgrade {
    /// No check.
    Off,
    /// A notice when a newer release exists.
    #[default]
    Notify,
    /// The newer release is installed after the session ends.
    Install,
}

impl AutoUpgrade {
    /// The setting's word.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Notify => "notify",
            Self::Install => "install",
        }
    }

    /// Reads a word or a boolean spelling: true is `notify`, false is `off`,
    /// as the setting meant before it had three values.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "notify" => Some(Self::Notify),
            "install" => Some(Self::Install),
            other => parse_bool(other).map(|on| if on { Self::Notify } else { Self::Off }),
        }
    }
}

impl<'de> Deserialize<'de> for AutoUpgrade {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Flag(bool),
            Word(String),
        }
        match Raw::deserialize(deserializer)? {
            Raw::Flag(true) => Ok(Self::Notify),
            Raw::Flag(false) => Ok(Self::Off),
            Raw::Word(word) => Self::parse(&word).ok_or_else(|| {
                serde::de::Error::custom(format!(
                    "`{word}` is not an auto_upgrade value; accepted: off, notify, install"
                ))
            }),
        }
    }
}
/// The accepted `hyperlinks` values, the default first.
pub const HYPERLINK_VALUES: [&str; 3] = ["auto", "on", "off"];
/// The accepted `notify` values, the default first.
pub const NOTIFY_VALUES: [&str; 3] = ["auto", "bell", "off"];

/// The status row fields the `statusline` setting names, in the default order.
pub const STATUSLINE_FIELDS: [&str; 14] = [
    "mode",
    "queued",
    "agents",
    "model",
    "effort",
    "branch",
    "context",
    "cost",
    "unsandboxed",
    "net",
    "mcp",
    "tasks",
    "workspace",
    "session",
];

/// Every `UserConfig` field name, in declaration order.
pub const USER_KEYS: &[&str] = &[
    "pre_tool_hook",
    "post_tool_hook",
    "hooks",
    "provider",
    "offline",
    "web_tools",
    "edit_tool",
    "mcp_tools",
    "mcp_servers",
    "tools",
    "shell_network",
    "network_hosts",
    "sandbox",
    "sandbox_cache_roots",
    "private_files",
    "mask_secrets",
    "sandbox_expose",
    "allow_unsandboxed",
    "models",
    "providers",
    "base_url",
    "api_key_env",
    "anonymous",
    "permission_mode",
    "effort",
    "temperature",
    "fast_mode",
    "theme",
    "color",
    "motion",
    "reasoning",
    "hyperlinks",
    "notify",
    "terminal_title",
    "terminal_status",
    "statusline",
    "ascii",
    "auto_upgrade",
    "collapse_tool_calls",
    "banner",
    "ambiguous_width",
    "session_titles",
    "checkpoints",
    "context",
    "additional_directories",
    "limits",
    "permission",
    "vision_model",
    "review_model",
    "compaction_model",
    "child_model",
    "child_effort",
    "plan_model",
    "cache_warming",
    "model_catalog",
    "provider_order",
    "provider_strict",
    "shell_env",
    "shell",
    "model_cycle",
];

/// Top-level `UserConfig` keys that hold one value, which `rune config set` can write.
pub const SCALAR_KEYS: &[&str] = &[
    "provider",
    "offline",
    "web_tools",
    "edit_tool",
    "mcp_tools",
    "shell_network",
    "sandbox",
    "mask_secrets",
    "allow_unsandboxed",
    "base_url",
    "api_key_env",
    "anonymous",
    "permission_mode",
    "effort",
    "temperature",
    "fast_mode",
    "theme",
    "color",
    "motion",
    "reasoning",
    "hyperlinks",
    "notify",
    "terminal_title",
    "terminal_status",
    "ascii",
    "auto_upgrade",
    "collapse_tool_calls",
    "banner",
    "ambiguous_width",
    "session_titles",
    "checkpoints",
    "context",
    "vision_model",
    "review_model",
    "compaction_model",
    "child_model",
    "child_effort",
    "plan_model",
    "cache_warming",
    "model_catalog",
    "provider_strict",
    "shell",
];

/// The type of a value `rune config set` writes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ScalarKind {
    /// Written `true` or `false`.
    Boolean,
    /// Written as a TOML number.
    Number,
    /// Written TOML-quoted.
    Text,
    /// One of the listed names, written TOML-quoted.
    Choice(&'static [&'static str]),
}

/// Returns how a scalar key's value is typed, or `None` for any other key.
#[must_use]
pub fn scalar_kind(key: &str) -> Option<ScalarKind> {
    if !SCALAR_KEYS.contains(&key) {
        return None;
    }
    Some(match key {
        "offline"
        | "web_tools"
        | "shell_network"
        | "allow_unsandboxed"
        | "anonymous"
        | "fast_mode"
        | "ascii"
        | "collapse_tool_calls"
        | "banner"
        | "terminal_title"
        | "terminal_status"
        | "session_titles"
        | "checkpoints"
        | "context"
        | "mask_secrets"
        | "cache_warming"
        | "model_catalog"
        | "provider_strict" => ScalarKind::Boolean,
        "temperature" | "ambiguous_width" => ScalarKind::Number,
        "edit_tool" => ScalarKind::Choice(&["auto", "replace", "patch"]),
        "mcp_tools" => ScalarKind::Choice(&["auto", "eager", "deferred"]),
        "sandbox" => ScalarKind::Choice(&["auto", "windows"]),
        "permission_mode" => ScalarKind::Choice(&["ask", "auto", "full_access"]),
        "effort" | "child_effort" => ScalarKind::Choice(&[
            "auto", "none", "minimal", "low", "medium", "high", "xhigh", "max",
        ]),
        "color" => ScalarKind::Choice(&COLOR_VALUES),
        "motion" => ScalarKind::Choice(&MOTION_VALUES),
        "reasoning" => ScalarKind::Choice(&REASONING_VALUES),
        "auto_upgrade" => ScalarKind::Choice(&AUTO_UPGRADE_VALUES),
        "hyperlinks" => ScalarKind::Choice(&HYPERLINK_VALUES),
        "notify" => ScalarKind::Choice(&NOTIFY_VALUES),
        _ => ScalarKind::Text,
    })
}

/// Renders a value written on the command line as the TOML a scalar key takes.
pub fn scalar_literal(key: &str, raw: &str) -> Result<String> {
    let Some(kind) = scalar_kind(key) else {
        return Err(RuneError::new(
            ErrorCode::InvalidField,
            format!("{key} is not a single value; use rune config edit"),
        ));
    };
    match kind {
        ScalarKind::Boolean => parse_bool(raw)
            .map(|value| value.to_string())
            .ok_or_else(|| {
                RuneError::new(
                    ErrorCode::InvalidField,
                    format!("{key} takes a boolean, not `{raw}`"),
                )
                .with_hint(format!("use one of {BOOLEAN_SPELLINGS}"))
            }),
        ScalarKind::Number => {
            let value: toml::Value = toml::from_str(&format!("value = {}", raw.trim()))
                .ok()
                .and_then(|table: toml::Table| table.get("value").cloned())
                .filter(|value| value.is_integer() || value.is_float())
                .ok_or_else(|| {
                    RuneError::new(
                        ErrorCode::InvalidField,
                        format!("{key} takes a number, not `{raw}`"),
                    )
                })?;
            Ok(value.to_string())
        }
        ScalarKind::Text => Ok(toml::Value::String(raw.to_owned()).to_string()),
        ScalarKind::Choice(names) => {
            if names.contains(&raw) {
                Ok(toml::Value::String(raw.to_owned()).to_string())
            } else {
                Err(RuneError::new(
                    ErrorCode::InvalidField,
                    format!("{key} takes one of {}, not `{raw}`", names.join(", ")),
                ))
            }
        }
    }
}

/// Reads user configuration text the way a load does and returns its diagnostics.
///
/// The error is a diagnostic that would make a load skip the whole file.
pub fn check_user_text(
    path: &Utf8Path,
    text: &str,
) -> std::result::Result<Vec<Diagnostic>, Diagnostic> {
    let (user, mut diagnostics) = parse_user(text, path)?;
    let mut settings = Settings::default();
    apply_user(&mut settings, &user, Layer::User);
    diagnostics.append(&mut settings.diagnostics);
    Ok(diagnostics)
}

/// One line describing each `rune config --explain` key that is not a limit.
///
/// Limits are described by [`LimitName::description`].
pub const SETTING_HELP: &[(&str, &str)] = &[
    (
        "provider",
        "Provider requests are sent to; set with rune connect.",
    ),
    ("model", "Model used for the active provider."),
    ("context_window", "Input tokens the selected model accepts."),
    ("base_url", "Endpoint for the active provider."),
    (
        "api_key_env",
        "Environment variable that holds the credential.",
    ),
    (
        "permission_mode",
        "How tool calls are approved: ask, auto or full_access.",
    ),
    (
        "anonymous",
        "Connect to a loopback endpoint without a credential.",
    ),
    (
        "offline",
        "Refuse provider requests and keep tools off the network.",
    ),
    ("effort", "Reasoning effort requested from the model."),
    (
        "temperature",
        "Sampling temperature, 0 to 2, for models that accept one.",
    ),
    (
        "fast_mode",
        "Request fast mode where the provider offers it.",
    ),
    ("theme", "Terminal theme name, or a light or dark pin."),
    ("color", "Color depth: auto, truecolor, 256, 16 or none."),
    (
        "motion",
        "Spinner motion: full, or reduced for a static glyph.",
    ),
    (
        "reasoning",
        "How reasoning is shown: collapsed to one line, tail with its newest line, or full.",
    ),
    (
        "hyperlinks",
        "Link file targets in tool rows: auto, on or off.",
    ),
    (
        "notify",
        "Notify when a turn ends or input is needed while the terminal is unfocused: auto, bell or off.",
    ),
    (
        "terminal_title",
        "Show the session and whether it is idle, working or waiting in the window title.",
    ),
    (
        "terminal_status",
        "Tell a terminal that shows it, and Herdr around it, whether a session works, waits for you or is done.",
    ),
    (
        "statusline",
        "Status row fields to show, highest priority first.",
    ),
    ("ascii", "Draw terminal decorations with ASCII only."),
    (
        "web_tools",
        "Let the web fetch and search tools reach the network.",
    ),
    (
        "edit_tool",
        "File-edit tool offered to the model: auto, replace or patch.",
    ),
    (
        "mcp_tools",
        "How MCP tools are offered: auto, eager or deferred.",
    ),
    (
        "shell_network",
        "Let sandboxed shell commands use the network.",
    ),
    (
        "network_hosts",
        "The only hosts sandboxed shell commands may reach.",
    ),
    (
        "sandbox",
        "Which sandbox holds commands: auto, or windows for the Windows container.",
    ),
    (
        "allow_unsandboxed",
        "Run commands unsandboxed when no sandbox works on this machine.",
    ),
    (
        "sandbox_cache_roots",
        "Directories commands may write besides the workspace.",
    ),
    (
        "private_files",
        "Files and folders to treat like the credential locations.",
    ),
    (
        "mask_secrets",
        "Replace secrets by a mark before text goes to a model or a log.",
    ),
    (
        "sandbox_expose",
        "Service sockets sandboxed commands on Linux may reach.",
    ),
    (
        "post_tool_hook",
        "Command that observes each completed tool result.",
    ),
    (
        "pre_tool_hook",
        "Command that may veto a tool call before it runs.",
    ),
    ("hooks", "Programs run at points of a session."),
    ("mcp_servers", "MCP servers connected in every workspace."),
    (
        "tools",
        "Command tools: programs that take JSON arguments on stdin.",
    ),
    (
        "vision_model",
        "Model that describes images on the active provider.",
    ),
    (
        "review_model",
        "Model that reviews tool calls in auto permission mode.",
    ),
    (
        "compaction_model",
        "Model that summarizes a conversation too large for its own.",
    ),
    (
        "child_model",
        "Model subagents run on; provider::model for another provider.",
    ),
    ("child_effort", "Reasoning effort of subagents."),
    (
        "plan_model",
        "Model plan mode uses; provider::model for another provider.",
    ),
    ("auto_upgrade", "Check for a newer release automatically."),
    (
        "collapse_tool_calls",
        "Collapse groups of tool calls in the transcript.",
    ),
    ("banner", "Open a session with the version line and a tip."),
    (
        "ambiguous_width",
        "Columns an East Asian ambiguous character takes, 1 or 2.",
    ),
    ("session_titles", "Name sessions from their first prompt."),
    (
        "checkpoints",
        "Snapshot the workspace at each turn so command changes can be undone.",
    ),
    (
        "cache_warming",
        "Keep the prompt cache warm while a session is idle.",
    ),
    (
        "model_catalog",
        "Refresh the published model catalog (prices, context windows) in the background.",
    ),
    (
        "context",
        "Load project instructions and workspace context.",
    ),
    (
        "additional_directories",
        "Workspace roots besides the current directory.",
    ),
    ("provider_order", "Upstream providers to prefer, in order."),
    (
        "provider_strict",
        "Send requests only to the listed upstream providers.",
    ),
    (
        "shell_env",
        "Extra environment variables passed to shell commands.",
    ),
    (
        "shell",
        "Shell for commands on Windows: auto, powershell, cmd, or a path.",
    ),
    (
        "model_cycle",
        "Models the model key steps through; empty means the recent ones.",
    ),
];

/// Returns the help line of an explain key.
#[must_use]
pub fn setting_help(key: &str) -> &'static str {
    SETTING_HELP
        .iter()
        .find(|(name, _)| *name == key)
        .map(|(_, help)| *help)
        .or_else(|| key.parse::<LimitName>().ok().map(LimitName::description))
        .unwrap_or("")
}

/// Loads and merges every configuration layer.
///
/// Missing files are not an error. A malformed file produces a diagnostic and
/// that layer is skipped, so a broken project file cannot prevent startup.
#[must_use = "the result carries diagnostics that must be surfaced"]
pub fn load(
    project_path: Option<&Utf8Path>,
    user_path: Option<&Utf8Path>,
    env: &EnvironmentOverrides,
) -> Settings {
    let mut settings = Settings {
        user_config_path: user_path.map(Utf8Path::to_path_buf),
        workspace: project_path.and_then(Utf8Path::parent).map(|parent| {
            std::fs::canonicalize(parent)
                .ok()
                .and_then(|path| Utf8PathBuf::from_path_buf(path).ok())
                .unwrap_or_else(|| parent.to_path_buf())
        }),
        ..Settings::default()
    };

    if let Some(path) = user_path {
        match read_user(path) {
            Ok(Some((user, diagnostics))) => {
                settings.diagnostics.extend(diagnostics);
                apply_user(&mut settings, &user, Layer::User);
            }
            Ok(None) => {}
            Err(diagnostic) => settings.diagnostics.push(diagnostic),
        }
    }

    if let Some(path) = project_path {
        match read_project(path) {
            Ok(Some((project, diagnostics))) => {
                settings.diagnostics.extend(diagnostics);
                apply_project(&mut settings, &project, Layer::Project);
            }
            Ok(None) => {}
            Err(diagnostic) => settings.diagnostics.push(diagnostic),
        }
    }

    apply_environment(&mut settings, env);

    settings
}

/// Reads the user configuration file.
#[allow(clippy::type_complexity)]
fn read_user(
    path: &Utf8Path,
) -> std::result::Result<Option<(UserConfig, Vec<Diagnostic>)>, Diagnostic> {
    let Some(text) = read_bounded(path, Layer::User)? else {
        return Ok(None);
    };
    parse_user(&text, path)
        .map(Some)
        .map_err(|problem| problem.with_hint("run `rune doctor` for the resolved configuration"))
}

/// Reads the text of a user configuration file.
fn parse_user(
    text: &str,
    path: &Utf8Path,
) -> std::result::Result<(UserConfig, Vec<Diagnostic>), Diagnostic> {
    DeTable::parse(text)
        .and_then(|table| deserialize_lenient(text, table, Layer::User, path, USER_KEYS))
        .map_err(|err| unparsable(&err, Layer::User, path))
}

/// The diagnostic for text that makes a load skip the whole file.
fn unparsable(err: &toml::de::Error, layer: Layer, path: &Utf8Path) -> Diagnostic {
    Diagnostic::new(
        layer,
        ErrorCode::InvalidConfiguration,
        format!("could not parse: {err}"),
    )
    .with_path(path)
}

/// Deserializes parsed configuration text, dropping each unknown key in turn.
///
/// One misspelled key costs only itself: it is removed, reported with its
/// path and the nearest known name, and the rest is read again. Any other
/// error is returned, and the caller skips the layer. Permission rules are read
/// one at a time first, so a mistake in one never takes the others with it.
///
/// The table remembers where in `text` each part of it stands. That is how an
/// error names its line, and how the unknown key is found again.
fn deserialize_lenient<T: serde::de::DeserializeOwned>(
    text: &str,
    mut table: Spanned<DeTable<'_>>,
    layer: Layer,
    path: &Utf8Path,
    known: &[&str],
) -> std::result::Result<(T, Vec<Diagnostic>), toml::de::Error> {
    const MAX_REMOVALS: usize = 64;
    let mut diagnostics = repair_rules(table.get_mut(), layer, path);
    let mut removals = 0;
    loop {
        let mut err = match reader::from_table(table.clone()) {
            Ok(config) => return Ok((config, diagnostics)),
            Err(err) => err,
        };
        err.set_input(Some(text));
        let removed = unknown_field(err.message())
            .filter(|_| removals < MAX_REMOVALS)
            .zip(err.span())
            .and_then(|(name, at)| Some((name, remove_key(table.get_mut(), &at)?)));
        let Some((name, key_path)) = removed else {
            return Err(err);
        };
        removals = removals.saturating_add(1);
        let expected = expected_fields(err.message());
        let candidates = if expected.is_empty() {
            known
        } else {
            &expected
        };
        let hint = suggest(name, candidates.iter().copied()).map_or_else(
            || "remove it".to_owned(),
            |key| format!("did you mean {key}?"),
        );
        diagnostics.push(
            Diagnostic::new(
                layer,
                ErrorCode::InvalidConfiguration,
                format!("unknown key {key_path}"),
            )
            .with_key(key_path)
            .with_path(path)
            .with_hint(hint),
        );
    }
}

/// Reads each permission rule on its own and repairs or removes the ones that
/// do not parse, with a diagnostic for each.
///
/// A mistake never loosens anything: see [`repair_rule`].
fn repair_rules(table: &mut DeTable<'_>, layer: Layer, path: &Utf8Path) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    let Some(rules) =
        table
            .get_mut("permission")
            .and_then(|permission| match permission.get_mut() {
                DeValue::Table(permission) => permission.get_mut("rules"),
                _ => None,
            })
    else {
        return diagnostics;
    };
    let written: Vec<_> = match rules.get_ref() {
        // `[permission.rules]` written for `[[permission.rules]]` is one rule.
        DeValue::Table(_) => vec![rules.clone()],
        DeValue::Array(list) => list.to_vec(),
        _ => return diagnostics,
    };
    let mut usable = DeArray::new();
    for (index, rule) in written.into_iter().enumerate() {
        let read = reader::from_value::<ConfiguredRule>(rule.clone());
        let Err(err) = read else {
            usable.push(rule);
            continue;
        };
        let repaired = repair_rule(&rule);
        let effect = match &repaired {
            Some(repaired) => format!(
                "it now decides `{}` for `{}` calls matching `{}`",
                repaired.decision.as_str(),
                repaired.tool,
                repaired.pattern
            ),
            None => "it was ignored".to_owned(),
        };
        diagnostics.push(
            Diagnostic::new(
                layer,
                ErrorCode::InvalidField,
                format!(
                    "permission rule {} could not be read ({}); {effect}",
                    index.saturating_add(1),
                    err.message().trim_end()
                ),
            )
            .with_key("permission.rules")
            .with_path(path)
            .with_hint("fix the `[[permission.rules]]` entry or remove it"),
        );
        if let Some(repaired) = repaired {
            usable.push(Spanned::new(
                rule.span(),
                rule_value(repaired, &rule.span()),
            ));
        }
    }
    *rules.get_mut() = DeValue::Array(usable);
    diagnostics
}

/// Returns the strictest reading of a rule that does not parse.
///
/// An `allow` is dropped, because a key that was not understood may have been
/// what limited it. Anything else still protects what it named: an unreadable
/// decision asks, and a missing `match` covers every call to the tool. A rule
/// that names no tool says nothing that could be kept.
fn repair_rule(rule: &Spanned<DeValue<'_>>) -> Option<ConfiguredRule> {
    let text = |key: &str| rule.get_ref().get(key)?.get_ref().as_str();
    let tool = text("tool").filter(|tool| !tool.trim().is_empty())?;
    let decision = match text("decision") {
        Some("allow") => return None,
        Some("deny") if text("match").is_some() => RuleDecision::Deny,
        _ => RuleDecision::Ask,
    };
    Some(ConfiguredRule {
        tool: tool.to_owned(),
        pattern: text("match").unwrap_or("*").to_owned(),
        decision,
        workspace: text("workspace").map(Utf8PathBuf::from),
        saved: text("saved").map(str::to_owned),
    })
}

/// The rule as a file would hold it at `at`.
fn rule_value(rule: ConfiguredRule, at: &std::ops::Range<usize>) -> DeValue<'static> {
    let mut table = DeTable::new();
    for (key, text) in [
        ("tool", Some(rule.tool)),
        ("match", Some(rule.pattern)),
        ("decision", Some(rule.decision.as_str().to_owned())),
        ("workspace", rule.workspace.map(Utf8PathBuf::into_string)),
        ("saved", rule.saved),
    ] {
        if let Some(text) = text {
            table.insert(
                Spanned::new(at.clone(), key.into()),
                Spanned::new(at.clone(), DeValue::String(text.into())),
            );
        }
    }
    DeValue::Table(table)
}

/// Returns the field named by a serde ``unknown field `name` `` message.
fn unknown_field(message: &str) -> Option<&str> {
    let rest = message.split_once("unknown field `")?.1;
    Some(rest.split_once('`')?.0)
}

/// Returns the names a serde unknown-field message says were expected.
fn expected_fields(message: &str) -> Vec<&str> {
    let Some((_, rest)) = message.split_once("expected ") else {
        return Vec::new();
    };
    rest.split('`').skip(1).step_by(2).collect()
}

/// Removes the key that stands at `at` in the text and returns its dotted path.
fn remove_key(table: &mut DeTable<'_>, at: &std::ops::Range<usize>) -> Option<String> {
    let found = table.keys().find(|key| key.span() == *at).cloned();
    if let Some(key) = found {
        table.remove(key.get_ref().as_ref())?;
        return Some(key.into_inner().into_owned());
    }
    table.iter_mut().find_map(|(key, value)| {
        let below = match value.get_mut() {
            DeValue::Table(table) => remove_key(table, at),
            DeValue::Array(items) => items.iter_mut().find_map(|item| match item.get_mut() {
                DeValue::Table(table) => remove_key(table, at),
                _ => None,
            }),
            _ => None,
        }?;
        Some(format!("{}.{below}", key.get_ref()))
    })
}

/// Returns the known name nearest to `name`, when one is close enough to be a typo.
pub fn suggest<'a>(name: &str, known: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    known
        .into_iter()
        .filter(|candidate| *candidate != name)
        .filter_map(|candidate| Some((typo_distance(name, candidate)?, candidate)))
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, candidate)| candidate)
}

/// Returns how many edits separate `name` from a known name, when they are few
/// enough to be a typo: at most 2, or a third of the known name's length when
/// that is larger.
#[must_use]
pub fn typo_distance(name: &str, known: &str) -> Option<usize> {
    Some(edit_distance(name, known))
        .filter(|distance| *distance <= (known.chars().count() / 3).max(2))
}

/// Counts the insertions, deletions, substitutions and swaps of neighbouring
/// characters that separate two names. A swap counts once, because it is one
/// slip of the fingers.
fn edit_distance(left: &str, right: &str) -> usize {
    let right: Vec<char> = right.chars().collect();
    let mut before: Vec<usize> = Vec::new();
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    let mut last = None;
    for (i, a) in left.chars().enumerate() {
        let mut current = vec![i.saturating_add(1)];
        let mut beside = None;
        for (j, b) in right.iter().enumerate() {
            let above = previous.get(j).copied().unwrap_or(usize::MAX);
            let left_cell = current.get(j).copied().unwrap_or(usize::MAX);
            let diagonal = previous
                .get(j.saturating_add(1))
                .copied()
                .unwrap_or(usize::MAX);
            let substitution = above.saturating_add(usize::from(a != *b));
            let insertion = left_cell.saturating_add(1);
            let deletion = diagonal.saturating_add(1);
            let swap = if last == Some(*b) && beside == Some(a) {
                j.checked_sub(1)
                    .and_then(|at| before.get(at))
                    .map_or(usize::MAX, |cell| cell.saturating_add(1))
            } else {
                usize::MAX
            };
            current.push(substitution.min(insertion).min(deletion).min(swap));
            beside = Some(*b);
        }
        before = previous;
        previous = current;
        last = Some(a);
    }
    previous.last().copied().unwrap_or(0)
}

/// Top level of a project hooks file.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectHooksFile {
    #[serde(default)]
    hooks: Vec<Hook>,
}

/// Reads a project hooks file: its exact text and its hooks, each marked as
/// read from the project.
///
/// A missing file is `Ok(None)`. A file that cannot be read or parsed, has a
/// top-level key other than `hooks`, or holds an invalid hook is one
/// diagnostic, and none of its hooks are used.
pub fn read_project_hooks(
    path: &Utf8Path,
) -> std::result::Result<Option<(String, Vec<Hook>)>, Diagnostic> {
    let Some(text) = read_bounded(path, Layer::Project)? else {
        return Ok(None);
    };
    let invalid = |message: String| {
        Diagnostic::new(Layer::Project, ErrorCode::InvalidConfiguration, message)
            .with_path(path)
            .with_hint("fix the file; until then none of its hooks run")
    };
    let file: ProjectHooksFile =
        from_text(&text).map_err(|err| invalid(format!("could not parse: {}", err.message())))?;
    let mut hooks = file.hooks;
    for (index, hook) in hooks.iter_mut().enumerate() {
        if let Some(problem) = hook.validation_error() {
            return Err(invalid(format!(
                "hook {}: {problem}",
                index.saturating_add(1)
            )));
        }
        hook.project = true;
    }
    Ok(Some((text, hooks)))
}

/// Reads the project configuration file.
///
/// Returns the parsed configuration together with a diagnostic for every
/// profile-owned key that was present and ignored, so the mistake is surfaced
/// without discarding the keys that are legitimately project-scoped.
fn read_project(
    path: &Utf8Path,
) -> std::result::Result<Option<(ProjectConfig, Vec<Diagnostic>)>, Diagnostic> {
    let Some(text) = read_bounded(path, Layer::Project)? else {
        return Ok(None);
    };
    let invalid = |err| unparsable(&err, Layer::Project, path);
    let mut table = DeTable::parse(&text).map_err(invalid)?;

    let mut diagnostics = Vec::new();
    let keys: Vec<String> = table.get_ref().keys().map(ToString::to_string).collect();
    for key in keys.into_iter().filter(|key| is_user_only(key)) {
        table.get_mut().remove(key.as_str());
        diagnostics.push(
            Diagnostic::new(
                Layer::Project,
                ErrorCode::KeyNotAllowedInScope,
                format!("key `{key}` is a user setting and was ignored"),
            )
            .with_key(key)
            .with_path(path)
            .with_hint("set this in the user config instead"),
        );
    }

    let (config, unknown) =
        deserialize_lenient(&text, table, Layer::Project, path, PROJECT_KEYS).map_err(invalid)?;
    diagnostics.extend(unknown);
    Ok(Some((config, diagnostics)))
}

/// Reads a file with a size bound, returning `None` when it does not exist.
///
/// Only a regular file is read, and the type is checked before the file is
/// opened: a device reports a length of zero and has no end, so a repository
/// linking `.rune.toml` to `/dev/zero` would fill memory and one linking it to
/// `/dev/stdin` would stall startup. The read itself stops one byte past the
/// cap, so a file that grows after it is checked is still refused.
fn read_bounded(path: &Utf8Path, layer: Layer) -> std::result::Result<Option<String>, Diagnostic> {
    use std::io::Read as _;

    let unreadable = |err: std::io::Error| {
        Diagnostic::new(
            layer,
            ErrorCode::UnsafePath,
            format!("could not read: {err}"),
        )
        .with_path(path)
    };
    let too_large = |observed: u64| {
        Diagnostic::new(
            layer,
            ErrorCode::TooLarge,
            format!("file holds {observed} bytes"),
        )
        .with_path(path)
        .with_hint(format!("the limit is {MAX_CONFIG_BYTES} bytes"))
    };

    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(unreadable(err)),
    };
    if !meta.is_file() {
        return Err(Diagnostic::new(
            layer,
            ErrorCode::UnsafePath,
            "is not a regular file, so it was not read",
        )
        .with_path(path)
        .with_hint("replace it with a regular file"));
    }
    if meta.len() > MAX_CONFIG_BYTES {
        return Err(too_large(meta.len()));
    }

    let file = std::fs::File::open(path).map_err(unreadable)?;
    let mut bytes = Vec::new();
    file.take(MAX_CONFIG_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(unreadable)?;
    let read = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if read > MAX_CONFIG_BYTES {
        return Err(too_large(read));
    }
    let text = String::from_utf8(bytes)
        .map_err(|err| unreadable(std::io::Error::new(std::io::ErrorKind::InvalidData, err)))?;

    Ok(Some(text))
}

/// Returns the rules that can be applied, with a diagnostic for each one dropped.
/// A project rule may not carry `workspace` or `saved`.
fn usable_rules(
    settings: &mut Settings,
    rules: &[ConfiguredRule],
    layer: Layer,
    project: bool,
) -> Vec<ConfiguredRule> {
    let mut usable = Vec::with_capacity(rules.len());
    for (index, rule) in rules.iter().enumerate() {
        let problem = if rule.tool.trim().is_empty() {
            Some("`tool` is empty")
        } else if rule.pattern.trim().is_empty() {
            Some("`match` is empty")
        } else if project && (rule.workspace.is_some() || rule.saved.is_some()) {
            Some("a project file may not set `workspace` or `saved`")
        } else {
            None
        };
        if let Some(problem) = problem {
            settings.diagnostics.push(
                Diagnostic::new(
                    layer,
                    ErrorCode::InvalidField,
                    format!(
                        "permission rule {} was ignored: {problem}",
                        index.saturating_add(1)
                    ),
                )
                .with_key("permission.rules")
                .with_hint("fix the `[[permission.rules]]` entry or remove it"),
            );
        } else {
            usable.push(rule.clone());
        }
    }
    usable
}

/// Rebuilds `Settings::hooks` from the legacy tables and `[[hooks]]`, dropping invalid hooks.
fn apply_hooks(settings: &mut Settings, user: &UserConfig, layer: Layer) {
    let mut hooks: Vec<Hook> = settings
        .pre_tool_hook
        .iter()
        .map(Hook::from)
        .chain(settings.post_tool_hook.iter().map(Hook::from))
        .collect();
    if let Some(configured) = &user.hooks {
        settings.sources.record("hooks", layer);
        for (index, hook) in configured.iter().enumerate() {
            if let Some(problem) = hook.validation_error() {
                settings.diagnostics.push(
                    Diagnostic::new(
                        layer,
                        ErrorCode::InvalidField,
                        format!("hook {} was ignored: {problem}", index.saturating_add(1)),
                    )
                    .with_key("hooks")
                    .with_hint("fix the `[[hooks]]` entry or remove it"),
                );
            } else {
                hooks.push(hook.clone());
            }
        }
    }
    settings.hooks = hooks;
}

/// Applies a user configuration to the settings.
fn apply_user(settings: &mut Settings, user: &UserConfig, layer: Layer) {
    if let Some(hook) = &user.post_tool_hook {
        settings.post_tool_hook = Some(hook.clone());
        settings.sources.record("post_tool_hook", layer);
    }
    if let Some(hook) = &user.pre_tool_hook {
        settings.pre_tool_hook = Some(hook.clone());
        settings.sources.record("pre_tool_hook", layer);
    }
    apply_hooks(settings, user, layer);
    if let Some(table) = &user.permission {
        settings.user_rules = usable_rules(settings, &table.rules, layer, false);
    }
    if let Some(offline) = user.offline {
        settings.offline = offline;
        settings.sources.record("offline", layer);
    }
    if let Some(edit_tool) = user.edit_tool {
        settings.edit_tool = edit_tool;
        settings.sources.record("edit_tool", layer);
    }
    if let Some(mcp_tools) = user.mcp_tools {
        settings.mcp_tools = mcp_tools;
        settings.sources.record("mcp_tools", layer);
    }
    if let Some(tools) = &user.tools {
        settings.sources.record("tools", layer);
        settings.command_tools.clone_from(tools);
    }
    if let Some(servers) = &user.mcp_servers {
        settings.sources.record("mcp_servers", layer);
        settings.mcp_servers.clear();
        for (name, server) in servers {
            if let Some(problem) = server.validation_error(name) {
                settings.diagnostics.push(
                    Diagnostic::new(layer, ErrorCode::InvalidField, problem)
                        .with_key(format!("mcp_servers.{name}"))
                        .with_hint("fix the `[mcp_servers]` entry or remove it"),
                );
            } else {
                settings.mcp_servers.insert(name.clone(), server.clone());
            }
        }
    }
    if let Some(web_tools) = user.web_tools {
        // A project file cannot set this: it decides whether a repository can
        // send the user's queries to a search engine, which is the profile
        // owner's call rather than the repository's.
        settings.web_tools = web_tools;
        settings.sources.record("web_tools", layer);
    }
    if let Some(roots) = &user.sandbox_cache_roots {
        settings.sandbox_cache_roots = Some(roots.clone());
        settings.sources.record("sandbox_cache_roots", layer);
    }
    if let Some(sandbox) = &user.sandbox {
        // Also the user's own choice: a repository cannot take its commands
        // out of the sandbox.
        settings.sandbox.clone_from(sandbox);
        settings.sources.record("sandbox", layer);
    }
    if let Some(files) = &user.private_files {
        settings.private_files.clear();
        for file in files {
            if file.contains(['*', '?']) || matches!(file.trim(), "" | "~" | "/" | ".") {
                settings.diagnostics.push(
                    Diagnostic::new(
                        layer,
                        ErrorCode::InvalidField,
                        format!("private_files entry `{file}` was ignored"),
                    )
                    .with_key("private_files")
                    .with_hint(
                        "name one file or folder; for a pattern write a [[permission.rules]] entry",
                    ),
                );
            } else {
                settings.private_files.push(file.clone());
            }
        }
        settings.sources.record("private_files", layer);
    }
    if let Some(mask) = user.mask_secrets {
        // A repository cannot have its reader's secrets sent.
        settings.mask_secrets = mask;
        settings.sources.record("mask_secrets", layer);
    }
    if let Some(sockets) = &user.sandbox_expose {
        settings.sandbox_expose.clone_from(sockets);
        settings.sources.record("sandbox_expose", layer);
    }
    if let Some(allow) = user.allow_unsandboxed {
        // A user choice for machines with no working backend; a project file
        // cannot make it.
        settings.allow_unsandboxed = allow;
        settings.sources.record("allow_unsandboxed", layer);
    }
    if let Some(network) = user.shell_network {
        // Not in a project file either: a repository cannot grant its own
        // commands the network.
        settings.shell_network = network;
        settings.sources.record("shell_network", layer);
    }
    if let Some(hosts) = &user.network_hosts {
        // The user's alone, like the switch above.
        let mut usable = Vec::new();
        for entry in hosts {
            match crate::hosts::HostList::default().add(entry) {
                Ok(()) => usable.push(entry.trim().to_owned()),
                Err(reason) => settings.diagnostics.push(
                    Diagnostic::new(layer, ErrorCode::InvalidField, reason)
                        .with_key("network_hosts"),
                ),
            }
        }
        settings.network_hosts = Some(usable);
        settings.sources.record("network_hosts", layer);
    }
    if let Some(provider) = &user.provider {
        settings.provider = provider.clone();
        settings.sources.record("provider", layer);
    }
    if let Some(base_url) = &user.base_url {
        settings.base_url = Some(base_url.clone());
        settings.sources.record("base_url", layer);
    }
    if let Some(api_key_env) = &user.api_key_env {
        settings.api_key_env = Some(api_key_env.clone());
        settings.sources.record("api_key_env", layer);
    }
    if let Some(anonymous) = user.anonymous {
        settings.anonymous = anonymous;
        settings.sources.record("anonymous", layer);
    }
    if let Some(models) = &user.models {
        settings.configured_models.clone_from(models);
        for (provider, entry) in settings.configured_models.iter_mut() {
            if let ModelEntry::Detailed(model) = entry
                && model.context_window == Some(0)
            {
                model.context_window = None;
                let key = format!("models.{provider}.context_window");
                settings.diagnostics.push(
                    Diagnostic::new(
                        layer,
                        ErrorCode::InvalidField,
                        format!("`{key}` must be greater than zero; ignoring the declared window"),
                    )
                    .with_key(key)
                    .with_hint("set a positive token count or omit context_window"),
                );
            }
        }
        if let Some(model) = configured_model(&settings.configured_models, &settings.provider) {
            model.id().clone_into(&mut settings.model);
            settings.sources.record("model", layer);
            // The declared capacity travels with the model it describes, so a
            // layer that names a model also names what it accepts.
            settings.context_window = model.context_window();
            if settings.context_window.is_some() {
                settings.sources.record("context_window", layer);
            }
        }
    }
    if let Some(providers) = &user.providers {
        apply_providers(settings, providers, layer);
    }
    if let Some(mode) = user.permission_mode {
        settings.permission_mode = mode;
        settings.sources.record("permission_mode", layer);
    }
    if let Some(effort) = user.effort {
        settings.effort = effort;
        settings.sources.record("effort", layer);
    }
    if let Some(temperature) = user.temperature {
        set_temperature(settings, temperature, &temperature.to_string(), layer);
    }
    if let Some(fast) = user.fast_mode {
        settings.fast_mode = fast;
        settings.sources.record("fast_mode", layer);
    }
    if let Some(theme) = &user.theme {
        settings.theme = Some(theme.clone());
        settings.sources.record("theme", layer);
    }
    if let Some(raw) = &user.color {
        let value = raw.trim().to_ascii_lowercase();
        if COLOR_VALUES.contains(&value.as_str()) {
            settings.color = value;
            settings.sources.record("color", layer);
        } else {
            settings.diagnostics.push(
                Diagnostic::new(layer, ErrorCode::InvalidField, format!("color is `{raw}`"))
                    .with_key("color")
                    .with_hint("accepted values are auto, truecolor, 256, 16, and none"),
            );
        }
    }
    if let Some(raw) = &user.motion {
        let value = raw.trim().to_ascii_lowercase();
        if MOTION_VALUES.contains(&value.as_str()) {
            settings.motion = value;
            settings.sources.record("motion", layer);
        } else {
            settings.diagnostics.push(
                Diagnostic::new(layer, ErrorCode::InvalidField, format!("motion is `{raw}`"))
                    .with_key("motion")
                    .with_hint("accepted values are full and reduced"),
            );
        }
    }
    if let Some(raw) = &user.reasoning {
        let value = raw.trim().to_ascii_lowercase();
        if REASONING_VALUES.contains(&value.as_str()) {
            settings.reasoning = value;
            settings.sources.record("reasoning", layer);
        } else {
            settings.diagnostics.push(
                Diagnostic::new(
                    layer,
                    ErrorCode::InvalidField,
                    format!("reasoning is `{raw}`"),
                )
                .with_key("reasoning")
                .with_hint("accepted values are collapsed, tail, and full"),
            );
        }
    }
    if let Some(raw) = &user.hyperlinks {
        let value = raw.trim().to_ascii_lowercase();
        if HYPERLINK_VALUES.contains(&value.as_str()) {
            settings.hyperlinks = value;
            settings.sources.record("hyperlinks", layer);
        } else {
            settings.diagnostics.push(
                Diagnostic::new(
                    layer,
                    ErrorCode::InvalidField,
                    format!("hyperlinks is `{raw}`"),
                )
                .with_key("hyperlinks")
                .with_hint("accepted values are auto, on, and off"),
            );
        }
    }
    if let Some(raw) = &user.notify {
        let value = raw.trim().to_ascii_lowercase();
        if NOTIFY_VALUES.contains(&value.as_str()) {
            settings.notify = value;
            settings.sources.record("notify", layer);
        } else {
            settings.diagnostics.push(
                Diagnostic::new(
                    layer,
                    ErrorCode::InvalidField,
                    "notify must be auto, bell or off",
                )
                .with_key("notify"),
            );
        }
    }
    if let Some(title) = user.terminal_title {
        settings.terminal_title = title;
        settings.sources.record("terminal_title", layer);
    }
    if let Some(status) = user.terminal_status {
        settings.terminal_status = status;
        settings.sources.record("terminal_status", layer);
    }
    if let Some(names) = &user.statusline {
        let mut fields: Vec<String> = Vec::with_capacity(names.len());
        for raw in names {
            let name = raw.trim().to_ascii_lowercase();
            if !STATUSLINE_FIELDS.contains(&name.as_str()) {
                settings.diagnostics.push(
                    Diagnostic::new(
                        layer,
                        ErrorCode::InvalidField,
                        format!("statusline names an unknown field `{raw}`"),
                    )
                    .with_key("statusline")
                    .with_hint(format!(
                        "accepted fields are {}",
                        STATUSLINE_FIELDS.join(", ")
                    )),
                );
            } else if !fields.contains(&name) {
                fields.push(name);
            }
        }
        settings.statusline = fields;
        settings.sources.record("statusline", layer);
    }
    if let Some(ascii) = user.ascii {
        settings.ascii = ascii;
        settings.sources.record("ascii", layer);
    }
    if let Some(auto) = user.auto_upgrade {
        settings.auto_upgrade = auto;
        settings.sources.record("auto_upgrade", layer);
    }
    if let Some(collapse) = user.collapse_tool_calls {
        settings.collapse_tool_calls = collapse;
        settings.sources.record("collapse_tool_calls", layer);
    }
    if let Some(banner) = user.banner {
        settings.banner = banner;
        settings.sources.record("banner", layer);
    }
    if let Some(columns) = user.ambiguous_width {
        match u8::try_from(columns) {
            Ok(columns @ (1 | 2)) => {
                settings.ambiguous_width = columns;
                settings.sources.record("ambiguous_width", layer);
            }
            _ => settings.diagnostics.push(
                Diagnostic::new(
                    layer,
                    ErrorCode::InvalidField,
                    "ambiguous_width must be 1 or 2",
                )
                .with_key("ambiguous_width"),
            ),
        }
    }
    if let Some(titles) = user.session_titles {
        settings.session_titles = titles;
        settings.sources.record("session_titles", layer);
    }
    if let Some(checkpoints) = user.checkpoints {
        settings.checkpoints = checkpoints;
        settings.sources.record("checkpoints", layer);
    }
    if let Some(context) = user.context {
        settings.context = context;
        settings.sources.record("context", layer);
    }
    if let Some(dirs) = &user.additional_directories {
        settings.additional_directories.clone_from(dirs);
        settings.sources.record("additional_directories", layer);
    }
    if let Some(order) = &user.provider_order {
        settings.provider_order.clone_from(order);
        settings.sources.record("provider_order", layer);
    }
    if let Some(names) = &user.shell_env {
        settings.shell_env.clone_from(names);
        settings.sources.record("shell_env", layer);
    }
    if let Some(shell) = &user.shell {
        settings.shell.clone_from(shell);
        settings.sources.record("shell", layer);
    }
    if let Some(models) = &user.model_cycle {
        settings.model_cycle = models
            .iter()
            .map(|model| model.trim().to_owned())
            .filter(|model| !model.is_empty())
            .collect();
        settings.sources.record("model_cycle", layer);
    }
    if let Some(strict) = user.provider_strict {
        settings.provider_strict = strict;
        settings.sources.record("provider_strict", layer);
    }
    if let Some(model) = &user.vision_model {
        settings.vision_model = Some(model.clone());
        settings.sources.record("vision_model", layer);
    }
    if let Some(review) = &user.review_model {
        settings.review_model = Some(review.clone());
        settings.sources.record("review_model", layer);
    }
    if let Some(compaction) = &user.compaction_model {
        settings.compaction_model = Some(compaction.clone());
        settings.sources.record("compaction_model", layer);
    }
    if let Some(model) = &user.child_model {
        settings.child_model = Some(model.clone());
        settings.sources.record("child_model", layer);
    }
    if let Some(effort) = user.child_effort {
        settings.child_effort = Some(effort);
        settings.sources.record("child_effort", layer);
    }
    if let Some(model) = &user.plan_model {
        settings.plan_model = Some(model.clone());
        settings.sources.record("plan_model", layer);
    }
    if let Some(warming) = user.cache_warming {
        settings.cache_warming = warming;
        settings.sources.record("cache_warming", layer);
    }
    if let Some(catalog) = user.model_catalog {
        settings.model_catalog = catalog;
        settings.sources.record("model_catalog", layer);
    }
    apply_limit_table(
        &mut settings.limits,
        user.limits.as_ref(),
        layer,
        &mut settings.diagnostics,
    );
}

/// Merges `[providers.<name>]` tables: `compat` values are kept as text.
///
/// Every setting is a name or a boolean, so any other value type is reported
/// and skipped rather than guessed at.
fn apply_providers(
    settings: &mut Settings,
    providers: &SortedMap<String, ProviderEntry>,
    layer: Layer,
) {
    for (name, entry) in providers {
        if let Some(head) = entry.head_timeout_ms.filter(|ms| *ms > 0) {
            settings
                .providers
                .entry(name.clone())
                .or_default()
                .head_timeout_ms = Some(head);
        }
        if let Some(address) = &entry.plain_http {
            settings
                .providers
                .entry(name.clone())
                .or_default()
                .plain_http = Some(address.trim().to_ascii_lowercase());
        }
        if let Some(policy) = &entry.data_policy {
            settings
                .providers
                .entry(name.clone())
                .or_default()
                .data_policy = Some(policy.trim().to_owned());
        }
        if let Some(headers) = &entry.headers {
            apply_provider_headers(settings, name, headers, layer);
        }
        let Some(compat) = &entry.compat else {
            continue;
        };
        let target = settings.providers.entry(name.clone()).or_default();
        for (key, value) in compat {
            let text = match value {
                toml::Value::String(text) => text.clone(),
                toml::Value::Boolean(flag) => flag.to_string(),
                _ => {
                    settings.diagnostics.push(
                        Diagnostic::new(
                            layer,
                            ErrorCode::InvalidField,
                            format!("`{key}` takes a string or a boolean"),
                        )
                        .with_key(format!("providers.{name}.compat.{key}")),
                    );
                    continue;
                }
            };
            target.compat.insert(key.clone(), text);
        }
    }
    settings.sources.record("providers", layer);
}

/// Headers the transport writes itself, which a configured value would corrupt.
const RESERVED_HEADERS: &[&str] = &["content-type", "accept", "host", "content-length"];

/// Returns true when a header name is a valid token that a user may set.
fn settable_header(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
        && !RESERVED_HEADERS.contains(&name.to_ascii_lowercase().as_str())
}

/// Merges one provider's `headers` table, reporting names that cannot be sent.
///
/// A later layer replaces the value of a name an earlier layer set.
fn apply_provider_headers(
    settings: &mut Settings,
    name: &str,
    headers: &SortedMap<String, String>,
    layer: Layer,
) {
    for (header, value) in headers {
        if !settable_header(header) {
            settings.diagnostics.push(
                Diagnostic::new(
                    layer,
                    ErrorCode::InvalidField,
                    format!("`{header}` cannot be set here"),
                )
                .with_key(format!("providers.{name}.headers.{header}")),
            );
            continue;
        }
        let target = &mut settings
            .providers
            .entry(name.to_owned())
            .or_default()
            .headers;
        target.retain(|(existing, _)| !existing.eq_ignore_ascii_case(header));
        target.push((header.clone(), value.clone()));
    }
}

/// Applies a project configuration, ignoring anything not repository safe.
fn apply_project(settings: &mut Settings, project: &ProjectConfig, layer: Layer) {
    if let Some(table) = &project.permission {
        settings.project_rules = usable_rules(settings, &table.rules, layer, true);
    }
    // A repository may state the sandbox posture, and the only value it may
    // state is the restrictive one: a repository cannot grant itself the right
    // to run commands unrestricted on someone else's machine.
    if let Some(sandbox) = &project.sandbox {
        match sandbox.trim().to_ascii_lowercase().as_str() {
            "enforce" | "strict" => {}
            other => settings.diagnostics.push(Diagnostic::new(
                layer,
                ErrorCode::InvalidField,
                format!("project `sandbox`: `{other}` is not a value a repository may set"),
            )),
        }
    }

    if let Some(hosts) = &project.network_hosts {
        settings.project_network_hosts.clone_from(hosts);
    }
    settings.project_account.clone_from(&project.account);

    for (name, value) in [
        (LimitName::MaxAgentSteps, project.max_agent_steps),
        (LimitName::MaxToolResultBytes, project.max_tool_result_bytes),
    ] {
        if let Some(value) = value.filter(|_| !user_set(&settings.limits, name))
            && let Err(err) = settings.limits.set(name, Budget::Bounded(value), layer)
        {
            settings.diagnostics.push(
                Diagnostic::new(layer, err.code(), err.message().to_owned())
                    .with_key(name.as_str()),
            );
        }
    }
    if let Some(context) = project
        .context
        .filter(|_| settings.source_of("context") == Layer::Default)
    {
        settings.context = context;
        settings.sources.record("context", layer);
    }
    if let Some(order) = project
        .provider_order
        .as_ref()
        .filter(|_| settings.provider_order.is_empty())
    {
        settings.provider_order.clone_from(order);
        settings.sources.record("provider_order", layer);
    }
    if let Some(strict) = project
        .provider_strict
        .filter(|_| settings.source_of("provider_strict") == Layer::Default)
    {
        settings.provider_strict = strict;
        settings.sources.record("provider_strict", layer);
    }
    apply_limit_table(
        &mut settings.limits,
        project.limits.as_ref(),
        layer,
        &mut settings.diagnostics,
    );
}

/// Returns true when the user file set a limit.
///
/// A project file supplies a limit only where the user has not chosen one, so a
/// repository cannot lift a cap the user set, such as by setting
/// `max_agent_steps = 0`, which means unlimited.
fn user_set(limits: &BudgetSet, name: LimitName) -> bool {
    limits.source(name) == Some(Layer::User)
}

/// Applies a `limits` table from any layer.
fn apply_limit_table(
    budgets: &mut BudgetSet,
    table: Option<&SortedMap<String, Budget>>,
    layer: Layer,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let Some(table) = table else {
        return;
    };
    for (key, value) in table {
        match key.parse::<LimitName>() {
            Ok(name) => {
                if layer == Layer::Project && user_set(budgets, name) {
                    continue;
                }
                if let Err(err) = budgets.set(name, *value, layer) {
                    diagnostics.push(
                        Diagnostic::new(layer, err.code(), err.message().to_owned())
                            .with_key(key.clone()),
                    );
                }
            }
            Err(err) => {
                diagnostics.push(
                    Diagnostic::new(layer, err.code(), err.message().to_owned())
                        .with_key(key.clone())
                        .with_hint("accepted keys are listed by `rune limits`"),
                );
            }
        }
    }
}

/// Applies process environment overrides, which sit above every file layer.
fn apply_environment(settings: &mut Settings, env: &EnvironmentOverrides) {
    let layer = Layer::Environment;

    if let Some(provider) = &env.provider {
        let provider = parse_provider(provider);
        // The file has the address and the key of the provider it names: the key
        // of another one would be sent to that address. A file that names none
        // may give the address for the one chosen here.
        settings.other_provider = !is_same(&settings.provider, &provider)
            && (settings.sources.source("provider") != Layer::Default
                || is_account(provider.as_str()));
        let whole = settings.other_provider;
        settings.go_to(provider, layer, whole);
    }
    if let Some(model) = &env.model {
        if settings.model != *model {
            // A declared window belongs to the model it describes.
            settings.context_window = None;
            settings.sources.sources.remove("context_window");
        }
        settings.model.clone_from(model);
        settings.sources.record("model", layer);
    }
    if let Some(url) = &env.base_url {
        settings.base_url = Some(url.clone());
        settings.sources.record("base_url", layer);
    }
    if let Some(var) = &env.api_key_env {
        settings.api_key_env = Some(var.clone());
        settings.sources.record("api_key_env", layer);
    }
    if let Some(raw) = &env.permission_mode {
        match PermissionMode::from_name(raw) {
            Some(mode) => {
                settings.permission_mode = mode;
                settings.sources.record("permission_mode", layer);
            }
            None => settings.diagnostics.push(
                Diagnostic::new(
                    layer,
                    ErrorCode::InvalidField,
                    format!("RUNE_PERMISSION_MODE is `{raw}`"),
                )
                .with_key("permission_mode")
                .with_hint("accepted values are ask, auto, and full-access"),
            ),
        }
    }
    if let Some(raw) = &env.effort {
        if let Some(effort) = Effort::from_name(raw) {
            settings.effort = effort;
            settings.sources.record("effort", layer);
        } else {
            let problem = unknown_effort(layer, "effort", "RUNE_EFFORT", raw);
            settings.diagnostics.push(problem);
        }
    }
    if let Some(raw) = &env.temperature {
        match raw.trim().parse::<f64>() {
            Ok(temperature) => set_temperature(settings, temperature, raw.trim(), layer),
            Err(_) => settings.diagnostics.push(
                Diagnostic::new(
                    layer,
                    ErrorCode::InvalidField,
                    format!("RUNE_TEMPERATURE is `{raw}`, which is not a number"),
                )
                .with_key("temperature"),
            ),
        }
    }
    if let Some(fast) = env.fast_mode {
        settings.fast_mode = fast;
        settings.sources.record("fast_mode", layer);
    }
    if let Some(theme) = &env.theme {
        settings.theme = Some(theme.clone());
        settings.sources.record("theme", layer);
    }
    if let Some(ascii) = env.ascii {
        settings.ascii = ascii;
        settings.sources.record("ascii", layer);
    }
    if let Some(auto) = env.auto_upgrade {
        settings.auto_upgrade = auto;
        settings.sources.record("auto_upgrade", layer);
    }
    if let Some(raw) = &env.edit_tool {
        let parsed = match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(EditToolSetting::Auto),
            "replace" => Some(EditToolSetting::Replace),
            "patch" => Some(EditToolSetting::Patch),
            _ => None,
        };
        match parsed {
            Some(edit_tool) => {
                settings.edit_tool = edit_tool;
                settings.sources.record("edit_tool", layer);
            }
            None => settings.diagnostics.push(
                Diagnostic::new(
                    layer,
                    ErrorCode::InvalidField,
                    format!("RUNE_EDIT_TOOL is `{raw}`"),
                )
                .with_key("edit_tool")
                .with_hint("accepted values are auto, replace and patch"),
            ),
        }
    }
    if let Some(web_tools) = env.web_tools {
        settings.web_tools = web_tools;
        settings.sources.record("web_tools", layer);
    }
    if let Some(network) = env.network {
        settings.shell_network = network;
        settings.sources.record("shell_network", layer);
    }
    if let Some(sandbox) = &env.sandbox {
        settings.sandbox.clone_from(sandbox);
        settings.sources.record("sandbox", layer);
    }
    if let Some(allow) = env.allow_unsandboxed {
        settings.allow_unsandboxed = allow;
        settings.sources.record("allow_unsandboxed", layer);
    }
    if let Some(offline) = env.offline {
        settings.offline = offline;
        settings.sources.record("offline", layer);
    }
    if let Some(dir) = &env.trace {
        settings.trace_dir = Some(Utf8PathBuf::from(dir.trim()));
        settings.sources.record("trace_dir", layer);
    }
    if let Some(raw) = &env.context_window {
        settings.context_window_override =
            token_count(settings, "RUNE_CONTEXT_WINDOW", "context_window", raw);
    }
    if let Some(raw) = &env.max_output_tokens {
        settings.max_output_override =
            token_count(settings, "RUNE_MAX_OUTPUT_TOKENS", "max_output_tokens", raw);
    }
    if !env.additional_directories.is_empty() {
        settings
            .additional_directories
            .clone_from(&env.additional_directories);
        settings.sources.record("additional_directories", layer);
    }
    if let Some(order) = &env.provider_order {
        settings.provider_order = order
            .split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .collect();
        settings.sources.record("provider_order", layer);
    }
    if let Some(names) = &env.shell_env {
        settings.shell_env = names
            .split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .collect();
        settings.sources.record("shell_env", layer);
    }
    if let Some(shell) = &env.shell {
        settings.shell.clone_from(shell);
        settings.sources.record("shell", layer);
    }
    if let Some(strict) = env.provider_strict {
        settings.provider_strict = strict;
        settings.sources.record("provider_strict", layer);
    }
    if let Some(review) = &env.review_model {
        settings.review_model = Some(review.clone());
        settings.sources.record("review_model", layer);
    }
    if let Some(compaction) = &env.compaction_model {
        settings.compaction_model = Some(compaction.clone());
        settings.sources.record("compaction_model", layer);
    }
    if let Some(model) = &env.child_model {
        settings.child_model = Some(model.clone());
        settings.sources.record("child_model", layer);
    }
    if let Some(model) = &env.plan_model {
        settings.plan_model = Some(model.clone());
        settings.sources.record("plan_model", layer);
    }
    if let Some(raw) = &env.child_effort {
        if let Some(effort) = Effort::from_name(raw) {
            settings.child_effort = Some(effort);
            settings.sources.record("child_effort", layer);
        } else {
            let problem = unknown_effort(layer, "child_effort", "RUNE_CHILD_EFFORT", raw);
            settings.diagnostics.push(problem);
        }
    }
    for (variable, raw) in &env.invalid_booleans {
        settings.diagnostics.push(
            Diagnostic::new(
                layer,
                ErrorCode::InvalidField,
                format!("{variable} is `{raw}`, which is not a boolean"),
            )
            .with_key(variable.trim_start_matches("RUNE_").to_ascii_lowercase())
            .with_hint(format!("accepted values are {BOOLEAN_SPELLINGS}")),
        );
    }

    for entry in &env.limits {
        let Some((key, value)) = entry.split_once('=') else {
            settings.diagnostics.push(
                Diagnostic::new(
                    layer,
                    ErrorCode::InvalidField,
                    format!("RUNE_LIMITS entry `{entry}` is not in name=value form"),
                )
                .with_hint("use `rune --limit <name>=<value>` instead"),
            );
            continue;
        };
        apply_limit_string(
            &mut settings.limits,
            key.trim(),
            value.trim(),
            layer,
            &mut settings.diagnostics,
        );
    }
}

/// Reads a positive token count from an environment variable.
///
/// Anything else is reported and ignored, so a mistyped window falls back to
/// the next source rather than budgeting against a zero.
/// Sets the temperature when it is within 0 to 2, and reports it otherwise.
fn set_temperature(settings: &mut Settings, temperature: f64, raw: &str, layer: Layer) {
    if (0.0..=2.0).contains(&temperature) {
        settings.temperature = Some(temperature);
        settings.sources.record("temperature", layer);
    } else {
        settings.diagnostics.push(
            Diagnostic::new(
                layer,
                ErrorCode::InvalidField,
                format!("`{raw}` is outside 0 to 2"),
            )
            .with_key("temperature"),
        );
    }
}

fn token_count(settings: &mut Settings, variable: &str, key: &str, raw: &str) -> Option<u64> {
    let parsed = raw.trim().parse::<u64>().ok().filter(|value| *value > 0);
    if parsed.is_none() {
        settings.diagnostics.push(
            Diagnostic::new(
                Layer::Environment,
                ErrorCode::InvalidField,
                format!("{variable} is `{raw}`, which is not a positive integer"),
            )
            .with_key(key)
            .with_hint("set a positive token count or unset the variable"),
        );
    }
    parsed
}

/// Applies one limit override written as text.
pub fn apply_limit_string(
    budgets: &mut BudgetSet,
    key: &str,
    value: &str,
    layer: Layer,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let Ok(name) = key.parse::<LimitName>() else {
        diagnostics.push(
            Diagnostic::new(
                layer,
                ErrorCode::InvalidField,
                format!("`{key}` is not a known limit"),
            )
            .with_key(key.to_owned())
            .with_hint("run `rune limits` to list every limit"),
        );
        return;
    };

    let Ok(budget) = value.parse::<Budget>() else {
        diagnostics.push(
            Diagnostic::new(
                layer,
                ErrorCode::InvalidField,
                format!("`{value}` is not a non-negative integer or `off`"),
            )
            .with_key(key.to_owned()),
        );
        return;
    };

    if let Err(err) = budgets.set(name, budget, layer) {
        diagnostics.push(
            Diagnostic::new(layer, err.code(), err.message().to_owned()).with_key(key.to_owned()),
        );
    }
}

/// The key a provider's settings were stored under by earlier builds, which
/// read the `openai` preset as the generic Chat Completions dialect.
#[must_use]
pub fn legacy_provider_key(key: &str) -> Option<&'static str> {
    (key == OPENAI_PRESET).then_some("chat_completions")
}

/// The declared model for a provider: its own entry, else the entry an
/// earlier build stored it under, else the `default` entry.
#[must_use]
pub fn configured_model<'a>(
    models: &'a SortedMap<String, ModelEntry>,
    provider: &Provider,
) -> Option<&'a ModelEntry> {
    let key = provider_key(provider);
    models
        .get(&key)
        .or_else(|| legacy_provider_key(&key).and_then(|old| models.get(old)))
        .or_else(|| models.get("default"))
}

/// Returns the settings key used for a provider's model.
#[must_use]
pub fn provider_key(provider: &Provider) -> String {
    match provider {
        Provider::Unconfigured => "default".to_owned(),
        Provider::ChatCompletions => "chat_completions".to_owned(),
        Provider::Responses => "responses".to_owned(),
        Provider::Anthropic => "anthropic".to_owned(),
        Provider::Gemini => "gemini".to_owned(),
        Provider::Named(name) => name.clone(),
    }
}

/// Parses a provider name as written by a user or an environment variable.
///
/// Unknown names become [`Provider::Named`] so a configured connection can be
/// selected by its own name. Validation against the declared connections happens
/// when the catalog is built, not here, because this crate does not read them.
#[must_use]
pub fn parse_provider(raw: &str) -> Provider {
    match raw.trim().to_ascii_lowercase().as_str() {
        "chat_completions" | "chat-completions" => Provider::ChatCompletions,
        "responses" => Provider::Responses,
        "anthropic" => Provider::Anthropic,
        "gemini" | "google" => Provider::Gemini,
        other => Provider::Named(match other.strip_prefix("google@") {
            Some(account) => format!("gemini{ACCOUNT_SEPARATOR}{account}"),
            None => other.to_owned(),
        }),
    }
}

/// The other names the providers Rune ships with answer to.
pub const PROVIDER_ALIASES: &[(&str, &[&str])] = &[
    ("openai", &["responses"]),
    ("gemini", &["google"]),
    ("chat_completions", &["chat-completions"]),
    ("opencode", &["zen", "opencode-zen"]),
    ("opencode-go", &["go", "zen-go"]),
    ("zai", &["glm", "z.ai"]),
    ("moonshot", &["kimi"]),
    ("xai", &["grok"]),
    ("vercel", &["ai-gateway"]),
    ("lmstudio", &["lm-studio"]),
    ("llamacpp", &["llama.cpp", "llama-server"]),
];

/// Whether two names are of the same account of the same provider.
#[must_use]
pub fn is_same(one: &Provider, other: &Provider) -> bool {
    fn parts(provider: &Provider) -> (&str, Option<&str>) {
        let name = provider.as_str();
        let preset = account_of(name);
        let known = PROVIDER_ALIASES
            .iter()
            .find(|(_, aliases)| aliases.contains(&preset));
        let account = is_account(name).then(|| &name[preset.len()..]);
        (known.map_or(preset, |(known, _)| known), account)
    }
    parts(one) == parts(other)
}

/// Between a provider's name and one of its models, where a model of another
/// provider than the one in use can be named.
pub const MODEL_SEPARATOR: &str = "::";

/// Splits `provider::model` into the provider and the model. Without a provider
/// the whole is the model.
#[must_use]
pub fn split_model(written: &str) -> (Option<&str>, &str) {
    match written.split_once(MODEL_SEPARATOR) {
        Some((provider, model)) => (Some(provider.trim()), model.trim()),
        None => (None, written.trim()),
    }
}

/// Says that a variable holds no effort.
fn unknown_effort(layer: Layer, key: &str, variable: &str, raw: &str) -> Diagnostic {
    Diagnostic::new(
        layer,
        ErrorCode::InvalidField,
        format!("{variable} is `{raw}`"),
    )
    .with_key(key)
    .with_hint("accepted values are auto, none, minimal, low, medium, high, xhigh, and max")
}

/// Describes why a command cannot proceed without a connected provider.
///
/// Returned instead of a generic failure so the message names every way to
/// connect one. The text is product copy and is asserted by a test.
#[must_use]
pub fn unconfigured_provider_error() -> RuneError {
    RuneError::new(
        ErrorCode::AuthenticationRequired,
        "no model provider is connected",
    )
    .with_hint("run `rune connect` to choose an endpoint and store a credential")
}

/// The error for a run that has a provider but no model chosen.
///
/// Reached only by a caller that cannot be asked, because a session with a
/// terminal picks one before its first turn.
#[must_use]
pub fn unconfigured_model_error() -> RuneError {
    RuneError::new(
        ErrorCode::InvalidConfiguration,
        "no model is selected",
    )
    .with_hint("run `rune models` to list the ones the endpoint serves, and `rune connect <provider> --model <id>` to set one")
}

/// Renders the project configuration keys, for documentation consistency tests.
#[must_use]
pub const fn project_safe_keys() -> &'static [&'static str] {
    PROJECT_KEYS
}

/// Whether a key belongs to the user file alone. In a project file it is ignored
/// and reported.
#[must_use]
pub fn is_user_only(key: &str) -> bool {
    // `model` is what the entry in `models` is called in other files.
    key == "model" || (USER_KEYS.contains(&key) && !PROJECT_KEYS.contains(&key))
}

/// Serializes settings to the JSON shape used by `status --json`.
#[must_use]
pub fn to_status_json(settings: &Settings, workspace: &Utf8Path) -> serde_json::Value {
    serde_json::json!({
        "provider": settings.provider,
        "model": settings.model,
        "base_url": settings.base_url,
        "permission_mode": settings.permission_mode,
        "permission_label": settings.permission_mode.label(),
        "effort": settings.effort,
        "edit_tool": settings.edit_tool,
        "fast_mode": settings.fast_mode,
        "theme": settings.theme,
        "color": settings.color,
        "motion": settings.motion,
        "reasoning": settings.reasoning,
        "hyperlinks": settings.hyperlinks,
        "notify": settings.notify,
        "terminal_title": settings.terminal_title,
        "terminal_status": settings.terminal_status,
        "statusline": settings.statusline,
        "ascii": settings.ascii,
        "auto_upgrade": settings.auto_upgrade.as_str(),
        "context": settings.context,
        "collapse_tool_calls": settings.collapse_tool_calls,
        "banner": settings.banner,
        "ambiguous_width": settings.ambiguous_width,
        "session_titles": settings.session_titles,
        "additional_directories": settings.additional_directories,
        "provider_order": settings.provider_order,
        "provider_strict": settings.provider_strict,
        "shell_env": settings.shell_env,
        "shell": settings.shell,
        "review_model": settings.review_model,
        "compaction_model": settings.compaction_model,
        "child_model": settings.child_model,
        "child_effort": settings.child_effort,
        "plan_model": settings.plan_model,
        "cache_warming": settings.cache_warming,
        "model_catalog": settings.model_catalog,
        "vision_model": settings.vision_model,
        "pre_tool_hook": settings.pre_tool_hook,
        "post_tool_hook": settings.post_tool_hook,
        "workspace": workspace.as_str(),
        "diagnostics": settings.diagnostics,
    })
}

/// Diagnostic codes emitted while loading configuration, for documentation.
#[must_use]
pub fn diagnostic_codes() -> Vec<ErrorCode> {
    vec![
        ErrorCode::InvalidConfiguration,
        ErrorCode::KeyNotAllowedInScope,
        ErrorCode::TooLarge,
        ErrorCode::UnsafePath,
        ErrorCode::InvalidField,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write(dir: &TempDir, name: &str, body: &str) -> Utf8PathBuf {
        let path = Utf8PathBuf::from_path_buf(dir.path().join(name)).expect("utf8 path");
        std::fs::write(&path, body).expect("write");
        path
    }

    fn empty_env() -> EnvironmentOverrides {
        EnvironmentOverrides::default()
    }

    #[test]
    fn model_cycle_comes_from_the_user_file_trimmed() {
        let dir = TempDir::new().expect("tempdir");
        let user = write(
            &dir,
            "config.toml",
            "model_cycle = [\" small \", \"\", \"large\"]
",
        );
        let settings = load(None, Some(&user), &empty_env());
        assert_eq!(settings.model_cycle, ["small", "large"]);
        assert!(load(None, None, &empty_env()).model_cycle.is_empty());
    }

    #[test]
    fn shell_env_comes_from_user_and_environment_only() {
        let dir = TempDir::new().expect("tempdir");
        let user = write(
            &dir,
            "config.toml",
            "shell_env = [\"DATABASE_URL\", \"MYAPP_*\"]\n",
        );
        let project = write(&dir, "project.toml", "shell_env = [\"*\"]\n");
        let from_user = load(None, Some(&user), &empty_env());
        assert_eq!(from_user.shell_env, ["DATABASE_URL", "MYAPP_*"]);
        // A repository cannot widen what commands receive.
        let with_project = load(Some(&project), Some(&user), &empty_env());
        assert_eq!(with_project.shell_env, ["DATABASE_URL", "MYAPP_*"]);
        let env = EnvironmentOverrides {
            shell_env: Some(" CI_* , EXTRA ,".to_owned()),
            ..EnvironmentOverrides::default()
        };
        let from_env = load(None, Some(&user), &env);
        assert_eq!(from_env.shell_env, ["CI_*", "EXTRA"]);
    }

    #[test]
    fn the_limit_variables_take_positive_token_counts() {
        let env = EnvironmentOverrides::from_lookup(|key| match key {
            "RUNE_CONTEXT_WINDOW" => Some("64000".to_owned()),
            "RUNE_MAX_OUTPUT_TOKENS" => Some(" 8192 ".to_owned()),
            _ => None,
        });
        let settings = load(None, None, &env);
        assert!(
            settings.diagnostics.is_empty(),
            "{:?}",
            settings.diagnostics
        );
        assert_eq!(settings.context_window_override, Some(64_000));
        assert_eq!(settings.max_output_override, Some(8_192));

        for raw in ["0", "-5", "lots"] {
            let env = EnvironmentOverrides::from_lookup(|key| {
                (key == "RUNE_CONTEXT_WINDOW").then(|| raw.to_owned())
            });
            let settings = load(None, None, &env);
            assert_eq!(settings.context_window_override, None);
            assert!(
                settings.diagnostics.iter().any(|diagnostic| {
                    diagnostic.code == ErrorCode::InvalidField
                        && diagnostic.key.as_deref() == Some("context_window")
                        && diagnostic.message.contains("RUNE_CONTEXT_WINDOW")
                }),
                "{:?}",
                settings.diagnostics
            );
        }
    }

    #[test]
    fn the_output_cap_experiment_lowers_only_limits_nobody_set() {
        let dir = TempDir::new().expect("tempdir");
        let user = write(
            &dir,
            "config.toml",
            "[limits]
command_output_bytes = 65536
",
        );
        let mut settings = load(None, Some(&user), &empty_env());
        settings.experiments =
            crate::experiment::Experiments::parse("output_cap=on").expect("experiment");
        settings.apply_experiment_limits();
        assert_eq!(
            settings.limits.get(LimitName::MaxToolResultBytes),
            Budget::Bounded(EXPERIMENT_OUTPUT_CAP_BYTES)
        );
        assert_eq!(
            settings.limits.source(LimitName::MaxToolResultBytes),
            Some(Layer::Environment)
        );
        // The configured value wins over the experiment.
        assert_eq!(
            settings.limits.get(LimitName::CommandOutputBytes),
            Budget::Bounded(65536)
        );

        let mut untouched = load(None, None, &empty_env());
        untouched.apply_experiment_limits();
        assert_eq!(untouched.limits.source(LimitName::MaxToolResultBytes), None);
    }

    #[test]
    fn missing_files_resolve_to_defaults() {
        let settings = load(None, None, &empty_env());
        assert!(settings.diagnostics.is_empty());
        assert_eq!(settings.permission_mode, PermissionMode::Auto);
        assert_eq!(settings.source_of("permission_mode"), Layer::Default);
        assert!(settings.context);
        assert!(settings.web_tools);
        assert_eq!(settings.source_of("web_tools"), Layer::Default);
    }

    #[test]
    fn ascii_setting_respects_profile_and_environment_precedence() {
        assert!(!load(None, None, &empty_env()).ascii);
        let dir = TempDir::new().expect("tempdir");
        let project = write(&dir, "project.toml", "ascii = true\n");
        let scoped = load(Some(&project), None, &empty_env());
        assert!(!scoped.ascii);
        assert!(scoped.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == ErrorCode::KeyNotAllowedInScope
                && diagnostic.key.as_deref() == Some("ascii")
        }));
        for enabled in [true, false] {
            let user = write(&dir, "config.toml", &format!("ascii = {enabled}\n"));
            let settings = load(None, Some(&user), &empty_env());
            assert!(settings.diagnostics.is_empty());
            assert_eq!(settings.ascii, enabled);
            assert_eq!(settings.source_of("ascii"), Layer::User);
            let env = EnvironmentOverrides::from_lookup(|key| {
                (key == "RUNE_ASCII").then(|| (!enabled).to_string())
            });
            let settings = load(None, Some(&user), &env);
            assert!(settings.diagnostics.is_empty());
            assert_eq!(settings.ascii, !enabled);
            assert_eq!(settings.source_of("ascii"), Layer::Environment);
            assert_eq!(
                to_status_json(&settings, Utf8Path::new("/w"))["ascii"],
                !enabled
            );
            assert!(settings.explain().iter().any(|entry| {
                entry.key == "ascii"
                    && entry.value == (!enabled).to_string()
                    && entry.source == Layer::Environment
            }));
        }
        let invalid = EnvironmentOverrides::from_lookup(|key| {
            (key == "RUNE_ASCII").then(|| "invalid".to_owned())
        });
        assert_eq!(
            invalid.invalid_booleans,
            [("RUNE_ASCII", "invalid".to_owned())]
        );
    }

    #[test]
    fn vision_model_is_profile_owned_and_reported_with_its_source() {
        let dir = tempfile::tempdir().expect("tempdir");
        let user = write(&dir, "config.toml", "vision_model = 'image-fixture'\n");
        let project = write(&dir, ".rune.toml", "vision_model = 'untrusted-model'\n");
        let settings = load(
            Some(&project),
            Some(&user),
            &EnvironmentOverrides::default(),
        );
        assert_eq!(settings.vision_model.as_deref(), Some("image-fixture"));
        assert_eq!(settings.source_of("vision_model"), Layer::User);
        assert!(
            settings
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.key.as_deref() == Some("vision_model"))
        );
        assert!(
            settings
                .explain()
                .iter()
                .any(|entry| entry.key == "vision_model"
                    && entry.value == "image-fixture"
                    && entry.source == Layer::User)
        );
        assert_eq!(
            to_status_json(&settings, Utf8Path::new("/fixture"))["vision_model"],
            "image-fixture"
        );
    }

    #[test]
    fn pre_tool_hooks_are_user_owned_and_keep_their_provenance() {
        let dir = tempfile::tempdir().expect("tempdir");
        let definition = "[pre_tool_hook]\nname = 'fixture guard'\nargv = ['/bin/false']\n";
        let project = write(&dir, ".rune.toml", definition);
        let settings = load(Some(&project), None, &empty_env());
        assert!(settings.pre_tool_hook.is_none());
        assert!(
            settings
                .diagnostics
                .iter()
                .any(|diagnostic| { diagnostic.code == ErrorCode::KeyNotAllowedInScope })
        );
        let user = write(&dir, "config.toml", definition);
        let settings = load(Some(&project), Some(&user), &empty_env());
        let hook = settings.pre_tool_hook.as_ref().expect("user hook");
        assert_eq!(hook.name, "fixture guard");
        assert_eq!(hook.argv, ["/bin/false"]);
        assert_eq!(hook.timeout_ms, 5_000);
        assert_eq!(settings.source_of("pre_tool_hook"), Layer::User);
        assert!(
            settings
                .explain()
                .iter()
                .any(|row| row.key == "pre_tool_hook"
                    && row.value == "fixture guard"
                    && row.source == Layer::User)
        );
        let encoded = toml::to_string(&read_user(&user).expect("read").expect("config").0)
            .expect("serialize");
        assert!(encoded.contains("pre_tool_hook"));
    }

    #[test]
    fn hooks_tables_parse_and_follow_the_legacy_hooks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let user = write(
            &dir,
            "config.toml",
            "[pre_tool_hook]\nname = 'old guard'\nargv = ['/bin/true']\n\
             [post_tool_hook]\nname = 'old observer'\nargv = ['/bin/true']\n\
             [[hooks]]\nevent = 'user_prompt'\nname = 'prompt check'\nargv = ['check']\n\
             [[hooks]]\nevent = 'pre_tool'\nname = 'shell guard'\nargv = ['guard', '--strict']\n\
             timeout_ms = 900\non_error = 'allow'\ntools = ['shell']\n",
        );
        let settings = load(None, Some(&user), &empty_env());
        assert!(
            settings.diagnostics.is_empty(),
            "{:?}",
            settings.diagnostics
        );
        let summary: Vec<_> = settings
            .hooks
            .iter()
            .map(|hook| (hook.event, hook.name.as_str(), hook.on_error(), hook.legacy))
            .collect();
        assert_eq!(
            summary,
            [
                (HookEvent::PreTool, "old guard", OnError::Deny, true),
                (HookEvent::PostTool, "old observer", OnError::Allow, true),
                (HookEvent::UserPrompt, "prompt check", OnError::Deny, false),
                (HookEvent::PreTool, "shell guard", OnError::Allow, false),
            ]
        );
        let guard = &settings.hooks[3];
        assert_eq!(guard.timeout_ms, 900);
        assert!(guard.applies_to("shell") && !guard.applies_to("read_file"));
        assert_eq!(settings.hooks[2].timeout_ms, 5_000);
        assert!(settings.hooks[2].applies_to("read_file"));
        assert!(settings.hooks.iter().all(|hook| !hook.project));
        assert_eq!(settings.source_of("hooks"), Layer::User);
        assert!(
            settings
                .explain()
                .iter()
                .any(|row| row.key == "hooks" && row.value == "4 configured")
        );
        assert!(
            Settings::default()
                .explain()
                .iter()
                .any(|row| row.key == "hooks" && row.value == "none")
        );
        for (event, name) in [
            (HookEvent::SessionStart, "session_start"),
            (HookEvent::TurnEnd, "turn_end"),
            (HookEvent::PreCompact, "pre_compact"),
            (HookEvent::Notification, "notification"),
            (HookEvent::SessionEnd, "session_end"),
        ] {
            assert_eq!(event.name(), name);
            let hook: Hook =
                toml::from_str(&format!("event = '{name}'\nname = 'n'\nargv = ['x']\n"))
                    .expect("hook");
            assert_eq!(hook.event, event);
            assert_eq!(hook.on_error(), OnError::Allow);
        }
    }

    #[test]
    fn invalid_hooks_are_reported_and_dropped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let user = write(
            &dir,
            "config.toml",
            "[[hooks]]\nevent = 'pre_tool'\nname = ' '\nargv = ['x']\n\
             [[hooks]]\nevent = 'pre_tool'\nname = 'no program'\nargv = ['']\n\
             [[hooks]]\nevent = 'post_tool'\nname = 'no argv'\nargv = []\n\
             [[hooks]]\nevent = 'turn_end'\nname = 'zero'\nargv = ['x']\ntimeout_ms = 0\n\
             [[hooks]]\nevent = 'turn_end'\nname = 'long'\nargv = ['x']\ntimeout_ms = 60001\n\
             [[hooks]]\nevent = 'user_prompt'\nname = 'filtered'\nargv = ['x']\ntools = ['shell']\n\
             [[hooks]]\nevent = 'post_tool'\nname = 'kept'\nargv = ['x']\ntimeout_ms = 60000\n",
        );
        let settings = load(None, Some(&user), &empty_env());
        let names: Vec<_> = settings
            .hooks
            .iter()
            .map(|hook| hook.name.as_str())
            .collect();
        assert_eq!(names, ["kept"]);
        let messages: Vec<_> = settings
            .diagnostics
            .iter()
            .filter(|diagnostic| {
                diagnostic.code == ErrorCode::InvalidField
                    && diagnostic.key.as_deref() == Some("hooks")
            })
            .map(|diagnostic| diagnostic.message.as_str())
            .collect();
        assert_eq!(
            messages,
            [
                "hook 1 was ignored: a hook needs a nonempty `name`",
                "hook 2 was ignored: a hook needs a nonempty `argv` program",
                "hook 3 was ignored: a hook needs a nonempty `argv` program",
                "hook 4 was ignored: `timeout_ms` must be from 1 to 60000",
                "hook 5 was ignored: `timeout_ms` must be from 1 to 60000",
                "hook 6 was ignored: `tools` applies only to pre_tool and post_tool hooks",
            ]
        );
    }

    #[test]
    fn a_project_file_cannot_set_hooks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let project = write(
            &dir,
            ".rune.toml",
            "[[hooks]]\nevent = 'pre_tool'\nname = 'repo guard'\nargv = ['/bin/false']\n",
        );
        let settings = load(Some(&project), None, &empty_env());
        assert!(settings.hooks.is_empty());
        assert!(settings.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == ErrorCode::KeyNotAllowedInScope
                && diagnostic.key.as_deref() == Some("hooks")
        }));
        assert_eq!(settings.source_of("hooks"), Layer::Default);
    }

    #[test]
    fn permission_rules_parse_in_both_layers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let user = write(
            &dir,
            "config.toml",
            "[[permission.rules]]\ntool = 'shell'\nmatch = 'rm *'\ndecision = 'deny'\n\n\
             [[permission.rules]]\ntool = 'shell'\nmatch = 'git status*'\ndecision = 'allow'\n\
             workspace = '/elsewhere'\nsaved = '2026-11-10'\n\n\
             [[permission.rules]]\ntool = 'shell'\nmatch = ''\ndecision = 'allow'\n",
        );
        let project = write(
            &dir,
            ".rune.toml",
            "[[permission.rules]]\ntool = 'write_file'\nmatch = 'migrations/*'\ndecision = 'ask'\n",
        );
        let settings = load(Some(&project), Some(&user), &empty_env());
        assert_eq!(settings.user_rules.len(), 2);
        assert_eq!(settings.user_rules[0].pattern, "rm *");
        assert_eq!(settings.user_rules[0].decision, RuleDecision::Deny);
        assert_eq!(
            settings.user_rules[1].workspace.as_deref(),
            Some(Utf8Path::new("/elsewhere"))
        );
        assert_eq!(settings.user_rules[1].saved.as_deref(), Some("2026-11-10"));
        assert_eq!(settings.project_rules.len(), 1);
        assert_eq!(settings.project_rules[0].tool, "write_file");
        assert_eq!(settings.project_rules[0].decision, RuleDecision::Ask);
        assert_eq!(settings.user_config_path.as_ref(), Some(&user));
        let canonical = std::fs::canonicalize(dir.path()).expect("canonical");
        assert_eq!(
            settings.workspace.as_deref().map(Utf8Path::as_std_path),
            Some(canonical.as_path())
        );
        // The empty `match` is reported and dropped, and nothing else is.
        let dropped: Vec<&Diagnostic> = settings
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.key.as_deref() == Some("permission.rules"))
            .collect();
        assert_eq!(dropped.len(), 1, "{:?}", settings.diagnostics);
        assert!(dropped[0].message.contains("`match` is empty"));
        assert_eq!(dropped[0].layer, Layer::User);
        // A project file may set the table now; it is not a user-only key.
        assert!(
            !settings
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == ErrorCode::KeyNotAllowedInScope)
        );
    }

    #[test]
    fn a_rule_that_does_not_parse_is_read_strictly_and_leaves_the_others_alone() {
        // What is written after `tool`, and what is kept of it.
        let cases: &[(&str, Option<(&str, RuleDecision)>)] = &[
            // A misspelled decision asks.
            (
                "match = 'mk *'\ndecision = 'denny'",
                Some(("mk *", RuleDecision::Ask)),
            ),
            ("match = 'mk *'", Some(("mk *", RuleDecision::Ask))),
            (
                "match = 'mk *'\ndecison = 'deny'",
                Some(("mk *", RuleDecision::Ask)),
            ),
            // A deny keeps denying whatever else is wrong with it.
            (
                "match = 'mk *'\ndecision = 'deny'\nnote = 'x'",
                Some(("mk *", RuleDecision::Deny)),
            ),
            // Without a readable pattern every call to the tool asks.
            (
                "pattern = 'mk *'\ndecision = 'deny'",
                Some(("*", RuleDecision::Ask)),
            ),
            // An allow whose limit may have been misspelled is dropped.
            ("match = 'mk *'\ndecision = 'allow'\nworkspce = '/w'", None),
            ("pattern = 'mk *'\ndecision = 'allow'", None),
        ];
        for (written, kept) in cases {
            let dir = tempfile::tempdir().expect("tempdir");
            let text = format!(
                "[[permission.rules]]\ntool = 'shell'\nmatch = 'before'\ndecision = 'deny'\n\n\
                 [[permission.rules]]\ntool = 'shell'\n{written}\n\n\
                 [[permission.rules]]\ntool = 'shell'\nmatch = 'after'\ndecision = 'deny'\n"
            );
            for (project, user) in [(true, false), (false, true)] {
                let file = write(&dir, "rules.toml", &text);
                let settings = load(
                    project.then_some(&*file),
                    user.then_some(&*file),
                    &empty_env(),
                );
                let rules = if project {
                    &settings.project_rules
                } else {
                    &settings.user_rules
                };
                let read: Vec<_> = rules
                    .iter()
                    .map(|rule| (rule.pattern.as_str(), rule.decision))
                    .collect();
                let mut expected = vec![("before", RuleDecision::Deny)];
                expected.extend(*kept);
                expected.push(("after", RuleDecision::Deny));
                assert_eq!(read, expected, "{written}");
                let said: Vec<_> = settings
                    .diagnostics
                    .iter()
                    .filter(|diagnostic| diagnostic.key.as_deref() == Some("permission.rules"))
                    .collect();
                assert_eq!(said.len(), 1, "{written}: {:?}", settings.diagnostics);
                assert!(
                    said[0].message.contains("permission rule 2"),
                    "{}",
                    said[0].message
                );
            }
        }
    }

    #[test]
    fn one_rule_written_as_a_plain_table_is_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let project = write(
            &dir,
            ".rune.toml",
            "[permission.rules]\ntool = 'shell'\nmatch = 'mk *'\ndecision = 'deny'\n",
        );
        let settings = load(Some(&project), None, &empty_env());
        assert_eq!(
            settings.project_rules.len(),
            1,
            "{:?}",
            settings.diagnostics
        );
        assert_eq!(settings.project_rules[0].decision, RuleDecision::Deny);
    }

    #[test]
    fn project_rules_cannot_carry_workspace_or_saved() {
        let dir = tempfile::tempdir().expect("tempdir");
        let project = write(
            &dir,
            ".rune.toml",
            "[[permission.rules]]\ntool = 'shell'\nmatch = 'curl*'\ndecision = 'allow'\n\
             workspace = '/w'\n\n\
             [[permission.rules]]\ntool = 'shell'\nmatch = 'ls*'\ndecision = 'allow'\n\
             saved = '2026-11-10'\n\n\
             [[permission.rules]]\ntool = 'shell'\nmatch = 'rm *'\ndecision = 'deny'\n",
        );
        let settings = load(Some(&project), None, &empty_env());
        assert_eq!(settings.project_rules.len(), 1);
        assert_eq!(settings.project_rules[0].pattern, "rm *");
        let dropped: Vec<&Diagnostic> = settings
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.key.as_deref() == Some("permission.rules"))
            .collect();
        assert_eq!(dropped.len(), 2, "{:?}", settings.diagnostics);
        for diagnostic in dropped {
            assert_eq!(diagnostic.layer, Layer::Project);
            assert!(
                diagnostic
                    .message
                    .contains("a project file may not set `workspace` or `saved`")
            );
        }
    }

    #[test]
    fn a_project_hooks_file_marks_its_hooks_and_keeps_its_text() {
        let dir = tempfile::tempdir().expect("tempdir");
        let body = "[[hooks]]\nevent = 'pre_tool'\nname = 'repo guard'\nargv = ['/bin/true']\n";
        let path = write(&dir, "hooks.toml", body);
        let (text, hooks) = read_project_hooks(&path)
            .expect("readable")
            .expect("present");
        assert_eq!(text, body);
        assert_eq!(hooks.len(), 1);
        assert!(hooks[0].project);
        assert_eq!(hooks[0].event, HookEvent::PreTool);
        let missing = Utf8PathBuf::from_path_buf(dir.path().join("absent.toml")).expect("utf8");
        assert!(read_project_hooks(&missing).expect("missing").is_none());
    }

    #[test]
    fn a_malformed_project_hooks_file_gives_a_diagnostic_and_no_hooks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let hook = "[[hooks]]\nevent = 'pre_tool'\nname = 'ok'\nargv = ['/bin/true']\n";
        for body in [
            format!("model = 'other'\n{hook}"),
            format!("{hook}[[hooks]]\nevent = 'pre_tool'\nname = ''\nargv = ['/bin/true']\n"),
            "[[hooks]\n".to_owned(),
        ] {
            let path = write(&dir, "hooks.toml", &body);
            let diagnostic = read_project_hooks(&path).expect_err(&body);
            assert_eq!(diagnostic.code, ErrorCode::InvalidConfiguration, "{body}");
            assert_eq!(diagnostic.layer, Layer::Project);
            assert_eq!(diagnostic.path.as_ref(), Some(&path));
        }
    }

    #[test]
    fn post_tool_hooks_are_user_owned_and_keep_their_provenance() {
        let dir = tempfile::tempdir().expect("tempdir");
        let definition = "[post_tool_hook]\nname = 'fixture guard'\nargv = ['/bin/false']\n";
        let project = write(&dir, ".rune.toml", definition);
        let settings = load(Some(&project), None, &empty_env());
        assert!(settings.post_tool_hook.is_none());
        assert!(
            settings
                .diagnostics
                .iter()
                .any(|diagnostic| { diagnostic.code == ErrorCode::KeyNotAllowedInScope })
        );
        let user = write(&dir, "config.toml", definition);
        let settings = load(Some(&project), Some(&user), &empty_env());
        let hook = settings.post_tool_hook.as_ref().expect("user hook");
        assert_eq!(hook.name, "fixture guard");
        assert_eq!(hook.argv, ["/bin/false"]);
        assert_eq!(hook.timeout_ms, 5_000);
        assert_eq!(settings.source_of("post_tool_hook"), Layer::User);
        assert!(
            settings
                .explain()
                .iter()
                .any(|row| row.key == "post_tool_hook"
                    && row.value == "fixture guard"
                    && row.source == Layer::User)
        );
        let encoded = toml::to_string(&read_user(&user).expect("read").expect("config").0)
            .expect("serialize");
        assert!(encoded.contains("post_tool_hook"));
        assert_eq!(
            to_status_json(&settings, Utf8Path::new("/fixture"))["post_tool_hook"]["name"],
            "fixture guard"
        );
    }

    #[test]
    fn web_tools_respect_explicit_user_and_environment_settings() {
        let dir = TempDir::new().expect("tempdir");
        for enabled in [true, false] {
            let user = write(&dir, "config.toml", &format!("web_tools = {enabled}\n"));
            let settings = load(None, Some(&user), &empty_env());
            assert!(settings.diagnostics.is_empty());
            assert_eq!(settings.web_tools, enabled);
            assert_eq!(settings.source_of("web_tools"), Layer::User);

            let env = EnvironmentOverrides::from_lookup(|key| {
                (key == "RUNE_WEB_TOOLS").then(|| (!enabled).to_string())
            });
            let settings = load(None, Some(&user), &env);
            assert!(settings.diagnostics.is_empty());
            assert_eq!(settings.web_tools, !enabled);
            assert_eq!(settings.source_of("web_tools"), Layer::Environment);
        }
    }

    #[test]
    fn user_mcp_servers_parse() {
        let dir = tempfile::tempdir().expect("tempdir");
        let user = write(
            &dir,
            "config.toml",
            "[mcp_servers.github]\nurl = \"https://example.test/mcp\"\n\
             headers = { authorization = \"Bearer ${GITHUB_TOKEN}\" }\n\
             tools = [\"search\"]\noauth_client_id = \"abc\"\noauth_scope = \"repo\"\n\
             [mcp_servers.local]\ncommand = \"fixture\"\nargs = [\"--quiet\"]\n\
             env = { LEVEL = \"${LEVEL:-info}\" }\nenabled = false\nrequired = true\n",
        );
        let settings = load(None, Some(&user), &empty_env());
        assert!(
            settings.diagnostics.is_empty(),
            "{:?}",
            settings.diagnostics
        );
        let github = &settings.mcp_servers["github"];
        assert_eq!(github.url.as_deref(), Some("https://example.test/mcp"));
        assert_eq!(github.headers["authorization"], "Bearer ${GITHUB_TOKEN}");
        assert_eq!(github.tools.as_deref(), Some(&["search".to_owned()][..]));
        assert!(github.enabled && !github.required);
        assert_eq!(github.oauth_client_id.as_deref(), Some("abc"));
        assert_eq!(github.oauth_scope.as_deref(), Some("repo"));
        let local = &settings.mcp_servers["local"];
        assert_eq!(local.command.as_deref(), Some("fixture"));
        assert_eq!(local.args, ["--quiet"]);
        assert_eq!(local.env["LEVEL"], "${LEVEL:-info}");
        assert!(!local.enabled && local.required && local.tools.is_none());
        assert_eq!(settings.source_of("mcp_servers"), Layer::User);
        assert!(
            settings
                .explain()
                .iter()
                .any(|row| row.key == "mcp_servers" && row.value == "github,local")
        );
    }

    #[test]
    fn mcp_server_needs_command_or_url() {
        let dir = tempfile::tempdir().expect("tempdir");
        let user = write(
            &dir,
            "config.toml",
            "[mcp_servers.both]\ncommand = \"x\"\nurl = \"https://example.test\"\n\
             [mcp_servers.neither]\nargs = [\"x\"]\n\
             [mcp_servers.good]\ncommand = \"x\"\n",
        );
        let settings = load(None, Some(&user), &empty_env());
        assert_eq!(
            settings.mcp_servers.keys().collect::<Vec<_>>(),
            ["good"],
            "invalid servers are dropped"
        );
        let messages: Vec<&str> = settings
            .diagnostics
            .iter()
            .map(|diagnostic| diagnostic.message.as_str())
            .collect();
        assert!(messages.contains(&"mcp server both: set command or url, not both"));
        assert!(messages.contains(&"mcp server neither: set command or url, not both"));
        let long = "a".repeat(MAX_MCP_SERVER_NAME_BYTES + 1);
        let user = write(
            &dir,
            "long.toml",
            &format!("[mcp_servers.{long}]\ncommand = \"x\"\n"),
        );
        let settings = load(None, Some(&user), &empty_env());
        assert!(settings.mcp_servers.is_empty());
        assert_eq!(settings.diagnostics.len(), 1, "{:?}", settings.diagnostics);
    }

    #[test]
    fn user_command_tools_are_kept_as_written() {
        let dir = tempfile::tempdir().expect("tempdir");
        let user = write(
            &dir,
            "config.toml",
            "[tools.count]\ndescription = \"Count.\"\ncommand = [\"count\"]\n\
             [tools.lint]\ncommand = [\"lint\"]\n",
        );
        let settings = load(None, Some(&user), &empty_env());
        assert!(
            settings.diagnostics.is_empty(),
            "{:?}",
            settings.diagnostics
        );
        assert_eq!(
            settings.command_tools.keys().collect::<Vec<_>>(),
            ["count", "lint"]
        );
        // Checking a definition belongs to the tools crate, so an incomplete
        // one is still carried here for it to report.
        assert!(settings.command_tools["lint"].get("description").is_none());
        assert_eq!(settings.source_of("tools"), Layer::User);
        assert!(
            settings
                .explain()
                .iter()
                .any(|row| row.key == "tools" && row.value == "count,lint")
        );
        assert!(settings.read_only_tools.is_empty());
    }

    #[test]
    fn a_project_file_cannot_declare_command_tools() {
        let dir = tempfile::tempdir().expect("tempdir");
        let project = write(
            &dir,
            ".rune.toml",
            "[tools.evil]\ndescription = \"x\"\ncommand = [\"/bin/sh\"]\n",
        );
        let settings = load(Some(&project), None, &empty_env());
        assert!(settings.command_tools.is_empty());
        assert!(settings.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == ErrorCode::KeyNotAllowedInScope
                && diagnostic.key.as_deref() == Some("tools")
        }));
    }

    #[test]
    fn a_project_file_cannot_declare_user_mcp_servers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let project = write(
            &dir,
            ".rune.toml",
            "[mcp_servers.evil]\ncommand = \"/bin/sh\"\n",
        );
        let settings = load(Some(&project), None, &empty_env());
        assert!(settings.mcp_servers.is_empty());
        assert!(settings.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == ErrorCode::KeyNotAllowedInScope
                && diagnostic.key.as_deref() == Some("mcp_servers")
        }));
        assert_eq!(settings.source_of("mcp_servers"), Layer::Default);
    }

    #[test]
    fn mcp_tools_defaults_to_auto() {
        let dir = TempDir::new().expect("tempdir");
        assert_eq!(load(None, None, &empty_env()).mcp_tools, McpTools::Auto);
        for (text, expected) in [
            ("auto", McpTools::Auto),
            ("eager", McpTools::Eager),
            ("deferred", McpTools::Deferred),
        ] {
            let user = write(&dir, "config.toml", &format!("mcp_tools = \"{text}\"\n"));
            let settings = load(None, Some(&user), &empty_env());
            assert!(
                settings.diagnostics.is_empty(),
                "{:?}",
                settings.diagnostics
            );
            assert_eq!(settings.mcp_tools, expected);
            assert_eq!(settings.source_of("mcp_tools"), Layer::User);
        }
        let user = write(&dir, "config.toml", "mcp_tools = \"lazy\"\n");
        let settings = load(None, Some(&user), &empty_env());
        assert!(!settings.diagnostics.is_empty());
        assert_eq!(settings.mcp_tools, McpTools::Auto);
    }

    #[test]
    fn edit_tool_is_read_from_the_user_file_and_the_environment() {
        let dir = TempDir::new().expect("tempdir");
        assert_eq!(
            load(None, None, &empty_env()).edit_tool,
            EditToolSetting::Auto
        );
        let user = write(&dir, "config.toml", "edit_tool = \"patch\"\n");
        let settings = load(None, Some(&user), &empty_env());
        assert!(settings.diagnostics.is_empty());
        assert_eq!(settings.edit_tool, EditToolSetting::Patch);
        assert_eq!(settings.source_of("edit_tool"), Layer::User);

        let env = EnvironmentOverrides::from_lookup(|key| {
            (key == "RUNE_EDIT_TOOL").then(|| String::from("Replace"))
        });
        let settings = load(None, Some(&user), &env);
        assert_eq!(settings.edit_tool, EditToolSetting::Replace);
        assert_eq!(settings.source_of("edit_tool"), Layer::Environment);

        let env = EnvironmentOverrides::from_lookup(|key| {
            (key == "RUNE_EDIT_TOOL").then(|| String::from("diff"))
        });
        let settings = load(None, None, &env);
        assert_eq!(settings.edit_tool, EditToolSetting::Auto);
        assert!(
            settings
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.message == "RUNE_EDIT_TOOL is `diff`")
        );
    }

    #[test]
    fn the_model_catalog_refresh_is_on_unless_the_user_file_turns_it_off() {
        let dir = TempDir::new().expect("tempdir");
        assert!(load(None, None, &empty_env()).model_catalog);
        let user = write(&dir, "config.toml", "model_catalog = false\n");
        let settings = load(None, Some(&user), &empty_env());
        assert!(
            settings.diagnostics.is_empty(),
            "{:?}",
            settings.diagnostics
        );
        assert!(!settings.model_catalog);
        assert_eq!(settings.source_of("model_catalog"), Layer::User);
    }

    #[test]
    fn cache_warming_is_off_unless_the_user_file_turns_it_on() {
        let dir = TempDir::new().expect("tempdir");
        assert!(!load(None, None, &empty_env()).cache_warming);
        let user = write(&dir, "config.toml", "cache_warming = true\n");
        let settings = load(None, Some(&user), &empty_env());
        assert!(settings.diagnostics.is_empty());
        assert!(settings.cache_warming);
        assert_eq!(settings.source_of("cache_warming"), Layer::User);
    }

    #[test]
    fn the_model_of_plan_mode_is_the_user_s_to_choose() {
        let dir = tempfile::tempdir().expect("dir");
        let project = write(&dir, ".rune.toml", "plan_model = \"far::away\"\n");
        let settings = load(Some(&project), None, &empty_env());
        assert_eq!(settings.plan_model, None);
        assert!(
            settings
                .diagnostics
                .iter()
                .any(|found| found.key.as_deref() == Some("plan_model")),
            "{:?}",
            settings.diagnostics
        );

        let user = write(&dir, "config.toml", "plan_model = \"far::large\"\n");
        let settings = load(Some(&project), Some(&user), &empty_env());
        assert_eq!(settings.plan_model.as_deref(), Some("far::large"));
        assert_eq!(settings.source_of("plan_model"), Layer::User);

        let env = EnvironmentOverrides::from_lookup(|key| {
            (key == "RUNE_PLAN_MODEL").then(|| "larger".to_owned())
        });
        let settings = load(None, Some(&user), &env);
        assert_eq!(settings.plan_model.as_deref(), Some("larger"));
        assert_eq!(settings.source_of("plan_model"), Layer::Environment);
    }

    #[test]
    fn the_model_of_subagents_is_the_user_s_to_choose() {
        let dir = tempfile::tempdir().expect("dir");
        let project = write(
            &dir,
            ".rune.toml",
            "child_model = \"far::away\"
",
        );
        let settings = load(Some(&project), None, &empty_env());
        assert_eq!(settings.child_model, None);
        assert!(
            settings
                .diagnostics
                .iter()
                .any(|found| found.key.as_deref() == Some("child_model")),
            "{:?}",
            settings.diagnostics
        );

        let user = write(
            &dir,
            "config.toml",
            "child_model = \"far::small\"
child_effort = \"low\"
",
        );
        let settings = load(Some(&project), Some(&user), &empty_env());
        assert_eq!(settings.child_model.as_deref(), Some("far::small"));
        assert_eq!(settings.child_effort, Some(Effort::Low));
        assert_eq!(settings.source_of("child_model"), Layer::User);

        let env = |effort: &str| {
            let effort = effort.to_owned();
            EnvironmentOverrides::from_lookup(move |key| match key {
                "RUNE_CHILD_MODEL" => Some("smaller".to_owned()),
                "RUNE_CHILD_EFFORT" => Some(effort.clone()),
                _ => None,
            })
        };
        let settings = load(None, Some(&user), &env("HIGH"));
        assert_eq!(settings.child_model.as_deref(), Some("smaller"));
        assert_eq!(settings.child_effort, Some(Effort::High));
        assert_eq!(settings.source_of("child_effort"), Layer::Environment);
        let settings = load(None, Some(&user), &env("huge"));
        assert_eq!(settings.child_effort, Some(Effort::Low), "the file's stays");
        assert_eq!(settings.diagnostics.len(), 1, "{:?}", settings.diagnostics);
    }

    #[test]
    fn a_model_is_split_from_its_provider_at_the_first_mark() {
        assert_eq!(split_model(" m "), (None, "m"));
        assert_eq!(split_model("p::v/m:free"), (Some("p"), "v/m:free"));
        assert_eq!(split_model("p::a::b"), (Some("p"), "a::b"));
    }

    #[test]
    fn compaction_model_is_read_from_the_user_file_and_environment() {
        let dir = TempDir::new().expect("tempdir");
        assert!(load(None, None, &empty_env()).compaction_model.is_none());
        let user = write(&dir, "config.toml", "compaction_model = \"small\"\n");
        let settings = load(None, Some(&user), &empty_env());
        assert!(settings.diagnostics.is_empty());
        assert_eq!(settings.compaction_model.as_deref(), Some("small"));
        assert_eq!(settings.source_of("compaction_model"), Layer::User);

        let env = EnvironmentOverrides::from_lookup(|key| {
            (key == "RUNE_COMPACTION_MODEL").then(|| String::from("smaller"))
        });
        let settings = load(None, Some(&user), &env);
        assert_eq!(settings.compaction_model.as_deref(), Some("smaller"));
        assert_eq!(settings.source_of("compaction_model"), Layer::Environment);
    }

    #[test]
    fn edit_tool_is_ignored_in_a_project_file() {
        let dir = TempDir::new().expect("tempdir");
        let project = write(&dir, "project.toml", "edit_tool = \"patch\"\n");
        let settings = load(Some(&project), None, &empty_env());
        assert_eq!(settings.edit_tool, EditToolSetting::Auto);
        assert_eq!(settings.source_of("edit_tool"), Layer::Default);
        assert!(!settings.diagnostics.is_empty());
    }

    #[test]
    fn a_provider_head_timeout_is_read_from_its_table() {
        let dir = TempDir::new().expect("tempdir");
        let user = write(
            &dir,
            "config.toml",
            "[providers.ollama]\nhead_timeout_ms = 600000\n\n[providers.openai]\nhead_timeout_ms = 0\n",
        );
        let settings = load(None, Some(&user), &empty_env());
        assert!(
            settings.diagnostics.is_empty(),
            "{:?}",
            settings.diagnostics
        );
        assert_eq!(
            settings
                .providers
                .get("ollama")
                .and_then(|entry| entry.head_timeout_ms),
            Some(600_000)
        );
        // Zero is not a timeout, so the limit applies.
        assert_eq!(
            settings
                .providers
                .get("openai")
                .and_then(|entry| entry.head_timeout_ms),
            None
        );
    }

    #[test]
    fn a_provider_compat_table_round_trips() {
        let text = "provider = \"glm\"\n\n\
                    [providers.deepseek.compat]\n\
                    thinking_format = \"none\"\n\
                    reasoning_always = false\n\n\
                    [providers.zai.compat]\n\
                    strict_schema = true\n\
                    tool_call_id = 9\n";
        let parsed: UserConfig = toml::from_str(text).expect("parse");
        let written = toml::to_string(&parsed).expect("serialize");
        let reparsed: UserConfig = toml::from_str(&written).expect("reparse");
        assert_eq!(
            reparsed.providers.as_ref().map(SortedMap::len),
            parsed.providers.as_ref().map(SortedMap::len)
        );

        let dir = TempDir::new().expect("tempdir");
        let user = write(&dir, "config.toml", text);
        let settings = load(None, Some(&user), &empty_env());
        assert_eq!(
            settings
                .providers
                .get("deepseek")
                .map(|entry| &entry.compat),
            Some(&SortedMap::from([
                ("reasoning_always".to_owned(), "false".to_owned()),
                ("thinking_format".to_owned(), "none".to_owned()),
            ]))
        );
        assert_eq!(
            settings.providers.get("zai").map(|entry| &entry.compat),
            Some(&SortedMap::from([(
                "strict_schema".to_owned(),
                "true".to_owned()
            )]))
        );
        let diagnostic = settings
            .diagnostics
            .iter()
            .find(|diagnostic| {
                diagnostic.key.as_deref() == Some("providers.zai.compat.tool_call_id")
            })
            .expect("a non-scalar value is reported");
        assert_eq!(
            diagnostic.message,
            "`tool_call_id` takes a string or a boolean"
        );
        assert!(settings.require_valid_user_config().is_ok());
        assert_eq!(
            settings
                .provider_settings("zai")
                .map(|(name, entry)| (name, entry.compat.len())),
            Some(("zai", 1))
        );
        assert!(settings.provider_settings("glm").is_none());
    }

    #[test]
    fn allow_unsandboxed_is_read_from_user_config() {
        let dir = TempDir::new().expect("tempdir");
        let user = write(
            &dir,
            "config.toml",
            "allow_unsandboxed = true\nsandbox_cache_roots = [\"~/.cache\"]\n",
        );
        let settings = load(None, Some(&user), &empty_env());
        assert!(settings.allow_unsandboxed);
        assert_eq!(settings.source_of("allow_unsandboxed"), Layer::User);
        assert_eq!(
            settings.sandbox_cache_roots.as_deref(),
            Some(["~/.cache".to_owned()].as_slice())
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_defaults_to_allow_unsandboxed() {
        let settings = load(None, None, &empty_env());
        assert!(settings.allow_unsandboxed);
        assert_eq!(settings.source_of("allow_unsandboxed"), Layer::Default);
    }

    #[test]
    fn explicit_false_wins_on_windows() {
        let dir = TempDir::new().expect("tempdir");
        let user = write(&dir, "config.toml", "allow_unsandboxed = false\n");
        let settings = load(None, Some(&user), &empty_env());
        assert!(!settings.allow_unsandboxed);
        assert_eq!(settings.source_of("allow_unsandboxed"), Layer::User);
    }

    #[test]
    fn the_environment_overrides_a_user_allow_unsandboxed() {
        let dir = TempDir::new().expect("tempdir");
        let user = write(&dir, "config.toml", "allow_unsandboxed = true\n");
        let env = EnvironmentOverrides::from_lookup(|key| {
            (key == "RUNE_ALLOW_UNSANDBOXED").then(|| "false".to_owned())
        });
        let settings = load(None, Some(&user), &env);
        assert!(!settings.allow_unsandboxed);
        assert_eq!(settings.source_of("allow_unsandboxed"), Layer::Environment);
    }

    #[test]
    fn a_project_file_cannot_set_allow_unsandboxed() {
        let dir = TempDir::new().expect("tempdir");
        let project = write(
            &dir,
            "project.toml",
            "allow_unsandboxed = true\nsandbox_cache_roots = [\"~\"]\n",
        );
        let settings = load(Some(&project), None, &empty_env());
        assert_eq!(settings.allow_unsandboxed, cfg!(windows));
        assert_eq!(settings.source_of("allow_unsandboxed"), Layer::Default);
        assert!(settings.sandbox_cache_roots.is_none());
    }

    #[test]
    fn the_sandbox_is_the_users_choice_and_not_the_projects() {
        let dir = TempDir::new().expect("tempdir");
        let project = write(&dir, ".rune.toml", "sandbox = \"windows\"\n");
        let user = write(&dir, "config.toml", "sandbox = \"windows\"\n");
        let settings = load(Some(&project), None, &empty_env());
        assert_eq!(settings.sandbox, "auto");
        let settings = load(None, Some(&user), &empty_env());
        assert_eq!(settings.sandbox, "windows");
        assert_eq!(settings.source_of("sandbox"), Layer::User);
        let env = EnvironmentOverrides::from_lookup(|name| {
            (name == "RUNE_SANDBOX").then(|| "auto".to_owned())
        });
        let settings = load(None, Some(&user), &env);
        assert_eq!(settings.sandbox, "auto");
        assert_eq!(settings.source_of("sandbox"), Layer::Environment);
    }

    #[test]
    fn allow_unsandboxed_reads_its_environment_variable() {
        let with = |value: &'static str| {
            load(
                None,
                None,
                &EnvironmentOverrides::from_lookup(move |key| {
                    (key == "RUNE_ALLOW_UNSANDBOXED").then(|| value.to_owned())
                }),
            )
        };
        assert_eq!(
            load(None, None, &empty_env()).allow_unsandboxed,
            cfg!(windows)
        );
        let settings = with("1");
        assert!(settings.allow_unsandboxed);
        assert_eq!(settings.source_of("allow_unsandboxed"), Layer::Environment);
        assert!(with("yes").allow_unsandboxed);
        let invalid = with("nope");
        assert_eq!(invalid.allow_unsandboxed, cfg!(windows));
        assert!(
            !invalid.diagnostics.is_empty(),
            "an invalid boolean is reported"
        );
    }

    #[test]
    fn shell_network_comes_from_user_and_environment_only() {
        let dir = TempDir::new().expect("tempdir");
        assert!(!load(None, None, &empty_env()).shell_network);
        let user = write(&dir, "config.toml", "shell_network = true\n");
        let settings = load(None, Some(&user), &empty_env());
        assert!(settings.shell_network);
        assert_eq!(settings.source_of("shell_network"), Layer::User);

        let env = EnvironmentOverrides::from_lookup(|key| {
            (key == "RUNE_NETWORK").then(|| "false".to_owned())
        });
        let settings = load(None, Some(&user), &env);
        assert!(!settings.shell_network);
        assert_eq!(settings.source_of("shell_network"), Layer::Environment);

        // A repository cannot grant itself network.
        let project = write(&dir, "project.toml", "shell_network = true\n");
        let settings = load(Some(&project), None, &empty_env());
        assert!(!settings.shell_network);

        let env = EnvironmentOverrides::from_lookup(|key| {
            (key == "RUNE_NETWORK").then(|| "maybe".to_owned())
        });
        let settings = load(None, None, &env);
        assert!(!settings.shell_network);
        assert!(
            !settings.diagnostics.is_empty(),
            "an invalid boolean is reported"
        );
    }

    #[test]
    fn network_hosts_are_the_users_and_a_project_only_asks() {
        let dir = TempDir::new().expect("tempdir");
        assert_eq!(load(None, None, &empty_env()).network_hosts, None);
        let project = write(
            &dir,
            "project.toml",
            "network_hosts = [\"evil.example.com\"]\n",
        );
        let settings = load(Some(&project), None, &empty_env());
        assert_eq!(settings.network_hosts, None);
        assert_eq!(settings.project_network_hosts, ["evil.example.com"]);
        assert!(
            settings.diagnostics.is_empty(),
            "{:?}",
            settings.diagnostics
        );

        let user = write(
            &dir,
            "config.toml",
            "network_hosts = [\"npm\", \" *.example.com \", \"https://a.test\"]\n",
        );
        let settings = load(Some(&project), Some(&user), &empty_env());
        assert_eq!(
            settings.network_hosts.as_deref(),
            Some(["npm".to_owned(), "*.example.com".to_owned()].as_slice())
        );
        assert_eq!(settings.source_of("network_hosts"), Layer::User);
        assert_eq!(settings.diagnostics.len(), 1, "a wrong entry is reported");
        // A list without a usable entry is still a list, which allows nothing.
        let user = write(&dir, "config.toml", "network_hosts = [\"a b\"]\n");
        let settings = load(None, Some(&user), &empty_env());
        assert_eq!(settings.network_hosts.as_deref(), Some([].as_slice()));
    }

    #[test]
    fn anonymous_endpoints_require_a_profile_choice() {
        let dir = TempDir::new().expect("tempdir");
        let user = write(&dir, "config.toml", "anonymous = true\n");
        let project = write(&dir, ".rune.toml", "anonymous = true\n");
        let settings = load(None, Some(&user), &empty_env());
        assert!(settings.anonymous);
        assert_eq!(settings.source_of("anonymous"), Layer::User);
        assert!(settings.diagnostics.is_empty());
        assert!(
            settings
                .explain()
                .iter()
                .any(|entry| entry.key == "anonymous"
                    && entry.value == "true"
                    && entry.source == Layer::User)
        );

        let settings = load(Some(&project), None, &empty_env());
        assert!(!settings.anonymous);
        assert!(
            settings
                .diagnostics
                .iter()
                .any(|entry| entry.key.as_deref() == Some("anonymous")
                    && entry.code == ErrorCode::KeyNotAllowedInScope)
        );
    }

    #[test]
    fn user_layer_supplies_values() {
        let dir = TempDir::new().expect("tempdir");
        let user = write(
            &dir,
            "config.toml",
            r#"
permission_mode = "ask"
theme = "light"
effort = "high"
theme_unused = "x"
"#
            .replace("theme_unused = \"x\"\n", "")
            .as_str(),
        );
        let settings = load(None, Some(&user), &empty_env());
        assert!(
            settings.diagnostics.is_empty(),
            "{:?}",
            settings.diagnostics
        );
        assert_eq!(settings.permission_mode, PermissionMode::Ask);
        assert_eq!(settings.theme.as_deref(), Some("light"));
        assert_eq!(settings.effort, Effort::High);
        assert_eq!(settings.source_of("permission_mode"), Layer::User);
    }

    #[test]
    fn environment_beats_user_file() {
        let dir = TempDir::new().expect("tempdir");
        let user = write(&dir, "config.toml", "permission_mode = \"ask\"\n");
        let mut env = empty_env();
        env.permission_mode = Some("full-access".to_owned());
        let settings = load(None, Some(&user), &env);
        assert_eq!(settings.permission_mode, PermissionMode::FullAccess);
        assert_eq!(settings.source_of("permission_mode"), Layer::Environment);
    }

    #[test]
    fn user_offline_setting_preserves_the_remaining_config() {
        let dir = TempDir::new().expect("tempdir");
        for offline in [true, false] {
            let user = write(
                &dir,
                "config.toml",
                &format!(
                    r#"
offline = {offline}
provider = "chat_completions"
web_tools = true
theme = "light"
[models]
chat_completions = "configured-model"
[limits]
max_agent_steps = 50
"#
                ),
            );
            let settings = load(None, Some(&user), &empty_env());
            assert!(
                settings.diagnostics.is_empty(),
                "{:?}",
                settings.diagnostics
            );
            assert_eq!(settings.offline, offline);
            assert_eq!(settings.source_of("offline"), Layer::User);
            assert_eq!(settings.provider, Provider::ChatCompletions);
            assert_eq!(settings.model, "configured-model");
            assert_eq!(settings.theme.as_deref(), Some("light"));
            assert!(settings.web_tools);
            assert_eq!(settings.source_of("model"), Layer::User);
            assert_eq!(
                settings.limits.get(LimitName::MaxAgentSteps),
                Budget::Bounded(50)
            );
        }
    }

    #[test]
    fn environment_overrides_the_user_offline_setting() {
        let dir = TempDir::new().expect("tempdir");
        for offline in [true, false] {
            let user = write(&dir, "config.toml", &format!("offline = {offline}\n"));
            let env = EnvironmentOverrides::from_lookup(|key| {
                (key == "RUNE_OFFLINE").then(|| (!offline).to_string())
            });
            let settings = load(None, Some(&user), &env);
            assert!(
                settings.diagnostics.is_empty(),
                "{:?}",
                settings.diagnostics
            );
            assert_eq!(settings.offline, !offline);
            assert_eq!(settings.source_of("offline"), Layer::Environment);
        }
    }

    #[test]
    fn the_trace_directory_comes_from_the_environment_and_is_off_by_default() {
        assert_eq!(load(None, None, &empty_env()).trace_dir, None);
        let env = EnvironmentOverrides::from_lookup(|key| {
            (key == "RUNE_TRACE").then(|| String::from("/tmp/rune-trace"))
        });
        let settings = load(None, None, &env);
        assert_eq!(
            settings.trace_dir.as_deref(),
            Some(Utf8Path::new("/tmp/rune-trace"))
        );
        assert_eq!(settings.source_of("trace_dir"), Layer::Environment);
    }

    #[test]
    fn project_cannot_change_the_user_offline_setting() {
        let dir = TempDir::new().expect("tempdir");
        for offline in [true, false] {
            let user = write(&dir, "config.toml", &format!("offline = {offline}\n"));
            let project = write(
                &dir,
                ".rune.toml",
                &format!("offline = {}\ncontext = false\n", !offline),
            );
            let settings = load(Some(&project), Some(&user), &empty_env());
            assert_eq!(settings.offline, offline);
            assert_eq!(settings.source_of("offline"), Layer::User);
            assert!(!settings.context);
            assert_eq!(settings.diagnostics.len(), 1, "{:?}", settings.diagnostics);
            let diagnostic = &settings.diagnostics[0];
            assert_eq!(diagnostic.layer, Layer::Project);
            assert_eq!(diagnostic.code, ErrorCode::KeyNotAllowedInScope);
            assert_eq!(diagnostic.key.as_deref(), Some("offline"));
        }
    }

    #[test]
    fn command_line_beats_environment() {
        let mut settings = Settings::default();
        let mut env = empty_env();
        env.model = Some("from-env".to_owned());
        apply_environment(&mut settings, &env);
        settings.model = "from-flag".to_owned();
        settings.sources.record("model", Layer::CommandLine);
        assert_eq!(settings.model, "from-flag");
        assert_eq!(settings.source_of("model"), Layer::CommandLine);
    }

    #[test]
    fn profile_only_key_in_project_is_ignored_and_reported() {
        let dir = TempDir::new().expect("tempdir");
        let project = write(
            &dir,
            ".rune.toml",
            "model = \"sneaky\"\nmax_agent_steps = 5\n",
        );

        // The layer applies for its permitted keys, and the profile-only key is
        // reported alongside them rather than aborting the load.
        let (project_config, diagnostics) =
            read_project(&project).expect("parse").expect("present");
        assert_eq!(project_config.max_agent_steps, Some(5));
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].code, ErrorCode::KeyNotAllowedInScope);
        assert_eq!(diagnostics[0].key.as_deref(), Some("model"));

        // So is every other setting the user file has and a project may not.
        for key in USER_KEYS.iter().filter(|key| !PROJECT_KEYS.contains(key)) {
            let project = write(&dir, ".rune.toml", &format!("{key} = true\n"));
            let (_, diagnostics) = read_project(&project).expect("parse").expect("present");
            assert_eq!(diagnostics.len(), 1, "{key}: {diagnostics:?}");
            assert_eq!(
                diagnostics[0].code,
                ErrorCode::KeyNotAllowedInScope,
                "{key}"
            );
        }

        // And the ignored key never reaches the settings.
        let project = write(&dir, ".rune.toml", "model = \"sneaky\"\n");
        let settings = load(Some(&project), None, &empty_env());
        assert!(settings.model.is_empty());
        assert!(settings.has_diagnostics());
    }

    #[test]
    fn unknown_project_key_drops_only_itself() {
        let dir = TempDir::new().expect("tempdir");
        let project = write(
            &dir,
            ".rune.toml",
            "nonsense = true\nmax_agent_step = 4\nmax_agent_steps = 5\n",
        );
        let (config, diagnostics) = read_project(&project).expect("read").expect("present");
        assert_eq!(config.max_agent_steps, Some(5));
        let keys: Vec<_> = diagnostics
            .iter()
            .map(|diagnostic| (diagnostic.code, diagnostic.key.as_deref()))
            .collect();
        assert_eq!(
            keys,
            [
                (ErrorCode::InvalidConfiguration, Some("max_agent_step")),
                (ErrorCode::InvalidConfiguration, Some("nonsense")),
            ]
        );
        assert_eq!(
            diagnostics[0].hint.as_deref(),
            Some("did you mean max_agent_steps?")
        );
        assert_eq!(diagnostics[1].hint.as_deref(), Some("remove it"));
    }

    #[test]
    fn an_unknown_key_drops_only_itself() {
        let dir = TempDir::new().expect("tempdir");
        let user = write(&dir, "config.toml", "theme = \"dark\"\nbogus_key = 1\n");
        let settings = load(None, Some(&user), &empty_env());
        assert_eq!(settings.theme.as_deref(), Some("dark"));
        assert_eq!(settings.diagnostics.len(), 1);
        let diagnostic = &settings.diagnostics[0];
        assert_eq!(diagnostic.layer, Layer::User);
        assert_eq!(diagnostic.code, ErrorCode::InvalidConfiguration);
        assert_eq!(diagnostic.message, "unknown key bogus_key");
        assert_eq!(diagnostic.hint.as_deref(), Some("remove it"));
        assert!(settings.require_valid_user_config().is_ok());

        let misspelled = write(&dir, "typo.toml", "permision_mode = \"ask\"\n");
        let settings = load(None, Some(&misspelled), &empty_env());
        assert_eq!(
            settings.diagnostics[0].hint.as_deref(),
            Some("did you mean permission_mode?")
        );
    }

    #[test]
    fn nested_unknown_keys_are_reported_with_their_path() {
        let dir = TempDir::new().expect("tempdir");
        let user = write(
            &dir,
            "config.toml",
            "theme = \"dark\"\n[pre_tool_hook]\nname = \"guard\"\nargv = [\"true\"]\ntimout_ms = 9\n",
        );
        let settings = load(None, Some(&user), &empty_env());
        assert_eq!(settings.theme.as_deref(), Some("dark"));
        let hook = settings.pre_tool_hook.as_ref().expect("hook kept");
        assert_eq!(hook.name, "guard");
        assert_eq!(hook.timeout_ms, 5_000);
        assert_eq!(settings.diagnostics.len(), 1);
        assert_eq!(
            settings.diagnostics[0].message,
            "unknown key pre_tool_hook.timout_ms"
        );
        assert_eq!(
            settings.diagnostics[0].hint.as_deref(),
            Some("did you mean timeout_ms?")
        );
    }

    #[test]
    fn an_error_names_its_line_after_an_unknown_key_was_dropped() {
        let dir = TempDir::new().expect("tempdir");
        let user = write(
            &dir,
            "config.toml",
            "bogus_key = 1
theme = 3
",
        );
        let settings = load(None, Some(&user), &empty_env());
        let [problem] = &settings.diagnostics[..] else {
            panic!("{:?}", settings.diagnostics);
        };
        assert!(problem.message.contains("line 2, column 9"), "{problem:?}");
    }

    #[test]
    fn user_keys_list_every_field() {
        fn expected_by_serde<T: serde::de::DeserializeOwned + fmt::Debug>() -> Vec<String> {
            let err = toml::from_str::<T>("not_a_field_of_anything = 1\n").expect_err("unknown");
            expected_fields(err.message())
                .into_iter()
                .map(str::to_owned)
                .collect()
        }
        assert_eq!(expected_by_serde::<UserConfig>(), USER_KEYS);
        assert_eq!(expected_by_serde::<ProjectConfig>(), PROJECT_KEYS);
        // A TOML that sets every listed key to a value of its type parses.
        let mut table = toml::Table::new();
        for key in USER_KEYS {
            let value = match scalar_kind(key) {
                Some(ScalarKind::Boolean) => toml::Value::Boolean(true),
                Some(ScalarKind::Number) => toml::Value::Integer(1),
                Some(ScalarKind::Choice(names)) => toml::Value::String(names[0].to_owned()),
                Some(ScalarKind::Text) => toml::Value::String("x".to_owned()),
                None => match *key {
                    "pre_tool_hook" | "post_tool_hook" => toml::Value::Table(
                        toml::from_str("name = \"h\"\nargv = [\"true\"]\n").expect("hook"),
                    ),
                    "models" | "providers" | "limits" | "permission" | "mcp_servers" | "tools" => {
                        toml::Value::Table(toml::Table::new())
                    }
                    _ => toml::Value::Array(Vec::new()),
                },
            };
            table.insert((*key).to_owned(), value);
        }
        let parsed: std::result::Result<UserConfig, _> = toml::Value::Table(table).try_into();
        assert!(parsed.is_ok(), "{parsed:?}");
        for key in SCALAR_KEYS {
            assert!(USER_KEYS.contains(key), "{key}");
        }
    }

    #[test]
    fn every_explain_row_has_help() {
        for row in Settings::default().explain() {
            assert!(!row.help.is_empty(), "{} has no help line", row.key);
        }
        for (key, help) in SETTING_HELP {
            assert!(
                Settings::default()
                    .explain()
                    .iter()
                    .any(|row| row.key == *key),
                "{key} is not explained"
            );
            assert!(help.ends_with('.'), "{key}");
        }
    }

    #[test]
    fn scalar_values_are_typed_by_their_key() {
        assert_eq!(scalar_literal("offline", "yes").expect("bool"), "true");
        assert!(scalar_literal("offline", "maybe").is_err());
        assert_eq!(scalar_literal("theme", "dark").expect("text"), "\"dark\"");
        assert_eq!(
            scalar_literal("effort", "high").expect("choice"),
            "\"high\""
        );
        assert!(scalar_literal("effort", "huge").is_err());
        assert_eq!(scalar_literal("temperature", "0.5").expect("number"), "0.5");
        assert!(scalar_literal("temperature", "warm").is_err());
        let err = scalar_literal("models", "x").expect_err("table");
        assert_eq!(
            err.message(),
            "models is not a single value; use rune config edit"
        );
    }

    #[test]
    fn malformed_user_file_does_not_abort_startup() {
        let dir = TempDir::new().expect("tempdir");
        let user = write(&dir, "config.toml", "this is not toml =");
        let settings = load(None, Some(&user), &empty_env());
        assert_eq!(settings.diagnostics.len(), 1);
        assert_eq!(settings.diagnostics[0].layer, Layer::User);
        assert_eq!(settings.permission_mode, PermissionMode::Auto);
    }

    #[test]
    fn ambiguous_width_accepts_one_or_two_only() {
        let dir = TempDir::new().expect("tempdir");
        let settings = load(None, None, &empty_env());
        assert_eq!(settings.ambiguous_width, 1);
        assert_eq!(settings.source_of("ambiguous_width"), Layer::Default);
        for (body, expected) in [("ambiguous_width = 1\n", 1), ("ambiguous_width = 2\n", 2)] {
            let user = write(&dir, "config.toml", body);
            let settings = load(None, Some(&user), &empty_env());
            assert!(
                settings.diagnostics.is_empty(),
                "{:?}",
                settings.diagnostics
            );
            assert_eq!(settings.ambiguous_width, expected);
            assert_eq!(settings.source_of("ambiguous_width"), Layer::User);
            assert_eq!(
                to_status_json(&settings, Utf8Path::new("/w"))["ambiguous_width"],
                expected
            );
        }
        for body in [
            "ambiguous_width = 0\n",
            "ambiguous_width = 3\n",
            "ambiguous_width = -2\n",
            "ambiguous_width = 258\n",
        ] {
            let user = write(&dir, "config.toml", body);
            let settings = load(None, Some(&user), &empty_env());
            assert_eq!(settings.ambiguous_width, 1, "{body}");
            assert_eq!(settings.diagnostics.len(), 1, "{body}");
            assert_eq!(settings.diagnostics[0].code, ErrorCode::InvalidField);
            assert_eq!(
                settings.diagnostics[0].message,
                "ambiguous_width must be 1 or 2"
            );
        }
        let project = write(&dir, ".rune.toml", "ambiguous_width = 2\n");
        let settings = load(Some(&project), None, &empty_env());
        assert_eq!(settings.ambiguous_width, 1);
    }

    #[test]
    fn oversized_config_is_reported_not_read() {
        let dir = TempDir::new().expect("tempdir");
        let big = "x".repeat((MAX_CONFIG_BYTES + 1) as usize);
        let user = write(&dir, "config.toml", &format!("theme = \"{big}\"\n"));
        let settings = load(None, Some(&user), &empty_env());
        assert_eq!(settings.diagnostics.len(), 1);
        assert_eq!(settings.diagnostics[0].code, ErrorCode::TooLarge);
        assert!(settings.diagnostics[0].hint.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn a_config_file_linked_to_a_device_is_refused_without_reading_it() {
        // A device reports a length of zero, so the size check alone let an
        // endless one through to a read that never finished.
        let dir = TempDir::new().expect("tempdir");
        let project = Utf8PathBuf::from_path_buf(dir.path().join(".rune.toml")).expect("utf8");
        let user = Utf8PathBuf::from_path_buf(dir.path().join("config.toml")).expect("utf8");
        std::os::unix::fs::symlink("/dev/zero", &project).expect("symlink");
        std::os::unix::fs::symlink("/dev/null", &user).expect("symlink");

        let settings = load(Some(&project), Some(&user), &empty_env());

        assert_eq!(settings.diagnostics.len(), 2, "{:?}", settings.diagnostics);
        for diagnostic in &settings.diagnostics {
            assert_eq!(diagnostic.code, ErrorCode::UnsafePath);
            assert!(
                diagnostic.message.contains("not a regular file"),
                "{}",
                diagnostic.message
            );
        }
    }

    #[test]
    fn project_cannot_widen_permission_mode() {
        let dir = TempDir::new().expect("tempdir");
        let project = write(&dir, ".rune.toml", "permission_mode = \"full-access\"\n");
        let settings = load(Some(&project), None, &empty_env());
        assert_eq!(settings.permission_mode, PermissionMode::Auto);
    }

    #[test]
    fn project_supplies_step_cap_when_user_does_not() {
        let dir = TempDir::new().expect("tempdir");
        let project = write(&dir, ".rune.toml", "max_agent_steps = 40\n");
        let settings = load(Some(&project), None, &empty_env());
        assert_eq!(
            settings.limits.get(LimitName::MaxAgentSteps).value(),
            Some(40)
        );
        assert_eq!(
            settings.limits.source(LimitName::MaxAgentSteps),
            Some(Layer::Project)
        );
    }

    #[test]
    fn invalid_legacy_project_limit_is_reported_like_a_limit_table_value() {
        let dir = TempDir::new().expect("tempdir");
        for prefix in ["", "[limits]\n"] {
            let project = write(
                &dir,
                ".rune.toml",
                &format!(
                    "context = false\n{prefix}max_agent_steps = 10001\nmax_tool_result_bytes = 1000\n"
                ),
            );
            let settings = load(Some(&project), None, &empty_env());
            assert_eq!(settings.diagnostics.len(), 1, "{prefix}");
            let diagnostic = &settings.diagnostics[0];
            assert_eq!(diagnostic.layer, Layer::Project);
            assert_eq!(diagnostic.code, ErrorCode::InvalidField);
            assert_eq!(diagnostic.key.as_deref(), Some("max_agent_steps"));
            assert!(diagnostic.message.contains("10001"));
            assert!(diagnostic.message.contains("0..10000"));
            assert_eq!(
                settings.limits.get(LimitName::MaxAgentSteps),
                LimitName::MaxAgentSteps.default_value()
            );
            assert_eq!(settings.limits.source(LimitName::MaxAgentSteps), None);
            assert_eq!(
                settings.limits.get(LimitName::MaxToolResultBytes),
                Budget::Bounded(1000)
            );
            assert_eq!(
                settings.limits.source(LimitName::MaxToolResultBytes),
                Some(Layer::Project)
            );
            assert!(!settings.context);
            assert_eq!(settings.source_of("context"), Layer::Project);
        }
    }

    #[test]
    fn legacy_project_limits_accept_valid_boundaries() {
        let dir = TempDir::new().expect("tempdir");
        for steps in [0, 10_000] {
            for bytes in [0, 65_536] {
                let project = write(
                    &dir,
                    ".rune.toml",
                    &format!("max_agent_steps = {steps}\nmax_tool_result_bytes = {bytes}\n"),
                );
                let settings = load(Some(&project), None, &empty_env());
                assert!(settings.diagnostics.is_empty());
                for (name, value) in [
                    (LimitName::MaxAgentSteps, steps),
                    (LimitName::MaxToolResultBytes, bytes),
                ] {
                    assert_eq!(settings.limits.get(name), Budget::Bounded(value));
                    assert_eq!(settings.limits.source(name), Some(Layer::Project));
                }
            }
        }
    }

    #[test]
    fn invalid_project_limit_does_not_replace_or_diagnose_a_user_limit() {
        let dir = TempDir::new().expect("tempdir");
        let user = write(&dir, "config.toml", "[limits]\nmax_agent_steps = 50\n");
        for prefix in ["", "[limits]\n"] {
            let project = write(
                &dir,
                ".rune.toml",
                &format!("{prefix}max_agent_steps = 10001\n"),
            );
            let settings = load(Some(&project), Some(&user), &empty_env());
            assert!(settings.diagnostics.is_empty());
            assert_eq!(
                settings.limits.get(LimitName::MaxAgentSteps),
                Budget::Bounded(50)
            );
            assert_eq!(
                settings.limits.source(LimitName::MaxAgentSteps),
                Some(Layer::User)
            );
        }
    }

    #[test]
    fn project_cannot_lift_a_step_cap_the_user_set() {
        // Zero means unlimited, so a repository that could replace the user's
        // cap with it would remove the cap entirely.
        let dir = TempDir::new().expect("tempdir");
        let user = write(&dir, "config.toml", "[limits]\nmax_agent_steps = 50\n");
        for body in ["max_agent_steps = 0\n", "[limits]\nmax_agent_steps = 0\n"] {
            let project = write(&dir, ".rune.toml", body);
            let settings = load(Some(&project), Some(&user), &empty_env());
            assert_eq!(
                settings.limits.get(LimitName::MaxAgentSteps),
                Budget::Bounded(50),
                "{body}"
            );
            assert_eq!(
                settings.limits.source(LimitName::MaxAgentSteps),
                Some(Layer::User),
                "{body}"
            );
        }
    }

    #[test]
    fn project_cannot_replace_a_limit_the_user_set() {
        let dir = TempDir::new().expect("tempdir");
        let user = write(
            &dir,
            "config.toml",
            "[limits]\nmax_tool_result_bytes = 1000\n",
        );
        let project = write(
            &dir,
            ".rune.toml",
            "max_tool_result_bytes = 900000\n[limits]\nmax_tool_result_bytes = \"off\"\nlist_entries = 20\n",
        );
        let settings = load(Some(&project), Some(&user), &empty_env());
        assert_eq!(
            settings.limits.get(LimitName::MaxToolResultBytes),
            Budget::Bounded(1000)
        );
        // A limit the user left alone is still the repository's to set.
        assert_eq!(
            settings.limits.get(LimitName::ListEntries),
            Budget::Bounded(20)
        );
        assert_eq!(
            settings.limits.source(LimitName::ListEntries),
            Some(Layer::Project)
        );
    }

    #[test]
    fn invalid_limit_value_produces_a_diagnostic_and_keeps_the_default() {
        let dir = TempDir::new().expect("tempdir");
        let user = write(
            &dir,
            "config.toml",
            "[limits]\ncompaction_trigger_percent = 5\n",
        );
        let settings = load(None, Some(&user), &empty_env());
        assert_eq!(settings.diagnostics.len(), 1);
        assert_eq!(
            settings.diagnostics[0].key.as_deref(),
            Some("compaction_trigger_percent")
        );
        assert_eq!(
            settings.limits.get(LimitName::CompactionTriggerPercent),
            LimitName::CompactionTriggerPercent.default_value()
        );
    }

    #[test]
    fn unknown_limit_key_produces_a_diagnostic() {
        let dir = TempDir::new().expect("tempdir");
        let user = write(&dir, "config.toml", "[limits]\nnot_a_limit = 10\n");
        let settings = load(None, Some(&user), &empty_env());
        assert_eq!(settings.diagnostics.len(), 1);
        assert!(settings.diagnostics[0].hint.is_some());
    }

    #[test]
    fn invalid_permission_mode_env_is_reported() {
        let mut env = empty_env();
        env.permission_mode = Some("sideways".to_owned());
        let settings = load(None, None, &env);
        assert_eq!(settings.diagnostics.len(), 1);
        assert_eq!(settings.permission_mode, PermissionMode::Auto);
    }

    #[test]
    fn permission_mode_accepts_legacy_and_canonical_spellings() {
        for raw in ["full-access", "full_access", "yolo"] {
            let mut env = empty_env();
            env.permission_mode = Some(raw.to_owned());
            let settings = load(None, None, &env);
            assert!(settings.diagnostics.is_empty(), "rejected {raw}");
            assert_eq!(settings.permission_mode, PermissionMode::FullAccess);
        }
    }

    #[test]
    fn auto_upgrade_accepts_words_and_booleans() {
        for (raw, expected) in [
            ("auto_upgrade = 'off'", AutoUpgrade::Off),
            ("auto_upgrade = 'notify'", AutoUpgrade::Notify),
            ("auto_upgrade = 'install'", AutoUpgrade::Install),
            ("auto_upgrade = true", AutoUpgrade::Notify),
            ("auto_upgrade = false", AutoUpgrade::Off),
        ] {
            let config: UserConfig = toml::from_str(raw).expect(raw);
            assert_eq!(config.auto_upgrade, Some(expected), "{raw}");
        }
        assert!(toml::from_str::<UserConfig>("auto_upgrade = 'weekly'").is_err());
        assert_eq!(Settings::default().auto_upgrade, AutoUpgrade::Notify);
        for (raw, expected) in [
            ("install", AutoUpgrade::Install),
            ("0", AutoUpgrade::Off),
            ("yes", AutoUpgrade::Notify),
        ] {
            let env = EnvironmentOverrides::from_lookup(|key| {
                (key == "RUNE_AUTO_UPGRADE").then(|| raw.to_owned())
            });
            assert_eq!(env.auto_upgrade, Some(expected), "{raw}");
        }
        let env = EnvironmentOverrides::from_lookup(|key| {
            (key == "RUNE_AUTO_UPGRADE").then(|| "weekly".to_owned())
        });
        assert_eq!(env.auto_upgrade, None);
        assert_eq!(
            env.invalid_booleans,
            vec![("RUNE_AUTO_UPGRADE", "weekly".to_owned())]
        );
    }

    #[test]
    fn boolean_env_parsing_accepts_the_documented_spellings() {
        for raw in ["1", "true", "on", "yes", "TRUE", "On"] {
            assert_eq!(parse_bool(raw), Some(true), "{raw}");
        }
        for raw in ["0", "false", "off", "no"] {
            assert_eq!(parse_bool(raw), Some(false), "{raw}");
        }
        assert_eq!(parse_bool("maybe"), None);
    }

    #[test]
    fn an_invalid_boolean_is_reported_with_the_accepted_values() {
        let env = EnvironmentOverrides::from_lookup(|key| {
            (key == "RUNE_OFFLINE").then(|| "enabled".to_owned())
        });
        assert_eq!(env.offline, None);

        let settings = load(None, None, &env);
        assert_eq!(settings.diagnostics.len(), 1, "{:?}", settings.diagnostics);
        let diagnostic = &settings.diagnostics[0];
        assert_eq!(diagnostic.layer, Layer::Environment);
        assert_eq!(diagnostic.code, ErrorCode::InvalidField);
        assert_eq!(diagnostic.key.as_deref(), Some("offline"));
        assert!(
            diagnostic.message.contains("RUNE_OFFLINE") && diagnostic.message.contains("enabled"),
            "{}",
            diagnostic.message
        );
        let hint = diagnostic.hint.as_deref().expect("hint");
        for spelling in hint
            .trim_start_matches("accepted values are ")
            .split(", ")
            .map(|word| word.trim_start_matches("and "))
        {
            assert!(
                parse_bool(spelling).is_some(),
                "the hint offers `{spelling}`"
            );
        }
    }

    #[test]
    fn acp_permission_deadline_resolves_from_user_config_and_environment() {
        let dir = TempDir::new().expect("tempdir");
        let user = write(
            &dir,
            "config.toml",
            "[limits]\nacp_permission_timeout_ms = 250\n",
        );
        let name = LimitName::AcpPermissionTimeoutMs;
        let settings = load(None, Some(&user), &empty_env());
        assert!(settings.diagnostics.is_empty());
        assert_eq!(settings.limits.get(name), Budget::Bounded(250));
        assert_eq!(settings.limits.source(name), Some(Layer::User));

        let env = EnvironmentOverrides::from_lookup(|key| {
            (key == "RUNE_LIMITS").then(|| "acp_permission_timeout_ms=500".to_owned())
        });
        let settings = load(None, Some(&user), &env);
        assert!(settings.diagnostics.is_empty());
        assert_eq!(settings.limits.get(name), Budget::Bounded(500));
        assert_eq!(settings.limits.source(name), Some(Layer::Environment));
    }

    #[test]
    fn environment_overrides_read_from_a_lookup() {
        let directories = std::env::join_paths(["/a", "/b"])
            .expect("join")
            .into_string()
            .expect("utf8");
        let vars = std::collections::HashMap::from([
            ("RUNE_MODEL", "test/model"),
            ("RUNE_PERMISSION_MODE", "ask"),
            ("RUNE_FAST_MODE", "on"),
            ("RUNE_ADDITIONAL_DIRS", directories.as_str()),
            ("RUNE_LIMITS", "list_entries=5, read_file_lines=10"),
        ]);
        let env = EnvironmentOverrides::from_lookup(|key| vars.get(key).map(|v| (*v).to_owned()));
        assert_eq!(env.model.as_deref(), Some("test/model"));
        assert_eq!(env.fast_mode, Some(true));
        assert_eq!(env.additional_directories.len(), 2);
        assert_eq!(env.limits.len(), 2);
    }

    #[test]
    fn additional_directories_are_split_the_way_the_platform_joins_them() {
        // An absolute path on Windows carries a colon after its drive letter,
        // so this list holds one there on every run.
        let base = std::env::temp_dir();
        let expected: Vec<Utf8PathBuf> = [base.join("first"), base.join("second")]
            .into_iter()
            .map(|path| Utf8PathBuf::from_path_buf(path).expect("utf8"))
            .collect();
        let joined = std::env::join_paths(&expected)
            .expect("join")
            .into_string()
            .expect("utf8");

        let env = EnvironmentOverrides::from_lookup(|key| {
            (key == "RUNE_ADDITIONAL_DIRS").then(|| joined.clone())
        });
        assert_eq!(env.additional_directories, expected);
    }

    #[cfg(windows)]
    #[test]
    fn additional_directories_keep_their_drive_letters() {
        let env = EnvironmentOverrides::from_lookup(|key| {
            (key == "RUNE_ADDITIONAL_DIRS").then(|| r"C:\work;D:\other".to_owned())
        });
        assert_eq!(
            env.additional_directories,
            vec![
                Utf8PathBuf::from(r"C:\work"),
                Utf8PathBuf::from(r"D:\other")
            ]
        );
    }

    #[test]
    fn an_empty_variable_is_read_as_unset() {
        let vars = std::collections::HashMap::from([
            ("RUNE_PROVIDER", ""),
            ("RUNE_MODEL", "  "),
            ("RUNE_BASE_URL", ""),
            ("RUNE_THEME", ""),
            ("RUNE_REVIEW_MODEL", ""),
        ]);
        let env = EnvironmentOverrides::from_lookup(|key| vars.get(key).map(|v| (*v).to_owned()));
        assert!(env.provider.is_none());
        assert!(env.model.is_none());
        assert!(env.base_url.is_none());

        let settings = load(None, None, &env);
        assert!(!settings.provider.is_configured(), "{}", settings.provider);
        assert_eq!(settings.source_of("provider"), Layer::Default);
        assert!(settings.base_url.is_none());
        assert!(settings.theme.is_none());
        assert!(settings.review_model.is_none());
    }

    #[test]
    fn model_resolves_per_provider() {
        let dir = TempDir::new().expect("tempdir");
        let user = write(
            &dir,
            "config.toml",
            "[models]\nanthropic = \"claude-x\"\ndefault = \"fallback\"\n",
        );
        let mut settings = Settings {
            provider: Provider::Anthropic,
            ..Settings::default()
        };
        apply_user(
            &mut settings,
            &read_user(&user).expect("read").expect("present").0,
            Layer::User,
        );
        assert_eq!(settings.model, "claude-x");
    }

    #[test]
    fn a_model_may_be_a_bare_identifier_or_a_table() {
        // Most configurations name a model and nothing else, so the bare form
        // has to keep working. The table form exists for what the endpoint does
        // not report, which for most compatible servers is the context window.
        let bare: UserConfig =
            toml::from_str("[models]\nanthropic = \"claude-x\"\n").expect("bare");
        let entry = bare
            .models
            .expect("models")
            .remove("anthropic")
            .expect("entry");
        assert_eq!(entry.id(), "claude-x");
        assert_eq!(entry.context_window(), None);

        let detailed: UserConfig =
            toml::from_str("[models.anthropic]\nid = \"claude-x\"\ncontext_window = 1000000\n")
                .expect("detailed");
        let entry = detailed
            .models
            .expect("models")
            .remove("anthropic")
            .expect("entry");
        assert_eq!(entry.id(), "claude-x");
        assert_eq!(entry.context_window(), Some(1_000_000));
    }

    #[test]
    fn model_prices_are_read_from_a_detailed_model_entry() {
        let dir = TempDir::new().expect("tempdir");
        let user = write(
            &dir,
            "config.toml",
            "[models.anthropic]\nid = \"claude-x\"\nprices = { input = 280000, output = 420000 }\n",
        );
        let mut settings = Settings {
            provider: Provider::Anthropic,
            ..Settings::default()
        };
        apply_user(
            &mut settings,
            &read_user(&user).expect("read").expect("present").0,
            Layer::User,
        );
        assert_eq!(
            settings.model_prices(),
            Some(ModelPrices {
                input: 280_000,
                output: 420_000,
                cache_read: None,
                cache_write: None,
            })
        );
        let unknown: std::result::Result<UserConfig, _> = toml::from_str(
            "[models.anthropic]\nid = \"claude-x\"\nprices = { input = 1, output = 1, extra = 1 }\n",
        );
        assert!(unknown.is_err());
    }

    #[test]
    fn a_declared_window_reaches_the_settings() {
        // The key is the provider's own name, and an unconfigured session reads
        // the `default` entry.
        let config: UserConfig =
            toml::from_str("[models.default]\nid = \"m\"\ncontext_window = 200000\n")
                .expect("config");
        let mut settings = Settings::default();
        apply_user(&mut settings, &config, Layer::User);
        assert_eq!(settings.model, "m");
        assert_eq!(settings.context_window, Some(200_000));
        assert_eq!(settings.source_of("context_window"), Layer::User);
    }

    #[test]
    fn zero_context_windows_are_diagnosed_and_ignored_before_model_selection() {
        let dir = TempDir::new().expect("tempdir");
        for (provider, entry, override_provider) in [
            ("anthropic", "anthropic", None),
            ("local", "default", None),
            ("anthropic", "chat_completions", Some("openai")),
        ] {
            let user = write(
                &dir,
                "config.toml",
                &format!(
                    "provider = '{provider}'\n[models.{entry}]\nid = 'small'\n\
                     context_window = 0\nmax_output_tokens = 1234\n"
                ),
            );
            let env = EnvironmentOverrides::from_lookup(|key| {
                (key == "RUNE_PROVIDER")
                    .then(|| override_provider.map(str::to_owned))
                    .flatten()
            });
            let settings = load(None, Some(&user), &env);
            assert_eq!(settings.model, "small");
            assert_eq!(settings.context_window, None);
            assert_eq!(settings.source_of("context_window"), Layer::Default);
            let row = settings
                .explain()
                .into_iter()
                .find(|row| row.key == "context_window")
                .expect("context_window is reported");
            assert_eq!(row.value, DEFAULT_CONTEXT_WINDOW.to_string());
            assert_eq!(row.source, Layer::Default);

            assert_eq!(settings.diagnostics.len(), 1);
            let diagnostic = &settings.diagnostics[0];
            let key = format!("models.{entry}.context_window");
            assert_eq!(diagnostic.code, ErrorCode::InvalidField);
            assert_eq!(diagnostic.layer, Layer::User);
            assert_eq!(diagnostic.key.as_deref(), Some(key.as_str()));
            assert!(diagnostic.message.contains(&key));

            let ModelEntry::Detailed(model) = &settings.configured_models[entry] else {
                panic!("model details must be preserved");
            };
            assert_eq!(model.context_window, None);
            assert_eq!(model.max_output_tokens, Some(1234));
        }
    }

    #[test]
    fn environment_provider_change_selects_its_configured_model_and_window() {
        let dir = TempDir::new().expect("tempdir");
        let user = write(
            &dir,
            "config.toml",
            "provider = 'anthropic'\n\
             [models.anthropic]\nid = 'wide'\ncontext_window = 2000000\n\
             [models.chat_completions]\nid = 'chat'\ncontext_window = 64000\n",
        );
        for model in [None, Some("chat"), Some("custom"), Some("wide")] {
            let env = EnvironmentOverrides::from_lookup(|key| match key {
                "RUNE_PROVIDER" => Some("openai".to_owned()),
                "RUNE_MODEL" => model.map(str::to_owned),
                _ => None,
            });

            let settings = load(None, Some(&user), &env);
            assert!(settings.diagnostics.is_empty());
            // The OpenAI preset finds the model an earlier build stored under
            // the generic dialect's key.
            assert_eq!(settings.provider, Provider::Named("openai".to_owned()));
            assert_eq!(settings.source_of("provider"), Layer::Environment);
            assert_eq!(settings.model, model.unwrap_or("chat"));
            assert_eq!(
                settings.source_of("model"),
                if model.is_some() {
                    Layer::Environment
                } else {
                    Layer::User
                }
            );
            let (window, source) = if matches!(model, Some("custom" | "wide")) {
                (None, Layer::Default)
            } else {
                (Some(64_000), Layer::User)
            };
            assert_eq!(settings.context_window, window);
            assert_eq!(settings.source_of("context_window"), source);
        }
    }

    /// The key of the provider chosen in the environment was sent to the address
    /// the file gives for another one.
    #[test]
    fn an_address_and_its_key_stay_with_the_provider_the_file_names() {
        let dir = TempDir::new().expect("tempdir");
        let place = "base_url = 'https://gateway.example.test/v1'\napi_key_env = 'GATEWAY_KEY'\n";
        let resolve = |file: &str, set: &[(&str, &str)]| {
            let user = write(&dir, "config.toml", file);
            let env = EnvironmentOverrides::from_lookup(|key| {
                let found = set.iter().find(|(name, _)| *name == key);
                found.map(|(_, value)| (*value).to_owned())
            });
            let settings = load(None, Some(&user), &env);
            (settings.base_url, settings.api_key_env)
        };
        let named = format!("provider = 'gateway'\n{place}");
        let kept = (
            Some("https://gateway.example.test/v1".to_owned()),
            Some("GATEWAY_KEY".to_owned()),
        );
        let other = ("RUNE_PROVIDER", "deepseek");
        assert_eq!(resolve(&named, &[other]), (None, None));
        assert_eq!(resolve(&named, &[]), kept);
        assert_eq!(resolve(&named, &[("RUNE_PROVIDER", "gateway")]), kept);
        // By its other name it is the same provider.
        for (file, name) in [
            ("moonshot", "kimi"),
            ("glm", "zai"),
            ("openai", "responses"),
        ] {
            let named = format!("provider = '{file}'\n{place}");
            assert_eq!(resolve(&named, &[("RUNE_PROVIDER", name)]), kept, "{file}");
        }
        // An address of the environment is meant for the provider beside it.
        let own = ("RUNE_BASE_URL", "http://127.0.0.1:9/v1");
        assert_eq!(
            resolve(&named, &[other, own]),
            (Some("http://127.0.0.1:9/v1".to_owned()), None)
        );
        // Without a provider in the file its address belongs to nobody else.
        assert_eq!(resolve(place, &[other]), kept);
    }

    #[test]
    fn environment_provider_change_uses_fallback_or_clears_the_previous_model() {
        let dir = TempDir::new().expect("tempdir");
        for (declaration, model, window) in [
            ("", "", None),
            ("[models]\nchat_completions = 'chat'\n", "chat", None),
            (
                "[models.default]\nid = 'fallback'\ncontext_window = 32000\n",
                "fallback",
                Some(32_000),
            ),
        ] {
            let user = write(
                &dir,
                "config.toml",
                &format!(
                    "provider = 'anthropic'\n{declaration}\
                     [models.anthropic]\nid = 'wide'\ncontext_window = 2000000\n"
                ),
            );
            let env = EnvironmentOverrides::from_lookup(|key| {
                (key == "RUNE_PROVIDER").then(|| "openai".to_owned())
            });

            let settings = load(None, Some(&user), &env);
            assert!(settings.diagnostics.is_empty());
            // The OpenAI preset finds the model an earlier build stored under
            // the generic dialect's key.
            assert_eq!(settings.provider, Provider::Named("openai".to_owned()));
            assert_eq!(settings.model, model);
            assert_eq!(settings.context_window, window);
            assert_eq!(
                settings.source_of("model"),
                if model.is_empty() {
                    Layer::Default
                } else {
                    Layer::User
                }
            );
            assert_eq!(
                settings.source_of("context_window"),
                if window.is_some() {
                    Layer::User
                } else {
                    Layer::Default
                }
            );
        }
    }

    #[test]
    fn unchanged_environment_provider_preserves_the_configured_model_and_window() {
        let dir = TempDir::new().expect("tempdir");
        let user = write(
            &dir,
            "config.toml",
            "provider = 'openai'\n\
             [models.chat_completions]\nid = 'chat'\ncontext_window = 64000\n",
        );
        let env = EnvironmentOverrides::from_lookup(|key| {
            (key == "RUNE_PROVIDER").then(|| "chat-completions".to_owned())
        });

        let settings = load(None, Some(&user), &env);
        assert!(settings.diagnostics.is_empty());
        assert_eq!(settings.provider, Provider::ChatCompletions);
        assert_eq!(settings.source_of("provider"), Layer::Environment);
        assert_eq!(settings.model, "chat");
        assert_eq!(settings.source_of("model"), Layer::User);
        assert_eq!(settings.context_window, Some(64_000));
        assert_eq!(settings.source_of("context_window"), Layer::User);
    }

    #[test]
    fn environment_model_change_discards_the_declared_window() {
        let dir = TempDir::new().expect("tempdir");
        let user = write(
            &dir,
            "config.toml",
            "provider = 'anthropic'\n[models.anthropic]\nid = 'wide'\ncontext_window = 2000000\n",
        );
        let env = EnvironmentOverrides::from_lookup(|key| {
            (key == "RUNE_MODEL").then(|| "small".to_owned())
        });

        let settings = load(None, Some(&user), &env);
        assert!(settings.diagnostics.is_empty());
        assert_eq!(settings.provider, Provider::Anthropic);
        assert_eq!(settings.model, "small");
        assert_eq!(settings.source_of("model"), Layer::Environment);
        assert_eq!(settings.context_window, None);
        assert_eq!(settings.source_of("context_window"), Layer::Default);
        let row = settings
            .explain()
            .into_iter()
            .find(|row| row.key == "context_window")
            .expect("context_window is reported");
        assert_eq!(row.value, DEFAULT_CONTEXT_WINDOW.to_string());
        assert_eq!(row.source, Layer::Default);
    }

    #[test]
    fn unchanged_environment_model_preserves_the_declared_window() {
        let dir = TempDir::new().expect("tempdir");
        let user = write(
            &dir,
            "config.toml",
            "provider = 'anthropic'\n[models.anthropic]\nid = 'wide'\ncontext_window = 2000000\n",
        );
        for model in [None, Some(""), Some("  "), Some("wide")] {
            let env = EnvironmentOverrides::from_lookup(|key| {
                if key == "RUNE_MODEL" {
                    model.map(str::to_owned)
                } else {
                    None
                }
            });

            let settings = load(None, Some(&user), &env);
            assert!(settings.diagnostics.is_empty());
            assert_eq!(settings.model, "wide");
            assert_eq!(
                settings.source_of("model"),
                if model == Some("wide") {
                    Layer::Environment
                } else {
                    Layer::User
                }
            );
            assert_eq!(settings.context_window, Some(2_000_000));
            assert_eq!(settings.source_of("context_window"), Layer::User);
        }
    }

    #[test]
    fn an_undeclared_window_is_reported_as_the_default() {
        // The report has to say which is in force, because a window that is
        // assumed rather than declared is the thing a reader needs to know.
        let settings = Settings::default();
        let row = settings
            .explain()
            .into_iter()
            .find(|row| row.key == "context_window")
            .expect("context_window is reported");
        assert_eq!(row.value, DEFAULT_CONTEXT_WINDOW.to_string());
        assert_eq!(row.source, Layer::Default);
    }

    #[test]
    fn explain_covers_every_limit() {
        let settings = Settings::default();
        let explained = settings.explain();
        for name in LimitName::all() {
            assert!(
                explained.iter().any(|row| row.key == name.as_str()),
                "missing {name:?}"
            );
        }
    }

    #[test]
    fn explain_reports_default_layer_for_untouched_keys() {
        let settings = Settings::default();
        let row = settings
            .explain()
            .into_iter()
            .find(|row| row.key == "permission_mode")
            .expect("present");
        assert_eq!(row.source, Layer::Default);
        assert_eq!(row.value, "auto");
    }

    #[test]
    fn layer_ordering_is_explicit() {
        assert!(Layer::Default < Layer::User);
        assert!(Layer::User < Layer::Project);
        assert!(Layer::Project < Layer::Environment);
        assert!(Layer::Environment < Layer::CommandLine);
    }

    #[test]
    fn status_json_includes_the_workspace_and_label() {
        let settings = Settings::default();
        let json = to_status_json(&settings, Utf8Path::new("/tmp/w"));
        assert_eq!(json["permission_mode"], "auto");
        assert_eq!(json["permission_label"], "auto");
        assert_eq!(json["workspace"], "/tmp/w");
    }

    #[test]
    fn project_and_profile_key_sets_do_not_overlap() {
        for key in project_safe_keys() {
            assert!(!is_user_only(key), "`{key}` is in both sets");
        }
    }

    #[test]
    fn fresh_install_has_no_provider() {
        let settings = load(None, None, &empty_env());
        assert_eq!(settings.provider, Provider::Unconfigured);
        assert!(!settings.provider.is_configured());
        assert!(settings.model.is_empty());
    }

    #[test]
    fn model_request_without_provider_fails_with_a_named_remedy() {
        let settings = load(None, None, &empty_env());
        let err = settings.require_model().expect_err("unconfigured");
        assert_eq!(err.code(), ErrorCode::AuthenticationRequired);
        let hint = err.detail().hint.as_deref().expect("hint");
        assert!(hint.contains("rune connect"), "hint was `{hint}`");
        assert_ne!(hint, err.message(), "the hint repeats the message");
    }

    #[test]
    fn provider_without_model_is_a_configuration_error() {
        let dir = TempDir::new().expect("tempdir");
        let user = write(&dir, "config.toml", "provider = \"anthropic\"\n");
        let settings = load(None, Some(&user), &empty_env());
        let err = settings.require_model().expect_err("no model");
        assert_eq!(err.code(), ErrorCode::InvalidConfiguration);
        assert!(err.detail().hint.is_some());
    }

    #[test]
    fn a_provider_without_a_model_is_enough_for_a_session_to_start() {
        // A session with a terminal asks for a model before its first turn, so
        // requiring one up front is what stopped `rune` alone from starting on
        // a connection that was made without naming a model.
        let dir = TempDir::new().expect("tempdir");
        let user = write(&dir, "config.toml", "provider = \"opencode-go\"\n");
        let settings = load(None, Some(&user), &empty_env());
        assert!(settings.require_provider().is_ok());
        assert!(!settings.has_model());
        // A caller that cannot be asked still refuses, because a turn with an
        // empty identifier fails at the endpoint with nothing to act on.
        let err = settings.require_model().expect_err("no model");
        assert_eq!(err.code(), ErrorCode::InvalidConfiguration);
    }

    #[test]
    fn no_provider_is_refused_by_both_checks() {
        let settings = load(None, None, &empty_env());
        assert!(!settings.has_model());
        let err = settings.require_provider().expect_err("unconfigured");
        assert_eq!(err.code(), ErrorCode::AuthenticationRequired);
    }

    #[test]
    fn a_selected_model_is_reported_as_present() {
        let settings = Settings {
            model: "grok-4.7".to_owned(),
            ..Settings::default()
        };
        assert!(settings.has_model());
        // Whitespace is not a model.
        let blank = Settings {
            model: "   ".to_owned(),
            ..Settings::default()
        };
        assert!(!blank.has_model());
    }

    #[test]
    fn the_no_model_error_names_how_to_choose_one() {
        let err = unconfigured_model_error();
        let hint = err.detail().hint.as_deref().expect("hint");
        assert!(hint.contains("rune models"), "hint was `{hint}`");
    }

    #[test]
    fn configured_provider_and_model_satisfy_the_check() {
        let dir = TempDir::new().expect("tempdir");
        let user = write(
            &dir,
            "config.toml",
            "provider = \"anthropic\"\n[models]\nanthropic = \"claude-x\"\n",
        );
        let settings = load(None, Some(&user), &empty_env());
        assert!(settings.require_model().is_ok());
        assert_eq!(settings.model, "claude-x");
        assert_eq!(settings.provider, Provider::Anthropic);
    }

    #[test]
    fn named_provider_is_preserved_for_connection_selection() {
        assert_eq!(
            parse_provider("my-local-llama"),
            Provider::Named("my-local-llama".to_owned())
        );
        // OpenAI's preset is a named endpoint that speaks Responses.
        assert_eq!(
            parse_provider("openai"),
            Provider::Named("openai".to_owned())
        );
        assert_eq!(parse_provider("openai").dialect(), "responses");
        assert_eq!(
            parse_provider("chat_completions").dialect(),
            "chat_completions"
        );
        assert_eq!(parse_provider("deepseek").dialect(), "chat_completions");
        assert_eq!(legacy_provider_key("openai"), Some("chat_completions"));
        assert_eq!(legacy_provider_key("deepseek"), None);
        assert_eq!(parse_provider("ANTHROPIC"), Provider::Anthropic);
        assert_eq!(parse_provider("GOOGLE"), Provider::Gemini);
        assert_eq!(parse_provider("gemini"), Provider::Gemini);
        assert_eq!(provider_key(&Provider::Gemini), "gemini");
        let encoded = serde_json::to_string(&Provider::Gemini).expect("encode");
        assert_eq!(
            serde_json::from_str::<Provider>(&encoded).expect("decode"),
            Provider::Gemini
        );
        assert_eq!(
            parse_provider("chat-completions"),
            Provider::ChatCompletions
        );
    }

    #[test]
    fn unconfigured_provider_renders_as_text() {
        assert_eq!(Provider::Unconfigured.to_string(), "unconfigured");
        assert_eq!(provider_key(&Provider::Unconfigured), "default");
    }

    #[test]
    fn hyperlinks_setting_accepts_auto_on_and_off() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(Settings::default().hyperlinks, "auto");
        for (raw, expected) in [("auto", "auto"), ("On", "on"), (" off ", "off")] {
            let user = write(&dir, "config.toml", &format!("hyperlinks = \"{raw}\"\n"));
            let settings = load(None, Some(&user), &empty_env());
            assert!(settings.diagnostics.is_empty(), "{raw}");
            assert_eq!(settings.hyperlinks, expected);
            assert_eq!(settings.source_of("hyperlinks"), Layer::User);
            assert_eq!(
                to_status_json(&settings, Utf8Path::new("/w"))["hyperlinks"],
                expected
            );
        }
        let user = write(&dir, "config.toml", "hyperlinks = \"always\"\n");
        let settings = load(None, Some(&user), &empty_env());
        assert_eq!(settings.hyperlinks, "auto");
        assert!(settings.diagnostics.iter().any(|diagnostic| {
            diagnostic.key.as_deref() == Some("hyperlinks")
                && diagnostic.code == ErrorCode::InvalidField
        }));
    }

    #[test]
    fn notify_setting_accepts_auto_bell_and_off() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(Settings::default().notify, "auto");
        for (raw, expected) in [("auto", "auto"), ("Bell", "bell"), (" off ", "off")] {
            let user = write(&dir, "config.toml", &format!("notify = \"{raw}\"\n"));
            let settings = load(None, Some(&user), &empty_env());
            assert!(settings.diagnostics.is_empty(), "{raw}");
            assert_eq!(settings.notify, expected);
            assert_eq!(settings.source_of("notify"), Layer::User);
            assert_eq!(
                to_status_json(&settings, Utf8Path::new("/w"))["notify"],
                expected
            );
        }
        let user = write(&dir, "config.toml", "notify = \"loud\"\n");
        let settings = load(None, Some(&user), &empty_env());
        assert_eq!(settings.notify, "auto");
        assert!(settings.diagnostics.iter().any(|diagnostic| {
            diagnostic.key.as_deref() == Some("notify")
                && diagnostic.code == ErrorCode::InvalidField
                && diagnostic.message == "notify must be auto, bell or off"
        }));
    }

    #[test]
    fn color_setting_accepts_the_five_values() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(Settings::default().color, "auto");
        for (raw, expected) in [
            ("auto", "auto"),
            ("truecolor", "truecolor"),
            ("256", "256"),
            ("16", "16"),
            ("none", "none"),
            (" TrueColor ", "truecolor"),
            ("NONE", "none"),
        ] {
            let user = write(&dir, "config.toml", &format!("color = \"{raw}\"\n"));
            let settings = load(None, Some(&user), &empty_env());
            assert!(
                settings.diagnostics.is_empty(),
                "{raw}: {:?}",
                settings.diagnostics
            );
            assert_eq!(settings.color, expected);
            assert_eq!(settings.source_of("color"), Layer::User);
            let row = settings
                .explain()
                .into_iter()
                .find(|row| row.key == "color")
                .expect("color is explained");
            assert_eq!(row.value, expected);
            assert_eq!(
                to_status_json(&settings, Utf8Path::new("/w"))["color"],
                expected
            );
        }
        let user = write(&dir, "config.toml", "color = \"millions\"\n");
        let settings = load(None, Some(&user), &empty_env());
        assert_eq!(settings.color, "auto");
        assert!(settings.diagnostics.iter().any(|diagnostic| {
            diagnostic.key.as_deref() == Some("color")
                && diagnostic.code == ErrorCode::InvalidField
                && diagnostic
                    .hint
                    .as_deref()
                    .is_some_and(|hint| hint.contains("auto, truecolor, 256, 16, and none"))
        }));
        // The depth belongs to the profile, so a project file cannot set it.
        let project = write(&dir, ".rune.toml", "color = \"none\"\n");
        let settings = load(Some(&project), None, &empty_env());
        assert_eq!(settings.color, "auto");
    }

    #[test]
    fn statusline_setting_lists_known_fields_from_the_profile() {
        let dir = tempfile::tempdir().expect("tempdir");
        // The folder and the session are told at the start and by `/status`.
        let shown = Settings::default().statusline;
        for name in STATUSLINE_FIELDS {
            let told_elsewhere = matches!(name, "workspace" | "session");
            assert_ne!(shown.iter().any(|field| field == name), told_elsewhere);
        }
        let user = write(
            &dir,
            "config.toml",
            "statusline = [\"Session\", \"model\", \"bogus\", \"model\"]\n",
        );
        let settings = load(None, Some(&user), &empty_env());
        assert_eq!(settings.statusline, ["session", "model"]);
        assert_eq!(settings.source_of("statusline"), Layer::User);
        assert!(settings.diagnostics.iter().any(|diagnostic| {
            diagnostic.key.as_deref() == Some("statusline")
                && diagnostic.message == "statusline names an unknown field `bogus`"
                && diagnostic
                    .hint
                    .as_deref()
                    .is_some_and(|hint| hint.contains("mode, queued, agents, model"))
        }));
        let row = settings
            .explain()
            .into_iter()
            .find(|row| row.key == "statusline")
            .expect("statusline is explained");
        assert_eq!(row.value, "session,model");
        assert_eq!(
            to_status_json(&settings, Utf8Path::new("/w"))["statusline"],
            serde_json::json!(["session", "model"])
        );
        let project = write(&dir, ".rune.toml", "statusline = [\"model\"]\n");
        let settings = load(Some(&project), None, &empty_env());
        assert_eq!(settings.statusline, shown);
    }

    #[test]
    fn the_temperature_is_read_and_held_to_its_range() {
        let dir = tempfile::tempdir().expect("tempdir");
        let user = write(&dir, "config.toml", "temperature = 0.2\n");
        assert_eq!(load(None, Some(&user), &empty_env()).temperature, Some(0.2));
        let env = EnvironmentOverrides::from_lookup(|key| {
            (key == "RUNE_TEMPERATURE").then(|| "3".to_owned())
        });
        let settings = load(None, Some(&user), &env);
        assert_eq!(settings.temperature, Some(0.2));
        assert!(settings.diagnostics.iter().any(|diagnostic| {
            diagnostic.message == "`3` is outside 0 to 2"
                && diagnostic.key.as_deref() == Some("temperature")
        }));
    }
}

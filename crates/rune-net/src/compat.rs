//! How each endpoint wants requests shaped and how each model family behaves.
//!
//! OpenAI-compatible servers differ in many small ways: which field caps the
//! answer, which role carries the instructions, how reasoning is asked for and
//! replayed. Writing those differences down as one table of named rules, with
//! a resolver that reports which rule set each value, keeps them in one place
//! and lets `rune models --explain` show the reason behind every value.

use std::borrow::Cow;
use std::fmt::Write as _;

use rune_core::SortedMap;
use rune_core::config::{EditToolSetting, Effort};
use rune_core::error::{Result, RuneError};
use sha2::{Digest as _, Sha256};

pub use rune_core::config::EditTool;

use crate::provider::ALL_EFFORTS;

/// Lists every value of a setting enum with its configuration name.
trait Named: Sized + 'static {
    /// Every configuration name, in declaration order.
    const NAMES: &'static [&'static str];
    /// Reads a configuration name.
    fn from_name(text: &str) -> Option<Self>;
}

macro_rules! named_enum {
    ($(#[$meta:meta])* $name:ident { $($(#[$vmeta:meta])* $variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name {
            $($(#[$vmeta])* #[serde(rename = $text)] $variant),+
        }

        impl $name {
            /// Returns the configuration name.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text),+
                }
            }

            /// Reads a configuration name, accepting exactly the names `as_str` returns.
            #[must_use]
            pub fn parse(text: &str) -> Option<Self> {
                match text {
                    $($text => Some(Self::$variant),)+
                    _ => None,
                }
            }
        }

        impl Named for $name {
            const NAMES: &'static [&'static str] = &[$($text),+];
            fn from_name(text: &str) -> Option<Self> {
                Self::parse(text)
            }
        }
    };
}

named_enum! {
    /// The request field that caps the answer length.
    MaxTokensField {
        /// `max_tokens`.
        MaxTokens => "max_tokens",
        /// `max_completion_tokens`.
        MaxCompletionTokens => "max_completion_tokens",
    }
}

named_enum! {
    /// The role that carries the instructions.
    SystemRole {
        /// `system`.
        System => "system",
        /// `developer`.
        Developer => "developer",
    }
}

named_enum! {
    /// The content of an assistant message that holds only tool calls.
    EmptyContent {
        /// JSON `null`.
        Null => "null",
        /// An empty string.
        EmptyString => "empty_string",
    }
}

named_enum! {
    /// The shape of tool call identifiers an endpoint accepts.
    CallIdShape {
        /// Any identifier.
        Any => "any",
        /// Exactly nine letters and digits.
        Alnum9 => "alnum9",
        /// At most forty characters.
        Max40 => "max40",
        /// Letters, digits, `_` and `-` only.
        ClaudeSafe => "claude_safe",
    }
}

named_enum! {
    /// How reasoning is asked for.
    ThinkingFormat {
        /// Not at all.
        None => "none",
        /// `reasoning_effort`.
        ReasoningEffort => "reasoning_effort",
        /// OpenRouter's `reasoning` object.
        OpenRouter => "openrouter",
        /// DeepSeek's `thinking` object.
        DeepSeek => "deepseek",
        /// Z.ai's `thinking` object.
        Zai => "zai",
        /// `enable_thinking`.
        QwenEnable => "qwen_enable",
        /// `chat_template_kwargs`.
        ChatTemplate => "chat_template",
        /// MiniMax's `reasoning_split`.
        MiniMax => "minimax",
    }
}

named_enum! {
    /// Where earlier reasoning is sent back.
    ReasoningReplay {
        /// It is not sent back.
        None => "none",
        /// `reasoning_content` on the assistant message.
        ReasoningContent => "reasoning_content",
        /// `reasoning` on the assistant message.
        Reasoning => "reasoning",
        /// `reasoning_details` on the assistant message.
        ReasoningDetails => "reasoning_details",
        /// In the field it arrived in.
        AsObserved => "as_observed",
        /// As a thinking part at the head of the content.
        ContentParts => "content_parts",
    }
}

named_enum! {
    /// Which prompt cache markers are sent.
    CacheMarkers {
        /// None.
        None => "none",
        /// Anthropic `cache_control` markers.
        Anthropic => "anthropic",
        /// The same, and the one field that keeps to the end of the conversation.
        Automatic => "automatic",
    }
}

named_enum! {
    /// How a gateway is asked to cache prompts for models that do not on their own.
    GatewayCaching {
        /// It is not asked.
        None => "none",
        /// `caching: "auto"` in Vercel's gateway options.
        Vercel => "vercel",
    }
}

named_enum! {
    /// The JSON Schema subset an endpoint accepts in tool schemas.
    SchemaRules {
        /// Any schema.
        Plain => "plain",
        /// Google's subset: string enums, one type, nullable.
        Gemini => "gemini",
        /// Moonshot's subset: bare references, one item schema.
        Moonshot => "moonshot",
    }
}

named_enum! {
    /// The model family an identifier belongs to.
    Family {
        /// Anthropic Claude.
        Claude => "claude",
        /// OpenAI GPT and o-series.
        Gpt => "gpt",
        /// Google Gemini.
        Gemini => "gemini",
        /// DeepSeek.
        DeepSeek => "deepseek",
        /// Moonshot Kimi.
        Kimi => "kimi",
        /// Z.ai GLM.
        Glm => "glm",
        /// Alibaba Qwen.
        Qwen => "qwen",
        /// MiniMax.
        MiniMax => "minimax",
        /// xAI Grok.
        Grok => "grok",
        /// Mistral.
        Mistral => "mistral",
        /// Meta Llama.
        Llama => "llama",
        /// Anything else.
        Other => "other",
    }
}

named_enum! {
    /// Whether a model reads images.
    Images {
        /// It does.
        Yes => "yes",
        /// It does not.
        No => "no",
        /// Not known.
        Unknown => "unknown",
    }
}

named_enum! {
    /// How a Claude model takes its thinking controls.
    ClaudeThinking {
        /// The model is not a Claude model.
        NotClaude => "not_claude",
        /// A token budget.
        Budget => "budget",
        /// Adaptive thinking.
        Adaptive => "adaptive",
        /// Adaptive thinking that cannot be turned off.
        AdaptiveAlwaysOn => "adaptive_always_on",
        /// Adaptive thinking between tool calls.
        AdaptiveBetweenTools => "adaptive_between_tools",
    }
}

/// How an endpoint wants Chat Completions requests shaped.
#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize)]
pub struct EndpointCompat {
    /// The field that caps the answer.
    pub max_tokens_field: MaxTokensField,
    /// The role of the instructions.
    pub system_role: SystemRole,
    /// Whether usage is requested in the stream.
    pub stream_usage: bool,
    /// Whether a stream must end with `[DONE]` to count as complete.
    pub needs_done_marker: bool,
    /// The content of an assistant message with only tool calls.
    pub assistant_content_when_only_calls: EmptyContent,
    /// Whether a tool result carries the tool name.
    pub tool_result_name: bool,
    /// Whether a tool result carries `is_error`, for a server that reads it.
    /// Not part of the dialect, so a strict server refuses it.
    pub tool_result_is_error: bool,
    /// Whether tools must be sent whenever the history holds tool calls.
    pub tools_with_tool_history: bool,
    /// Whether an assistant message must follow a tool result.
    pub assistant_after_tool_result: bool,
    /// The tool call identifiers the endpoint accepts.
    pub tool_call_id: CallIdShape,
    /// How reasoning is asked for.
    pub thinking_format: ThinkingFormat,
    /// Where earlier reasoning is sent back.
    pub reasoning_replay: ReasoningReplay,
    /// Whether reasoning is sent back on every assistant message.
    pub reasoning_always: bool,
    /// Which prompt cache markers are sent.
    pub cache_control: CacheMarkers,
    /// Whether `prompt_cache_key` is sent.
    pub prompt_cache_key: bool,
    /// Whether `parallel_tool_calls` is sent.
    pub parallel_tool_calls_field: bool,
    /// Whether tool schemas are sent with `strict`.
    pub strict_schema: bool,
    /// The schema subset tool schemas are rewritten into.
    pub schema_rules: SchemaRules,
    /// Whether an answer that opens with a `<think>` tag starts with thinking,
    /// as it does from a server that does not take the thinking out itself.
    pub thinking_tags: bool,
    /// How the gateway is asked to cache prompts.
    pub gateway_caching: GatewayCaching,
    /// Whether the usage report states what the gateway charged.
    pub billed_cost: bool,
    /// Whether an answer's schema is sent as `response_format`. Many servers
    /// cannot enforce one beside tools: they refuse it, or never call a tool.
    pub output_schema: bool,
    /// Which upstream providers the user allows, by what they do with a request.
    pub data_policy: DataPolicy,
    /// How the endpoint is told so.
    pub data_switch: DataSwitch,
    /// Whether a new effort can be said inside the conversation, to a model that
    /// takes one there. It needs a beta header, which not every gateway passes on.
    pub effort_in_messages: bool,
}

impl Default for EndpointCompat {
    fn default() -> Self {
        Self {
            max_tokens_field: MaxTokensField::MaxTokens,
            system_role: SystemRole::System,
            stream_usage: true,
            needs_done_marker: false,
            assistant_content_when_only_calls: EmptyContent::Null,
            tool_result_name: false,
            tool_result_is_error: false,
            tools_with_tool_history: false,
            assistant_after_tool_result: false,
            tool_call_id: CallIdShape::Any,
            thinking_format: ThinkingFormat::ReasoningEffort,
            reasoning_replay: ReasoningReplay::None,
            reasoning_always: false,
            cache_control: CacheMarkers::None,
            prompt_cache_key: false,
            parallel_tool_calls_field: true,
            strict_schema: false,
            schema_rules: SchemaRules::Plain,
            thinking_tags: true,
            gateway_caching: GatewayCaching::None,
            billed_cost: false,
            output_schema: false,
            data_policy: DataPolicy::Any,
            data_switch: DataSwitch::None,
            effort_in_messages: false,
        }
    }
}

named_enum! {
    /// What a gateway is asked to keep a request away from: upstream providers
    /// that do more with it than answer.
    DataPolicy {
        /// Any upstream the gateway would choose.
        Any => "any",
        /// None that may train on it.
        NoTraining => "no-training",
        /// None that keeps it, nor any that may train on it.
        NoRetention => "no-retention",
    }
}

/// How a gateway is told a [`DataPolicy`].
#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DataSwitch {
    /// There is no way to tell it, or nobody behind it to choose from.
    None,
    /// In OpenRouter's `provider` object
    /// (<https://openrouter.ai/docs/guides/routing/provider-selection>).
    OpenRouter,
    /// In Vercel's gateway options
    /// (<https://vercel.com/docs/ai-gateway/security-and-compliance/zdr>).
    Vercel,
}

/// The names of the endpoint settings, in declaration order.
const ENDPOINT_FIELDS: [&str; 23] = [
    "max_tokens_field",
    "system_role",
    "stream_usage",
    "needs_done_marker",
    "assistant_content_when_only_calls",
    "tool_result_name",
    "tool_result_is_error",
    "tools_with_tool_history",
    "assistant_after_tool_result",
    "tool_call_id",
    "thinking_format",
    "reasoning_replay",
    "reasoning_always",
    "cache_control",
    "prompt_cache_key",
    "parallel_tool_calls_field",
    "strict_schema",
    "schema_rules",
    "thinking_tags",
    "gateway_caching",
    "billed_cost",
    "output_schema",
    "effort_in_messages",
];

impl EndpointCompat {
    /// Returns each setting's name and value, in declaration order.
    #[must_use]
    pub fn fields(&self) -> [(&'static str, String); 23] {
        let values = [
            self.max_tokens_field.as_str().to_owned(),
            self.system_role.as_str().to_owned(),
            self.stream_usage.to_string(),
            self.needs_done_marker.to_string(),
            self.assistant_content_when_only_calls.as_str().to_owned(),
            self.tool_result_name.to_string(),
            self.tool_result_is_error.to_string(),
            self.tools_with_tool_history.to_string(),
            self.assistant_after_tool_result.to_string(),
            self.tool_call_id.as_str().to_owned(),
            self.thinking_format.as_str().to_owned(),
            self.reasoning_replay.as_str().to_owned(),
            self.reasoning_always.to_string(),
            self.cache_control.as_str().to_owned(),
            self.prompt_cache_key.to_string(),
            self.parallel_tool_calls_field.to_string(),
            self.strict_schema.to_string(),
            self.schema_rules.as_str().to_owned(),
            self.thinking_tags.to_string(),
            self.gateway_caching.as_str().to_owned(),
            self.billed_cost.to_string(),
            self.output_schema.to_string(),
            self.effort_in_messages.to_string(),
        ];
        let mut values = values.into_iter();
        ENDPOINT_FIELDS.map(|name| (name, values.next().unwrap_or_default()))
    }

    /// Sets one setting from its configuration value.
    ///
    /// Returns `None` for an unknown name, and the accepted values when the
    /// value is not one of them.
    fn set(
        &mut self,
        name: &str,
        value: &str,
    ) -> Option<std::result::Result<(), &'static [&'static str]>> {
        Some(match name {
            "max_tokens_field" => set_named(&mut self.max_tokens_field, value),
            "system_role" => set_named(&mut self.system_role, value),
            "stream_usage" => set_flag(&mut self.stream_usage, value),
            "needs_done_marker" => set_flag(&mut self.needs_done_marker, value),
            "assistant_content_when_only_calls" => {
                set_named(&mut self.assistant_content_when_only_calls, value)
            }
            "tool_result_name" => set_flag(&mut self.tool_result_name, value),
            "tool_result_is_error" => set_flag(&mut self.tool_result_is_error, value),
            "tools_with_tool_history" => set_flag(&mut self.tools_with_tool_history, value),
            "assistant_after_tool_result" => set_flag(&mut self.assistant_after_tool_result, value),
            "tool_call_id" => set_named(&mut self.tool_call_id, value),
            "thinking_format" => set_named(&mut self.thinking_format, value),
            "reasoning_replay" => set_named(&mut self.reasoning_replay, value),
            "reasoning_always" => set_flag(&mut self.reasoning_always, value),
            "cache_control" => set_named(&mut self.cache_control, value),
            "prompt_cache_key" => set_flag(&mut self.prompt_cache_key, value),
            "parallel_tool_calls_field" => set_flag(&mut self.parallel_tool_calls_field, value),
            "strict_schema" => set_flag(&mut self.strict_schema, value),
            "schema_rules" => set_named(&mut self.schema_rules, value),
            "thinking_tags" => set_flag(&mut self.thinking_tags, value),
            "gateway_caching" => set_named(&mut self.gateway_caching, value),
            "billed_cost" => set_flag(&mut self.billed_cost, value),
            "output_schema" => set_flag(&mut self.output_schema, value),
            "effort_in_messages" => set_flag(&mut self.effort_in_messages, value),
            _ => return None,
        })
    }
}

/// Stores a named value, or returns the accepted names.
fn set_named<T: Named>(
    slot: &mut T,
    value: &str,
) -> std::result::Result<(), &'static [&'static str]> {
    *slot = T::from_name(value).ok_or(T::NAMES)?;
    Ok(())
}

/// Stores a boolean value, or returns the accepted spellings.
fn set_flag(slot: &mut bool, value: &str) -> std::result::Result<(), &'static [&'static str]> {
    *slot = match value {
        "true" => true,
        "false" => false,
        _ => return Err(&["true", "false"]),
    };
    Ok(())
}

/// Sampling values a model family is published with.
#[derive(Clone, Copy, PartialEq, Debug, Default, serde::Serialize)]
pub struct Sampling {
    /// Temperature.
    pub temperature: Option<f64>,
    /// Nucleus sampling cutoff.
    pub top_p: Option<f64>,
    /// Top-k cutoff.
    pub top_k: Option<u32>,
}

impl Sampling {
    /// Returns the set parts as `temperature=1.0 top_p=0.95 top_k=64`, or `none`.
    fn describe(&self) -> String {
        let parts: Vec<String> = [
            self.temperature
                .map(|value| format!("temperature={value:?}")),
            self.top_p.map(|value| format!("top_p={value:?}")),
            self.top_k.map(|value| format!("top_k={value}")),
        ]
        .into_iter()
        .flatten()
        .collect();
        if parts.is_empty() {
            "none".to_owned()
        } else {
            parts.join(" ")
        }
    }
}

/// How a model family behaves.
#[derive(Clone, Copy, PartialEq, Debug, serde::Serialize)]
pub struct ModelTraits {
    /// The family.
    pub family: Family,
    /// The edit tool the model is trained to use.
    pub edit_tool: EditTool,
    /// The id of the prompt notes for the family: `gpt`, `claude`, `gemini`
    /// or `open_weight`.
    pub prompt_overlay: &'static str,
    /// The effort used when none is configured.
    pub default_effort: Effort,
    /// The efforts the model accepts.
    pub efforts: &'static [Effort],
    /// Published sampling values.
    pub sampling: Sampling,
    /// Whether the model reads images.
    pub images: Images,
    /// How a Claude model takes its thinking controls.
    pub claude_thinking: ClaudeThinking,
    /// Whether the model accepts a forced tool choice.
    pub forced_tool_choice: bool,
    /// The level a request without one gets, of a model that takes a new effort
    /// inside the conversation; `Auto` of every other.
    pub implied_effort: Effort,
}

impl Default for ModelTraits {
    fn default() -> Self {
        Self {
            family: Family::Other,
            edit_tool: EditTool::Replace,
            prompt_overlay: overlay_of(Family::Other),
            default_effort: Effort::Auto,
            efforts: ALL_EFFORTS,
            sampling: Sampling::default(),
            images: Images::Unknown,
            claude_thinking: ClaudeThinking::NotClaude,
            forced_tool_choice: true,
            implied_effort: Effort::Auto,
        }
    }
}

impl ModelTraits {
    /// The level `effort` stands for in a conversation whose effort can change
    /// without a new start: `None` when it cannot at this endpoint, or when
    /// `effort` turns thinking off, which holds for the whole request.
    #[must_use]
    pub const fn effort_inside(&self, compat: &EndpointCompat, effort: Effort) -> Option<Effort> {
        if !compat.effort_in_messages || matches!(self.implied_effort, Effort::Auto) {
            return None;
        }
        match effort {
            Effort::None => None,
            Effort::Auto => Some(self.implied_effort),
            Effort::Minimal => Some(Effort::Low),
            level => Some(level),
        }
    }

    /// Whether the effort is part of what the model reads first, so that another
    /// one than before empties the cache for the whole prompt.
    ///
    /// The vendors of these families say so, and OpenRouter of every model behind
    /// it. DeepSeek, Z.ai, xAI and MiniMax do not say, and are not listed.
    #[must_use]
    pub const fn effort_heads_prompt(&self, compat: &EndpointCompat) -> bool {
        matches!(compat.thinking_format, ThinkingFormat::OpenRouter)
            || matches!(
                self.family,
                Family::Claude | Family::Gpt | Family::Gemini | Family::Kimi
            )
    }

    /// Whether another tool choice than before takes the conversation out of the
    /// cache as well: Claude forgets the messages, and Gemini reads a request that
    /// may call no tool as one without any.
    #[must_use]
    pub const fn tool_choice_heads_prompt(&self) -> bool {
        matches!(self.family, Family::Claude | Family::Gemini)
    }

    /// Returns each trait's name and value, in declaration order.
    #[must_use]
    pub fn fields(&self) -> Vec<(&'static str, String)> {
        let edit_tool = match self.edit_tool {
            EditTool::Replace => "replace",
            EditTool::Patch => "patch",
        };
        vec![
            ("family", self.family.as_str().to_owned()),
            ("edit_tool", edit_tool.to_owned()),
            ("prompt_overlay", self.prompt_overlay.to_owned()),
            ("default_effort", self.default_effort.as_str().to_owned()),
            (
                "efforts",
                self.efforts
                    .iter()
                    .map(|effort| effort.as_str())
                    .collect::<Vec<_>>()
                    .join(","),
            ),
            ("sampling", self.sampling.describe()),
            ("images", self.images.as_str().to_owned()),
            ("claude_thinking", self.claude_thinking.as_str().to_owned()),
            ("forced_tool_choice", self.forced_tool_choice.to_string()),
            ("implied_effort", self.implied_effort.as_str().to_owned()),
        ]
    }
}

/// What a rule matches on.
enum Key {
    /// The canonical preset name.
    Preset(&'static str),
    /// The endpoint host.
    Host(&'static str),
    /// The model family.
    Family(Family),
    /// The preset at the endpoint host it was made for.
    PresetAtHost(&'static str, &'static str),
    /// The endpoint host and a model id prefix.
    HostAndModelPrefix(&'static str, &'static str),
    /// The endpoint host and any of these model ids.
    HostAndModels(&'static str, &'static [&'static str]),
}

/// One named change to the endpoint settings.
struct EndpointRule {
    key: Key,
    apply: fn(&mut EndpointCompat),
}

/// What a resolution matches the rules against.
struct Target {
    preset: String,
    host: String,
    model: String,
    family: Family,
}

impl Key {
    fn matches(&self, target: &Target) -> bool {
        match self {
            Self::Preset(name) => target.preset == *name,
            Self::Host(host) => target.host == *host,
            Self::Family(family) => target.family == *family,
            Self::PresetAtHost(name, host) => target.preset == *name && target.host == *host,
            Self::HostAndModelPrefix(host, prefix) => {
                target.host == *host && target.model.starts_with(prefix)
            }
            Self::HostAndModels(host, models) => {
                target.host == *host && models.contains(&target.model.as_str())
            }
        }
    }

    fn name(&self) -> String {
        match self {
            Self::Preset(name) => format!("preset {name}"),
            Self::Host(host) => format!("host {host}"),
            Self::Family(family) => format!("model family {}", family.as_str()),
            Self::PresetAtHost(name, host) => format!("preset {name} at {host}"),
            Self::HostAndModelPrefix(host, prefix) => format!("host {host} with model {prefix}"),
            Self::HostAndModels(host, _) => format!("host {host} with this model"),
        }
    }
}

/// Where OpenAI serves its API.
const OPENAI_HOST: &str = "api.openai.com";

fn openai(compat: &mut EndpointCompat) {
    compat.system_role = SystemRole::Developer;
    compat.max_tokens_field = MaxTokensField::MaxCompletionTokens;
    compat.tool_call_id = CallIdShape::Max40;
    compat.prompt_cache_key = true;
    compat.thinking_tags = false;
    compat.output_schema = true;
}

fn effort_inside(compat: &mut EndpointCompat) {
    compat.effort_in_messages = true;
}

fn deepseek(compat: &mut EndpointCompat) {
    compat.thinking_format = ThinkingFormat::DeepSeek;
    compat.reasoning_replay = ReasoningReplay::ReasoningContent;
    compat.reasoning_always = true;
}

fn openrouter(compat: &mut EndpointCompat) {
    compat.thinking_format = ThinkingFormat::OpenRouter;
    compat.reasoning_replay = ReasoningReplay::ReasoningDetails;
    compat.prompt_cache_key = true;
    compat.billed_cost = true;
    compat.output_schema = true;
    compat.data_switch = DataSwitch::OpenRouter;
}

fn opencode(compat: &mut EndpointCompat) {
    compat.billed_cost = true;
}

/// Anthropic, Alibaba and MiniMax models behind this gateway are cached only
/// when it is asked to, and one switch covers them all.
fn vercel(compat: &mut EndpointCompat) {
    compat.gateway_caching = GatewayCaching::Vercel;
    compat.output_schema = true;
    compat.data_switch = DataSwitch::Vercel;
}

/// Claude behind this gateway: one field marks the end of the conversation
/// wherever it is.
fn automatic_markers(compat: &mut EndpointCompat) {
    compat.cache_control = CacheMarkers::Automatic;
}

fn anthropic_markers(compat: &mut EndpointCompat) {
    compat.cache_control = CacheMarkers::Anthropic;
}

fn zai(compat: &mut EndpointCompat) {
    compat.thinking_format = ThinkingFormat::Zai;
    compat.reasoning_replay = ReasoningReplay::ReasoningContent;
}

fn moonshot(compat: &mut EndpointCompat) {
    compat.reasoning_replay = ReasoningReplay::ReasoningContent;
    compat.reasoning_always = true;
    compat.schema_rules = SchemaRules::Moonshot;
    compat.prompt_cache_key = true;
}

fn gemini_schemas(compat: &mut EndpointCompat) {
    compat.schema_rules = SchemaRules::Gemini;
}

fn minimax(compat: &mut EndpointCompat) {
    compat.thinking_format = ThinkingFormat::MiniMax;
    compat.reasoning_replay = ReasoningReplay::AsObserved;
}

fn xai(compat: &mut EndpointCompat) {
    compat.prompt_cache_key = true;
    compat.billed_cost = true;
    compat.output_schema = true;
}

fn qwen(compat: &mut EndpointCompat) {
    compat.thinking_format = ThinkingFormat::QwenEnable;
}

fn chat_template(compat: &mut EndpointCompat) {
    compat.thinking_format = ThinkingFormat::ChatTemplate;
}

fn mistral(compat: &mut EndpointCompat) {
    compat.tool_call_id = CallIdShape::Alnum9;
    compat.assistant_after_tool_result = true;
    compat.thinking_format = ThinkingFormat::None;
}

/// What Mistral's own address takes, whichever model it serves.
fn mistral_api(compat: &mut EndpointCompat) {
    mistral(compat);
    compat.reasoning_replay = ReasoningReplay::ContentParts;
    compat.prompt_cache_key = true;
}

fn reasoning_effort(compat: &mut EndpointCompat) {
    compat.thinking_format = ThinkingFormat::ReasoningEffort;
}

fn claude(compat: &mut EndpointCompat) {
    compat.tool_call_id = CallIdShape::ClaudeSafe;
}

/// What a DeepSeek or Kimi model needs back on every route: its reasoning in
/// `reasoning_content` on each earlier assistant message, present even when
/// empty. Without it a conversation with tools is refused.
fn replay_reasoning_always(compat: &mut EndpointCompat) {
    compat.reasoning_replay = ReasoningReplay::ReasoningContent;
    compat.reasoning_always = true;
}

/// What a GLM model needs back on every route.
fn replay_reasoning_content(compat: &mut EndpointCompat) {
    compat.reasoning_replay = ReasoningReplay::ReasoningContent;
}

/// What a MiniMax or a Qwen model needs back on every route: its reasoning in
/// the field it arrived in.
fn replay_as_observed(compat: &mut EndpointCompat) {
    compat.reasoning_replay = ReasoningReplay::AsObserved;
}

/// Builds one rule.
const fn on(key: Key, apply: fn(&mut EndpointCompat)) -> EndpointRule {
    EndpointRule { key, apply }
}

/// The models OpenRouter caches only where a marker asks for it, besides
/// Claude: its documentation names each, and says dated snapshots take none.
const OPENROUTER_MARKED: &[&str] = &[
    "deepseek/deepseek-v3.2",
    "qwen/qwen3-max",
    "qwen/qwen-plus",
    "qwen/qwen3.6-plus",
    "qwen/qwen3-coder-plus",
    "qwen/qwen3-coder-flash",
];

/// The models at Mistral's own address that take a level, by the names its page on
/// reasoning and its model cards give them. Any other refuses the field.
const MISTRAL_LEVELS: &[&str] = &[
    "mistral-large-latest",
    "mistral-large-4",
    "mistral-large-4-0",
    "mistral-medium-latest",
    "mistral-medium-3-5",
    "mistral-small-latest",
    "mistral-small-2603",
    "zai-glm-5-3",
    "zai-glm-5-3-flash",
];

/// The endpoint rules, applied in order; a later rule overwrites an earlier one.
///
/// The model family rules come first. A model needs its reasoning sent back
/// whichever gateway or local server carries it, so the family sets how; a
/// preset or host that is known to translate, such as a router with its own
/// reasoning field, overrides it below. They set only the replay, never the
/// vendor's thinking controls, which another route may not accept.
///
/// Before them stand the local servers, which hand to the template whatever field
/// they sent reasoning in themselves; a family with a rule of its own keeps it there.
const ENDPOINT_RULES: &[EndpointRule] = &[
    on(Key::Preset("ollama"), replay_as_observed),
    on(Key::Preset("lmstudio"), replay_as_observed),
    on(Key::Preset("llamacpp"), replay_as_observed),
    on(Key::Preset("vllm"), replay_as_observed),
    on(Key::Preset("sglang"), replay_as_observed),
    on(Key::Preset("jan"), replay_as_observed),
    on(Key::Family(Family::Qwen), replay_as_observed),
    on(Key::Family(Family::DeepSeek), replay_reasoning_always),
    on(Key::Family(Family::Kimi), replay_reasoning_always),
    on(Key::Family(Family::Glm), replay_reasoning_content),
    on(Key::Family(Family::MiniMax), replay_as_observed),
    on(Key::Host(OPENAI_HOST), openai),
    on(Key::Preset(crate::chatgpt::NAME), openai),
    // In the Responses dialect alone, which the preset speaks.
    on(Key::PresetAtHost("openai", OPENAI_HOST), effort_inside),
    on(Key::Host("api.anthropic.com"), effort_inside),
    on(Key::Preset("deepseek"), deepseek),
    on(Key::Host("api.deepseek.com"), deepseek),
    on(Key::Preset("openrouter"), openrouter),
    on(Key::Host("openrouter.ai"), openrouter),
    on(
        Key::HostAndModelPrefix("openrouter.ai", "anthropic/"),
        automatic_markers,
    ),
    // As it names the newest model of a kind.
    on(
        Key::HostAndModelPrefix("openrouter.ai", "~anthropic/"),
        automatic_markers,
    ),
    on(
        Key::HostAndModels("openrouter.ai", OPENROUTER_MARKED),
        anthropic_markers,
    ),
    on(Key::Preset("vercel"), vercel),
    on(Key::Host("ai-gateway.vercel.sh"), vercel),
    on(Key::Preset("opencode"), opencode),
    on(Key::Preset("opencode-go"), opencode),
    on(Key::Host("opencode.ai"), opencode),
    on(Key::Preset("zai"), zai),
    on(Key::Host("api.z.ai"), zai),
    on(Key::Host("open.bigmodel.cn"), zai),
    on(Key::Preset("moonshot"), moonshot),
    on(Key::Host("api.moonshot.ai"), moonshot),
    on(Key::Host("api.moonshot.cn"), moonshot),
    on(Key::Preset("minimax"), minimax),
    on(Key::Host("api.minimax.io"), minimax),
    on(Key::Preset("xai"), xai),
    on(Key::Host("api.x.ai"), xai),
    on(
        Key::Host("generativelanguage.googleapis.com"),
        gemini_schemas,
    ),
    on(Key::Host("dashscope.aliyuncs.com"), qwen),
    on(Key::Host("dashscope-intl.aliyuncs.com"), qwen),
    on(Key::Preset("llamacpp"), chat_template),
    on(Key::Family(Family::Mistral), mistral),
    on(Key::Preset("mistral"), mistral_api),
    on(Key::Host("api.mistral.ai"), mistral_api),
    on(
        Key::HostAndModels("api.mistral.ai", MISTRAL_LEVELS),
        reasoning_effort,
    ),
    on(Key::Family(Family::Claude), claude),
];

/// Returns the canonical preset name for a provider name or alias.
///
/// A name that is neither a preset nor an alias is returned lower-cased.
#[must_use]
pub fn canonical_preset(provider: &str) -> String {
    let wanted = provider.trim().to_ascii_lowercase();
    crate::providers::lookup(&wanted).map_or(wanted, |entry| entry.name.to_owned())
}

/// Returns the prompt overlay id of a family.
const fn overlay_of(family: Family) -> &'static str {
    match family {
        Family::Gpt => "gpt",
        Family::Claude => "claude",
        Family::Gemini => "gemini",
        Family::DeepSeek
        | Family::Kimi
        | Family::Glm
        | Family::Qwen
        | Family::MiniMax
        | Family::Grok
        | Family::Mistral
        | Family::Llama
        | Family::Other => "open_weight",
    }
}

/// Returns the family of a model id.
fn family_of(model: &str) -> Family {
    let id = model.to_ascii_lowercase();
    let bare = id.strip_prefix("openai/").unwrap_or(&id);
    let has = |needles: &[&str]| needles.iter().any(|needle| id.contains(needle));
    if has(&["claude"]) {
        Family::Claude
    } else if has(&["gpt-", "codex"]) || ["o1", "o3", "o4"].iter().any(|p| bare.starts_with(p)) {
        Family::Gpt
    } else if has(&["gemini"]) {
        Family::Gemini
    } else if has(&["deepseek"]) {
        Family::DeepSeek
    } else if has(&["kimi", "moonshot"]) {
        Family::Kimi
    } else if has(&["glm"]) {
        Family::Glm
    } else if has(&["qwen", "qwq"]) {
        Family::Qwen
    } else if has(&["minimax"]) {
        Family::MiniMax
    } else if has(&["grok"]) {
        Family::Grok
    } else if has(&[
        "mistral",
        "devstral",
        "codestral",
        "magistral",
        "pixtral",
        "mixtral",
        "ministral",
    ]) {
        Family::Mistral
    } else if has(&["llama"]) {
        Family::Llama
    } else {
        Family::Other
    }
}

/// The value one setting resolved to and the rule that set it.
#[derive(Clone, PartialEq, Eq, Debug, serde::Serialize)]
pub struct Applied {
    /// The setting name.
    pub field: &'static str,
    /// Its final value.
    pub value: String,
    /// The rule that set the value, or `default`.
    pub rule: String,
}

/// The resolved settings for one endpoint and model, with provenance.
#[derive(Clone, PartialEq, Debug)]
pub struct Resolution {
    /// The endpoint settings.
    pub endpoint: EndpointCompat,
    /// The model traits.
    pub model: ModelTraits,
    /// One entry per field of both, the endpoint settings first.
    pub applied: Vec<Applied>,
    /// The efforts of the model alone, before what the endpoint can carry.
    model_efforts: &'static [Effort],
    /// Those Alibaba's own address takes for it.
    alibaba_efforts: &'static [Effort],
}

impl Resolution {
    /// Limits the model's efforts to what the endpoint's thinking format can
    /// say, so a level that would be dropped or merged is never offered.
    fn settle_efforts(&mut self) {
        let format = self.endpoint.thinking_format;
        self.model.efforts = match format {
            ThinkingFormat::None => FIXED,
            ThinkingFormat::QwenEnable => self.alibaba_efforts,
            // A template knows a level or passes it over, and these are the ones
            // most of them know.
            ThinkingFormat::ChatTemplate if self.model_efforts.len() == ALL_EFFORTS.len() => {
                OFF_OR_LOW_TO_HIGH
            }
            _ => self.model_efforts,
        };
        record(
            &mut self.applied[ENDPOINT_FIELDS.len()..],
            &self.model.fields(),
            &format!("thinking_format {}", format.as_str()),
        );
    }

    /// Returns the provenance of the endpoint settings.
    #[must_use]
    pub fn compat_rows(&self) -> &[Applied] {
        self.applied
            .get(..ENDPOINT_FIELDS.len())
            .unwrap_or_default()
    }

    /// Returns the provenance of the model traits.
    #[must_use]
    pub fn trait_rows(&self) -> &[Applied] {
        self.applied
            .get(ENDPOINT_FIELDS.len()..)
            .unwrap_or_default()
    }
}

/// Starts provenance with every field set by `default`.
fn defaults(fields: &[(&'static str, String)]) -> Vec<Applied> {
    fields
        .iter()
        .map(|(field, value)| Applied {
            field,
            value: value.clone(),
            rule: "default".to_owned(),
        })
        .collect()
}

/// Names `rule` on every field whose value changed.
fn record(applied: &mut [Applied], after: &[(&'static str, String)], rule: &str) {
    for (entry, (_, value)) in applied.iter_mut().zip(after) {
        if entry.value != *value {
            entry.value.clone_from(value);
            rule.clone_into(&mut entry.rule);
        }
    }
}

/// Returns the traits of a model and the rule behind each.
fn traits_for(model: &str) -> (ModelTraits, Vec<Applied>) {
    let id = model.to_ascii_lowercase();
    let family = family_of(&id);
    let mut traits = ModelTraits::default();
    let mut applied = defaults(&traits.fields());

    traits.family = family;
    traits.efforts = efforts_of(family, &id);
    traits.prompt_overlay = overlay_of(family);
    match family {
        Family::Gpt => {
            if ["gpt-5", "gpt-6", "codex", "gpt-oss"]
                .iter()
                .any(|marker| id.contains(marker))
            {
                traits.edit_tool = EditTool::Patch;
            }
            traits.implied_effort = gpt_implied_effort(&id);
        }
        Family::Gemini => {
            traits.sampling = Sampling {
                temperature: Some(1.0),
                top_p: Some(0.95),
                top_k: Some(64),
            };
        }
        Family::Qwen => traits.sampling.temperature = Some(0.55),
        Family::Glm => {
            if ["glm-4.6", "glm-4.7", "glm-5"]
                .iter()
                .any(|version| id.contains(version))
            {
                traits.sampling.temperature = Some(1.0);
            }
        }
        Family::MiniMax => {
            traits.sampling.temperature = Some(1.0);
            traits.sampling.top_p = Some(0.95);
        }
        Family::Claude
        | Family::DeepSeek
        | Family::Kimi
        | Family::Grok
        | Family::Mistral
        | Family::Llama
        | Family::Other => {}
    }
    traits.images = images_of(family, &id);
    record(
        &mut applied,
        &traits.fields(),
        &format!("model family {}", family.as_str()),
    );
    if family == Family::Claude {
        let rule = claude_controls(&id, &mut traits);
        record(&mut applied, &traits.fields(), &rule);
    }
    (traits, applied)
}

/// Whether a model reads images, where its vendor's documentation says so (read
/// 2026-12-24). A name the vendor does not use says nothing, whatever family it
/// is taken for.
fn images_of(family: Family, id: &str) -> Images {
    let name = id.rsplit('/').next().unwrap_or(id);
    let said = match family {
        // "All current models support text and image input", of versions 4 and up:
        // <https://platform.claude.com/docs/en/about-claude/models/overview>.
        Family::Claude => {
            name.starts_with("claude-")
                && claude_version(name).is_none_or(|(_, major, _)| major >= 4)
        }
        // "All latest OpenAI models support text and image input", with the older
        // ones in the table of image costs:
        // <https://developers.openai.com/api/docs/models> and `/guides/images-vision`.
        Family::Gpt => {
            name.starts_with("gpt-4o")
                || name == "o1"
                || name == "o3"
                || name.starts_with("o4-mini")
                || name.starts_with("gpt-")
                    && version_after(name, "gpt-").is_some_and(|version| version >= (4, 1))
        }
        // "Gemini models are built to be multimodal from the ground up":
        // <https://ai.google.dev/gemini-api/docs/image-understanding>.
        Family::Gemini => name.starts_with("gemini-"),
        // `deepseek-flash` does and `deepseek-v4-pro` does not. The earlier names
        // of the first are also those of models without it, so they stay open:
        // <https://api-docs.deepseek.com/quick_start/pricing/>.
        Family::DeepSeek => match name {
            "deepseek-flash" => true,
            "deepseek-v4-flash" | "deepseek-v4-flash-vision-exp" => return Images::Unknown,
            _ => return Images::No,
        },
        _ => false,
    };
    if said { Images::Yes } else { Images::Unknown }
}

/// The tier of a Claude model.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tier {
    /// Fable.
    Fable,
    /// Mythos.
    Mythos,
    /// Opus.
    Opus,
    /// Sonnet.
    Sonnet,
    /// Haiku.
    Haiku,
}

impl Tier {
    /// Every tier.
    const ALL: [Self; 5] = [
        Self::Fable,
        Self::Mythos,
        Self::Opus,
        Self::Sonnet,
        Self::Haiku,
    ];

    /// Returns the name used in model ids.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fable => "fable",
            Self::Mythos => "mythos",
            Self::Opus => "opus",
            Self::Sonnet => "sonnet",
            Self::Haiku => "haiku",
        }
    }
}

/// Returns the tier and version of a Claude model id.
///
/// The version is the first one or two numbers next to the tier word, after it
/// (`claude-opus-5-5`) or, when none follows, before it
/// (`claude-3-5-sonnet-20241022`). A number of more than two digits is a date
/// and ends the version.
#[must_use]
pub fn claude_version(model: &str) -> Option<(Tier, u32, u32)> {
    let id = model.to_ascii_lowercase();
    let id = id
        .strip_prefix("anthropic/")
        .or_else(|| id.strip_prefix("anthropic."))
        .unwrap_or(&id);
    let tokens: Vec<&str> = id
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect();
    let (at, tier) = tokens.iter().enumerate().find_map(|(at, token)| {
        Tier::ALL
            .into_iter()
            .find(|tier| tier.as_str() == *token)
            .map(|tier| (at, tier))
    })?;
    let number = |token: &&str| -> Option<u32> {
        if token.len() <= 2 && token.bytes().all(|byte| byte.is_ascii_digit()) {
            token.parse().ok()
        } else {
            None
        }
    };
    let mut version: Vec<u32> = tokens
        .get(at.saturating_add(1)..)
        .unwrap_or_default()
        .iter()
        .map_while(number)
        .take(2)
        .collect();
    if version.is_empty() {
        version = tokens
            .get(..at)
            .unwrap_or_default()
            .iter()
            .rev()
            .map_while(number)
            .take(2)
            .collect();
        version.reverse();
    }
    let major = *version.first()?;
    let minor = version.get(1).copied().unwrap_or(0);
    Some((tier, major, minor))
}

/// Whether sampling values may be sent to a model: never to Claude, GPT or
/// Kimi models, and to DeepSeek's thinking mode only with effort `none`,
/// since it ignores them while thinking.
#[must_use]
pub fn accepts_sampling(traits: &ModelTraits, effort: Effort, compat: &EndpointCompat) -> bool {
    if matches!(traits.family, Family::Claude | Family::Gpt | Family::Kimi) {
        return false;
    }
    compat.thinking_format != ThinkingFormat::DeepSeek || effort == Effort::None
}

/// The place of an effort in the order used for clamping, lowest first.
/// `Auto` has none.
const fn effort_rank(effort: Effort) -> Option<u8> {
    match effort {
        Effort::Auto => None,
        Effort::None => Some(0),
        Effort::Minimal => Some(1),
        Effort::Low => Some(2),
        Effort::Medium => Some(3),
        Effort::High => Some(4),
        Effort::Xhigh => Some(5),
        Effort::Max => Some(6),
    }
}

/// Moves a requested level to one the model accepts: the same level, else the
/// nearest accepted level above it, else the nearest below. `Auto` and an
/// empty list pass through. A list with no level but `Auto` gives `Auto`: the
/// model has nothing to choose.
#[must_use]
pub fn clamp_effort(requested: Effort, accepted: &[Effort]) -> Effort {
    let Some(rank) = effort_rank(requested) else {
        return requested;
    };
    if accepted.is_empty() || accepted.contains(&requested) {
        return requested;
    }
    let ranked = || {
        accepted
            .iter()
            .filter_map(|effort| effort_rank(*effort).map(|place| (place, *effort)))
    };
    ranked()
        .filter(|(place, _)| *place > rank)
        .min_by_key(|(place, _)| *place)
        .or_else(|| {
            ranked()
                .filter(|(place, _)| *place < rank)
                .max_by_key(|(place, _)| *place)
        })
        .map_or(Effort::Auto, |(_, effort)| effort)
}

/// The level to send: the model's default when the user set none, then
/// clamped to the levels the model accepts.
#[must_use]
pub fn effective_effort(requested: Effort, user_set: bool, traits: &ModelTraits) -> Effort {
    let requested = if !user_set && traits.default_effort != Effort::Auto {
        traits.default_effort
    } else {
        requested
    };
    clamp_effort(requested, traits.efforts)
}

/// A model whose reasoning takes no setting, or that does not reason.
const FIXED: &[Effort] = &[Effort::Auto];

/// A model whose reasoning is only ever on or off.
const SWITCH: &[Effort] = &[Effort::Auto, Effort::None, Effort::High];

/// `low`, `medium` and `high`.
const LOW_TO_HIGH: &[Effort] = &[Effort::Auto, Effort::Low, Effort::Medium, Effort::High];

/// `minimal` to `high`.
const MINIMAL_TO_HIGH: &[Effort] = &[
    Effort::Auto,
    Effort::Minimal,
    Effort::Low,
    Effort::Medium,
    Effort::High,
];

/// `minimal` to `xhigh`.
const MINIMAL_TO_XHIGH: &[Effort] = &[
    Effort::Auto,
    Effort::Minimal,
    Effort::Low,
    Effort::Medium,
    Effort::High,
    Effort::Xhigh,
];

/// `low` to `xhigh`.
const LOW_TO_XHIGH: &[Effort] = &[
    Effort::Auto,
    Effort::Low,
    Effort::Medium,
    Effort::High,
    Effort::Xhigh,
];

/// The levels every reasoning model of the Responses dialect has taken, for a
/// model whose name says nothing.
const RESPONSES_EFFORTS: &[Effort] = LOW_TO_XHIGH;

/// `low` to `max`.
const LOW_TO_MAX: &[Effort] = &[
    Effort::Auto,
    Effort::Low,
    Effort::Medium,
    Effort::High,
    Effort::Xhigh,
    Effort::Max,
];

/// `medium` to `xhigh`.
const MEDIUM_TO_XHIGH: &[Effort] = &[Effort::Auto, Effort::Medium, Effort::High, Effort::Xhigh];

/// `none`, then `low` to `high`.
const OFF_OR_LOW_TO_HIGH: &[Effort] = &[
    Effort::Auto,
    Effort::None,
    Effort::Low,
    Effort::Medium,
    Effort::High,
];

/// `none`, then `low` to `xhigh`.
const OFF_OR_LOW_TO_XHIGH: &[Effort] = &[
    Effort::Auto,
    Effort::None,
    Effort::Low,
    Effort::Medium,
    Effort::High,
    Effort::Xhigh,
];

/// `none`, then `low` to `max`.
const OFF_OR_LOW_TO_MAX: &[Effort] = &[
    Effort::Auto,
    Effort::None,
    Effort::Low,
    Effort::Medium,
    Effort::High,
    Effort::Xhigh,
    Effort::Max,
];

/// `none`, then `low` to `max` without `xhigh`.
const OFF_OR_LOW_TO_MAX_WITHOUT_XHIGH: &[Effort] = &[
    Effort::Auto,
    Effort::None,
    Effort::Low,
    Effort::Medium,
    Effort::High,
    Effort::Max,
];

/// `low` and `high`.
const LOW_OR_HIGH: &[Effort] = &[Effort::Auto, Effort::Low, Effort::High];

/// `low`, `high` and `max`.
const LOW_HIGH_MAX: &[Effort] = &[Effort::Auto, Effort::Low, Effort::High, Effort::Max];

/// `none`, `low`, `high` and `max`.
const OFF_OR_LOW_HIGH_MAX: &[Effort] = &[
    Effort::Auto,
    Effort::None,
    Effort::Low,
    Effort::High,
    Effort::Max,
];

/// `none`, `low`, `high` and `xhigh`.
const OFF_OR_LOW_HIGH_XHIGH: &[Effort] = &[
    Effort::Auto,
    Effort::None,
    Effort::Low,
    Effort::High,
    Effort::Xhigh,
];

/// `none`, `low`, `medium` and `xhigh`.
const OFF_OR_LOW_MEDIUM_XHIGH: &[Effort] = &[
    Effort::Auto,
    Effort::None,
    Effort::Low,
    Effort::Medium,
    Effort::Xhigh,
];

/// `none`, `high` and `max`.
const OFF_OR_HIGH_MAX: &[Effort] = &[Effort::Auto, Effort::None, Effort::High, Effort::Max];

/// A token budget from `minimal` up. `xhigh` would ask for the same as `max`.
const BUDGETS: &[Effort] = &[
    Effort::Auto,
    Effort::Minimal,
    Effort::Low,
    Effort::Medium,
    Effort::High,
    Effort::Max,
];

/// [`BUDGETS`] on a model that can also stop reasoning.
const OFF_OR_BUDGETS: &[Effort] = &[
    Effort::Auto,
    Effort::None,
    Effort::Minimal,
    Effort::Low,
    Effort::Medium,
    Effort::High,
    Effort::Max,
];

/// Reads the `<major>.<minor>` or `<major>` version that follows `marker` in a
/// lower-case model id.
fn version_after(id: &str, marker: &str) -> Option<(u32, u32)> {
    let (_, rest) = id.split_once(marker)?;
    let mut numbers = rest
        .split(|c: char| !c.is_ascii_digit() && c != '.')
        .next()?
        .split('.');
    let major = numbers.next()?.parse().ok()?;
    let minor = match numbers.next() {
        Some(minor) if !minor.is_empty() => minor.parse().ok()?,
        _ => 0,
    };
    Some((major, minor))
}

/// The efforts a model accepts, by family and version: the one place that says
/// so. Every dialect sends what this allows, and a level outside it is moved
/// with a notice.
///
/// Taken from the vendors' documentation and the published model catalog. A
/// version newer than any known one gets the levels its family has kept, not
/// the ones it might have gained. A family nothing is known about gets all.
pub(crate) fn efforts_of(family: Family, id: &str) -> &'static [Effort] {
    let has = |names: &[&str]| names.iter().any(|name| id.contains(name));
    match family {
        Family::Gpt => gpt_efforts(id),
        Family::Gemini => gemini_efforts(id),
        // Read from the thinking controls, with the rest of a Claude model.
        Family::Claude => LOW_TO_MAX,
        Family::DeepSeek => OFF_OR_LOW_HIGH_MAX,
        // The small one took levels the others do not have.
        Family::Kimi if has(&["k3.2-flash"]) => LOW_TO_MAX,
        Family::Kimi => match version_after(id, "kimi-k") {
            Some((2, 6)) => SWITCH,
            Some((2, _)) => FIXED,
            _ => LOW_HIGH_MAX,
        },
        // As Mistral writes the name of the one it serves.
        Family::Glm if has(&["glm-5-3"]) => LOW_HIGH_MAX,
        Family::Glm => match version_after(id, "glm-") {
            Some(version) if version < (5, 2) => SWITCH,
            Some((5, 2)) => OFF_OR_HIGH_MAX,
            _ => LOW_HIGH_MAX,
        },
        Family::MiniMax => match version_after(id, "minimax-m") {
            Some((3, 1)) if has(&["flash"]) => LOW_TO_MAX,
            Some(version) if version >= (4, 0) => LOW_TO_MAX,
            _ => FIXED,
        },
        Family::Grok => match version_after(id, "grok-") {
            Some((3, _)) if has(&["mini"]) => LOW_OR_HIGH,
            // 4.20 is a line of its own, older than 4.3 whatever the number says.
            Some((4, 20)) if has(&["multi-agent"]) => LOW_TO_XHIGH,
            Some((4, 20)) => FIXED,
            Some((4, 3)) => OFF_OR_LOW_TO_XHIGH,
            Some(version) if version < (4, 3) => FIXED,
            _ => LOW_TO_XHIGH,
        },
        Family::Mistral if has(&["large"]) => LOW_TO_HIGH,
        Family::Mistral if has(&["medium", "small"]) => SWITCH,
        Family::Qwen | Family::Mistral | Family::Llama | Family::Other => ALL_EFFORTS,
    }
}

/// The efforts of a model at Alibaba's own address, which has a level for some
/// Qwen models and only a switch for the rest.
fn alibaba_efforts(id: &str) -> &'static [Effort] {
    match version_after(id, "qwen") {
        Some((4, _)) => OFF_OR_LOW_HIGH_XHIGH,
        Some((3, 8)) => OFF_OR_LOW_MEDIUM_XHIGH,
        _ if id.contains("qwen3.6-flash") => OFF_OR_LOW_MEDIUM_XHIGH,
        _ => SWITCH,
    }
}

/// [`efforts_of`] for GPT models.
fn gpt_efforts(id: &str) -> &'static [Effort] {
    let has = |name: &str| id.contains(name);
    if has("gpt-oss") {
        return LOW_TO_HIGH;
    }
    let Some(version) = version_after(id, "gpt-") else {
        let bare = id.rsplit('/').next().unwrap_or(id);
        return if ["o1", "o3", "o4"].iter().any(|name| bare.starts_with(name)) {
            LOW_TO_HIGH
        } else {
            LOW_TO_XHIGH
        };
    };
    match version {
        (..5, _) => FIXED,
        (5, 0) if has("codex") => LOW_TO_HIGH,
        (5, 0) => MINIMAL_TO_HIGH,
        (5, 2..) if has("-pro") => MEDIUM_TO_XHIGH,
        (5, 1) => OFF_OR_LOW_TO_HIGH,
        (5, 2..6) => OFF_OR_LOW_TO_XHIGH,
        (5, _) => OFF_OR_LOW_TO_MAX,
        // The larger models stopped taking `none`; the smaller ones did not.
        _ if has("luna") || has("terra") => OFF_OR_LOW_TO_MAX,
        (6, 0) if !has("astra") => OFF_OR_LOW_TO_MAX,
        _ => LOW_TO_MAX,
    }
}

/// [`efforts_of`] for Gemini models.
fn gemini_efforts(id: &str) -> &'static [Effort] {
    let has = |name: &str| id.contains(name);
    match version_after(id, "gemini-") {
        Some(version) if version < (2, 5) => FIXED,
        Some((2, _)) if has("pro") => BUDGETS,
        Some((2, _)) => OFF_OR_BUDGETS,
        Some((3, 0)) if has("pro") => LOW_OR_HIGH,
        Some((3, minor)) if minor < 7 && !has("pro") => MINIMAL_TO_HIGH,
        Some((3, _)) => LOW_TO_HIGH,
        Some(_) if has("hydrogen") || has("neon") => LOW_TO_XHIGH,
        Some(_) => LOW_TO_HIGH,
        None if has("helium") => MINIMAL_TO_XHIGH,
        None if has("flash-lite") => MINIMAL_TO_HIGH,
        // The names without a version follow the newest model of their kind.
        None if has("flash") || has("pro") => LOW_TO_HIGH,
        None => MINIMAL_TO_HIGH,
    }
}

/// Whether OpenAI places the `instructions` of a request to this model behind
/// the conversation, where no prompt cache reaches them and each request pays
/// for them in full. What holds for the whole conversation is then to be sent
/// as its first message.
///
/// The vendor says so of "models starting with GPT-6.2"
/// (<https://developers.openai.com/api/docs/guides/prompt-caching>, read
/// 2026-12-24). A name without a version is taken for a newer one: the models
/// before that take a first message as well, so nothing is lost if it is not.
pub(crate) fn instructions_come_last(model: &str) -> bool {
    let id = model.to_ascii_lowercase();
    version_after(&id, "gpt-").map_or_else(
        || {
            !["o1", "o3", "o4", "codex-mini", "gpt-oss"]
                .iter()
                .any(|older| id.starts_with(older))
        },
        |version| version >= (6, 2),
    )
}

/// The efforts a model accepts when the Gemini dialect carries it.
pub(crate) fn gemini_dialect_efforts(model: &str) -> &'static [Effort] {
    gemini_efforts(&model.to_ascii_lowercase())
}

/// The efforts a model accepts when the Responses dialect carries it.
pub(crate) fn responses_dialect_efforts(model: &str) -> &'static [Effort] {
    match family_of(model) {
        Family::Other => RESPONSES_EFFORTS,
        family => efforts_of(family, &model.to_ascii_lowercase()),
    }
}

/// Sets the thinking controls of a Claude model and returns the rule name.
fn claude_controls(id: &str, traits: &mut ModelTraits) -> String {
    let Some((tier, major, minor)) = claude_version(id) else {
        traits.claude_thinking = ClaudeThinking::AdaptiveAlwaysOn;
        traits.forced_tool_choice = false;
        traits.efforts = LOW_TO_MAX;
        return "model claude".to_owned();
    };
    let version = (major, minor);
    let (thinking, forced, efforts) = match tier {
        Tier::Fable | Tier::Mythos if version >= (5, 1) => {
            (ClaudeThinking::AdaptiveAlwaysOn, false, LOW_TO_MAX)
        }
        Tier::Fable | Tier::Mythos => (ClaudeThinking::AdaptiveAlwaysOn, true, LOW_TO_MAX),
        // Sonnet 5.5 alone thinks only between tool calls when asked to think
        // as little as possible. Later versions refuse that form.
        Tier::Sonnet if version == (5, 5) => (
            ClaudeThinking::AdaptiveBetweenTools,
            false,
            OFF_OR_LOW_TO_MAX,
        ),
        Tier::Opus | Tier::Sonnet if version >= (5, 5) => {
            (ClaudeThinking::AdaptiveAlwaysOn, false, LOW_TO_MAX)
        }
        Tier::Opus | Tier::Sonnet | Tier::Haiku if major >= 5 => {
            (ClaudeThinking::Adaptive, true, OFF_OR_LOW_TO_MAX)
        }
        Tier::Opus if version == (4, 7) || version == (4, 8) => {
            (ClaudeThinking::Adaptive, true, OFF_OR_LOW_TO_MAX)
        }
        Tier::Opus | Tier::Sonnet if version == (4, 6) => (
            ClaudeThinking::Adaptive,
            true,
            OFF_OR_LOW_TO_MAX_WITHOUT_XHIGH,
        ),
        _ => (ClaudeThinking::Budget, true, ALL_EFFORTS),
    };
    traits.claude_thinking = thinking;
    traits.forced_tool_choice = forced;
    traits.efforts = efforts;
    traits.implied_effort = implied_effort(tier, version);
    format!("model {} {major}.{minor}", tier.as_str())
}

/// [`ModelTraits::implied_effort`] of a Claude model, for the versions the vendor
/// names, as any other refuses the request:
/// <https://platform.claude.com/docs/en/build-with-claude/effort-per-message> and
/// `/effort#default-effort-level`, read 2026-12-24.
const fn implied_effort(tier: Tier, version: (u32, u32)) -> Effort {
    match (tier, version) {
        (Tier::Fable | Tier::Mythos, (5, 1 | 2))
        | (Tier::Opus, (5, 0))
        | (Tier::Sonnet, (5, 5)) => Effort::High,
        (Tier::Opus, (5, 5 | 6)) | (Tier::Sonnet, (5, 6)) | (Tier::Haiku, (5, 5)) => Effort::Medium,
        _ => Effort::Auto,
    }
}

/// [`ModelTraits::implied_effort`] of a GPT model. From GPT-6 on they take a new
/// effort inside the conversation, and of these the vendor names the level a
/// request without one gets.
fn gpt_implied_effort(id: &str) -> Effort {
    let has = |names: &[&str]| names.iter().any(|name| id.contains(name));
    let named = match version_after(id, "gpt-") {
        Some((6, 0)) => has(&["sol", "luna"]),
        Some((6, 1)) => has(&["sol", "terra"]),
        Some((6, 3)) => has(&["astra"]),
        _ => false,
    };
    if named && !has(&["-pro", "healthcare"]) {
        Effort::Medium
    } else {
        Effort::Auto
    }
}

/// Returns the host of a base URL, lower-cased.
///
/// OpenAI serves a project whose data stays in a region at the same API with the
/// region in front, as in `eu.api.openai.com`, so that is the same host here.
pub(crate) fn host_from_url(base_url: &str) -> String {
    let lower = base_url.trim().to_ascii_lowercase();
    let rest = lower
        .split_once("://")
        .map_or(lower.as_str(), |(_, rest)| rest);
    let host = crate::transport::host_of(rest);
    match host.split_once('.') {
        Some((_, OPENAI_HOST)) => OPENAI_HOST.to_owned(),
        _ => host.to_owned(),
    }
}

/// Resolves the settings for a provider, endpoint and model, naming the rule
/// behind every value.
#[must_use]
pub fn explain(provider: &str, base_url: Option<&str>, model: &str) -> Resolution {
    let target = Target {
        preset: canonical_preset(provider),
        host: base_url.map(host_from_url).unwrap_or_default(),
        model: model.to_ascii_lowercase(),
        family: family_of(model),
    };
    let mut endpoint = EndpointCompat::default();
    let mut applied = defaults(&endpoint.fields());
    for rule in ENDPOINT_RULES {
        if rule.key.matches(&target) {
            (rule.apply)(&mut endpoint);
            record(&mut applied, &endpoint.fields(), &rule.key.name());
        }
    }
    let (model_traits, traits_applied) = traits_for(model);
    applied.extend(traits_applied);
    let mut resolution = Resolution {
        endpoint,
        model: model_traits,
        applied,
        model_efforts: model_traits.efforts,
        alibaba_efforts: alibaba_efforts(&target.model),
    };
    // A name that tells nothing about the model still goes through a dialect
    // that spells only some levels.
    if model_traits.family == Family::Other {
        let named = match target.preset.as_str() {
            "openai" | crate::chatgpt::NAME => Some(RESPONSES_EFFORTS),
            "gemini" => Some(MINIMAL_TO_HIGH),
            _ => None,
        };
        if let Some(efforts) = named {
            resolution.model_efforts = efforts;
            resolution.model.efforts = efforts;
            record(
                &mut resolution.applied[ENDPOINT_FIELDS.len()..],
                &resolution.model.fields(),
                &format!("preset {}", target.preset),
            );
        }
    }
    resolution.settle_efforts();
    resolution
}

/// Resolves the settings for a provider, endpoint and model.
#[must_use]
pub fn resolve(
    provider: &str,
    base_url: Option<&str>,
    model: &str,
) -> (EndpointCompat, ModelTraits) {
    let resolution = explain(provider, base_url, model);
    (resolution.endpoint, resolution.model)
}

/// Applies the user's `[providers.<name>.compat]` settings over a resolution.
pub fn apply_overrides(
    resolution: &mut Resolution,
    name: &str,
    overrides: &SortedMap<String, String>,
) -> Result<()> {
    let rule = format!("user [providers.{name}.compat]");
    for (key, value) in overrides {
        let field = format!("providers.{name}.compat.{key}");
        let Some(outcome) = resolution.endpoint.set(key, value) else {
            let closest = ENDPOINT_FIELDS
                .iter()
                .map(|candidate| (distance(key, candidate), *candidate))
                .min();
            let hint = match closest {
                Some((gap, candidate)) if gap <= 3 => format!(
                    "did you mean `{candidate}`? run `rune models --explain` to see every setting"
                ),
                _ => "run `rune models --explain` to see every setting".to_owned(),
            };
            return Err(RuneError::invalid_field(
                field,
                format!("`{key}` is not a compatibility setting"),
            )
            .with_hint(hint));
        };
        if let Err(accepted) = outcome {
            return Err(RuneError::invalid_field(
                field,
                format!("`{value}` is not a value of `{key}`"),
            )
            .with_hint(format!("use one of: {}", accepted.join(", "))));
        }
        if let Some(entry) = resolution
            .applied
            .iter_mut()
            .find(|entry| entry.field == key)
        {
            entry.value.clone_from(value);
            rule.clone_into(&mut entry.rule);
        }
    }
    resolution.settle_efforts();
    Ok(())
}

/// Returns the edit distance between two names.
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, left) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i.saturating_add(1);
        for (j, right) in b.iter().enumerate() {
            let next = j.saturating_add(1);
            let above = row[next];
            let substitution = diagonal.saturating_add(usize::from(left != *right));
            row[next] = above
                .saturating_add(1)
                .min(row[j].saturating_add(1))
                .min(substitution);
            diagonal = above;
        }
    }
    row[b.len()]
}

/// The edit tool a model is trained to use. `Patch` for GPT-family ids that
/// contain `gpt-5`, `gpt-6`, `codex` or `gpt-oss`; otherwise `Replace`.
#[must_use]
pub fn edit_tool_for(model_id: &str) -> EditTool {
    traits_for(model_id).0.edit_tool
}

/// Applies the user's setting over the model's default.
#[must_use]
pub fn edit_tool(setting: EditToolSetting, model_id: &str) -> EditTool {
    match setting {
        EditToolSetting::Auto => edit_tool_for(model_id),
        EditToolSetting::Replace => EditTool::Replace,
        EditToolSetting::Patch => EditTool::Patch,
    }
}

/// Returns a tool call identifier in the shape an endpoint accepts.
///
/// An identifier that already fits is returned unchanged. The mapping depends
/// on the identifier alone, so a call and its result always agree and a call
/// maps the same way on every request of a session.
#[must_use]
pub fn shape_call_id(id: &str, shape: CallIdShape) -> Cow<'_, str> {
    let safe = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    match shape {
        CallIdShape::Any => Cow::Borrowed(id),
        CallIdShape::ClaudeSafe if id.chars().all(safe) => Cow::Borrowed(id),
        CallIdShape::ClaudeSafe => {
            Cow::Owned(id.chars().map(|c| if safe(c) { c } else { '_' }).collect())
        }
        CallIdShape::Max40 if id.len() <= 40 => Cow::Borrowed(id),
        CallIdShape::Max40 => {
            let mut cut = 31;
            while !id.is_char_boundary(cut) {
                cut = cut.saturating_sub(1);
            }
            let mut shaped = id.get(..cut).unwrap_or_default().to_owned();
            shaped.push('_');
            for byte in Sha256::digest(id.as_bytes()).iter().take(4) {
                let _ = write!(shaped, "{byte:02x}");
            }
            Cow::Owned(shaped)
        }
        CallIdShape::Alnum9 if id.len() == 9 && id.bytes().all(|b| b.is_ascii_alphanumeric()) => {
            Cow::Borrowed(id)
        }
        CallIdShape::Alnum9 => {
            const DIGITS: &[u8; 62] =
                b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
            let mut number = Sha256::digest(id.as_bytes())
                .iter()
                .take(8)
                .fold(0_u64, |acc, byte| (acc << 8) | u64::from(*byte));
            let mut reversed = Vec::new();
            loop {
                reversed.push(DIGITS[(number % 62) as usize]);
                number /= 62;
                if number == 0 {
                    break;
                }
            }
            while reversed.len() < 9 {
                reversed.push(b'0');
            }
            Cow::Owned(
                reversed
                    .iter()
                    .rev()
                    .take(9)
                    .map(|byte| char::from(*byte))
                    .collect(),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instructions_come_last_from_gpt_6_2_on() {
        for (model, last) in [
            ("gpt-4.1", false),
            ("gpt-5-2025-08-07", false),
            ("gpt-5.6-astra", false),
            ("gpt-6-luna", false),
            ("gpt-6.1-sol", false),
            ("ft:gpt-6.1-sol:acme::x1", false),
            ("o4-mini", false),
            ("codex-mini-latest", false),
            ("gpt-6.2-sol", true),
            ("GPT-6.2-Astra-2026-11-01", true),
            ("ft:gpt-6.2-sol:acme::x1", true),
            ("gpt-6.3-astra", true),
            ("gpt-6.10", true),
            ("gpt-7", true),
            // Names nobody knows yet.
            ("gpt-nova", true),
            ("astra-latest", true),
        ] {
            assert_eq!(instructions_come_last(model), last, "{model}");
        }
    }

    #[test]
    fn call_id_shapes_are_stable_and_distinct() {
        assert_eq!(shape_call_id("call:1/x", CallIdShape::Any), "call:1/x");
        assert_eq!(
            shape_call_id("toolu_01-Ab", CallIdShape::ClaudeSafe),
            "toolu_01-Ab"
        );
        assert_eq!(
            shape_call_id("call:1/x.y", CallIdShape::ClaudeSafe),
            "call_1_x_y"
        );

        let short = "a".repeat(40);
        assert_eq!(shape_call_id(&short, CallIdShape::Max40), short.as_str());
        // A multi-byte character starting at byte 30 spans byte 31.
        let wide = format!("{}é{}", "a".repeat(30), "b".repeat(9));
        assert_eq!(wide.len(), 41);
        let shaped = shape_call_id(&wide, CallIdShape::Max40);
        assert_eq!(shaped.len(), 39);
        assert!(
            shaped.starts_with(&format!("{}_", "a".repeat(30))),
            "{shaped}"
        );
        let prefix = "p".repeat(31);
        let first = format!("{prefix}{}", "x".repeat(19));
        let second = format!("{prefix}{}", "y".repeat(19));
        let (first, second) = (
            shape_call_id(&first, CallIdShape::Max40),
            shape_call_id(&second, CallIdShape::Max40),
        );
        assert_eq!(first.len(), 40);
        assert_eq!(second.len(), 40);
        assert_ne!(first, second);

        assert_eq!(shape_call_id("Ab3dE6gH9", CallIdShape::Alnum9), "Ab3dE6gH9");
        let nine = shape_call_id("call_0123456789", CallIdShape::Alnum9);
        assert_eq!(nine.len(), 9);
        assert!(nine.bytes().all(|b| b.is_ascii_alphanumeric()), "{nine}");
        assert_ne!(nine, shape_call_id("call_0123456788", CallIdShape::Alnum9));

        for shape in [
            CallIdShape::ClaudeSafe,
            CallIdShape::Max40,
            CallIdShape::Alnum9,
        ] {
            let id = "call.with:odd/characters-and-a-long-tail-0123456789";
            assert_eq!(shape_call_id(id, shape), shape_call_id(id, shape));
        }
    }

    fn value(resolution: &Resolution, field: &str) -> String {
        resolution
            .applied
            .iter()
            .find(|entry| entry.field == field)
            .map_or_else(|| panic!("no field {field}"), |entry| entry.value.clone())
    }

    fn rule(resolution: &Resolution, field: &str) -> String {
        resolution
            .applied
            .iter()
            .find(|entry| entry.field == field)
            .map_or_else(|| panic!("no field {field}"), |entry| entry.rule.clone())
    }

    const OPENAI: Option<&str> = Some("https://api.openai.com/v1");
    const ROUTER: Option<&str> = Some("https://openrouter.ai/api/v1");
    const GENERIC: Option<&str> = Some("https://example.test/v1");
    const CLAUDE: Option<&str> = Some("https://api.anthropic.com");

    /// `(provider, base_url, model, field, expected value)`.
    #[rustfmt::skip]
    const ROWS: &[(&str, Option<&str>, &str, &str, &str)] = &[
        ("chat_completions", OPENAI, "gpt-5", "system_role", "developer"),
        ("chat_completions", OPENAI, "gpt-5", "max_tokens_field", "max_completion_tokens"),
        ("chat_completions", OPENAI, "gpt-5", "tool_call_id", "max40"),
        ("chat_completions", OPENAI, "gpt-5", "prompt_cache_key", "true"),
        // The same API on a plan, and for a project whose data stays in a region.
        ("chatgpt", None, "gpt-6.2-sol", "system_role", "developer"),
        ("openai", Some("https://eu.api.openai.com/v1"), "gpt-6.2-sol", "system_role", "developer"),
        ("openai", Some("https://notapi.openai.com/v1"), "gpt-6.2-sol", "system_role", "system"),
        ("openai", Some("https://api.openai.com.example.test/v1"), "gpt-6.2-sol", "system_role", "system"),
        ("anthropic", CLAUDE, "claude-opus-5-6", "effort_in_messages", "true"),
        ("anthropic@work", CLAUDE, "claude-opus-5-6", "effort_in_messages", "true"),
        ("anthropic", GENERIC, "claude-opus-5-6", "effort_in_messages", "false"),
        ("openrouter", ROUTER, "anthropic/claude-opus-5.6", "effort_in_messages", "false"),
        ("openai", OPENAI, "gpt-6.1-sol", "effort_in_messages", "true"),
        ("openai@work", OPENAI, "gpt-6.1-sol", "effort_in_messages", "true"),
        ("openai", GENERIC, "gpt-6.1-sol", "effort_in_messages", "false"),
        ("chat_completions", OPENAI, "gpt-6.1-sol", "effort_in_messages", "false"),
        ("chatgpt", None, "gpt-6.1-sol", "effort_in_messages", "false"),
        ("openai", OPENAI, "gpt-6.1-sol", "implied_effort", "medium"),
        ("openai", OPENAI, "gpt-6-luna", "implied_effort", "medium"),
        ("openai", OPENAI, "gpt-6.3-astra", "implied_effort", "medium"),
        // Its page does not say what a request without a level gets.
        ("openai", OPENAI, "gpt-6.2-sol", "implied_effort", "auto"),
        ("openai", OPENAI, "gpt-5.6-sol", "implied_effort", "auto"),
        // Named by the vendor, with the level each has when none is sent.
        ("anthropic", CLAUDE, "claude-fable-5-2", "implied_effort", "high"),
        ("anthropic", CLAUDE, "claude-mythos-5-1", "implied_effort", "high"),
        ("anthropic", CLAUDE, "claude-opus-5-6", "implied_effort", "medium"),
        ("anthropic", CLAUDE, "claude-opus-5-5", "implied_effort", "medium"),
        ("anthropic", CLAUDE, "claude-opus-5", "implied_effort", "high"),
        ("anthropic", CLAUDE, "claude-opus-5-20260724", "implied_effort", "high"),
        ("anthropic", CLAUDE, "claude-sonnet-5-6", "implied_effort", "medium"),
        ("anthropic", CLAUDE, "claude-sonnet-5-5", "implied_effort", "high"),
        ("anthropic", CLAUDE, "claude-haiku-5-5", "implied_effort", "medium"),
        // They refuse a new effort inside the conversation, or nothing says.
        ("anthropic", CLAUDE, "claude-fable-5", "implied_effort", "auto"),
        ("anthropic", CLAUDE, "claude-sonnet-5", "implied_effort", "auto"),
        ("anthropic", CLAUDE, "claude-opus-4-8", "implied_effort", "auto"),
        ("anthropic", CLAUDE, "claude-opus-5-9", "implied_effort", "auto"),
        ("deepseek", None, "deepseek-flash", "thinking_format", "deepseek"),
        ("deepseek", None, "deepseek-flash", "reasoning_replay", "reasoning_content"),
        ("chat_completions", Some("https://api.deepseek.com"), "deepseek-flash", "reasoning_always", "true"),
        ("openrouter", None, "qwen/qwen3-coder", "thinking_format", "openrouter"),
        ("chat_completions", ROUTER, "deepseek/deepseek-flash", "reasoning_replay", "reasoning_details"),
        ("chat_completions", ROUTER, "deepseek/deepseek-flash", "prompt_cache_key", "true"),
        ("chat_completions", ROUTER, "anthropic/claude-sonnet-5-5", "cache_control", "automatic"),
        ("openrouter", ROUTER, "~anthropic/claude-sonnet-latest", "cache_control", "automatic"),
        ("openrouter", ROUTER, "qwen/qwen3-max", "cache_control", "anthropic"),
        // A dated snapshot takes no markers.
        ("openrouter", ROUTER, "qwen/qwen3.5-plus-02-15", "cache_control", "none"),
        ("openrouter", ROUTER, "qwen/qwen3-max", "billed_cost", "true"),
        ("openrouter", ROUTER, "qwen/qwen3-max", "gateway_caching", "none"),
        ("chat_completions", Some("https://ai-gateway.vercel.sh/v1"), "zai/glm-5.3", "gateway_caching", "vercel"),
        ("vercel", None, "zai/glm-5.3", "billed_cost", "false"),
        ("vercel", None, "zai/glm-5.3", "output_schema", "true"),
        ("openrouter", None, "zai/glm-5.3", "output_schema", "true"),
        ("xai", None, "grok-5", "output_schema", "true"),
        ("chat_completions", OPENAI, "gpt-5", "output_schema", "true"),
        // It would keep the model from calling a tool, or is refused beside one.
        ("ollama", None, "qwen3-coder", "output_schema", "false"),
        ("deepseek", None, "deepseek-flash", "output_schema", "false"),
        ("opencode-go", None, "kimi-k3", "billed_cost", "true"),
        ("chat_completions", ROUTER, "deepseek/deepseek-flash", "cache_control", "none"),
        ("zai", None, "glm-5", "thinking_format", "zai"),
        ("glm", None, "glm-5.3", "reasoning_replay", "reasoning_content"),
        ("chat_completions", Some("https://api.z.ai/api/paas/v4"), "glm-5", "thinking_format", "zai"),
        ("chat_completions", Some("https://open.bigmodel.cn/api/paas/v4"), "glm-5", "thinking_format", "zai"),
        ("moonshot", None, "kimi-k3", "reasoning_replay", "reasoning_content"),
        ("kimi", None, "kimi-k3", "reasoning_always", "true"),
        ("chat_completions", Some("https://api.moonshot.ai/v1"), "kimi-k3", "reasoning_always", "true"),
        ("chat_completions", Some("https://api.moonshot.cn/v1"), "kimi-k3", "reasoning_replay", "reasoning_content"),
        ("minimax", None, "minimax-m3", "thinking_format", "minimax"),
        ("chat_completions", Some("https://api.minimax.io/v1"), "minimax-m3", "reasoning_replay", "as_observed"),
        ("xai", None, "grok-5", "prompt_cache_key", "true"),
        ("chat_completions", Some("https://api.x.ai/v1"), "grok-5", "prompt_cache_key", "true"),
        ("chat_completions", Some("https://dashscope.aliyuncs.com/compatible-mode/v1"), "qwen3-coder", "thinking_format", "qwen_enable"),
        ("chat_completions", Some("https://dashscope-intl.aliyuncs.com/compatible-mode/v1"), "qwen3-coder", "thinking_format", "qwen_enable"),
        ("llamacpp", None, "qwen3-coder", "thinking_format", "chat_template"),
        ("mistral", None, "devstral-medium", "tool_call_id", "alnum9"),
        // Its own address keeps thinking in the content, also of another vendor's model.
        ("mistral", None, "zai-glm-5-3", "reasoning_replay", "content_parts"),
        ("chat_completions", GENERIC, "mistral-large-latest", "reasoning_replay", "none"),
        ("chat_completions", Some("https://api.mistral.ai/v1"), "my-model", "assistant_after_tool_result", "true"),
        ("chat_completions", Some("https://api.mistral.ai/v1"), "my-model", "thinking_format", "none"),
        ("mistral", Some("https://api.mistral.ai/v1"), "devstral-medium-latest", "efforts", "auto"),
        ("mistral", Some("https://api.mistral.ai/v1"), "mistral-large-latest", "efforts", "auto,low,medium,high"),
        ("mistral", Some("https://api.mistral.ai/v1"), "mistral-small-2603", "efforts", "auto,none,high"),
        ("mistral", Some("https://api.mistral.ai/v1"), "zai-glm-5-3", "efforts", "auto,low,high,max"),
        ("chat_completions", GENERIC, "mistral-large-latest", "efforts", "auto"),
        ("moonshot", None, "kimi-k3.2-flash", "efforts", "auto,low,medium,high,xhigh,max"),
        ("moonshot", None, "kimi-k3.1-pro", "efforts", "auto,low,high,max"),
        ("chat_completions", Some("https://dashscope-intl.aliyuncs.com/compatible-mode/v1"), "qwen4-max", "efforts", "auto,none,low,high,xhigh"),
        ("chat_completions", Some("https://dashscope-intl.aliyuncs.com/compatible-mode/v1"), "qwen3.8-flash", "efforts", "auto,none,low,medium,xhigh"),
        ("chat_completions", Some("https://dashscope-intl.aliyuncs.com/compatible-mode/v1"), "qwen3.7-max", "efforts", "auto,none,high"),
        ("llamacpp", None, "my-model", "efforts", "auto,none,low,medium,high"),
        ("llamacpp", None, "gpt-oss-20b", "efforts", "auto,low,medium,high"),
        ("chat_completions", GENERIC, "mistral-large-latest", "tool_call_id", "alnum9"),
        ("chat_completions", GENERIC, "claude-sonnet-5-5", "tool_call_id", "claude_safe"),
        ("groq", Some("https://api.groq.com/openai/v1"), "llama-4", "thinking_format", "reasoning_effort"),
        ("vercel", Some("https://ai-gateway.vercel.sh/v1"), "my-model", "prompt_cache_key", "false"),
        ("lmstudio", Some("http://127.0.0.1:1234/v1"), "my-model", "thinking_format", "reasoning_effort"),
        ("ollama", Some("http://localhost:11434/v1"), "my-model", "reasoning_replay", "as_observed"),
        ("vllm", Some("http://localhost:8000/v1"), "glm-5.3", "reasoning_replay", "reasoning_content"),
        ("chat_completions", GENERIC, "qwen4-max", "reasoning_replay", "as_observed"),
        ("openrouter", ROUTER, "qwen/qwen4-max", "reasoning_replay", "reasoning_details"),
        ("chat_completions", GENERIC, "my-model", "reasoning_replay", "none"),
        // A family's replay holds on routes with no rule of their own.
        ("opencode-go", None, "deepseek-v4.1-flash", "reasoning_replay", "reasoning_content"),
        ("opencode-go", None, "deepseek-v4.1-flash", "reasoning_always", "true"),
        ("opencode", None, "kimi-k3.1-pro", "reasoning_always", "true"),
        ("vercel", Some("https://ai-gateway.vercel.sh/v1"), "zai/glm-5.3", "reasoning_replay", "reasoning_content"),
        ("chat_completions", GENERIC, "minimax-m3.1", "reasoning_replay", "as_observed"),
        ("ollama", Some("http://localhost:11434/v1"), "deepseek-r2:14b", "reasoning_replay", "reasoning_content"),
        // The family never sets the vendor's thinking controls elsewhere.
        ("opencode-go", None, "deepseek-v4.1-flash", "thinking_format", "reasoning_effort"),
        ("chat_completions", GENERIC, "my-model", "tool_call_id", "any"),
        ("chat_completions", GENERIC, "claude-opus-5-5", "family", "claude"),
        ("chat_completions", GENERIC, "claude-opus-5-5", "claude_thinking", "adaptive_always_on"),
        ("chat_completions", GENERIC, "claude-haiku-4-5", "claude_thinking", "budget"),
        ("chat_completions", GENERIC, "gpt-5.1-codex", "family", "gpt"),
        ("chat_completions", GENERIC, "gpt-5.1-codex", "edit_tool", "patch"),
        ("chat_completions", GENERIC, "openai/o3-mini", "family", "gpt"),
        ("chat_completions", GENERIC, "o4-mini", "edit_tool", "replace"),
        ("chat_completions", GENERIC, "gpt-4.1", "images", "yes"),
        ("chat_completions", GENERIC, "gemini-3.5-pro", "family", "gemini"),
        ("chat_completions", GENERIC, "gemini-3.5-pro", "sampling", "temperature=1.0 top_p=0.95 top_k=64"),
        ("chat_completions", GENERIC, "deepseek-flash", "family", "deepseek"),
        ("chat_completions", GENERIC, "openai/gpt-6.3-astra", "images", "yes"),
        ("chat_completions", GENERIC, "gpt-oss-120b", "images", "unknown"),
        ("chat_completions", GENERIC, "gpt-3.5-turbo", "images", "unknown"),
        ("chat_completions", GENERIC, "o3-mini", "images", "unknown"),
        ("chat_completions", GENERIC, "claude-opus-5-6", "images", "yes"),
        ("chat_completions", GENERIC, "qwen3-claude-distill", "images", "unknown"),
        ("chat_completions", GENERIC, "deepseek/deepseek-flash", "images", "yes"),
        ("chat_completions", GENERIC, "deepseek-v4-pro", "images", "no"),
        ("chat_completions", GENERIC, "deepseek-v4-flash", "images", "unknown"),
        ("chat_completions", GENERIC, "moonshot-v1-8k", "family", "kimi"),
        ("chat_completions", GENERIC, "kimi-k3", "sampling", "none"),
        ("chat_completions", GENERIC, "glm-4.7", "family", "glm"),
        ("chat_completions", GENERIC, "glm-4.7", "sampling", "temperature=1.0"),
        ("chat_completions", GENERIC, "glm-4.5", "sampling", "none"),
        ("chat_completions", GENERIC, "qwq-32b", "family", "qwen"),
        ("chat_completions", GENERIC, "qwen3-coder", "sampling", "temperature=0.55"),
        ("chat_completions", GENERIC, "MiniMax-M3", "family", "minimax"),
        ("chat_completions", GENERIC, "minimax-m3", "sampling", "temperature=1.0 top_p=0.95"),
        ("chat_completions", GENERIC, "grok-5", "family", "grok"),
        ("chat_completions", GENERIC, "codestral-latest", "family", "mistral"),
        ("chat_completions", GENERIC, "ministral-8b", "family", "mistral"),
        ("chat_completions", GENERIC, "llama-4-maverick", "family", "llama"),
        ("chat_completions", GENERIC, "my-model", "family", "other"),
        ("chat_completions", GENERIC, "my-model", "prompt_overlay", "open_weight"),
        ("chat_completions", GENERIC, "qwen3-coder", "prompt_overlay", "open_weight"),
        ("chat_completions", GENERIC, "deepseek-chat", "prompt_overlay", "open_weight"),
        ("chat_completions", GENERIC, "gpt-5.5", "prompt_overlay", "gpt"),
        ("anthropic", None, "claude-sonnet-5-5", "prompt_overlay", "claude"),
        ("chat_completions", GENERIC, "gemini-3.5-pro", "prompt_overlay", "gemini"),
    ];

    #[test]
    fn the_table_resolves_every_preset_and_family() {
        for (provider, base_url, model, field, expected) in ROWS {
            let resolution = explain(provider, *base_url, model);
            assert_eq!(
                value(&resolution, field),
                *expected,
                "{provider} {base_url:?} {model} {field}"
            );
        }
        assert_eq!(
            rule(&explain("glm", None, "glm-5.3"), "thinking_format"),
            "preset zai"
        );
        assert_eq!(
            rule(
                &explain(
                    "chat_completions",
                    Some("https://example.test/v1"),
                    "mistral-large-latest"
                ),
                "tool_call_id"
            ),
            "model family mistral"
        );
    }

    #[test]
    fn claude_versions_parse_from_every_id_form() {
        let cases = [
            ("claude-opus-5-5", Some((Tier::Opus, 5, 5))),
            ("claude-sonnet-5-5", Some((Tier::Sonnet, 5, 5))),
            ("claude-opus-4-6", Some((Tier::Opus, 4, 6))),
            ("claude-haiku-4-5", Some((Tier::Haiku, 4, 5))),
            ("anthropic/claude-sonnet-5.5", Some((Tier::Sonnet, 5, 5))),
            ("claude-opus-4-5-20251101", Some((Tier::Opus, 4, 5))),
            ("claude-fable-5-1", Some((Tier::Fable, 5, 1))),
            ("claude-mythos-5-1", Some((Tier::Mythos, 5, 1))),
            ("claude-sonnet-5", Some((Tier::Sonnet, 5, 0))),
            ("claude-3-5-sonnet-20241022", Some((Tier::Sonnet, 3, 5))),
            ("anthropic.claude-opus-4-7-v1:0", Some((Tier::Opus, 4, 7))),
            ("claude-sonnet-4@20250514", Some((Tier::Sonnet, 4, 0))),
            ("claude-mythos-preview", None),
            ("claude", None),
        ];
        for (id, expected) in cases {
            assert_eq!(claude_version(id), expected, "{id}");
        }
        let resolution = explain("anthropic", None, "claude-sonnet-5-5");
        assert_eq!(rule(&resolution, "claude_thinking"), "model sonnet 5.5");
        assert_eq!(rule(&resolution, "forced_tool_choice"), "model sonnet 5.5");
        assert_eq!(
            rule(
                &explain("anthropic", None, "claude-mythos-preview"),
                "claude_thinking"
            ),
            "model claude"
        );
    }

    #[test]
    fn every_family_accepts_the_levels_its_models_are_published_with() {
        // (provider, model, levels besides `auto`)
        let cases = [
            ("openai", "gpt-4.1", ""),
            ("openai", "gpt-5", "minimal,low,medium,high"),
            ("openai", "gpt-5.1", "none,low,medium,high"),
            ("openai", "gpt-5.4", "none,low,medium,high,xhigh"),
            ("openai", "gpt-5.4-pro", "medium,high,xhigh"),
            ("openai", "gpt-5.6-sol", "none,low,medium,high,xhigh,max"),
            ("openai", "gpt-6-sol", "none,low,medium,high,xhigh,max"),
            ("openai", "gpt-6-astra", "low,medium,high,xhigh,max"),
            ("openai", "gpt-6-luna", "none,low,medium,high,xhigh,max"),
            ("openai", "gpt-6.1-sol", "low,medium,high,xhigh,max"),
            ("openai", "gpt-6.1-terra", "none,low,medium,high,xhigh,max"),
            ("openai", "gpt-6.3-astra", "low,medium,high,xhigh,max"),
            ("openai", "o3", "low,medium,high"),
            ("openai", "house-model", "low,medium,high,xhigh"),
            ("groq", "openai/gpt-oss-120b", "low,medium,high"),
            ("gemini", "gemini-2.0-flash", ""),
            (
                "gemini",
                "gemini-2.5-flash",
                "none,minimal,low,medium,high,max",
            ),
            ("gemini", "gemini-2.5-pro", "minimal,low,medium,high,max"),
            ("gemini", "gemini-3-pro-preview", "low,high"),
            ("gemini", "gemini-3.1-pro-preview", "low,medium,high"),
            ("gemini", "gemini-3.5-flash-lite", "minimal,low,medium,high"),
            ("gemini", "gemini-3.8-flash", "low,medium,high"),
            ("gemini", "gemini-4-argon", "low,medium,high"),
            ("gemini", "gemini-4-neon", "low,medium,high,xhigh"),
            ("gemini", "gemini-flash-latest", "low,medium,high"),
            ("anthropic", "claude-opus-4-6", "none,low,medium,high,max"),
            (
                "anthropic",
                "claude-opus-5",
                "none,low,medium,high,xhigh,max",
            ),
            (
                "anthropic",
                "claude-sonnet-5-6",
                "low,medium,high,xhigh,max",
            ),
            ("deepseek", "deepseek-flash", "none,low,high,max"),
            ("zai", "glm-4.7", "none,high"),
            ("zai", "glm-5.2", "none,high,max"),
            ("zai", "glm-5.4", "low,high,max"),
            ("moonshot", "kimi-k2.6", "none,high"),
            ("moonshot", "kimi-k2.7-code", ""),
            ("moonshot", "kimi-k3.1-pro", "low,high,max"),
            ("minimax", "MiniMax-M2.7", ""),
            ("minimax", "MiniMax-M3.1-Flash", "low,medium,high,xhigh,max"),
            ("minimax", "MiniMax-M4", "low,medium,high,xhigh,max"),
            ("xai", "grok-4.3", "none,low,medium,high,xhigh"),
            ("xai", "grok-4.7", "low,medium,high,xhigh"),
            ("mistral", "mistral-large-latest", ""),
            ("llamacpp", "my-model", "none,low,medium,high"),
            (
                "chat_completions",
                "my-model",
                "none,minimal,low,medium,high,xhigh,max",
            ),
        ];
        for (provider, model, levels) in cases {
            let (_, traits) = resolve(provider, None, model);
            let accepted: Vec<&str> = traits
                .efforts
                .iter()
                .filter(|effort| **effort != Effort::Auto)
                .map(|effort| effort.as_str())
                .collect();
            assert_eq!(accepted.join(","), levels, "{provider} {model}");
            assert!(traits.efforts.contains(&Effort::Auto), "{model}");
        }
        // A thinking format the user sets is what decides.
        let mut resolution = explain("mistral", None, "mistral-large-latest");
        let format =
            SortedMap::from([("thinking_format".to_owned(), "reasoning_effort".to_owned())]);
        apply_overrides(&mut resolution, "mistral", &format).expect("override");
        assert_eq!(resolution.model.efforts, LOW_TO_HIGH);
    }

    #[test]
    fn no_dialect_sends_a_level_the_table_leaves_out() {
        use crate::provider::{Provider, RequestPlan};
        let sent = |dialect: &dyn Provider, provider: &str, model: &str, effort: Effort| {
            let mut plan = RequestPlan::new(model);
            plan.messages = vec![crate::message::Message::user("hi")];
            (plan.compat, plan.traits) = resolve(provider, None, model);
            plan.effort = effective_effort(effort, true, &plan.traits);
            let body = dialect.build_request(&plan).expect("body");
            let level = [
                "/reasoning/effort",
                "/generationConfig/thinkingConfig/thinkingLevel",
                "/reasoning_effort",
            ]
            .iter()
            .find_map(|at| body.pointer(at)?.as_str())
            .map(str::to_ascii_lowercase);
            (plan.effort, level)
        };
        let responses = crate::responses::Responses;
        let gemini = crate::gemini::Gemini;
        let chat = crate::chat_completions::ChatCompletions;
        let cases: [(&dyn Provider, &str, &str); 9] = [
            (&responses, "openai", "gpt-5"),
            (&responses, "openai", "gpt-5.4"),
            (&responses, "openai", "gpt-6-luna"),
            (&responses, "openai", "gpt-6.1-sol"),
            (&gemini, "gemini", "gemini-3.6-flash"),
            (&gemini, "gemini", "gemini-3.8-flash"),
            (&gemini, "gemini", "gemini-4-neon"),
            (&chat, "zai", "glm-5.4"),
            (&chat, "minimax", "MiniMax-M4"),
        ];
        for (dialect, provider, model) in cases {
            for requested in ALL_EFFORTS.iter().skip(1) {
                let (effective, level) = sent(dialect, provider, model, *requested);
                // What the user is told is what goes on the wire.
                assert_eq!(
                    level.as_deref(),
                    Some(effective.as_str()),
                    "{provider} {model} {requested}"
                );
            }
        }
    }

    #[test]
    fn an_unknown_endpoint_keeps_the_shapes_sent_today() {
        let (compat, traits) = resolve(
            "chat_completions",
            Some("https://example.test/v1"),
            "my-model",
        );
        assert_eq!(compat, EndpointCompat::default());
        assert_eq!(traits.family, Family::Other);
        assert_eq!(traits, ModelTraits::default());
    }

    #[test]
    fn hosts_match_exactly_and_ignore_case() {
        let (spoofed, _) = resolve(
            "chat_completions",
            Some("https://api.deepseek.com.evil.test"),
            "my-model",
        );
        assert_eq!(spoofed, EndpointCompat::default());
        let (upper, _) = resolve(
            "chat_completions",
            Some("HTTPS://API.DEEPSEEK.COM/"),
            "my-model",
        );
        assert_eq!(upper.thinking_format, ThinkingFormat::DeepSeek);
    }

    #[test]
    fn every_field_names_the_rule_that_set_it() {
        let resolution = explain(
            "chat_completions",
            Some("https://api.deepseek.com"),
            "deepseek-flash",
        );
        let expected: Vec<&str> = ENDPOINT_FIELDS
            .iter()
            .copied()
            .chain(
                ModelTraits::default()
                    .fields()
                    .iter()
                    .map(|(name, _)| *name),
            )
            .collect();
        let named: Vec<&str> = resolution.applied.iter().map(|entry| entry.field).collect();
        assert_eq!(named, expected);
        assert_eq!(resolution.compat_rows().len(), 23);
        assert_eq!(resolution.trait_rows().len(), 10);
        assert!(
            resolution
                .applied
                .iter()
                .all(|entry| !entry.rule.is_empty())
        );
        assert_eq!(
            rule(&resolution, "thinking_format"),
            "host api.deepseek.com"
        );
        assert_eq!(rule(&resolution, "stream_usage"), "default");
        assert_eq!(rule(&resolution, "images"), "model family deepseek");
    }

    #[test]
    fn every_name_reads_back_as_its_value() {
        for name in ThinkingFormat::NAMES {
            let parsed = ThinkingFormat::parse(name).expect("known name");
            assert_eq!(parsed.as_str(), *name);
            assert_eq!(serde_json::to_value(parsed).expect("json"), *name);
        }
        assert_eq!(CallIdShape::Alnum9.as_str(), "alnum9");
        assert_eq!(CallIdShape::ClaudeSafe.as_str(), "claude_safe");
        assert_eq!(ThinkingFormat::parse("open_router"), None);
    }

    #[test]
    fn an_override_is_applied_and_named() {
        let mut resolution = explain("deepseek", None, "deepseek-flash");
        assert_eq!(rule(&resolution, "thinking_format"), "preset deepseek");
        let overrides = SortedMap::from([
            ("thinking_format".to_owned(), "none".to_owned()),
            ("strict_schema".to_owned(), "true".to_owned()),
        ]);
        apply_overrides(&mut resolution, "deepseek", &overrides).expect("valid overrides");
        assert_eq!(resolution.endpoint.thinking_format, ThinkingFormat::None);
        assert!(resolution.endpoint.strict_schema);
        assert_eq!(value(&resolution, "thinking_format"), "none");
        assert_eq!(
            rule(&resolution, "thinking_format"),
            "user [providers.deepseek.compat]"
        );
        // The model family sets the replay first; the preset agrees.
        assert_eq!(
            rule(&resolution, "reasoning_replay"),
            "model family deepseek"
        );
    }

    #[test]
    fn an_unknown_override_suggests_the_closest_name() {
        let mut resolution = explain("zai", None, "glm-5");
        let overrides = SortedMap::from([("thinking_formt".to_owned(), "zai".to_owned())]);
        let error = apply_overrides(&mut resolution, "zai", &overrides).expect_err("unknown key");
        assert_eq!(
            error.message(),
            "`thinking_formt` is not a compatibility setting"
        );
        assert_eq!(
            error.hint(),
            Some(
                "did you mean `thinking_format`? run `rune models --explain` to see every setting"
            )
        );

        let overrides = SortedMap::from([("colour".to_owned(), "red".to_owned())]);
        let error = apply_overrides(&mut resolution, "zai", &overrides).expect_err("unknown key");
        assert_eq!(
            error.hint(),
            Some("run `rune models --explain` to see every setting")
        );
    }

    #[test]
    fn an_override_value_outside_the_field_is_refused() {
        let mut resolution = explain("moonshot", None, "kimi-k3");
        let overrides = SortedMap::from([("reasoning_always".to_owned(), "yes".to_owned())]);
        let error =
            apply_overrides(&mut resolution, "moonshot", &overrides).expect_err("bad value");
        assert_eq!(
            error.message(),
            "`yes` is not a value of `reasoning_always`"
        );
        assert_eq!(error.hint(), Some("use one of: true, false"));

        let overrides = SortedMap::from([("tool_call_id".to_owned(), "short".to_owned())]);
        let error =
            apply_overrides(&mut resolution, "moonshot", &overrides).expect_err("bad value");
        assert_eq!(
            error.hint(),
            Some("use one of: any, alnum9, max40, claude_safe")
        );
    }

    #[test]
    fn edit_tool_follows_the_model_id() {
        for (id, expected) in [
            ("gpt-5", EditTool::Patch),
            ("gpt-5.1-codex", EditTool::Patch),
            ("GPT-6-Luna", EditTool::Patch),
            ("openai/gpt-oss-120b", EditTool::Patch),
            ("codex-mini-latest", EditTool::Patch),
            ("gpt-4.1", EditTool::Replace),
            ("claude-opus-5-5", EditTool::Replace),
            ("deepseek-chat", EditTool::Replace),
            ("", EditTool::Replace),
        ] {
            assert_eq!(edit_tool_for(id), expected, "{id}");
        }
    }

    #[test]
    fn the_setting_overrides_the_model() {
        assert_eq!(
            edit_tool(EditToolSetting::Replace, "gpt-5"),
            EditTool::Replace
        );
        assert_eq!(
            edit_tool(EditToolSetting::Patch, "claude-opus-5-5"),
            EditTool::Patch
        );
        assert_eq!(edit_tool(EditToolSetting::Auto, "gpt-5"), EditTool::Patch);
    }

    #[test]
    fn clamping_prefers_the_next_level_up() {
        let accepted = [Effort::Low, Effort::Medium, Effort::High];
        assert_eq!(clamp_effort(Effort::Minimal, &accepted), Effort::Low);
        assert_eq!(clamp_effort(Effort::None, &accepted), Effort::Low);
        assert_eq!(clamp_effort(Effort::Medium, &accepted), Effort::Medium);
        assert_eq!(
            clamp_effort(Effort::Xhigh, OFF_OR_LOW_TO_MAX_WITHOUT_XHIGH),
            Effort::Max
        );
    }

    #[test]
    fn clamping_falls_back_to_the_next_level_down() {
        let accepted = [Effort::Low, Effort::Medium, Effort::High];
        assert_eq!(clamp_effort(Effort::Xhigh, &accepted), Effort::High);
        assert_eq!(clamp_effort(Effort::Max, &accepted), Effort::High);
    }

    #[test]
    fn auto_and_unknown_lists_pass_through() {
        assert_eq!(clamp_effort(Effort::Max, &[]), Effort::Max);
        assert_eq!(clamp_effort(Effort::Auto, &[Effort::Low]), Effort::Auto);
    }

    #[test]
    fn the_model_default_applies_only_when_the_user_set_none() {
        let traits = ModelTraits {
            default_effort: Effort::Medium,
            efforts: &[Effort::Low, Effort::Medium, Effort::High],
            ..ModelTraits::default()
        };
        assert_eq!(
            effective_effort(Effort::Auto, false, &traits),
            Effort::Medium
        );
        assert_eq!(effective_effort(Effort::Auto, true, &traits), Effort::Auto);
        assert_eq!(effective_effort(Effort::Xhigh, true, &traits), Effort::High);
        let plain = ModelTraits::default();
        assert_eq!(effective_effort(Effort::Auto, false, &plain), Effort::Auto);
    }

    #[test]
    fn sampling_is_withheld_from_models_that_reject_it() {
        let accepts = |provider: &str, model: &str, effort: Effort| {
            let (compat, traits) = resolve(provider, None, model);
            accepts_sampling(&traits, effort, &compat)
        };
        for model in ["claude-sonnet-5-5", "gpt-5.5", "kimi-k2.6"] {
            assert!(!accepts("chat_completions", model, Effort::Auto), "{model}");
        }
        for model in ["qwen3-coder", "gemini-3.8-flash", "glm-4.7", "minimax-m3"] {
            assert!(accepts("chat_completions", model, Effort::Auto), "{model}");
        }
        assert!(!accepts("deepseek", "deepseek-flash", Effort::Auto));
        assert!(accepts("deepseek", "deepseek-flash", Effort::None));
    }
}

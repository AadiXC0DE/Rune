//! Provider dialect contract.
//!
//! A dialect owns everything specific to one endpoint shape: how a request body
//! is written, how a stream frame is reduced, and how the conversation is
//! projected onto that wire format. It owns nothing else. Transport, retries,
//! credentials, and product state live elsewhere, so adding a dialect cannot
//! disturb the agent loop.

use rune_core::config::Effort;
use rune_core::error::{ErrorCode, Result, RuneError};

use crate::compat::{DataPolicy, DataSwitch, Family};
use crate::message::{ContentPart, Message, ToolSpec};
use crate::stream::{Limit, StreamReducer};

/// What the model should do with tools on this request.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ToolChoice {
    /// The model decides.
    #[default]
    Auto,
    /// Do not call tools.
    None,
    /// The model must call a tool.
    Required,
}

impl ToolChoice {
    /// Returns the wire representation shared by the dialects that use it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::None => "none",
            Self::Required => "required",
        }
    }
}

/// A fully specified request, ready to serialize.
#[derive(Clone, Debug)]
pub struct RequestPlan {
    /// Model identifier.
    pub model: String,
    /// System instructions, kept separate because some dialects place them
    /// outside the message list.
    pub instructions: String,
    /// Conversation messages, excluding the system lane.
    pub messages: Vec<Message>,
    /// Base64 image bytes, keyed by the image references in `messages`.
    /// Shared so projecting a request does not copy the attachment payloads.
    pub image_data: rune_core::SortedMap<u64, std::sync::Arc<str>>,
    /// Advertised tools.
    pub tools: Vec<ToolSpec>,
    /// Tool choice for this request.
    pub tool_choice: ToolChoice,
    /// Whether the model may call several tools at once.
    pub parallel_tool_calls: bool,
    /// Reasoning effort, when the model supports it.
    pub effort: Effort,
    /// Whether fast mode is requested.
    pub fast_mode: bool,
    /// Whether the reasoning text is shown, so a dialect that can omit it
    /// should return it.
    pub show_reasoning: bool,
    /// Output token ceiling, when one applies.
    pub max_output_tokens: Option<u64>,
    /// Ordered upstream provider preference, applied where the endpoint supports it.
    pub provider_order: Vec<String>,
    /// Whether the request is restricted to the listed providers.
    pub provider_strict: bool,
    /// How the endpoint wants requests shaped.
    pub compat: crate::compat::EndpointCompat,
    /// How the model family behaves.
    pub traits: crate::compat::ModelTraits,
    /// Session-stable cache routing key, when the host supplies one.
    pub cache_key: Option<String>,
    /// Opaque name of the conversation the request belongs to, for a gateway
    /// that routes by it. Without one the process stands for the conversation.
    pub conversation: Option<String>,
    /// Whether readable reasoning summaries are requested where the dialect
    /// supports them.
    pub reasoning_summary: bool,
    /// Sampling values sent where the dialect carries them; none by default.
    pub sampling: crate::compat::Sampling,
    /// The dialect and model of this request, as `dialect:model`; empty when
    /// the caller does not say.
    pub origin: String,
    /// Which cache markers a dialect that places them may add.
    pub cache_markers: MarkerPolicy,
    /// Leading bytes of `instructions` that are the same in every workspace;
    /// zero when the instructions are not split.
    pub stable_instructions_len: usize,
    /// The schema the text of the answer has to match, reduced by
    /// [`crate::schema::enforceable`], sent where the dialect can enforce one.
    pub output_schema: Option<std::sync::Arc<serde_json::Value>>,
}

/// The name an answer's schema is sent under, where a dialect wants one.
pub const OUTPUT_SCHEMA_NAME: &str = "answer";

/// Which cache markers a dialect that places them may add.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum MarkerPolicy {
    /// The stable prefix and the newest message.
    #[default]
    Full,
    /// The stable prefix and the message before the newest one: a one-off request
    /// appended to a prefix other requests share reads the cache and writes nothing new.
    SharedPrefix,
    /// None: a one-off request that shares no prefix.
    None,
}

impl RequestPlan {
    /// Builds a plan with the defaults a fresh request uses.
    #[must_use]
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            instructions: String::new(),
            messages: Vec::new(),
            image_data: rune_core::SortedMap::new(),
            tools: Vec::new(),
            tool_choice: ToolChoice::Auto,
            parallel_tool_calls: true,
            effort: Effort::Auto,
            fast_mode: false,
            show_reasoning: false,
            max_output_tokens: None,
            provider_order: Vec::new(),
            provider_strict: false,
            compat: crate::compat::EndpointCompat::default(),
            traits: crate::compat::ModelTraits::default(),
            cache_key: None,
            conversation: None,
            reasoning_summary: true,
            sampling: crate::compat::Sampling::default(),
            origin: String::new(),
            cache_markers: MarkerPolicy::Full,
            stable_instructions_len: 0,
            output_schema: None,
        }
    }

    /// The answer's schema for the OpenAI dialects, which take an object only,
    /// and whether they can enforce it to the letter.
    #[must_use]
    pub fn openai_output_schema(&self) -> Option<(&serde_json::Value, bool)> {
        self.output_schema
            .as_deref()
            .filter(|schema| schema.get("type").is_some_and(|kind| kind == "object"))
            .map(|schema| (schema, crate::schema::requires_everything(schema)))
    }

    /// Returns the instructions as one block, or as a workspace-independent
    /// block and the rest when `stable_instructions_len` splits them.
    #[must_use]
    pub fn system_blocks(&self) -> Vec<&str> {
        let cut = self.stable_instructions_len;
        if cut > 0 && cut < self.instructions.len() && self.instructions.is_char_boundary(cut) {
            let (stable, rest) = self.instructions.split_at(cut);
            let (stable, rest) = (stable.trim_end(), rest.trim_start());
            if !stable.is_empty() && !rest.is_empty() {
                return vec![stable, rest];
            }
        }
        vec![&self.instructions]
    }

    /// Returns true when the request advertises tools.
    #[must_use]
    pub fn has_tools(&self) -> bool {
        !self.tools.is_empty()
    }
}

/// Tokens a model may think before an answer that is meant to be short. Most
/// vendors count them against the ceiling of the answer, and Moonshot asks for
/// at least 16,000 together. What is not used costs nothing.
pub const THINKING_ROOM: u64 = 16_384;

impl RequestPlan {
    /// Returns what to add to the ceiling of a short answer so that thinking
    /// cannot use it up: nothing where the model does not think, or where no more
    /// is known of it than its name.
    #[must_use]
    pub const fn thinking_room(&self) -> u64 {
        let known = self.traits.efforts.len() < ALL_EFFORTS.len();
        let may = match self.effort {
            Effort::None => false,
            // Most models that take no level do not think at all.
            Effort::Auto if self.traits.efforts.len() <= 1 => {
                matches!(self.traits.family, Family::Kimi | Family::MiniMax)
            }
            Effort::Auto | Effort::Minimal | Effort::Low => known,
            _ => true,
        };
        if may { THINKING_ROOM } else { 0 }
    }

    /// Has the last message ask for `least`, where a message can.
    fn think_less(&mut self, least: Effort) {
        let level = |effort| self.traits.effort_inside(&self.compat, effort);
        if level(self.effort).is_none() {
            return;
        }
        // None at all holds for a whole request only.
        let least = level(if least == Effort::None {
            Effort::Low
        } else {
            least
        });
        let now = self
            .messages
            .iter()
            .rev()
            .find_map(|message| message.effort);
        if level(now.unwrap_or(self.effort)) == least {
            return;
        }
        // The first mark says what the conversation began with.
        if let Some(first) = self.messages.first_mut().filter(|_| now.is_none()) {
            first.effort = Some(self.effort);
        }
        if let Some(last) = self.messages.last_mut() {
            last.effort = least;
        }
    }

    /// Turns the next request of a conversation, with a message of its own at the
    /// end, into one beside it: read from the cache and answered in text of at most
    /// `answer` tokens, at the effort `least` where another one costs no cache or
    /// can begin with that message.
    ///
    /// `most` is the longest answer the model is known to give.
    pub fn set_beside(&mut self, dialect: &str, least: Effort, answer: u64, most: Option<u64>) {
        self.cache_markers = MarkerPolicy::SharedPrefix;
        let anthropic = dialect == crate::anthropic::NAME;
        if !anthropic && !self.traits.tool_choice_heads_prompt() {
            self.tool_choice = ToolChoice::None;
        }
        if !anthropic && !self.traits.effort_heads_prompt(&self.compat) {
            self.effort = least;
        }
        // Where another effort can begin with the message, both are saved.
        if dialect == crate::responses::NAME {
            self.think_less(least);
        }
        self.max_output_tokens = Some(if anthropic {
            // A manual budget is held below the ceiling, and another budget than
            // before would discard the cached messages, so it comes on top.
            answer.saturating_add(crate::anthropic::thinking_budget(self.effort).unwrap_or(0))
        } else {
            answer
                .saturating_add(self.thinking_room())
                .min(most.unwrap_or(u64::MAX).max(answer))
        });
    }
}

/// The images a tool turn carries, for dialects that send them after the
/// results in a user message.
///
/// Returns `None` when the turn holds no image. Otherwise returns the text that
/// introduces the images and the media type and base64 data of each image whose
/// data the plan holds; an image without data is left out.
pub(crate) fn tool_turn_images<'a>(
    message: &'a Message,
    plan: &'a RequestPlan,
) -> Option<(&'static str, Vec<(&'a str, &'a str)>)> {
    let mut any = false;
    let mut images = Vec::new();
    for part in &message.parts {
        if let ContentPart::Image { image } = part {
            any = true;
            if let Some(data) = plan.image_data.get(&image.id) {
                images.push((image.media_type.as_str(), data.as_ref()));
            }
        }
    }
    if !any {
        return None;
    }
    let text = if images.is_empty() {
        "Images from the tool results above are no longer available."
    } else {
        "Images from the tool results above."
    };
    Some((text, images))
}

/// Names the cacheable prefix of a request: the instructions and the tools.
///
/// The endpoint routes requests with the same key to the same cache, which is
/// what makes a long shared prefix actually hit. Deriving the key from the
/// prefix itself means two requests share a key exactly when they share that
/// prefix, across turns and across sessions in one workspace, with no
/// identifier leaving the machine that is not already implied by the request.
#[must_use]
pub fn prefix_cache_key(instructions: &str, tools: &[ToolSpec]) -> String {
    use sha2::{Digest as _, Sha256};
    use std::fmt::Write as _;

    let mut hasher = Sha256::new();
    hasher.update(instructions.as_bytes());
    for tool in tools {
        hasher.update(b"\x1e");
        hasher.update(tool.name.as_bytes());
        hasher.update(b"\x1f");
        hasher.update(tool.description.as_bytes());
        hasher.update(b"\x1f");
        hasher.update(tool.input_schema.to_string().as_bytes());
    }
    let digest = hasher.finalize();
    let mut key = String::from("rune-");
    for byte in digest.iter().take(16) {
        let _ = write!(key, "{byte:02x}");
    }
    key
}

/// Rune effort selections expressible by the full reasoning dialects.
pub const ALL_EFFORTS: &[Effort] = &[
    Effort::Auto,
    Effort::None,
    Effort::Minimal,
    Effort::Low,
    Effort::Medium,
    Effort::High,
    Effort::Xhigh,
    Effort::Max,
];

/// How tool arguments arrive in this dialect's response stream.
#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStreaming {
    /// This dialect cannot carry tool calls in its stream.
    Unsupported,
    /// Arguments arrive as incremental fragments.
    Incremental,
    /// Complete calls arrive inside stream frames, without argument fragments.
    CompleteCalls,
}

/// Controls and content expressible by a dialect, independent of model support.
///
/// A server or model can impose further restrictions. These diagnostics describe
/// Rune's wire implementation, not a claim inferred from a model identifier.
#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct ProviderCapabilities {
    /// Accepted Rune effort selections, including automatic provider defaults.
    pub efforts: &'static [Effort],
    /// The dialect can serialize image content.
    pub images: bool,
    /// How tool calls are decoded while streaming.
    pub tool_streaming: ToolStreaming,
    /// The dialect can express fast mode.
    pub fast_mode: bool,
    /// The request must state an output ceiling, so one the model is known to
    /// accept is better than the dialect's conservative fallback.
    pub requires_output_ceiling: bool,
}

impl Default for ProviderCapabilities {
    fn default() -> Self {
        Self {
            efforts: &[Effort::Auto],
            images: false,
            tool_streaming: ToolStreaming::Unsupported,
            fast_mode: false,
            requires_output_ceiling: false,
        }
    }
}

impl ProviderCapabilities {
    /// Rejects selections this dialect cannot express before any request is sent.
    pub fn validate(self, dialect: &str, plan: &RequestPlan) -> Result<()> {
        let unsupported = |field: &str| {
            RuneError::new(
                ErrorCode::Unsupported,
                format!("the `{dialect}` dialect does not support the selected `{field}`"),
            )
            .with_hint("run `rune capabilities` to inspect supported selections")
        };
        if !self.efforts.contains(&plan.effort) {
            return Err(unsupported("effort"));
        }
        if plan.fast_mode && !self.fast_mode {
            return Err(unsupported("fast_mode"));
        }
        if !self.images
            && plan.messages.iter().any(|message| {
                message
                    .parts
                    .iter()
                    .any(|part| matches!(part, ContentPart::Image { .. }))
            })
        {
            return Err(unsupported("images"));
        }
        Ok(())
    }
}

/// A dialect.
pub trait Provider: Send + Sync {
    /// Short name, used in diagnostics and in the model key.
    fn name(&self) -> &'static str;

    /// Whose reasoning this is, recorded with an answer. Reasoning is sent back
    /// only to where it came from, which for one dialect can be two places that
    /// cannot read each other's.
    fn reasoning_source(&self) -> &'static str {
        self.name()
    }

    /// Serializes a request body.
    fn build_request(&self, plan: &RequestPlan) -> Result<serde_json::Value>;

    /// Returns the fixed request path, or the resource prefix for a dialect
    /// whose path depends on the model. Completions use [`Self::completion_path`].
    fn request_path(&self) -> &'static str;

    /// Returns the completion path for this plan, including a model when the
    /// endpoint places it in the URL. Fixed-path dialects keep their path.
    fn completion_path(&self, _plan: &RequestPlan) -> Result<String> {
        Ok(self.request_path().to_owned())
    }

    /// Returns the path that lists the models this endpoint serves.
    ///
    /// A dialect whose endpoint has no such path answers `None`, and the caller
    /// reports that rather than sending a request that cannot succeed.
    fn models_path(&self) -> Option<&'static str> {
        None
    }

    /// Creates a reducer for one response.
    fn reducer(&self) -> Box<dyn StreamReducer>;

    /// Creates a reducer for the response to `plan`, for a dialect whose
    /// reading depends on the endpoint.
    fn reducer_for(&self, _plan: &RequestPlan) -> Box<dyn StreamReducer> {
        self.reducer()
    }

    /// Returns the request headers a dialect requires beyond the defaults.
    ///
    /// The credential is passed separately so a dialect never handles it.
    fn extra_headers(&self) -> Vec<(&'static str, String)> {
        Vec::new()
    }

    /// Reports the features this implementation can express on the wire.
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::default()
    }

    /// Returns an error when the plan cannot be expressed in this dialect.
    fn validate(&self, plan: &RequestPlan) -> Result<()> {
        if plan.model.trim().is_empty() {
            return Err(RuneError::missing_field("model"));
        }
        crate::message::validate(&plan.messages)?;
        crate::message::validate_tool_specs(&plan.tools)?;
        self.capabilities().validate(self.name(), plan)?;
        validate_order(&plan.provider_order)?;
        // A dialect that cannot express the preference must refuse it, because
        // accepting a control and dropping it leaves the caller believing
        // something was applied that was not.
        if self.routing() == Routing::Unsupported && !plan.provider_order.is_empty() {
            return Err(RuneError::invalid_field(
                "provider_order",
                format!(
                    "the `{}` dialect cannot express an upstream preference",
                    self.name()
                ),
            )
            .with_hint("remove the provider order, or use a dialect that supports it"));
        }
        if plan.provider_strict && plan.provider_order.is_empty() {
            return Err(RuneError::invalid_field(
                "provider_strict",
                "a strict provider selection requires a nonempty provider_order",
            ));
        }
        // One that cannot pass it on refuses it too: what was asked for is that
        // the request goes nowhere else.
        if plan.compat.data_policy != DataPolicy::Any
            && (self.routing() == Routing::Unsupported
                || plan.compat.data_switch == DataSwitch::None)
        {
            return Err(RuneError::invalid_field(
                "data_policy",
                "this endpoint has no way to be told which upstream providers may be used",
            )
            .with_hint(
                "it works for `openrouter` and `vercel`; elsewhere the provider's own terms apply, so remove `data_policy` there",
            ));
        }
        Ok(())
    }

    /// Stream limits for this dialect.
    fn limits(&self) -> Limit {
        Limit::default()
    }

    /// Reports whether this dialect can express an upstream preference.
    ///
    /// A dialect that cannot must say so rather than accepting the setting and
    /// dropping it, because a routing control that silently does nothing is
    /// worse than one that is refused.
    fn routing(&self) -> Routing {
        Routing::Unsupported
    }

    /// Returns true when this replay value carries reasoning that is signed or encrypted
    /// and valid only after the exact history that produced it.
    fn replay_is_signed(&self, _replay: &str) -> bool {
        false
    }
}

/// How a dialect handles an upstream provider preference.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Routing {
    /// The dialect carries the preference as provider options.
    Supported,
    /// The dialect has no way to express it.
    Unsupported,
}

/// Largest number of slugs accepted in a provider order.
pub const MAX_PROVIDER_ORDER: usize = 32;

/// Longest provider slug accepted.
pub const MAX_SLUG_BYTES: usize = 128;

/// Validates one provider slug.
///
/// A slug is a lowercase identifier with optional dotted or dashed segments, as
/// upstream services name their providers. Anything else would be rejected by
/// the endpoint after the request had been billed.
pub fn validate_slug(slug: &str) -> Result<()> {
    if slug.is_empty() {
        return Err(
            RuneError::invalid_field("provider_order", "a provider slug cannot be empty")
                .with_hint("remove the empty entry, or give it a name"),
        );
    }
    if slug.len() > MAX_SLUG_BYTES {
        return Err(RuneError::too_large(
            "provider_order",
            slug.len(),
            MAX_SLUG_BYTES,
        ));
    }
    let well_formed = slug.bytes().all(|b| {
        b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.' || b == b'/'
    }) && !slug.starts_with(['-', '.', '/'])
        && !slug.ends_with(['-', '.', '/']);
    if !well_formed {
        return Err(RuneError::invalid_field(
            "provider_order",
            format!("`{slug}` is not a provider slug"),
        )
        .with_hint("use lowercase letters, digits, hyphens, dots, and slashes"));
    }
    Ok(())
}

/// Validates a whole provider order.
pub fn validate_order(order: &[String]) -> Result<()> {
    if order.len() > MAX_PROVIDER_ORDER {
        return Err(RuneError::too_many(
            "provider_order",
            order.len(),
            MAX_PROVIDER_ORDER,
            "entries",
        ));
    }
    let mut seen = std::collections::HashSet::new();
    for slug in order {
        validate_slug(slug)?;
        if !seen.insert(slug.as_str()) {
            return Err(RuneError::invalid_field(
                "provider_order",
                format!("`{slug}` appears more than once"),
            ));
        }
    }
    Ok(())
}

/// Builds the provider options object for a request.
///
/// Returns `None` when there is nothing to express, so a dialect emits no
/// options rather than an empty object an endpoint might reject.
#[must_use]
pub fn provider_options(plan: &RequestPlan) -> Option<serde_json::Value> {
    let mut options = serde_json::Map::new();
    let policy = plan.compat.data_policy;
    let keeps_nothing = policy == DataPolicy::NoRetention;
    // What keeps nothing cannot train on it, but each is a list of its own.
    let flags = match plan.compat.data_switch {
        _ if policy == DataPolicy::Any => Vec::new(),
        DataSwitch::None => Vec::new(),
        DataSwitch::OpenRouter => vec![
            ("data_collection", serde_json::json!("deny")),
            ("zdr", serde_json::json!(keeps_nothing)),
        ],
        DataSwitch::Vercel => vec![
            ("disallowPromptTraining", serde_json::json!(true)),
            ("zeroDataRetention", serde_json::json!(keeps_nothing)),
        ],
    };
    for (name, value) in flags {
        if value != serde_json::json!(false) {
            options.insert(name.to_owned(), value);
        }
    }
    // The restrictive form refuses anything off the list; the preference form
    // falls back to whatever the endpoint would have chosen.
    if plan.provider_order.is_empty() {
        // The endpoint chooses.
    } else if plan.provider_strict {
        options.insert(
            "only".to_owned(),
            serde_json::json!(plan.provider_order.clone()),
        );
    } else {
        options.insert(
            "order".to_owned(),
            serde_json::json!(plan.provider_order.clone()),
        );
    }
    (!options.is_empty()).then_some(serde_json::Value::Object(options))
}

/// Formats a plan for display in a trace, with the message text summarized.
///
/// Used by the transport when it records a failed request, so a diagnostic never
/// contains a full conversation.
#[must_use]
pub fn summarize_plan(plan: &RequestPlan) -> serde_json::Value {
    serde_json::json!({
        "model": plan.model,
        "messages": plan.messages.len(),
        "tools": plan.tools.len(),
        "tool_choice": plan.tool_choice.as_str(),
        "instructions_bytes": plan.instructions.len(),
        "max_output_tokens": plan.max_output_tokens,
        "effort": plan.effort.as_str(),
        "fast_mode": plan.fast_mode,
        "provider_order": plan.provider_order.len(),
        "provider_strict": plan.provider_strict,
        "data_policy": plan.compat.data_policy.as_str(),
    })
}

/// A check that a provider wrapper forwards every method to the dialect it
/// wraps.
///
/// A wrapper that only adds request data, such as image bytes, must answer
/// every other question exactly as its dialect does. A method it does not
/// forward falls back to the trait's default without any error: a wrapper
/// that missed `replay_is_signed` once let signed reasoning be edited. The
/// probe answers each method in a way no default does, so a missed method is
/// named here.
#[doc(hidden)]
pub mod forwarding {
    use super::{Effort, Limit, Provider, ProviderCapabilities, RequestPlan, Result, Routing};
    use super::{RuneError, StreamReducer, ToolStreaming};
    use crate::stream::{FinishReason, ProviderEvent, Usage};

    /// The reply the probe's reducers give, which names the reducer.
    struct ProbeReducer(&'static str);

    impl StreamReducer for ProbeReducer {
        fn apply(&mut self, _payload: Option<&str>, _out: &mut Vec<ProviderEvent>) -> Result<()> {
            Ok(())
        }
        fn is_finished(&self) -> bool {
            true
        }
        fn usage(&self) -> Usage {
            Usage::default()
        }
        fn finish(&self) -> Result<FinishReason> {
            Err(RuneError::new(super::ErrorCode::Internal, self.0))
        }
    }

    /// A dialect whose every answer differs from the trait's default.
    struct Probe;

    const SIGNED: &str = "probe-signed-replay";

    impl Provider for Probe {
        fn name(&self) -> &'static str {
            "probe"
        }
        fn reasoning_source(&self) -> &'static str {
            "probe reasoning"
        }
        fn build_request(&self, plan: &RequestPlan) -> Result<serde_json::Value> {
            Ok(serde_json::json!({ "probe": plan.model }))
        }
        fn request_path(&self) -> &'static str {
            "/probe/request"
        }
        fn completion_path(&self, plan: &RequestPlan) -> Result<String> {
            Ok(format!("/probe/completion/{}", plan.model))
        }
        fn models_path(&self) -> Option<&'static str> {
            Some("/probe/models")
        }
        fn reducer(&self) -> Box<dyn StreamReducer> {
            Box::new(ProbeReducer("probe reducer"))
        }
        fn reducer_for(&self, _plan: &RequestPlan) -> Box<dyn StreamReducer> {
            Box::new(ProbeReducer("probe reducer for a plan"))
        }
        fn extra_headers(&self) -> Vec<(&'static str, String)> {
            vec![("x-probe", "1".to_owned())]
        }
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                efforts: &[Effort::Auto, Effort::High],
                images: true,
                tool_streaming: ToolStreaming::CompleteCalls,
                fast_mode: true,
                requires_output_ceiling: true,
            }
        }
        fn validate(&self, _plan: &RequestPlan) -> Result<()> {
            Err(RuneError::new(
                super::ErrorCode::Internal,
                "probe validation",
            ))
        }
        fn limits(&self) -> Limit {
            let mut limit = Limit::default();
            limit.max_events = limit.max_events.saturating_add(7);
            limit
        }
        fn routing(&self) -> Routing {
            Routing::Supported
        }
        fn replay_is_signed(&self, replay: &str) -> bool {
            replay == SIGNED
        }
    }

    /// Every observable answer of a provider, for one plan.
    fn answers(provider: &dyn Provider) -> Vec<(&'static str, String)> {
        let plan = RequestPlan::new("probe-model");
        let reducer = |reducer: Box<dyn StreamReducer>| format!("{:?}", reducer.finish().err());
        vec![
            ("name", provider.name().to_owned()),
            ("reasoning_source", provider.reasoning_source().to_owned()),
            (
                "build_request",
                format!("{:?}", provider.build_request(&plan).ok()),
            ),
            ("request_path", provider.request_path().to_owned()),
            (
                "completion_path",
                format!("{:?}", provider.completion_path(&plan).ok()),
            ),
            ("models_path", format!("{:?}", provider.models_path())),
            ("reducer", reducer(provider.reducer())),
            ("reducer_for", reducer(provider.reducer_for(&plan))),
            ("extra_headers", format!("{:?}", provider.extra_headers())),
            ("capabilities", format!("{:?}", provider.capabilities())),
            ("validate", format!("{:?}", provider.validate(&plan).err())),
            ("limits", format!("{:?}", provider.limits())),
            ("routing", format!("{:?}", provider.routing())),
            (
                "replay_is_signed",
                format!("{:?}", provider.replay_is_signed(SIGNED)),
            ),
        ]
    }

    /// Returns the methods `wrap` answers differently from the dialect it
    /// wraps, which is empty for a wrapper that forwards everything.
    pub fn unforwarded(
        wrap: impl FnOnce(Box<dyn Provider>) -> Box<dyn Provider>,
    ) -> Vec<&'static str> {
        let wrapped = wrap(Box::new(Probe));
        answers(&Probe)
            .into_iter()
            .zip(answers(wrapped.as_ref()))
            .filter(|((_, direct), (_, through))| direct != through)
            .map(|((method, _), _)| method)
            .collect()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Forwards everything but one method, as a wrapper might by mistake.
        struct Forgetful(Box<dyn Provider>);

        impl Provider for Forgetful {
            fn name(&self) -> &'static str {
                self.0.name()
            }
            fn reasoning_source(&self) -> &'static str {
                self.0.reasoning_source()
            }
            fn build_request(&self, plan: &RequestPlan) -> Result<serde_json::Value> {
                self.0.build_request(plan)
            }
            fn request_path(&self) -> &'static str {
                self.0.request_path()
            }
            fn completion_path(&self, plan: &RequestPlan) -> Result<String> {
                self.0.completion_path(plan)
            }
            fn models_path(&self) -> Option<&'static str> {
                self.0.models_path()
            }
            fn reducer(&self) -> Box<dyn StreamReducer> {
                self.0.reducer()
            }
            fn reducer_for(&self, plan: &RequestPlan) -> Box<dyn StreamReducer> {
                self.0.reducer_for(plan)
            }
            fn extra_headers(&self) -> Vec<(&'static str, String)> {
                self.0.extra_headers()
            }
            fn capabilities(&self) -> ProviderCapabilities {
                self.0.capabilities()
            }
            fn validate(&self, plan: &RequestPlan) -> Result<()> {
                self.0.validate(plan)
            }
            fn limits(&self) -> Limit {
                self.0.limits()
            }
            fn routing(&self) -> Routing {
                self.0.routing()
            }
        }

        #[test]
        fn a_wrapper_that_forgets_a_method_is_named() {
            assert_eq!(
                unforwarded(|inner| Box::new(Forgetful(inner))),
                vec!["replay_is_signed"]
            );
        }

        #[test]
        fn every_defaulted_method_is_detected() {
            struct Same(Box<dyn Provider>);
            impl Provider for Same {
                fn name(&self) -> &'static str {
                    "probe"
                }
                fn build_request(&self, plan: &RequestPlan) -> Result<serde_json::Value> {
                    self.0.build_request(plan)
                }
                fn request_path(&self) -> &'static str {
                    self.0.request_path()
                }
                fn reducer(&self) -> Box<dyn StreamReducer> {
                    self.0.reducer()
                }
            }
            // Every defaulted method differs from the probe's answer.
            assert_eq!(
                unforwarded(|inner| Box::new(Same(inner))),
                vec![
                    "reasoning_source",
                    "completion_path",
                    "models_path",
                    "reducer_for",
                    "extra_headers",
                    "capabilities",
                    "validate",
                    "limits",
                    "routing",
                    "replay_is_signed",
                ]
            );
        }
    }
}

#[cfg(test)]
mod routing_tests {
    use super::*;

    fn plan(order: &[&str], strict: bool) -> RequestPlan {
        RequestPlan {
            model: "test/model".to_owned(),
            instructions: String::new(),
            messages: Vec::new(),
            image_data: rune_core::SortedMap::new(),
            tools: Vec::new(),
            tool_choice: ToolChoice::Auto,
            parallel_tool_calls: false,
            effort: Effort::Auto,
            fast_mode: false,
            show_reasoning: false,
            max_output_tokens: None,
            provider_order: order.iter().map(|s| (*s).to_owned()).collect(),
            provider_strict: strict,
            compat: crate::compat::EndpointCompat::default(),
            traits: crate::compat::ModelTraits::default(),
            cache_key: None,
            conversation: None,
            reasoning_summary: true,
            sampling: crate::compat::Sampling::default(),
            origin: String::new(),
            cache_markers: MarkerPolicy::Full,
            stable_instructions_len: 0,
            output_schema: None,
        }
    }

    #[test]
    fn a_strict_order_emits_the_restrictive_form() {
        let options = provider_options(&plan(&["a", "b"], true)).expect("options");
        assert_eq!(options["only"], serde_json::json!(["a", "b"]));
        assert!(options.get("order").is_none(), "{options}");
    }

    #[test]
    fn a_preference_emits_the_order_form() {
        let options = provider_options(&plan(&["a", "b"], false)).expect("options");
        assert_eq!(options["order"], serde_json::json!(["a", "b"]));
        assert!(options.get("only").is_none(), "{options}");
    }

    #[test]
    fn an_empty_order_emits_nothing() {
        // An empty object would be sent to an endpoint that never asked for one.
        assert!(provider_options(&plan(&[], true)).is_none());
        assert!(provider_options(&plan(&[], false)).is_none());
    }

    #[test]
    fn a_well_formed_slug_passes() {
        for slug in ["anthropic", "openai/gpt-4", "deep.seek", "a-1"] {
            validate_slug(slug).unwrap_or_else(|err| panic!("`{slug}` was refused: {err}"));
        }
    }

    #[test]
    fn a_malformed_slug_is_refused() {
        for slug in [
            "",
            "Upper",
            "has space",
            "-leading",
            "trailing-",
            ".dot",
            "a_b",
        ] {
            assert!(validate_slug(slug).is_err(), "`{slug}` was accepted");
        }
    }

    #[test]
    fn an_oversized_slug_is_refused() {
        let long = "a".repeat(MAX_SLUG_BYTES + 1);
        assert!(validate_slug(&long).is_err());
    }

    #[test]
    fn a_repeated_slug_is_refused() {
        let order = vec!["a".to_owned(), "a".to_owned()];
        let err = validate_order(&order).expect_err("refused");
        assert!(err.message().contains("more than once"), "{err}");
    }

    #[test]
    fn an_empty_entry_is_refused() {
        assert!(validate_order(&[String::new()]).is_err());
    }

    #[test]
    fn an_oversized_order_is_refused() {
        let order: Vec<String> = (0..=MAX_PROVIDER_ORDER).map(|i| format!("p{i}")).collect();
        assert!(validate_order(&order).is_err());
    }

    #[test]
    fn an_empty_order_is_valid_and_clears_an_inherited_one() {
        // An empty list is how a higher layer clears a lower layer's list, so
        // it must be accepted rather than treated as a mistake.
        validate_order(&[]).expect("accepted");
    }

    #[test]
    fn a_dialect_without_routing_refuses_an_order() {
        // The compatible dialect supports it; the Anthropic one does not, and
        // must refuse rather than drop the setting.
        let plan = plan(&["a"], false);
        let anthropic = crate::anthropic::Anthropic;
        let err = anthropic.validate(&plan).expect_err("refused");
        assert!(err.message().contains("cannot express"), "{err}");
        assert!(err.hint().is_some());
    }

    #[test]
    fn a_dialect_with_routing_accepts_an_order() {
        let plan = plan(&["a", "b"], true);
        crate::chat_completions::ChatCompletions
            .validate(&plan)
            .expect("accepted");
    }

    #[test]
    fn a_dialect_without_routing_accepts_an_empty_order() {
        // Refusing an empty order would break every request on that dialect.
        let anthropic = crate::anthropic::Anthropic;
        anthropic.validate(&plan(&[], false)).expect("accepted");
    }

    #[test]
    fn a_strict_selection_without_an_order_is_refused() {
        let error = crate::chat_completions::ChatCompletions
            .validate(&plan(&[], true))
            .expect_err("a restriction needs providers");
        assert_eq!(error.field(), Some("provider_strict"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal dialect used to prove the trait is implementable outside this
    /// crate, which is the property that lets a third party add one.
    struct FakeDialect;

    struct FakeReducer {
        finished: bool,
    }

    impl StreamReducer for FakeReducer {
        fn apply(
            &mut self,
            payload: Option<&str>,
            out: &mut Vec<crate::stream::ProviderEvent>,
        ) -> Result<()> {
            match payload {
                Some("done") => {
                    self.finished = true;
                    out.push(crate::stream::ProviderEvent::Finish {
                        reason: crate::stream::FinishReason::Stop,
                    });
                    Ok(())
                }
                Some(text) => {
                    out.push(crate::stream::ProviderEvent::TextDelta {
                        delta: text.to_owned(),
                    });
                    Ok(())
                }
                None => Ok(()),
            }
        }

        fn is_finished(&self) -> bool {
            self.finished
        }

        fn usage(&self) -> crate::stream::Usage {
            crate::stream::Usage::default()
        }

        fn finish(&self) -> Result<crate::stream::FinishReason> {
            if self.finished {
                Ok(crate::stream::FinishReason::Stop)
            } else {
                Err(crate::stream::incomplete_stream())
            }
        }
    }

    impl Provider for FakeDialect {
        fn name(&self) -> &'static str {
            "fake"
        }

        fn build_request(&self, plan: &RequestPlan) -> Result<serde_json::Value> {
            Ok(serde_json::json!({ "model": plan.model }))
        }

        fn request_path(&self) -> &'static str {
            "/v1/fake"
        }

        fn reducer(&self) -> Box<dyn StreamReducer> {
            Box::new(FakeReducer { finished: false })
        }
    }

    #[test]
    fn the_trait_is_object_safe() {
        let providers: Vec<Box<dyn Provider>> = vec![Box::new(FakeDialect)];
        assert_eq!(providers.len(), 1);
    }

    #[test]
    fn a_dialect_rejects_a_plan_without_a_model() {
        let dialect = FakeDialect;
        let plan = RequestPlan::new("");
        let err = dialect.validate(&plan).expect_err("rejected");
        assert_eq!(err.code(), ErrorCode::MissingField);
    }

    #[test]
    fn a_dialect_validates_the_history_it_receives() {
        let dialect = FakeDialect;
        let mut plan = RequestPlan::new("m");
        plan.messages = vec![
            Message::system("one"),
            Message::user("hi"),
            Message::system("late"),
        ];
        let err = dialect.validate(&plan).expect_err("rejected");
        assert_eq!(err.detail().invariant.as_deref(), Some("system_first"));
    }

    #[test]
    fn a_dialect_rejects_a_duplicate_tool_advertisement() {
        let dialect = FakeDialect;
        let mut plan = RequestPlan::new("m");
        let spec = ToolSpec {
            name: "read_file".to_owned(),
            description: "d".to_owned(),
            input_schema: serde_json::json!({ "type": "object" }),
        };
        plan.tools = vec![spec.clone(), spec];
        assert!(dialect.validate(&plan).is_err());
    }

    #[test]
    fn built_in_diagnostics_match_expressible_effort_and_speed_selections() {
        let dialects: Vec<Box<dyn Provider>> = vec![
            Box::new(crate::anthropic::Anthropic),
            Box::new(crate::chat_completions::ChatCompletions),
            Box::new(crate::responses::Responses),
            Box::new(crate::gemini::Gemini),
        ];
        for dialect in dialects {
            let capabilities = dialect.capabilities();
            assert!(capabilities.images);
            assert_ne!(capabilities.tool_streaming, ToolStreaming::Unsupported);
            for effort in ALL_EFFORTS {
                let mut plan = RequestPlan::new("fixture");
                plan.effort = *effort;
                let accepted = capabilities.efforts.contains(effort);
                assert_eq!(
                    dialect.validate(&plan).is_ok(),
                    accepted,
                    "{}: {effort}",
                    dialect.name()
                );
                if accepted {
                    dialect.build_request(&plan).expect("expressible effort");
                }
            }
            let mut plan = RequestPlan::new("fixture");
            plan.fast_mode = true;
            assert_eq!(
                dialect.validate(&plan).is_ok(),
                capabilities.fast_mode,
                "{}",
                dialect.name()
            );
            if capabilities.fast_mode {
                assert_eq!(
                    dialect.build_request(&plan).expect("fast mode")["service_tier"],
                    "priority"
                );
            }
        }
    }

    #[test]
    fn an_undeclared_image_capability_is_rejected() {
        let mut plan = RequestPlan::new("fixture");
        let mut message = Message::user("describe");
        message.parts.push(ContentPart::Image {
            image: crate::message::ImageRef {
                id: 1,
                media_type: "image/png".to_owned(),
                encoded_bytes: 4,
            },
        });
        plan.messages.push(message);
        let error = FakeDialect.validate(&plan).expect_err("images unsupported");
        assert_eq!(error.code(), ErrorCode::Unsupported);
        assert!(error.message().contains("images"));
    }

    #[test]
    fn a_truncated_stream_is_an_error_not_a_success() {
        let mut reducer = FakeReducer { finished: false };
        let mut events = Vec::new();
        reducer.apply(Some("hello"), &mut events).expect("apply");
        assert_eq!(events.len(), 1);

        let err = reducer.finish().expect_err("truncated");
        assert_eq!(err.code(), ErrorCode::IncompleteStream);
    }

    #[test]
    fn a_completed_stream_reports_its_reason() {
        let mut reducer = FakeReducer { finished: false };
        let mut events = Vec::new();
        reducer.apply(Some("done"), &mut events).expect("apply");
        assert!(reducer.is_finished());
        assert_eq!(
            reducer.finish().expect("finished"),
            crate::stream::FinishReason::Stop
        );
    }

    #[test]
    fn default_headers_and_limits_are_empty_and_bounded() {
        let dialect = FakeDialect;
        assert!(dialect.extra_headers().is_empty());
        assert_eq!(dialect.limits().max_events, Limit::default().max_events);
    }

    #[test]
    fn tool_choice_renders_the_shared_spelling() {
        assert_eq!(ToolChoice::Auto.as_str(), "auto");
        assert_eq!(ToolChoice::None.as_str(), "none");
        assert_eq!(ToolChoice::Required.as_str(), "required");
    }

    #[test]
    fn summarizing_a_plan_omits_the_conversation() {
        let mut plan = RequestPlan::new("m");
        plan.instructions = "long instructions".to_owned();
        plan.messages = vec![Message::user("secret text")];
        let summary = summarize_plan(&plan);
        let rendered = summary.to_string();
        assert!(!rendered.contains("secret text"));
        assert_eq!(summary["messages"], 1);
        assert_eq!(summary["instructions_bytes"], 17);
    }
}

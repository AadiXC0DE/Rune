//! Token accounting and context budgets.
//!
//! The estimate drives the compaction trigger. It is the provider's reported
//! input for the latest request, plus an estimate for whatever was added since;
//! with no report yet the whole request is estimated. See [`text_tokens`].

use rune_core::SortedMap;
use rune_core::budget::{Budget, BudgetSet, LimitName};
use rune_core::error::{ErrorCode, Result, RuneError};

use rune_net::message::{ContentPart, Role};
use rune_net::provider::{Provider, RequestPlan};
use serde::{Deserialize, Serialize};

/// Divisor applied to a byte count to estimate tokens.
///
/// Four bytes per token is the long-standing working figure for English text and
/// source code in the byte-pair vocabularies the current models use. It applies
/// to whatever the provider has not yet counted.
pub const DEFAULT_BYTES_PER_TOKEN: u64 = 4;

/// Tokens charged for one image, whatever its encoded size.
pub const IMAGE_TOKENS: u64 = 1_500;

/// The size of one built request, measured the way the estimate needs it.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Measure {
    /// Serialized body bytes, minus the base64 bytes of attached images.
    pub text_bytes: u64,
    /// The tokens those are estimated at.
    pub text_tokens: u64,
    /// Image parts in the request.
    pub images: u64,
}

/// Reported input of one completed request, kept to anchor the next estimate.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Anchor {
    /// Dialect name (`Provider::name`) and model the request went to.
    pub dialect: String,
    pub model: String,
    /// Input tokens the provider reported, cached parts included.
    pub input_tokens: u64,
    /// The measure of that request.
    pub measure: Measure,
}

/// Most bytes of a request one token can be expected to cover.
///
/// Prose and code run at three to five bytes a token. A count that leaves each
/// token with more than this is not the size of the request: some servers
/// report only the part they had not cached, or a constant.
const MOST_BYTES_PER_TOKEN: u64 = 12;

/// Requests below this many bytes are too small to judge a count by.
const JUDGED_BYTES: u64 = 16 * 1024;

impl Anchor {
    /// Returns false when the reported count cannot be the request's size, so
    /// trusting it would let a conversation outgrow its window unseen.
    fn is_plausible(&self) -> bool {
        self.measure.text_bytes < JUDGED_BYTES
            || self.input_tokens.saturating_mul(MOST_BYTES_PER_TOKEN) >= self.measure.text_bytes
    }
}

/// Measures a plan as the dialect would send it.
pub fn measure(dialect: &dyn Provider, plan: &RequestPlan) -> Result<Measure> {
    let body = dialect.build_request(plan)?;
    let body = serde_json::to_vec(&body)
        .map_err(|err| RuneError::new(ErrorCode::Internal, err.to_string()))?;
    Ok(measure_body(&body, plan))
}

/// Measures a plan with this serialized body.
pub(crate) fn measure_body(body: &[u8], plan: &RequestPlan) -> Measure {
    let mut measure = Measure {
        text_bytes: body.len() as u64,
        text_tokens: text_tokens(body),
        images: 0,
    };
    for part in plan.messages.iter().flat_map(|message| &message.parts) {
        if let ContentPart::Image { image } = part {
            measure.images = measure.images.saturating_add(1);
            if let Some(data) = plan.image_data.get(&image.id) {
                measure.text_bytes = measure.text_bytes.saturating_sub(data.len() as u64);
                let counted = text_tokens(data.as_bytes());
                measure.text_tokens = measure.text_tokens.saturating_sub(counted);
            }
        }
    }
    measure
}

/// Estimates the input tokens of a request.
/// Returns the estimate and whether it was anchored.
#[must_use]
pub fn estimate_input(
    now: Measure,
    anchor: Option<&Anchor>,
    dialect: &str,
    model: &str,
) -> (u64, bool) {
    if let Some(anchor) = anchor
        && anchor.dialect == dialect
        && anchor.model == model
        && now.text_bytes >= anchor.measure.text_bytes
        && now.images >= anchor.measure.images
        && anchor.is_plausible()
    {
        let appended = now.text_tokens.saturating_sub(anchor.measure.text_tokens);
        // Where the provider counted more than was estimated it will again.
        let known = anchor.measure.text_tokens.max(1);
        let appended = u128::from(appended)
            .saturating_mul(u128::from(
                anchor.input_tokens.clamp(known, known.saturating_mul(2)),
            ))
            .div_ceil(u128::from(known));
        let appended = u64::try_from(appended).unwrap_or(u64::MAX);
        let images = now
            .images
            .saturating_sub(anchor.measure.images)
            .saturating_mul(IMAGE_TOKENS);
        return (
            anchor
                .input_tokens
                .saturating_add(appended)
                .saturating_add(images),
            true,
        );
    }
    (
        now.text_tokens
            .saturating_add(now.images.saturating_mul(IMAGE_TOKENS)),
        false,
    )
}

/// An estimate of the tokens a request will occupy.
///
/// Carries the capacity it is measured against, so a decision about what to do
/// is a method on the estimate rather than a function taking two loosely related
/// numbers. That removes a way for the caller to measure one capacity and gate
/// on another.
#[derive(Clone, Copy, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct Estimate {
    /// Serialized request size in bytes.
    pub serialized_bytes: u64,
    /// Estimated input tokens.
    pub input_tokens: u64,
    /// Output tokens reserved for the response.
    pub output_tokens: u64,
    /// Usable input capacity for this model.
    pub capacity: u64,
    /// The longest answer the request asks for, zero when it names none.
    pub asked_output: u64,
    /// Whether the estimate was anchored on provider-reported usage.
    pub calibrated: bool,
}

impl Estimate {
    /// Builds an estimate for a request.
    #[must_use]
    pub fn new(serialized_bytes: u64, input_tokens: u64, capacity: u64) -> Self {
        Self {
            serialized_bytes,
            input_tokens,
            output_tokens: 0,
            capacity,
            asked_output: 0,
            calibrated: false,
        }
    }

    /// Records the output reserve.
    #[must_use]
    pub const fn with_output_reserve(mut self, tokens: u64) -> Self {
        self.output_tokens = tokens;
        self
    }

    /// Returns the total the request occupies.
    #[must_use]
    pub const fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    /// Returns the fraction of the capacity the request occupies, as a percent.
    ///
    /// Saturates at one hundred so a request far over capacity reports as full
    /// rather than wrapping.
    #[must_use]
    pub fn used_percent(&self) -> u8 {
        if self.capacity == 0 {
            return 100;
        }
        let scaled = u128::from(self.total_tokens()).saturating_mul(100);
        let percent = scaled.checked_div(u128::from(self.capacity)).unwrap_or(0);
        u8::try_from(percent.min(100)).unwrap_or(100)
    }

    /// Returns the tokens still available.
    #[must_use]
    pub const fn remaining(&self) -> u64 {
        self.capacity.saturating_sub(self.total_tokens())
    }
}

/// Estimates tokens from a byte count, rounding up.
#[must_use]
pub fn estimate_tokens(bytes: u64) -> u64 {
    bytes.div_ceil(DEFAULT_BYTES_PER_TOKEN)
}

/// Estimates the tokens of a text by what it is made of.
///
/// Four bytes a token holds for prose. A table of numbers has less than one and a half:
/// models read up to three digits at a time, and most signs on their own. So those are
/// counted, and the larger of the two is taken.
#[must_use]
pub fn text_tokens(text: &[u8]) -> u64 {
    let mut tokens = 0_u64;
    let (mut digits, mut letters) = (0_u64, 0_u64);
    for byte in text {
        if byte.is_ascii_digit() {
            // One for each three of a row of digits.
            tokens = tokens.saturating_add(u64::from(digits % 3 == 0));
            digits = digits.saturating_add(1);
            letters = 0;
            continue;
        }
        digits = 0;
        if byte.is_ascii_alphabetic() || !byte.is_ascii() {
            // One for each word, and more for a long one.
            tokens = tokens.saturating_add(u64::from(letters % 6 == 0));
            letters = letters.saturating_add(1);
        } else {
            letters = 0;
            tokens = tokens.saturating_add(u64::from(!byte.is_ascii_whitespace()));
        }
    }
    tokens.max(estimate_tokens(text.len() as u64))
}

/// Tokens an answer is given room for at least, unless that is a quarter of the window.
const LEAST_OUTPUT: u64 = 4_096;

/// The part of the output a request asks for that has to be kept free: what an answer
/// takes, and not all it could take. With 32,000 tokens held back a message of 70,000
/// had no place in a window of 100,000.
#[must_use]
pub fn needed_output(window: u64, asked: u64) -> u64 {
    asked.min((window / 16).max(LEAST_OUTPUT.min(window / 4)))
}

/// The usable input capacity for a model.
///
/// Output reserve is subtracted because a request that fills the entire context
/// leaves no room for the response, which the endpoint rejects.
#[must_use]
pub fn usable_input_tokens(context_window: u64, max_output_tokens: u64) -> u64 {
    context_window.saturating_sub(max_output_tokens)
}

/// What to do about capacity.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapacityDecision {
    /// The request fits with room to spare.
    Fits,
    /// The request fits but is close to the trigger, so compaction should be
    /// prepared before the next request is built.
    Approaching,
    /// The request is over the trigger and must be compacted first.
    Compact,
    /// The request cannot fit even after compaction, which means the retained
    /// tail is itself too large.
    OverCapacity,
}

impl CapacityDecision {
    /// Returns the wire representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fits => "fits",
            Self::Approaching => "approaching",
            Self::Compact => "compact",
            Self::OverCapacity => "over_capacity",
        }
    }

    /// Returns true when the request may be sent without compaction.
    #[must_use]
    pub const fn may_send(self) -> bool {
        matches!(self, Self::Fits | Self::Approaching)
    }
}

/// Percentage points below the ceiling at which the caller is warned.
const APPROACHING_BAND_PERCENT: u64 = 10;

/// Share of the window held back, and the floor the reserve grows toward.
pub const RESERVE_PERCENT: u64 = 15;
pub const RESERVE_FLOOR: u64 = 16_000;

/// Share of the window the floor may take while it grows toward
/// [`RESERVE_FLOOR`]. Phasing the floor in keeps the ceiling rising with the
/// window: a fixed floor from one window size up dropped the ceiling of a
/// 32,000-token window to half, below a slightly smaller window's.
const RESERVE_FLOOR_PERCENT: u64 = 25;

/// The window the ceiling is computed from: the model's window, capped by
/// `context_cap_tokens` unless that is zero.
#[must_use]
pub fn effective_window(window: u64, limits: &BudgetSet) -> u64 {
    match limits.get(LimitName::ContextCapTokens) {
        Budget::Bounded(cap) if cap > 0 => window.min(cap),
        _ => window,
    }
}

/// The input-token level at which compaction is required, or `None` for an unknown window.
///
/// An explicitly configured `compaction_trigger_percent` replaces the reserve.
#[must_use]
pub fn ceiling(window: u64, limits: &BudgetSet) -> Option<u64> {
    if window == 0 {
        return None;
    }
    let effective = effective_window(window, limits);
    if limits.source(LimitName::CompactionTriggerPercent).is_some() {
        return Some(effective.saturating_mul(u64::from(trigger_percent(limits))) / 100);
    }
    let floor = RESERVE_FLOOR.min(effective.saturating_mul(RESERVE_FLOOR_PERCENT) / 100);
    let reserve = (effective.saturating_mul(RESERVE_PERCENT) / 100).max(floor);
    Some(effective.saturating_sub(reserve))
}

/// The percent of usable input at which a request is compacted.
#[must_use]
pub fn trigger_percent(limits: &BudgetSet) -> u8 {
    u8::try_from(
        limits
            .get_usize(LimitName::CompactionTriggerPercent)
            .min(99),
    )
    .unwrap_or(80)
}

/// Decides what to do about the current capacity.
///
/// Compaction is required once the input reaches `ceiling` (see [`ceiling`]),
/// or when the input and the output reserve together exceed the capacity. The
/// approaching band sits ten percentage points of capacity below the ceiling,
/// which gives the caller one request of warning before compaction is required.
/// `estimate` measures the full request; `retained_estimate` measures the request
/// after removing the planned prefix, including any fixed request overhead. If
/// no prefix can be removed, pass the full estimate as the retained estimate.
#[must_use]
pub fn decide_capacity(
    estimate: &Estimate,
    retained_estimate: &Estimate,
    ceiling: u64,
) -> CapacityDecision {
    let band = estimate.capacity.saturating_mul(APPROACHING_BAND_PERCENT) / 100;

    if retained_estimate.total_tokens() > estimate.capacity {
        // Only the retained request proves that removing the prefix cannot help.
        CapacityDecision::OverCapacity
    } else if estimate.total_tokens() > estimate.capacity || estimate.input_tokens >= ceiling {
        CapacityDecision::Compact
    } else if estimate.input_tokens.saturating_add(band) >= ceiling {
        CapacityDecision::Approaching
    } else {
        CapacityDecision::Fits
    }
}

/// A running record of usage for one session.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub struct UsageTotals {
    /// Input tokens reported.
    pub input_tokens: Option<u64>,
    /// Output tokens reported.
    pub output_tokens: Option<u64>,
    /// Cache read tokens reported.
    pub cache_read_tokens: Option<u64>,
    /// Cache write tokens reported.
    pub cache_write_tokens: Option<u64>,
    /// Reasoning tokens reported.
    pub reasoning_tokens: Option<u64>,
    /// Requests that contributed.
    pub requests: u64,
}

impl UsageTotals {
    /// Folds one report into the totals.
    ///
    /// A count the provider did not report leaves the running total unchanged
    /// rather than resetting it, and a reported zero is added as zero. The
    /// difference between absent and zero is preserved exactly.
    pub fn observe(&mut self, usage: &rune_net::stream::Usage) {
        self.input_tokens = add(self.input_tokens, usage.input_tokens);
        self.output_tokens = add(self.output_tokens, usage.output_tokens);
        self.cache_read_tokens = add(self.cache_read_tokens, usage.cache_read_tokens);
        self.cache_write_tokens = add(self.cache_write_tokens, usage.cache_write_tokens);
        self.reasoning_tokens = add(self.reasoning_tokens, usage.reasoning_tokens);
        self.requests = self.requests.saturating_add(1);
    }

    /// Returns the total tokens across every reported category.
    #[must_use]
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens
            .unwrap_or(0)
            .saturating_add(self.output_tokens.unwrap_or(0))
    }

    /// Returns true when no report has been folded in.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.requests == 0
    }
}

/// Bytes of the instruction sections, recorded once when a host builds them.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct InstructionSizes {
    /// The base system prompt and the tool guidance.
    pub base: usize,
    /// The skill catalog.
    pub skill_catalog: usize,
    /// Project instruction files.
    pub project: usize,
    /// The repository map.
    pub map: usize,
}

/// The parts a [`ContextBreakdown`] reports.
pub const CONTEXT_PARTS: [&str; 11] = [
    "base_prompt",
    "tool_schemas",
    "skill_catalog",
    "project_instructions",
    "repository_map",
    "user_messages",
    "assistant_text",
    "reasoning",
    "tool_results",
    "checkpoint",
    "other",
];

/// Where the estimated tokens of one request go.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ContextBreakdown {
    /// The estimated input tokens of the request.
    pub total_tokens: u64,
    /// Whether the estimate was anchored on provider-reported usage.
    pub anchored: bool,
    /// The input-token level at which compaction is required, when the window is known.
    pub ceiling_tokens: Option<u64>,
    /// Tokens left under the ceiling, when the window is known.
    pub free_tokens: Option<u64>,
    /// Tokens by part; every key is present, zero when empty.
    pub parts: SortedMap<&'static str, u64>,
    /// Tool result tokens by tool name.
    pub tool_results: SortedMap<String, u64>,
}

/// Bytes and images counted under one part.
#[derive(Clone, Copy, Default)]
struct Share {
    bytes: u64,
    images: u64,
}

/// Reports the estimated tokens of each part of a request.
///
/// Text tokens are shared out by bytes and each image costs [`IMAGE_TOKENS`]
/// in the part that holds it, so the parts always sum to the estimate. Bytes
/// nothing else claims, such as framing and the environment line, are `other`.
pub fn context_breakdown(
    dialect: &dyn Provider,
    plan: &RequestPlan,
    sizes: InstructionSizes,
    anchor: Option<&Anchor>,
    ceiling: Option<u64>,
) -> Result<ContextBreakdown> {
    let now = measure(dialect, plan)?;
    let (total, anchored) = estimate_input(now, anchor, dialect.name(), &plan.model);

    let mut parts: SortedMap<&'static str, Share> =
        CONTEXT_PARTS.map(|key| (key, Share::default())).into();
    let mut tools: SortedMap<String, Share> = SortedMap::new();
    let mut add = |key: &'static str, bytes: u64, images: u64| {
        let share = parts.entry(key).or_default();
        share.bytes = share.bytes.saturating_add(bytes);
        share.images = share.images.saturating_add(images);
    };
    add("base_prompt", sizes.base as u64, 0);
    add("skill_catalog", sizes.skill_catalog as u64, 0);
    add("project_instructions", sizes.project as u64, 0);
    add("repository_map", sizes.map as u64, 0);
    for spec in &plan.tools {
        let bytes = serde_json::to_vec(spec)
            .map_err(|err| RuneError::new(ErrorCode::Internal, err.to_string()))?
            .len() as u64;
        add("tool_schemas", bytes, 0);
    }
    for message in &plan.messages {
        let text_part = match message.role {
            Role::System => "other",
            Role::Assistant => "assistant_text",
            Role::User
                if message
                    .parts
                    .first()
                    .and_then(ContentPart::as_text)
                    .is_some_and(|text| text.starts_with(CHECKPOINT_TAG)) =>
            {
                "checkpoint"
            }
            Role::User | Role::Tool => "user_messages",
        };
        // A stored replay is what the dialect sends in place of the reasoning parts.
        let replayed = message.role == Role::Assistant && message.replay.is_some();
        if replayed {
            add(
                "reasoning",
                message.replay.as_ref().map_or(0, String::len) as u64,
                0,
            );
        }
        let mut result_tool: Option<&str> = None;
        for part in &message.parts {
            match part {
                // System messages are framing, counted in `other` by difference.
                ContentPart::Text { .. } if message.role == Role::System => {}
                ContentPart::Text { text } => add(text_part, text.len() as u64, 0),
                ContentPart::Reasoning { text } if !replayed => {
                    add("reasoning", text.len() as u64, 0);
                }
                ContentPart::Reasoning { .. } => {}
                ContentPart::ToolCall {
                    name, arguments, ..
                } => add(
                    "assistant_text",
                    name.len().saturating_add(arguments.len()) as u64,
                    0,
                ),
                ContentPart::ToolResult { name, content, .. } => {
                    let share = tools.entry(name.clone()).or_default();
                    share.bytes = share.bytes.saturating_add(content.len() as u64);
                    result_tool = Some(name);
                }
                ContentPart::Image { .. } => match result_tool {
                    Some(name) => {
                        let share = tools.entry(name.to_owned()).or_default();
                        share.images = share.images.saturating_add(1);
                    }
                    None => add(text_part, 0, 1),
                },
            }
        }
    }
    let counted = parts
        .values()
        .chain(tools.values())
        .fold(0_u64, |sum, share| sum.saturating_add(share.bytes));
    let other_bytes = now.text_bytes.saturating_sub(counted);
    if let Some(share) = parts.get_mut("other") {
        share.bytes = other_bytes;
    }

    let mut remaining = total;
    let mut take = |tokens: u64| {
        let tokens = tokens.min(remaining);
        remaining = remaining.saturating_sub(tokens);
        tokens
    };
    let image_tokens = |share: &Share| share.images.saturating_mul(IMAGE_TOKENS);
    let images_total = parts
        .values()
        .chain(tools.values())
        .fold(0_u64, |sum, share| sum.saturating_add(image_tokens(share)));
    let text_tokens = total.saturating_sub(images_total);
    let denominator = counted.saturating_add(other_bytes);
    let text_share = |bytes: u64| -> u64 {
        let share = u128::from(text_tokens)
            .saturating_mul(u128::from(bytes))
            .checked_div(u128::from(denominator))
            .unwrap_or(0);
        u64::try_from(share).unwrap_or(u64::MAX)
    };

    let mut tool_results = SortedMap::new();
    let mut results_sum = 0_u64;
    for (name, share) in &tools {
        let tokens = take(text_share(share.bytes).saturating_add(image_tokens(share)));
        results_sum = results_sum.saturating_add(tokens);
        tool_results.insert(name.clone(), tokens);
    }
    let mut report: SortedMap<&'static str, u64> = SortedMap::new();
    for (key, share) in &parts {
        let tokens = match *key {
            "tool_results" => results_sum,
            "other" => 0,
            _ => take(text_share(share.bytes).saturating_add(image_tokens(share))),
        };
        report.insert(*key, tokens);
    }
    // The other part takes its share and every rounding remainder.
    report.insert("other", remaining);

    Ok(ContextBreakdown {
        total_tokens: total,
        anchored,
        ceiling_tokens: ceiling,
        free_tokens: ceiling.map(|ceiling| ceiling.saturating_sub(total)),
        parts: report,
        tool_results,
    })
}

/// The tag that opens a checkpoint message.
const CHECKPOINT_TAG: &str = "<conversation-checkpoint>";

/// Adds a reported count to a running total, preserving absence.
fn add(total: Option<u64>, reported: Option<u64>) -> Option<u64> {
    match (total, reported) {
        (Some(total), Some(reported)) => Some(total.saturating_add(reported)),
        (Some(total), None) => Some(total),
        (None, Some(reported)) => Some(reported),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn anchor(input_tokens: u64, text_bytes: u64) -> Anchor {
        Anchor {
            dialect: "chat_completions".to_owned(),
            model: "model-a".to_owned(),
            input_tokens,
            measure: Measure {
                text_bytes,
                text_tokens: text_bytes.div_ceil(4),
                images: 0,
            },
        }
    }

    fn call_id(raw: &str) -> rune_core::id::ToolCallId {
        rune_core::id::ToolCallId::new(raw).expect("id")
    }

    fn result(id: &str, name: &str, content: &str) -> ContentPart {
        ContentPart::ToolResult {
            id: call_id(id),
            name: name.to_owned(),
            content: content.to_owned(),
            is_error: false,
        }
    }

    fn tool_message(parts: Vec<ContentPart>) -> rune_net::message::Message {
        rune_net::message::Message {
            role: Role::Tool,
            parts,
            replay: None,
            origin: None,
            effort: None,
        }
    }

    /// A plan with instructions, a tool, a user message, a call and its result.
    fn sample_plan() -> RequestPlan {
        let mut plan = RequestPlan::new("model-a");
        plan.instructions = format!("{}\n\n{}", "b".repeat(400), "p".repeat(1_200));
        plan.tools = vec![rune_core::tool::ToolSpec {
            name: "read_file".to_owned(),
            description: "Reads a file.".to_owned(),
            input_schema: serde_json::json!({"type": "object"}),
        }];
        plan.messages = vec![
            rune_net::message::Message::user("fix the failing test"),
            rune_net::message::Message::assistant(vec![
                ContentPart::Text {
                    text: "Reading it.".to_owned(),
                },
                ContentPart::ToolCall {
                    id: call_id("call-1"),
                    name: "read_file".to_owned(),
                    arguments: r#"{"path":"src/lib.rs"}"#.to_owned(),
                },
            ]),
            tool_message(vec![result("call-1", "read_file", &"x".repeat(8_000))]),
        ];
        plan
    }

    fn sample_sizes() -> InstructionSizes {
        InstructionSizes {
            base: 400,
            skill_catalog: 0,
            project: 1_200,
            map: 0,
        }
    }

    fn sum(breakdown: &ContextBreakdown) -> u64 {
        breakdown.parts.values().sum()
    }

    #[test]
    fn the_parts_sum_to_the_total() {
        let provider = rune_net::chat_completions::ChatCompletions;
        let plan = sample_plan();
        let breakdown =
            context_breakdown(&provider, &plan, sample_sizes(), None, Some(100_000)).expect("ok");
        assert_eq!(breakdown.parts.len(), CONTEXT_PARTS.len());
        assert_eq!(sum(&breakdown), breakdown.total_tokens);
        assert!(!breakdown.anchored);
        assert!(breakdown.parts["base_prompt"] > 0, "{breakdown:?}");
        assert!(breakdown.parts["project_instructions"] > breakdown.parts["base_prompt"]);
        assert!(breakdown.parts["tool_schemas"] > 0);
        assert!(breakdown.parts["user_messages"] > 0);
        assert!(breakdown.parts["assistant_text"] > 0);
        assert_eq!(breakdown.parts["checkpoint"], 0);
        assert_eq!(
            breakdown.free_tokens,
            Some(100_000 - breakdown.total_tokens)
        );

        // An anchored total that no byte count explains still sums exactly.
        let measured = measure(&provider, &plan).expect("measure");
        let anchor = Anchor {
            dialect: provider.name().to_owned(),
            model: "model-a".to_owned(),
            input_tokens: 4_321,
            measure: measured,
        };
        let anchored =
            context_breakdown(&provider, &plan, sample_sizes(), Some(&anchor), None).expect("ok");
        assert!(anchored.anchored);
        assert_eq!(anchored.total_tokens, 4_321);
        assert_eq!(sum(&anchored), 4_321);
    }

    #[test]
    fn a_checkpoint_is_counted_apart() {
        let provider = rune_net::chat_completions::ChatCompletions;
        let mut plan = sample_plan();
        plan.messages.insert(
            0,
            rune_net::message::Message::user(format!(
                "<conversation-checkpoint>\n{}\n</conversation-checkpoint>",
                "s".repeat(6_000)
            )),
        );
        let breakdown =
            context_breakdown(&provider, &plan, sample_sizes(), None, None).expect("ok");
        assert!(
            breakdown.parts["checkpoint"] > breakdown.parts["user_messages"] * 10,
            "{breakdown:?}"
        );
        assert_eq!(sum(&breakdown), breakdown.total_tokens);
    }

    #[test]
    fn tool_results_are_split_by_tool() {
        let provider = rune_net::chat_completions::ChatCompletions;
        let mut plan = sample_plan();
        plan.messages.push(tool_message(vec![result(
            "call-2",
            "bash",
            &"y".repeat(2_000),
        )]));
        let breakdown =
            context_breakdown(&provider, &plan, sample_sizes(), None, None).expect("ok");
        let read = breakdown.tool_results["read_file"];
        let bash = breakdown.tool_results["bash"];
        assert!(read > bash * 3, "{breakdown:?}");
        assert!(bash > 0);
        assert_eq!(breakdown.parts["tool_results"], read + bash);
        assert_eq!(sum(&breakdown), breakdown.total_tokens);
    }

    #[test]
    fn an_unknown_window_has_no_free_space() {
        let provider = rune_net::chat_completions::ChatCompletions;
        let breakdown =
            context_breakdown(&provider, &sample_plan(), sample_sizes(), None, None).expect("ok");
        assert_eq!(breakdown.ceiling_tokens, None);
        assert_eq!(breakdown.free_tokens, None);
        let json = serde_json::to_value(&breakdown).expect("json");
        assert!(json["ceiling_tokens"].is_null());
        assert!(json["free_tokens"].is_null());
        let full = context_breakdown(&provider, &sample_plan(), sample_sizes(), None, Some(10))
            .expect("ok");
        assert_eq!(full.free_tokens, Some(0));
    }

    #[test]
    fn an_image_counts_in_the_part_that_holds_it() {
        let provider = rune_net::chat_completions::ChatCompletions;
        let mut plan = sample_plan();
        let image = ContentPart::Image {
            image: rune_net::message::ImageRef {
                id: 7,
                media_type: "image/png".to_owned(),
                encoded_bytes: 300_000,
            },
        };
        plan.messages.push(tool_message(vec![
            result("call-2", "screenshot", "captured"),
            image.clone(),
        ]));
        plan.messages
            .push(rune_net::message::Message::user_parts(vec![image]));
        plan.image_data.insert(7, "A".repeat(400_000).into());
        let breakdown =
            context_breakdown(&provider, &plan, sample_sizes(), None, None).expect("ok");
        assert!(
            breakdown.tool_results["screenshot"] >= IMAGE_TOKENS,
            "{breakdown:?}"
        );
        assert!(breakdown.parts["user_messages"] >= IMAGE_TOKENS);
        assert!(breakdown.parts["other"] < IMAGE_TOKENS);
        assert_eq!(sum(&breakdown), breakdown.total_tokens);
    }

    #[test]
    fn estimates_round_up() {
        assert_eq!(estimate_tokens(5), 2);
        assert_eq!(estimate_tokens(0), 0);
    }

    #[test]
    fn numbers_and_signs_count_for_more_than_prose() {
        let prose = "The dump holds what each meter had counted when it was read at night. ";
        assert_eq!(text_tokens(prose.repeat(40).as_bytes()), 40 * 70 / 4);
        // A provider counted 82,000 tokens in 113,000 bytes of these.
        let table = "2026-03-01T00:00:00Z;NV-07AE2D;005787.937;kWh;OK;2a99d7185dda\n";
        let table = table.repeat(1_825);
        let counted = text_tokens(table.as_bytes());
        assert!((65_000..82_000).contains(&counted), "{counted}");
        // Where one proved to be denser still, what is added is taken to be so too.
        let anchor = anchor(1_500, 4_000);
        let now = Measure {
            text_bytes: 8_000,
            text_tokens: 2_000,
            images: 0,
        };
        let (estimate, _) = estimate_input(now, Some(&anchor), "chat_completions", "model-a");
        assert_eq!(estimate, 3_000);
    }

    #[test]
    fn an_anchor_adds_the_bytes_appended_since_it() {
        let anchor = anchor(1_000, 4_000);
        let now = Measure {
            text_bytes: 4_401,
            text_tokens: 1_101,
            images: 0,
        };
        assert_eq!(
            estimate_input(now, Some(&anchor), "chat_completions", "model-a"),
            (1_101, true)
        );
    }

    #[test]
    fn an_anchor_from_another_model_is_ignored() {
        let anchor = anchor(1_000, 4_000);
        let now = Measure {
            text_bytes: 4_401,
            text_tokens: 1_101,
            images: 0,
        };
        assert_eq!(
            estimate_input(now, Some(&anchor), "chat_completions", "model-b"),
            (1_101, false)
        );
        assert_eq!(
            estimate_input(now, Some(&anchor), "anthropic", "model-a"),
            (1_101, false)
        );
    }

    #[test]
    fn a_count_too_small_for_its_request_is_not_an_anchor() {
        let now = Measure {
            text_bytes: 400_400,
            text_tokens: 100_100,
            images: 0,
        };
        let estimate = |reported| {
            let anchor = anchor(reported, 400_000);
            estimate_input(now, Some(&anchor), "chat_completions", "model-a")
        };
        // A constant, or only the part that was not cached.
        assert_eq!(estimate(100), (100_100, false));
        assert_eq!(estimate(20_000), (100_100, false));
        // Dense text is still counted as the provider counts it.
        assert_eq!(estimate(40_000), (40_100, true));
    }

    #[test]
    fn a_request_smaller_than_its_anchor_is_estimated_from_bytes() {
        let anchor = anchor(5_000, 4_000);
        let now = Measure {
            text_bytes: 3_999,
            text_tokens: 1_000,
            images: 0,
        };
        assert_eq!(
            estimate_input(now, Some(&anchor), "chat_completions", "model-a"),
            (1_000, false)
        );
    }

    #[test]
    fn images_count_a_fixed_amount_whatever_their_size() {
        let provider = rune_net::chat_completions::ChatCompletions;
        let mut plan = RequestPlan::new("model-a");
        plan.messages = vec![rune_net::message::Message::user_parts(vec![
            ContentPart::Text {
                text: "what is in this picture".to_owned(),
            },
            ContentPart::Image {
                image: rune_net::message::ImageRef {
                    id: 7,
                    media_type: "image/png".to_owned(),
                    encoded_bytes: 300_000,
                },
            },
        ])];
        plan.image_data.insert(7, "A".repeat(400_000).into());
        let measured = measure(&provider, &plan).expect("measure");
        assert_eq!(measured.images, 1);
        assert!(measured.text_bytes < 2_000, "{measured:?}");
        let (tokens, anchored) = estimate_input(measured, None, provider.name(), "model-a");
        assert!(!anchored);
        assert!(tokens < IMAGE_TOKENS + 500, "{tokens}");
    }

    #[test]
    fn usable_input_subtracts_the_output_reserve() {
        assert_eq!(usable_input_tokens(200_000, 8192), 191_808);
    }

    #[test]
    fn usable_input_never_underflows() {
        assert_eq!(usable_input_tokens(1000, 8192), 0);
        assert_eq!(usable_input_tokens(0, 0), 0);
    }

    #[test]
    fn a_percentage_is_computed_against_capacity() {
        let estimate = Estimate::new(400, 50, 1000).with_output_reserve(50);
        assert_eq!(estimate.used_percent(), 10);
        let full = Estimate::new(400, 50, 100).with_output_reserve(50);
        assert_eq!(full.used_percent(), 100);
    }

    #[test]
    fn a_percentage_saturates_rather_than_wrapping() {
        let estimate = Estimate::new(0, u64::MAX, 100);
        assert_eq!(estimate.used_percent(), 100);
    }

    #[test]
    fn a_zero_capacity_reports_full() {
        let estimate = Estimate::default();
        assert_eq!(estimate.used_percent(), 100);
    }

    #[test]
    fn remaining_capacity_never_underflows() {
        let estimate = Estimate::new(0, 10, 100);
        assert_eq!(estimate.remaining(), 90);
        let over = Estimate::new(0, 500, 100);
        assert_eq!(over.remaining(), 0);
    }

    #[test]
    fn capacity_below_the_trigger_fits() {
        let ceiling = 800;
        let estimate = Estimate::new(0, 10, 1000);
        assert_eq!(
            decide_capacity(&estimate, &estimate, ceiling),
            CapacityDecision::Fits
        );
    }

    #[test]
    fn capacity_near_the_trigger_warns_before_compacting() {
        let ceiling = 800;
        // Seventy-five percent of capacity is within ten points of a ceiling at
        // eighty, so it is inside the approaching band and still sendable.
        let estimate = Estimate::new(0, 750, 1000);
        assert_eq!(
            decide_capacity(&estimate, &estimate, ceiling),
            CapacityDecision::Approaching
        );
    }

    #[test]
    fn capacity_at_the_trigger_requires_compaction() {
        let ceiling = 800;
        let estimate = Estimate::new(0, 800, 1000);
        assert_eq!(
            decide_capacity(&estimate, &estimate, ceiling),
            CapacityDecision::Compact
        );
    }

    #[test]
    fn capacity_over_the_total_is_reported_as_such() {
        let ceiling = 800;
        let estimate = Estimate::new(0, 1200, 1000);
        assert_eq!(
            decide_capacity(&estimate, &estimate, ceiling),
            CapacityDecision::OverCapacity
        );
    }

    #[test]
    fn full_history_over_capacity_is_compactable_when_the_retained_request_fits() {
        let ceiling = 800;
        let full = Estimate::new(8000, 2000, 1000);
        let retained = Estimate::new(400, 100, 1000);
        assert_eq!(
            decide_capacity(&full, &retained, ceiling),
            CapacityDecision::Compact
        );
    }

    #[test]
    fn retained_capacity_includes_the_output_reserve_and_allows_an_exact_fit() {
        let ceiling = 800;
        let full = Estimate::new(8000, 2000, 1000).with_output_reserve(100);
        let retained = Estimate::new(3600, 900, 1000).with_output_reserve(100);
        assert_eq!(
            decide_capacity(&full, &retained, ceiling),
            CapacityDecision::Compact
        );
        let too_large = retained.with_output_reserve(101);
        assert_eq!(
            decide_capacity(&full, &too_large, ceiling),
            CapacityDecision::OverCapacity
        );
    }

    #[test]
    fn the_trigger_can_be_tuned_without_a_rebuild() {
        let mut limits = BudgetSet::new();
        limits
            .set(
                LimitName::CompactionTriggerPercent,
                Budget::Bounded(50),
                rune_core::config::Layer::User,
            )
            .expect("set");
        let estimate = Estimate::new(0, 600, 1000);
        let ceiling = ceiling(1000, &limits).expect("ceiling");
        assert_eq!(
            decide_capacity(&estimate, &estimate, ceiling),
            CapacityDecision::Compact
        );
    }

    /// A limit set with one limit set in the user file.
    fn with_limit(name: LimitName, value: u64) -> BudgetSet {
        let mut limits = BudgetSet::new();
        limits
            .set(name, Budget::Bounded(value), rune_core::config::Layer::User)
            .expect("set");
        limits
    }

    #[test]
    fn the_ceiling_reserves_fifteen_percent_or_a_phased_floor() {
        let limits = BudgetSet::new();
        assert_eq!(ceiling(200_000, &limits), Some(170_000));
        assert_eq!(ceiling(128_000, &limits), Some(108_800));
        // The floor takes a quarter of a small window, up to 16,000 tokens.
        assert_eq!(ceiling(100_000, &limits), Some(84_000));
        assert_eq!(ceiling(64_000, &limits), Some(48_000));
        assert_eq!(ceiling(32_000, &limits), Some(24_000));
        assert_eq!(ceiling(16_000, &limits), Some(12_000));
        assert_eq!(ceiling(1_000_000, &limits), Some(217_600));
        let uncapped = with_limit(LimitName::ContextCapTokens, 0);
        assert_eq!(ceiling(1_000_000, &uncapped), Some(850_000));
        assert_eq!(effective_window(1_000_000, &limits), 256_000);
        assert_eq!(effective_window(1_000_000, &uncapped), 1_000_000);
    }

    #[test]
    fn the_ceiling_never_falls_as_the_window_grows() {
        let limits = BudgetSet::new();
        let mut previous = 0;
        for window in (1_000..=300_000).step_by(250) {
            let current = ceiling(window, &limits).expect("ceiling");
            assert!(
                current >= previous,
                "a {window}-token window has ceiling {current}, below {previous}"
            );
            previous = current;
        }
    }

    #[test]
    fn an_explicit_percent_replaces_the_reserve() {
        let limits = with_limit(LimitName::CompactionTriggerPercent, 80);
        assert_eq!(ceiling(128_000, &limits), Some(102_400));
    }

    #[test]
    fn an_unknown_window_has_no_ceiling() {
        assert_eq!(ceiling(0, &BudgetSet::new()), None);
        let limits = with_limit(LimitName::CompactionTriggerPercent, 80);
        assert_eq!(ceiling(0, &limits), None);
    }

    #[test]
    fn capacity_decisions_have_distinct_names() {
        let all = [
            CapacityDecision::Fits,
            CapacityDecision::Approaching,
            CapacityDecision::Compact,
            CapacityDecision::OverCapacity,
        ];
        let mut seen = std::collections::HashSet::new();
        for decision in all {
            assert!(seen.insert(decision.as_str()), "duplicate {decision:?}");
        }
    }

    #[test]
    fn only_fitting_and_approaching_may_send_without_compaction() {
        assert!(CapacityDecision::Fits.may_send());
        assert!(CapacityDecision::Approaching.may_send());
        assert!(!CapacityDecision::Compact.may_send());
        assert!(!CapacityDecision::OverCapacity.may_send());
    }

    #[test]
    fn usage_totals_accumulate_reported_counts() {
        let mut totals = UsageTotals::default();
        assert!(totals.is_empty());

        totals.observe(&rune_net::stream::Usage {
            input_tokens: Some(100),
            output_tokens: Some(20),
            ..rune_net::stream::Usage::default()
        });
        totals.observe(&rune_net::stream::Usage {
            input_tokens: Some(50),
            output_tokens: Some(10),
            ..rune_net::stream::Usage::default()
        });

        assert_eq!(totals.input_tokens, Some(150));
        assert_eq!(totals.output_tokens, Some(30));
        assert_eq!(totals.requests, 2);
        assert_eq!(totals.total_tokens(), 180);
    }

    #[test]
    fn an_unreported_count_stays_absent_across_reports() {
        let mut totals = UsageTotals::default();
        totals.observe(&rune_net::stream::Usage {
            input_tokens: Some(10),
            ..rune_net::stream::Usage::default()
        });
        totals.observe(&rune_net::stream::Usage {
            input_tokens: Some(10),
            ..rune_net::stream::Usage::default()
        });
        assert_eq!(totals.output_tokens, None);
        assert_eq!(totals.reasoning_tokens, None);
    }

    #[test]
    fn a_reported_zero_is_accumulated_as_zero() {
        let mut totals = UsageTotals::default();
        totals.observe(&rune_net::stream::Usage {
            input_tokens: Some(0),
            ..rune_net::stream::Usage::default()
        });
        // The distinction between absent and zero is a contract, so a reported
        // zero must not become absent.
        assert_eq!(totals.input_tokens, Some(0));
    }

    #[test]
    fn a_count_first_reported_late_is_still_captured() {
        let mut totals = UsageTotals::default();
        totals.observe(&rune_net::stream::Usage::default());
        assert_eq!(totals.cache_read_tokens, None);
        totals.observe(&rune_net::stream::Usage {
            cache_read_tokens: Some(5),
            ..rune_net::stream::Usage::default()
        });
        assert_eq!(totals.cache_read_tokens, Some(5));
    }

    #[test]
    fn usage_totals_round_trip_through_json() {
        let mut totals = UsageTotals::default();
        totals.observe(&rune_net::stream::Usage {
            input_tokens: Some(1),
            ..rune_net::stream::Usage::default()
        });
        let json = serde_json::to_string(&totals).expect("serialize");
        let parsed: UsageTotals = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(parsed, totals);
    }
}

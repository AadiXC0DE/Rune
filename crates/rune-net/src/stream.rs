//! Normalized stream events.
//!
//! Providers differ in framing, field names, and how they report termination.
//! They agree on nothing except that this enum is the only currency the agent
//! loop consumes, so a dialect quirk cannot reach the rest of the system.

use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::id::ToolCallId;
use serde::{Deserialize, Serialize};

/// Why the model stopped.
///
/// Normalized across dialects. A dialect maps its own terminal label onto one of
/// these. A label it does not recognize arrives after a complete answer, so it
/// is read as a natural stop, while a stream that ends without any label is
/// still incomplete.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    /// The model finished naturally.
    Stop,
    /// The model wants tools run.
    ToolCalls,
    /// The response hit the output token limit.
    MaxTokens,
    /// A content filter stopped the response.
    ContentFilter,
    /// The turn reached its model-step limit.
    MaxModelTurns,
    /// The model declined.
    Refused,
    /// The turn was cancelled.
    Cancelled,
    /// The provider reported an error in the stream.
    ProviderError,
}

impl FinishReason {
    /// Returns the wire representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::ToolCalls => "tool_calls",
            Self::MaxTokens => "max_tokens",
            Self::ContentFilter => "content_filter",
            Self::MaxModelTurns => "max_model_turns",
            Self::Refused => "refused",
            Self::Cancelled => "cancelled",
            Self::ProviderError => "provider_error",
        }
    }

    /// Returns true when the turn completed and can be answered.
    #[must_use]
    pub const fn is_success(self) -> bool {
        matches!(self, Self::Stop | Self::ToolCalls)
    }
}

/// Token counts reported by a provider.
///
/// Every field is optional because the distinction between "not reported" and
/// "reported as zero" is part of the product contract. An unreported count is
/// absent; a reported zero stays zero.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub struct Usage {
    /// Input tokens for the whole prompt, including any read from or written
    /// to a prompt cache. The two cache counts are parts of this one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    /// Output tokens.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    /// Tokens read from a prompt cache.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    /// Tokens written to a prompt cache.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    /// Reasoning tokens, counted separately where the provider does so.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    /// What the gateway says it charged, in millionths of a dollar, where its
    /// documentation says it reports that.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billed_micros: Option<u64>,
    /// What this cost, in millionths of a dollar, each request priced by its own
    /// size. Set by whoever sent the request and knows its price; never written
    /// down with the counts, which are the provider's.
    #[serde(skip)]
    pub priced_micros: Option<u64>,
    /// Whether these are the counts of several requests. Some prices rise with
    /// the size of a request, which a sum no longer tells.
    #[serde(skip)]
    pub summed: bool,
    /// Whether the request was answered in fast mode, which has a price of its own.
    #[serde(skip)]
    pub fast: bool,
}

impl Usage {
    /// Returns true when no count was reported.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.input_tokens.is_none()
            && self.output_tokens.is_none()
            && self.cache_read_tokens.is_none()
            && self.cache_write_tokens.is_none()
            && self.reasoning_tokens.is_none()
            && self.billed_micros.is_none()
            && self.priced_micros.is_none()
    }

    /// Combines two reports by taking the larger value per field.
    ///
    /// Streaming providers may restate running totals. Taking the larger value
    /// is correct for a monotonic counter and avoids double counting. It is
    /// only correct within one response: separate requests are summed.
    #[must_use]
    pub fn merge_max(self, other: Self) -> Self {
        fn max(a: Option<u64>, b: Option<u64>) -> Option<u64> {
            match (a, b) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (Some(a), None) | (None, Some(a)) => Some(a),
                (None, None) => None,
            }
        }
        Self {
            input_tokens: max(self.input_tokens, other.input_tokens),
            output_tokens: max(self.output_tokens, other.output_tokens),
            cache_read_tokens: max(self.cache_read_tokens, other.cache_read_tokens),
            cache_write_tokens: max(self.cache_write_tokens, other.cache_write_tokens),
            reasoning_tokens: max(self.reasoning_tokens, other.reasoning_tokens),
            billed_micros: max(self.billed_micros, other.billed_micros),
            priced_micros: max(self.priced_micros, other.priced_micros),
            summed: self.summed || other.summed,
            fast: self.fast || other.fast,
        }
    }

    /// Combines the reports of two separate requests by adding each field.
    ///
    /// Every request is billed on its own, so a turn of several steps costs the
    /// sum of them. A count neither side reported stays absent. An amount is kept
    /// only while every request has one: part of a sum is no sum.
    #[must_use]
    pub fn merge_sum(self, other: Self) -> Self {
        fn sum(a: Option<u64>, b: Option<u64>) -> Option<u64> {
            match (a, b) {
                (Some(a), Some(b)) => Some(a.saturating_add(b)),
                (Some(a), None) | (None, Some(a)) => Some(a),
                (None, None) => None,
            }
        }
        let amount = |one: Option<u64>, two: Option<u64>| match (one, two) {
            (Some(one), Some(two)) => Some(one.saturating_add(two)),
            (one, None) if other.is_empty() => one,
            (None, two) if self.is_empty() => two,
            _ => None,
        };
        Self {
            input_tokens: sum(self.input_tokens, other.input_tokens),
            output_tokens: sum(self.output_tokens, other.output_tokens),
            cache_read_tokens: sum(self.cache_read_tokens, other.cache_read_tokens),
            cache_write_tokens: sum(self.cache_write_tokens, other.cache_write_tokens),
            reasoning_tokens: sum(self.reasoning_tokens, other.reasoning_tokens),
            billed_micros: amount(self.billed_micros, other.billed_micros),
            priced_micros: amount(self.priced_micros, other.priced_micros),
            summed: self.summed || other.summed || !(self.is_empty() || other.is_empty()),
            fast: self.fast || other.fast,
        }
    }
}

/// One event from a model stream.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ProviderEvent {
    /// Text to append to the answer.
    TextDelta {
        /// The appended text.
        delta: String,
    },
    /// Reasoning text to append.
    ReasoningDelta {
        /// The appended text.
        delta: String,
    },
    /// A tool call has begun. Arguments arrive in subsequent deltas.
    ToolCallStart {
        /// Identifier assigned by the model.
        id: ToolCallId,
        /// Tool name.
        name: String,
    },
    /// A fragment of a tool call's arguments.
    ToolCallDelta {
        /// Identifier of the call being extended.
        id: ToolCallId,
        /// Appended fragment.
        delta: String,
    },
    /// A tool call's arguments are complete.
    ToolCallEnd {
        /// Identifier of the completed call.
        id: ToolCallId,
        /// Complete arguments as a JSON string.
        arguments: String,
    },
    /// Token counts reported mid-stream.
    Usage(Usage),
    /// Opaque provider state to store with the assistant message and replay.
    Replay {
        /// The state, exactly as the provider produced it.
        state: String,
    },
    /// The stream finished.
    Finish {
        /// Normalized stop reason.
        reason: FinishReason,
    },
}

/// Byte and count limits applied to one stream.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Limit {
    /// Largest single event payload.
    pub max_event_bytes: usize,
    /// Largest total payload across the stream.
    pub max_total_bytes: usize,
    /// Largest number of events.
    pub max_events: usize,
    /// Largest number of tool calls.
    pub max_tool_calls: usize,
    /// Largest accumulated arguments for one tool call.
    pub max_tool_arguments_bytes: usize,
    /// Largest accumulated assistant content.
    pub max_content_bytes: usize,
}

impl Default for Limit {
    fn default() -> Self {
        Self {
            max_event_bytes: 1024 * 1024,
            max_total_bytes: 32 * 1024 * 1024,
            max_events: 100_000,
            max_tool_calls: 128,
            max_tool_arguments_bytes: 1024 * 1024,
            max_content_bytes: 8 * 1024 * 1024,
        }
    }
}

impl Limit {
    /// Rejects a frame that exceeds the per-event bound.
    pub fn check_event(&self, bytes: usize) -> Result<()> {
        if bytes > self.max_event_bytes {
            return Err(RuneError::too_large(
                "stream.event",
                bytes,
                self.max_event_bytes,
            ));
        }
        Ok(())
    }

    /// Rejects a stream that has grown past its total bound.
    pub fn check_total(&self, bytes: usize) -> Result<()> {
        if bytes > self.max_total_bytes {
            return Err(RuneError::too_large(
                "stream.total",
                bytes,
                self.max_total_bytes,
            ));
        }
        Ok(())
    }

    /// Rejects a stream with too many events.
    pub fn check_events(&self, count: usize) -> Result<()> {
        if count > self.max_events {
            return Err(RuneError::too_many(
                "stream.events",
                count,
                self.max_events,
                "events",
            ));
        }
        Ok(())
    }

    /// Rejects a stream with too many tool calls.
    pub fn check_tool_calls(&self, count: usize) -> Result<()> {
        if count > self.max_tool_calls {
            return Err(RuneError::too_many(
                "stream.tool_calls",
                count,
                self.max_tool_calls,
                "tool calls",
            ));
        }
        Ok(())
    }
}

/// A dialect reducer: parsed frames in, normalized events out.
///
/// Implementations are stateful. A frame that violates the dialect returns an
/// error, and a reducer that has already produced a terminal event rejects
/// further input rather than emitting a second finish.
pub trait StreamReducer {
    /// Feeds one decoded frame payload.
    ///
    /// A payload of `None` means the stream ended, which is how a missing
    /// terminal event is detected.
    fn apply(&mut self, payload: Option<&str>, out: &mut Vec<ProviderEvent>) -> Result<()>;

    /// Returns true once a terminal event has been emitted.
    fn is_finished(&self) -> bool;

    /// Accumulated token usage.
    fn usage(&self) -> Usage;

    /// Opaque provider state to store with the assistant message.
    fn replay(&self) -> Option<String> {
        None
    }

    /// What the provider named as the reason, when it declined on policy grounds
    /// and gave one.
    fn refusal(&self) -> Option<String> {
        None
    }

    /// Checks that the stream ended cleanly.
    ///
    /// Called after the transport reports end of stream. A reducer that never
    /// saw a terminal event must fail here, because a truncated stream must
    /// never yield a success with partial arguments.
    fn finish(&self) -> Result<FinishReason>;

    /// Closes what can be kept from a stream that was cut.
    ///
    /// Called with the events so far when the transport fails mid-stream, so
    /// a call whose arguments are already whole can still run.
    fn salvage(&mut self, _out: &mut Vec<ProviderEvent>) {}
}

/// Builds the error used when a stream ends without a terminal event.
#[must_use]
pub fn incomplete_stream() -> RuneError {
    RuneError::new(
        ErrorCode::IncompleteStream,
        "the response stream ended without a completion event",
    )
    .with_hint("the connection may have dropped; retry the request")
}

/// Builds the error used when a frame violates the dialect.
#[must_use]
pub fn protocol_violation(detail: impl Into<String>) -> RuneError {
    RuneError::new(ErrorCode::ProtocolViolation, detail)
}

/// The invariant that marks an answer the model spoiled itself.
pub(crate) const SPOILED: &str = "spoiled_answer";

/// Builds the error for an answer that ended and cannot be used, such as a call that is no
/// JSON, or that broke off for a reason nobody knows. Asking again may help, but not for
/// long.
#[must_use]
pub(crate) fn spoiled(message: impl Into<String>) -> RuneError {
    RuneError::new(ErrorCode::RequestRejected, message).with_invariant(SPOILED)
}

/// Names a provider gives a transient failure, matched within its error type.
const TRANSIENT_FAILURES: &[&str] = &[
    "overloaded",
    "rate_limit",
    "api_error",
    "server_error",
    "internal",
    "unavailable",
    "timeout",
    "upstream",
    "gateway",
    "stream_error",
    "aborted",
    "connection",
];

/// Names a provider gives a request that fails the same way when it is sent again.
const LASTING_FAILURES: &[&str] = &[
    "invalid",
    "bad_request",
    "not_found",
    "unsupported",
    "not_supported",
    "auth",
    "permission",
    "forbidden",
    "billing",
    "payment",
    "too_large",
    "too_long",
    "context",
    "length",
];

/// Builds the error for a failure the provider reported inside a stream.
///
/// The endpoint had taken the request when it began to answer, so what goes wrong after
/// that is transient and reported as a rejection the transport retries, whatever a
/// gateway calls it. Only a failure that is named for the request itself, or carries a
/// status that says so, fails the same way when repeated and is reported as an invalid
/// request, except a context overflow, which is reported so that overflow recovery sees
/// it.
#[must_use]
pub fn stream_failure(error: &serde_json::Value, fallback: &str) -> RuneError {
    let message = error
        .get("message")
        .and_then(serde_json::Value::as_str)
        .or_else(|| error.as_str())
        .unwrap_or(fallback);
    let code = ["code", "type"]
        .iter()
        .find_map(|key| error.get(*key).and_then(serde_json::Value::as_str));
    if let Some((kind, hint)) = code.and_then(crate::chatgpt::meaning) {
        return crate::error::NetError::new(kind, message)
            .with_provider_code(code.unwrap_or_default())
            .with_hint(hint)
            .to_rune_error();
    }
    // Read first: a limit that is used up is often named as a rate limit too.
    if let Some(limit) = crate::error::limit_in_stream(error, code, message) {
        return limit.to_rune_error();
    }
    let transient = is_transient_failure(error);
    if transient == Some(true) {
        return RuneError::new(ErrorCode::RequestRejected, message.to_owned());
    }
    if crate::error::is_overflow(None, code, message) {
        return RuneError::new(ErrorCode::TooLarge, message.to_owned())
            .with_provider_code("context_overflow");
    }
    if crate::error::is_policy(&format!("{} {message}", code.unwrap_or_default())) {
        return crate::error::NetError::new(crate::FailureKind::ContentFiltered, message)
            .with_hint(crate::error::refusal_hint(error))
            .to_rune_error();
    }
    if transient == Some(false) {
        return RuneError::new(ErrorCode::InvalidField, message.to_owned());
    }
    // It may be a break, or a model that does not fit into memory and never will.
    spoiled(message)
}

/// The names in a map of content filters that stopped something, as
/// `{"violence": {"filtered": true}}`.
pub(crate) fn filtered(filters: &serde_json::Value) -> Option<String> {
    let names: Vec<String> = filters
        .as_object()?
        .iter()
        .filter(|(_, filter)| {
            filter.get("filtered").and_then(serde_json::Value::as_bool) == Some(true)
        })
        .map(|(name, _)| name.replace('_', " "))
        .collect();
    (!names.is_empty()).then(|| names.join(", "))
}

/// Whether a reported failure names a transient condition, or one of the request itself.
/// `None` when it names neither.
///
/// Endpoints put the name under `type`, `code`, or `status`, and some give an
/// HTTP status there instead, so every one of them is read.
fn is_transient_failure(error: &serde_json::Value) -> Option<bool> {
    let of_status = |status: u64| match status {
        408 | 409 | 425 | 429 | 499 | 500..600 => Some(true),
        400..500 => Some(false),
        _ => None,
    };
    let told: Vec<bool> = ["type", "code", "status"]
        .iter()
        .filter_map(|key| error.get(*key))
        .filter_map(|value| match value {
            serde_json::Value::Number(number) => number.as_u64().and_then(of_status),
            serde_json::Value::String(name) => {
                let lower = name.to_ascii_lowercase();
                let named = |names: &[&str]| names.iter().any(|name| lower.contains(name));
                if let Ok(status) = lower.parse() {
                    of_status(status)
                } else if named(TRANSIENT_FAILURES) {
                    Some(true)
                } else {
                    named(LASTING_FAILURES).then_some(false)
                }
            }
            _ => None,
        })
        .collect();
    if told.contains(&true) {
        Some(true)
    } else {
        told.first().copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_breaks_off_in_an_answer_is_asked_for_again_unless_the_request_is_at_fault() {
        use crate::error::{FailureKind, NetError};
        use serde_json::json;
        let kind = |error: &serde_json::Value| NetError::from(stream_failure(error, "x")).kind();
        for error in [
            json!({"type": "upstream_error", "message": "m"}),
            json!({"code": "bad_gateway"}),
            json!({"code": "stream_error"}),
            json!({"type": "aborted"}),
            json!({"code": 502}),
            json!({"code": 499, "type": "weird"}),
        ] {
            assert_eq!(kind(&error), FailureKind::ProviderError, "{error}");
        }
        // What names nothing may last, so it is not tried for long.
        for error in [
            json!({"message": "Connection closed."}),
            json!({"message": "model requires more system memory than is available"}),
            json!(null),
        ] {
            assert_eq!(kind(&error), FailureKind::SpoiledAnswer, "{error}");
        }
        for error in [
            json!({"type": "invalid_request_error", "message": "m"}),
            json!({"code": 400, "message": "m"}),
            json!({"code": "model_not_found"}),
            json!({"type": "authentication_error"}),
        ] {
            assert_eq!(kind(&error), FailureKind::InvalidRequest, "{error}");
        }
        let spoiled = NetError::from(spoiled("no JSON"));
        assert_eq!(spoiled.kind(), FailureKind::SpoiledAnswer);
        assert!(spoiled.is_retryable());
    }

    #[test]
    fn finish_reasons_have_distinct_names() {
        let all = [
            FinishReason::Stop,
            FinishReason::ToolCalls,
            FinishReason::MaxTokens,
            FinishReason::ContentFilter,
            FinishReason::MaxModelTurns,
            FinishReason::Refused,
            FinishReason::Cancelled,
            FinishReason::ProviderError,
        ];
        let mut seen = std::collections::HashSet::new();
        for reason in all {
            assert!(seen.insert(reason.as_str()), "duplicate {reason:?}");
        }
    }

    #[test]
    fn only_stop_and_tool_calls_are_successes() {
        assert!(FinishReason::Stop.is_success());
        assert!(FinishReason::ToolCalls.is_success());
        for reason in [
            FinishReason::MaxTokens,
            FinishReason::ContentFilter,
            FinishReason::Cancelled,
            FinishReason::ProviderError,
            FinishReason::Refused,
            FinishReason::MaxModelTurns,
        ] {
            assert!(!reason.is_success(), "{reason:?} should not be a success");
        }
    }

    #[test]
    fn unreported_counts_stay_absent() {
        let usage = Usage::default();
        assert!(usage.is_empty());
        let json = serde_json::to_value(usage).expect("serialize");
        assert_eq!(json, serde_json::json!({}));
    }

    #[test]
    fn a_reported_zero_is_not_absent() {
        let usage = Usage {
            input_tokens: Some(0),
            ..Usage::default()
        };
        assert!(!usage.is_empty());
        let json = serde_json::to_value(usage).expect("serialize");
        assert_eq!(json["input_tokens"], 0);
        assert!(json.get("output_tokens").is_none());
    }

    #[test]
    fn merging_usage_takes_the_larger_count() {
        let first = Usage {
            input_tokens: Some(100),
            output_tokens: Some(10),
            ..Usage::default()
        };
        let second = Usage {
            input_tokens: Some(150),
            output_tokens: Some(5),
            ..Usage::default()
        };
        let merged = first.merge_max(second);
        assert_eq!(merged.input_tokens, Some(150));
        assert_eq!(merged.output_tokens, Some(10));
    }

    #[test]
    fn a_limit_named_inside_a_stream_is_not_taken_for_a_short_one() {
        let limit = stream_failure(
            &serde_json::json!({"type": "rate_limit_error", "message": "Usage limit reached"}),
            "failed",
        );
        assert!(crate::error::is_limit(&limit), "{limit}");
        assert_eq!(limit.message(), "Usage limit reached");
        let short = stream_failure(
            &serde_json::json!({"type": "rate_limit_error", "message": "Slow down"}),
            "failed",
        );
        assert_eq!(short.code(), ErrorCode::RequestRejected);
    }

    #[test]
    fn a_charge_is_summed_only_while_every_request_reported_one() {
        let billed = |micros| Usage {
            input_tokens: Some(10),
            billed_micros: micros,
            ..Usage::default()
        };
        let both = billed(Some(3)).merge_sum(billed(Some(4)));
        assert_eq!(both.billed_micros, Some(7));
        assert_eq!(both.merge_sum(billed(None)).billed_micros, None);
        // The empty total a sum starts from is not a request.
        let started = Usage::default().merge_sum(billed(Some(3)));
        assert_eq!(started.billed_micros, Some(3));
        assert_eq!(started.merge_sum(Usage::default()).billed_micros, Some(3));
        assert_eq!(
            billed(Some(3)).merge_max(billed(Some(3))).billed_micros,
            Some(3)
        );
    }

    #[test]
    fn a_sum_knows_it_is_one_and_is_not_written_down() {
        let request = Usage {
            input_tokens: Some(10),
            priced_micros: Some(4),
            ..Usage::default()
        };
        // An empty total and a response without counts add no request.
        let alone = Usage::default().merge_sum(request);
        assert!(!alone.merge_sum(Usage::default()).summed);
        assert!(!request.merge_max(request).summed);
        let two = alone.merge_sum(request);
        assert!(two.summed);
        assert_eq!(two.priced_micros, Some(8));
        let unpriced = Usage {
            priced_micros: None,
            ..request
        };
        assert_eq!(two.merge_sum(unpriced).priced_micros, None);
        assert_eq!(
            serde_json::to_string(&two).expect("written"),
            r#"{"input_tokens":20}"#
        );
    }

    #[test]
    fn merging_preserves_a_count_present_on_only_one_side() {
        let first = Usage {
            input_tokens: Some(1),
            ..Usage::default()
        };
        let second = Usage {
            reasoning_tokens: Some(7),
            ..Usage::default()
        };
        let merged = first.merge_max(second);
        assert_eq!(merged.input_tokens, Some(1));
        assert_eq!(merged.reasoning_tokens, Some(7));
    }

    #[test]
    fn summing_usage_adds_every_request() {
        let first = Usage {
            input_tokens: Some(100),
            output_tokens: Some(10),
            cache_read_tokens: Some(40),
            ..Usage::default()
        };
        let second = Usage {
            input_tokens: Some(150),
            output_tokens: Some(5),
            reasoning_tokens: Some(7),
            ..Usage::default()
        };
        let summed = first.merge_sum(second);
        assert_eq!(summed.input_tokens, Some(250));
        assert_eq!(summed.output_tokens, Some(15));
        assert_eq!(summed.cache_read_tokens, Some(40));
        assert_eq!(summed.reasoning_tokens, Some(7));
        // A count neither request reported is still absent, not zero.
        assert_eq!(summed.cache_write_tokens, None);
    }

    #[test]
    fn limits_reject_oversized_input() {
        let limit = Limit {
            max_event_bytes: 10,
            max_total_bytes: 20,
            max_events: 3,
            max_tool_calls: 1,
            ..Limit::default()
        };
        assert!(limit.check_event(10).is_ok());
        assert!(limit.check_event(11).is_err());
        assert!(limit.check_total(20).is_ok());
        assert!(limit.check_total(21).is_err());
        assert!(limit.check_events(3).is_ok());
        assert!(limit.check_events(4).is_err());
        assert!(limit.check_tool_calls(1).is_ok());
        assert!(limit.check_tool_calls(2).is_err());
    }

    #[test]
    fn limit_errors_name_the_bound() {
        let limit = Limit {
            max_event_bytes: 5,
            ..Limit::default()
        };
        let err = limit.check_event(9).expect_err("rejected");
        assert_eq!(err.code(), ErrorCode::TooLarge);
        assert_eq!(err.field(), Some("stream.event"));
    }

    #[test]
    fn incomplete_stream_names_the_remedy() {
        let err = incomplete_stream();
        assert_eq!(err.code(), ErrorCode::IncompleteStream);
        assert!(err.detail().hint.is_some());
    }

    #[test]
    fn a_transient_stream_failure_is_retried() {
        for error in [
            serde_json::json!({ "type": "overloaded_error", "message": "Overloaded" }),
            serde_json::json!({ "type": "api_error", "message": "Internal server error" }),
            serde_json::json!({ "type": "rate_limit_error", "message": "slow down" }),
            serde_json::json!({ "code": "server_error", "message": "try again" }),
            serde_json::json!({ "code": 502, "message": "Provider disconnected" }),
            serde_json::json!({ "code": 503, "status": "UNAVAILABLE", "message": "busy" }),
        ] {
            let err = crate::error::NetError::from(stream_failure(&error, "failed"));
            assert!(err.is_retryable(), "{error} was not retried");
            assert_eq!(err.kind(), crate::error::FailureKind::ProviderError);
        }
    }

    #[test]
    fn a_refused_stream_request_is_not_retried() {
        for error in [
            serde_json::json!({ "type": "invalid_request_error", "message": "bad field" }),
            serde_json::json!({ "code": "invalid_prompt", "message": "refused" }),
            serde_json::json!({ "code": 400, "message": "bad" }),
        ] {
            let err = crate::error::NetError::from(stream_failure(&error, "failed"));
            assert!(!err.is_retryable(), "{error} was retried");
            assert_eq!(err.kind(), crate::error::FailureKind::InvalidRequest);
        }
    }

    #[test]
    fn an_overflow_reported_in_the_stream_is_an_overflow() {
        let frame: serde_json::Value =
            serde_json::from_str(r#"{"type":"error","error":{"message":"prompt is too long"}}"#)
                .expect("frame");
        let failure = stream_failure(&frame["error"], "failed");
        assert_eq!(failure.code(), ErrorCode::TooLarge);
        let err = crate::error::NetError::from(failure);
        assert_eq!(err.kind(), crate::error::FailureKind::ContextTooLong);
        assert!(!err.is_retryable());
    }

    #[test]
    fn a_stream_failure_keeps_the_provider_explanation() {
        let explained = stream_failure(&serde_json::json!({ "message": "why" }), "fallback");
        assert_eq!(explained.message(), "why");
        let bare = stream_failure(&serde_json::json!("plain text"), "fallback");
        assert_eq!(bare.message(), "plain text");
        let silent = stream_failure(&serde_json::Value::Null, "fallback");
        assert_eq!(silent.message(), "fallback");
    }
}

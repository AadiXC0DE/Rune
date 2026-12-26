//! Transport and provider error taxonomy.
//!
//! Distinct from the workspace error type because a caller needs to decide
//! whether to retry, and that decision depends on the failure kind rather than
//! on the message.

use rune_core::error::{ErrorCode, RuneError};
use serde::{Deserialize, Serialize};
use std::result::Result as StdResult;

/// Why a provider request failed.
///
/// The agent loop decides whether to retry from this value and nothing else, so
/// a new dialect maps its failures onto these kinds rather than inventing its
/// own vocabulary.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    /// The request was malformed. Retrying cannot help.
    InvalidRequest,
    /// The credential is missing, rejected, or insufficient.
    Unauthorized,
    /// The account is out of credit or quota.
    QuotaExceeded,
    /// The plan or billing behind the key is not active. The key is fine.
    PlanInactive,
    /// The endpoint rate limited the request.
    RateLimited,
    /// The model identifier is unknown to the endpoint.
    ModelNotFound,
    /// The endpoint has the model, and this key or plan may not use it.
    ModelNotAllowed,
    /// The context is longer than the model accepts.
    ContextTooLong,
    /// The endpoint is temporarily unavailable.
    Unavailable,
    /// The request timed out.
    Timeout,
    /// The connection failed.
    Network,
    /// No route to the endpoint: its host name did not resolve or the network
    /// is down. Retried on a time budget of its own, since an outage says
    /// nothing about the request.
    Unreachable,
    /// The response could not be decoded.
    Decode,
    /// The stream ended before a terminal event.
    IncompleteStream,
    /// A frame violated the dialect.
    ProtocolViolation,
    /// The provider reported an error in the stream.
    ProviderError,
    /// The model ended its answer with something that cannot be used.
    SpoiledAnswer,
    /// The provider blocked the request on policy grounds.
    ContentFiltered,
    /// Local policy forbids the request, such as when offline mode is enabled.
    PolicyDenied,
    /// The request was cancelled.
    Cancelled,
}

impl FailureKind {
    /// Returns the wire representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::Unauthorized => "unauthorized",
            Self::QuotaExceeded => "quota_exceeded",
            Self::PlanInactive => "plan_inactive",
            Self::RateLimited => "rate_limited",
            Self::ModelNotFound => "model_not_found",
            Self::ModelNotAllowed => "model_not_allowed",
            Self::ContextTooLong => "context_too_long",
            Self::Unavailable => "unavailable",
            Self::Timeout => "timeout",
            Self::Network => "network",
            Self::Unreachable => "unreachable",
            Self::Decode => "decode",
            Self::IncompleteStream => "incomplete_stream",
            Self::ProtocolViolation => "protocol_violation",
            Self::ProviderError => "provider_error",
            Self::SpoiledAnswer => "spoiled_answer",
            Self::ContentFiltered => "content_filtered",
            Self::PolicyDenied => "policy_denied",
            Self::Cancelled => "cancelled",
        }
    }

    /// Returns true when repeating the identical request could succeed.
    ///
    /// A cancellation, policy refusal, and malformed request are not retryable.
    /// A rate limit is retryable only after the endpoint's own delay, which the
    /// caller applies.
    #[must_use]
    pub const fn is_retryable(self) -> bool {
        matches!(
            self,
            Self::RateLimited
                | Self::Unavailable
                | Self::Timeout
                | Self::Network
                | Self::Unreachable
                | Self::IncompleteStream
                | Self::ProviderError
                | Self::SpoiledAnswer
        )
    }

    /// Returns true when the failure is attributable to the request, not the
    /// endpoint. These are surfaced to the model as a tool-visible error rather
    /// than retried.
    #[must_use]
    pub const fn is_request_fault(self) -> bool {
        matches!(
            self,
            Self::InvalidRequest
                | Self::ModelNotFound
                | Self::ModelNotAllowed
                | Self::ContextTooLong
                | Self::ContentFiltered
        )
    }

    /// Maps onto the workspace error code used in machine-readable output.
    #[must_use]
    pub const fn code(self) -> ErrorCode {
        match self {
            Self::InvalidRequest => ErrorCode::InvalidField,
            Self::Unauthorized => ErrorCode::AuthenticationRequired,
            Self::QuotaExceeded | Self::PlanInactive => ErrorCode::LimitExceeded,
            Self::RateLimited => ErrorCode::RateLimited,
            Self::ModelNotFound | Self::ModelNotAllowed => ErrorCode::NotFound,
            Self::ContextTooLong => ErrorCode::TooLarge,
            Self::Unavailable | Self::Network | Self::Unreachable | Self::Decode => {
                ErrorCode::TransportFailure
            }
            Self::Timeout => ErrorCode::Timeout,
            Self::IncompleteStream => ErrorCode::IncompleteStream,
            Self::ProtocolViolation => ErrorCode::ProtocolViolation,
            Self::ProviderError | Self::SpoiledAnswer => ErrorCode::RequestRejected,
            Self::ContentFiltered => ErrorCode::RequestRejected,
            Self::PolicyDenied => ErrorCode::PermissionDenied,
            Self::Cancelled => ErrorCode::Cancelled,
        }
    }
}

/// A provider failure.
#[derive(Clone, Debug)]
pub struct NetError {
    /// What went wrong.
    kind: FailureKind,
    /// Human-readable message, already redacted.
    message: String,
    /// HTTP status, when the failure came from a response.
    status: Option<u16>,
    /// Delay the endpoint asked for before a retry.
    retry_after_ms: Option<u64>,
    /// The endpoint's own verdict on whether a retry can succeed.
    should_retry: Option<bool>,
    /// Provider error code, when one was reported.
    provider_code: Option<String>,
    /// Repair hint.
    hint: Option<String>,
    /// The error a caller-supplied client reported, returned unchanged by
    /// [`NetError::to_rune_error`] so its code and detail survive the trip.
    source: Option<Box<RuneError>>,
    /// What a stream produced before it was cut, so the caller can keep it.
    partial: Option<Box<crate::transport::StreamOutcome>>,
    /// The overflow was read from a refusal with an empty body, not from
    /// anything the endpoint said.
    overflow_inferred: bool,
    /// What the platform said about a failed connection, where the message
    /// says it in plain words.
    platform: Option<String>,
    /// No connection was made, so the endpoint never saw the request.
    never_connected: bool,
}

impl NetError {
    /// Wraps an error from a caller-supplied client, keeping it whole.
    ///
    /// The kind is read from its code, so retries treat it like the same
    /// failure from the built-in client; any other code is not retried.
    #[must_use]
    pub fn from_rune_error(error: RuneError) -> Self {
        let kind = match error.code() {
            ErrorCode::RateLimited => FailureKind::RateLimited,
            ErrorCode::TransportFailure => FailureKind::Network,
            ErrorCode::Timeout => FailureKind::Timeout,
            ErrorCode::IncompleteStream => FailureKind::IncompleteStream,
            ErrorCode::RequestRejected => FailureKind::ProviderError,
            ErrorCode::Cancelled => FailureKind::Cancelled,
            _ => FailureKind::InvalidRequest,
        };
        Self {
            retry_after_ms: error.detail().retry_after_ms,
            ..Self::new(kind, error.message().to_owned())
        }
        .with_source(error)
    }

    /// Keeps the original error.
    fn with_source(mut self, error: RuneError) -> Self {
        self.source = Some(Box::new(error));
        self
    }
    /// Builds an error.
    #[must_use]
    pub fn new(kind: FailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            status: None,
            retry_after_ms: None,
            should_retry: None,
            provider_code: None,
            hint: None,
            source: None,
            partial: None,
            overflow_inferred: false,
            platform: None,
            never_connected: false,
        }
    }

    /// Keeps what the platform said beside a message in plain words.
    #[must_use]
    pub(crate) fn with_platform(mut self, said: impl Into<String>) -> Self {
        self.platform = Some(said.into());
        self
    }

    /// Records that no connection was made.
    #[must_use]
    pub(crate) const fn never_connected(mut self) -> Self {
        self.never_connected = true;
        self
    }

    /// The name a retry reports for this failure: that of its kind, except that
    /// whatever kept a connection from being made is `unreachable`. The kind
    /// alone decides how long it is retried.
    #[must_use]
    pub const fn retry_name(&self) -> &'static str {
        if self.never_connected {
            FailureKind::Unreachable.as_str()
        } else {
            self.kind.as_str()
        }
    }

    /// Whether the endpoint refused the key itself. A key it knows and does not
    /// allow what was asked, such as listing models, may do for everything else.
    #[must_use]
    pub fn refuses_key(&self) -> bool {
        self.kind == FailureKind::Unauthorized && self.hint() != Some(FORBIDDEN_HINT)
    }

    /// Attaches the HTTP status.
    #[must_use]
    pub const fn with_status(mut self, status: u16) -> Self {
        self.status = Some(status);
        self
    }

    /// Attaches the delay the endpoint requested.
    #[must_use]
    pub const fn with_retry_after(mut self, millis: u64) -> Self {
        self.retry_after_ms = Some(millis);
        self
    }

    /// Attaches the endpoint's verdict on whether a retry can succeed.
    #[must_use]
    pub const fn with_should_retry(mut self, should_retry: bool) -> Self {
        self.should_retry = Some(should_retry);
        self
    }

    /// Attaches the provider's own error code.
    #[must_use]
    pub fn with_provider_code(mut self, code: impl Into<String>) -> Self {
        self.provider_code = Some(code.into());
        self
    }

    /// Attaches a repair hint.
    #[must_use]
    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// Attaches what a cut stream produced before it stopped.
    #[must_use]
    pub fn with_partial(mut self, partial: crate::transport::StreamOutcome) -> Self {
        self.partial = Some(Box::new(partial));
        self
    }

    /// Returns what a cut stream produced before it stopped, when kept.
    #[must_use]
    pub fn partial(&self) -> Option<&crate::transport::StreamOutcome> {
        self.partial.as_deref()
    }

    /// Returns what went wrong.
    #[must_use]
    pub const fn kind(&self) -> FailureKind {
        self.kind
    }

    /// Whether this is an overflow only because a 400 or 413 came back with
    /// an empty body. Some endpoints refuse an overlong request that way, but
    /// so do others for unrelated faults, so the caller should believe it
    /// only for a request large enough to have overflowed.
    #[must_use]
    pub const fn overflow_is_inferred(&self) -> bool {
        self.overflow_inferred
    }

    /// Returns the message.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Returns the HTTP status, when there was one.
    #[must_use]
    pub const fn status(&self) -> Option<u16> {
        self.status
    }

    /// Returns the requested retry delay.
    #[must_use]
    pub const fn retry_after_ms(&self) -> Option<u64> {
        self.retry_after_ms
    }

    /// Returns the endpoint's verdict on whether a retry can succeed, when it
    /// gave one.
    #[must_use]
    pub const fn should_retry(&self) -> Option<bool> {
        self.should_retry
    }

    /// Returns the provider's error code.
    #[must_use]
    pub fn provider_code(&self) -> Option<&str> {
        self.provider_code.as_deref()
    }

    /// Returns true when repeating the request could succeed.
    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        self.kind.is_retryable()
    }

    /// Converts to the workspace error type, preserving the code, hint and
    /// provider metadata. Provider codes are redacted before being exposed.
    #[must_use]
    pub fn to_rune_error(&self) -> RuneError {
        if let Some(source) = &self.source {
            return (**source).clone();
        }
        let mut error = RuneError::new(self.kind.code(), self.message.clone());
        if let Some(hint) = &self.hint {
            error = error.with_hint(hint.clone());
        }
        if let Some(status) = self.status {
            error = error.with_observed(format!("http {status}"));
        } else if let Some(said) = &self.platform {
            error = error.with_observed(said.clone());
        }
        if let Some(code) = &self.provider_code {
            error = error.with_provider_code(crate::redact::redact(code));
        }
        if let Some(millis) = self.retry_after_ms {
            error = error.with_retry_after(millis);
        }
        match self.kind {
            FailureKind::ContentFiltered => error.with_invariant(REFUSED),
            FailureKind::QuotaExceeded | FailureKind::PlanInactive => as_limit(error),
            _ => error,
        }
    }

    /// Returns the repair hint, when one was attached.
    #[must_use]
    pub fn hint(&self) -> Option<&str> {
        self.hint.as_deref()
    }

    /// Maps an HTTP status and body to a failure kind.
    ///
    /// Whether the endpoint refused reasoning it wrote itself, because something
    /// before it is not what it was: the instructions, a tool or a message.
    #[must_use]
    pub fn refuses_reasoning(&self) -> bool {
        let text = self.message.to_lowercase();
        self.kind == FailureKind::InvalidRequest
            && text.contains("thinking")
            && (text.contains("bound to a different conversation")
                || text.contains("invalid `signature`"))
    }

    /// Endpoints do not agree on a machine-readable error shape, so the body's
    /// code and wording are read as well as the status, in a fixed order where
    /// the first match wins. What the endpoint said is kept in the message: it
    /// is the only party that knows which field it refused.
    #[must_use]
    pub fn classify_status(status: u16, body: &str) -> Self {
        let described = describe_body(body);
        let (code, explanation) = match &described {
            Some((code, explanation)) => (code.as_deref(), explanation.as_str()),
            None => (None, ""),
        };
        let text = format!("{explanation} {body}");
        let lower = text.to_lowercase();
        let has = |phrases: &[&str]| phrases.iter().any(|phrase| lower.contains(phrase));
        let client_error = (400..500).contains(&status);

        let (kind, hint) = if let Some((kind, hint)) = code.and_then(crate::chatgpt::meaning) {
            (kind, Some(hint))
        } else if is_overflow(Some(status), code, &text) {
            (FailureKind::ContextTooLong, Some(OVERFLOW_HINT))
        } else if status == 413 {
            (FailureKind::InvalidRequest, Some(BODY_TOO_LARGE_HINT))
        } else if client_error && has(POLICY) {
            (FailureKind::ContentFiltered, None)
        } else if client_error && has(PLAN) {
            (FailureKind::PlanInactive, Some(PLAN_HINT))
        } else if status == 402
            || (matches!(status, 400 | 401 | 403 | 429) && has(QUOTA))
            || code == Some("insufficient_quota")
        {
            (FailureKind::QuotaExceeded, Some(QUOTA_HINT))
        } else if matches!(status, 400 | 401 | 403) && has(MODEL_ACCESS) {
            (FailureKind::ModelNotAllowed, Some(MODEL_ACCESS_HINT))
        } else if matches!(status, 400 | 401 | 403) && has(NO_KEY) {
            (FailureKind::Unauthorized, Some(NO_KEY_HINT))
        } else if status == 401 || (matches!(status, 400 | 403) && has(WRONG_KEY)) {
            (FailureKind::Unauthorized, Some(AUTH_HINT))
        } else if status == 403 {
            (FailureKind::Unauthorized, Some(FORBIDDEN_HINT))
        } else if status == 429 {
            (FailureKind::RateLimited, None)
        } else if matches!(status, 408 | 504) {
            (FailureKind::Timeout, None)
        } else if matches!(status, 409 | 425 | 499)
            || status >= 500
            || status == 400 && has(FOR_NOW)
        {
            (FailureKind::Unavailable, None)
        } else if status == 404 {
            let hint = if has(&["model"]) {
                MODEL_HINT
            } else {
                NOT_FOUND_HINT
            };
            (FailureKind::ModelNotFound, Some(hint))
        } else if client_error {
            let hint = has(NO_TOOLS).then_some(NO_TOOLS_HINT);
            (FailureKind::InvalidRequest, hint)
        } else {
            (FailureKind::ProviderError, None)
        };

        let mut error =
            Self::new(kind, format!("the endpoint returned HTTP {status}")).with_status(status);
        if !explanation.is_empty() {
            error.message = format!("the endpoint returned HTTP {status}: {explanation}");
        }
        if let Some(code) = code {
            error = error.with_provider_code(code);
        }
        if let Some(hint) = hint {
            error = error.with_hint(hint);
        }
        if kind == FailureKind::ContentFiltered {
            let body = serde_json::from_str(body).unwrap_or_default();
            error = error.with_hint(refusal_hint(&body));
        }
        error.overflow_inferred = kind == FailureKind::ContextTooLong && body.trim().is_empty();
        error
    }
}

/// How gateways say with a status for bad requests that nothing is wrong with this one.
const FOR_NOW: &[&str] = &["temporarily unavailable", "try again later"];

/// How servers say that a model was not made for tools.
const NO_TOOLS: &[&str] = &[
    "does not support tools",
    "does not support tool",
    "does not support function calling",
    "tools are not supported",
    "tool use is not supported",
];
const NO_TOOLS_HINT: &str = "this model cannot use tools, and Rune needs them to read and change files; choose another with /model or `--model`";
const OVERFLOW_HINT: &str = "the conversation is longer than this model accepts";
const BODY_TOO_LARGE_HINT: &str = "the request body is larger than the endpoint accepts; remove large attachments or output from the conversation";
const QUOTA_HINT: &str = "the account behind this key is out of credit or quota; add credit on the provider's billing page, or run `rune connect` to use another provider";
const PLAN_HINT: &str = "the key is fine, but the plan or billing behind it is not active; renew it on the provider's billing page, or run `rune connect` to use another provider";
const AUTH_HINT: &str = "the provider refused this key; run `rune connect` and give another one, or correct the variable it comes from";
const NO_KEY_HINT: &str =
    "the request reached the provider without a key; run `rune connect` to store one";
const FORBIDDEN_HINT: &str = "the provider knows this key and does not allow it this; check the plan and the key's permissions on the provider's site, or run `rune connect` to use another provider";
const MODEL_ACCESS_HINT: &str = "this key or plan may not use this model; run `rune models` to see the ones it lists and choose one with `--model`, or ask for access on the provider's site";
const MODEL_HINT: &str = "this key does not see that model; run `rune models` to list the ones it does and choose one with `--model`";
const NOT_FOUND_HINT: &str =
    "nothing answers at that address; check `base_url`, then the model id with `rune models`";

/// Says why and when a request is sent again, from the name
/// [`NetError::retry_name`] gave the failure and the address it was for:
/// `again` is how the wait is said, and `attempts` which attempt comes next, of
/// how many. An unreachable host is tried for a time and not a number of times.
#[must_use]
pub fn retry_words(
    name: &str,
    base_url: &str,
    again: &str,
    delay: std::time::Duration,
    attempts: (usize, usize),
) -> String {
    let seconds = delay.as_secs_f64();
    if name == FailureKind::Unreachable.as_str() {
        let host = crate::transport::first_stop(base_url);
        return format!("cannot reach {host}; {again} in {seconds:.1} s");
    }
    let (next, most) = attempts;
    format!(
        "provider request failed ({}); {again} in {seconds:.1} s (attempt {next} of {most})",
        name.replace('_', " ")
    )
}

/// Hints that send somebody out of the session they are in, and what they are
/// in one. The line under a failure already names the command that helps, so
/// what only repeats it is left out.
const IN_A_SESSION: &[(&str, &str)] = &[
    (AUTH_HINT, ""),
    (MODEL_HINT, ""),
    (
        NO_KEY_HINT,
        "the request reached the provider without a key",
    ),
    (
        MODEL_ACCESS_HINT,
        "this key or plan may not use this model; pick another, or ask for access on the provider's site",
    ),
    (", or run `rune connect` to use another provider", ""),
    (", or check `base_url`", ""),
    ("`rune connect", "`/connect"),
    ("`rune models`", "`/model`"),
];

/// Says a hint for somebody inside a session, where only its own commands
/// work. `None` when nothing of it is left to say.
#[must_use]
pub fn hint_in_session(hint: &str) -> Option<String> {
    // These have no form inside a session.
    if hint.contains("--new-account") {
        return Some(hint.to_owned());
    }
    let said = IN_A_SESSION
        .iter()
        .fold(hint.to_owned(), |hint, (outside, inside)| {
            hint.replace(outside, inside)
        });
    let said = said.trim_start_matches("; ");
    (!said.is_empty()).then(|| said.to_owned())
}

/// Wordings vendors use for a request longer than the model's context window.
const OVERFLOW_PATTERNS: &[&str] = &[
    r"prompt is too long",
    r"input is too long for (?:the )?(?:requested|selected) model",
    r"too large for the model'?s configured input limit",
    r"exceeded this model context window limit",
    r"exceeds the context window",
    r"input length and `?max_tokens`? exceed context limit",
    r"exceeds (?:the )?(?:model'?s )?maximum context length",
    r"input token count.*exceeds the maximum",
    r"number of input tokens exceeds maximum length",
    r"tokens in request more than max tokens allowed",
    r"maximum prompt length is \d+",
    r"reduce the length of the messages",
    r"requested input length \d+ exceeds maximum input length",
    r"maximum context length is \d+ tokens",
    r"exceeds (?:the )?maximum allowed input length of \d+ tokens",
    r"input \(\d+ tokens\) is longer than the model'?s context length",
    r"exceeds the limit of \d+",
    r"exceeds the available context size",
    r"greater than the context length",
    r"`inputs` tokens \+ `max_new_tokens` must be <= \d+",
    r"context window exceeds limit",
    r"context window exceeded",
    r"exceeded model token limit",
    r"input token length too long",
    r"context[_ ]length[_ ]exceeded",
    r"context length is only \d+ tokens",
    r"input length.*exceeds.*context length",
    r"prompt (?:too long|exceeds max length|超长)",
    r"too large for model with \d+ maximum context length",
    r"prompt has \d+ tokens, but the configured context size is \d+ tokens",
    r"model_context_window_exceeded",
    r"range of input length should be",
    r"too many tokens",
    r"token limit exceeded",
    r"\brequest_too_large",
    r"decoded body exceeds",
];

/// Wordings that resemble an overflow but name a rate limit or a bad setting.
const NOT_OVERFLOW_PATTERNS: &[&str] = &[
    r"^\s*(?:throttling error|service unavailable):",
    r"rate limit",
    r"too many requests",
    r"max[_ ]tokens must be less than",
    r"too many tokens(?: per day)?,? please wait",
];

/// Provider codes that name a context overflow.
const OVERFLOW_CODES: &[&str] = &[
    "context_length_exceeded",
    "model_context_window_exceeded",
    "request_too_large",
];

/// Wordings for an account that has nothing left to spend.
const QUOTA: &[&str] = &[
    "insufficient_quota",
    "insufficient quota",
    "insufficient balance",
    "insufficient_balance",
    "insufficient credit",
    "insufficient_credit",
    "insufficient fund",
    "insufficient_fund",
    "exceeded your current quota",
    "exceeded_current_quota",
    "budget exceeded",
    "usage limit",
    "usage_limit",
    "limit exhausted",
    "spending limit",
    "spend limit",
    "spend_limit",
    "key limit exceeded",
    "credit balance is too low",
    "any credits",
    "out of credits",
    "available credits",
];

/// Wordings for a plan, subscription or billing set-up that is not active.
/// Read before the quota ones: renewing helps here and adding credit does not.
const PLAN: &[&str] = &[
    "package has expired",
    "plan has expired",
    "plan expired",
    "subscription has expired",
    "subscription expired",
    "subscription has ended",
    "subscription has lapsed",
    "subscription has been cancel",
    "subscription is not active",
    "subscription is inactive",
    "no active subscription",
    "an active subscription",
    "renew your subscription",
    "billing_not_active",
    "account is not active",
    "organization has been disabled",
    "payment method",
    "credit card on file",
];

/// Wordings for a model that exists and that this key or plan may not use.
const MODEL_ACCESS: &[&str] = &[
    "does not have access to model",
    "do not have access to model",
    "not have access to the model",
    "not have access to this model",
    "not yet include access to",
    "not allowed to access model",
    "key_model_access_denied",
    "model_permission_blocked",
    "permission to access model",
    "permission to access the model",
    "permission to use this model",
    "not authorized to access this model",
    "not included in your plan",
    "not available on your plan",
    "not available in your plan",
];

/// Wordings for a request that carried no key at all.
const NO_KEY: &[&str] = &[
    "no auth credentials found",
    "didn't provide an api key",
    "did not provide an api key",
    "missing bearer",
    "missing api key",
    "no api key provided",
    "x-api-key header is required",
    "unregistered callers",
];

/// Wordings for a key the endpoint does not accept, for the endpoints that say
/// so with another status than 401.
const WRONG_KEY: &[&str] = &[
    "incorrect api key",
    "invalid api key",
    "invalid x-api-key",
    "api key not valid",
    "api key is invalid",
    "api key was reported as leaked",
    "api key expired",
    "api key has expired",
];

/// The invariant of an error that says a provider declined on policy grounds.
const REFUSED: &str = "provider_policy";

/// Whether `error` says that the provider declined the request on policy
/// grounds, which another model may not.
#[must_use]
pub fn is_refusal(error: &RuneError) -> bool {
    error.detail().invariant.as_deref() == Some(REFUSED)
}

/// The invariant of an error that says a limit of the account is reached.
const LIMIT: &str = "provider_limit";

/// Shortest wait worth naming as the time a limit resets.
const NAMED_RESET_MS: u64 = 60_000;

/// Whether `error` says that a plan or usage limit is reached or that credit is
/// gone. Sending the request again does not help, another account may.
#[must_use]
pub fn is_limit(error: &RuneError) -> bool {
    error.detail().invariant.as_deref() == Some(LIMIT)
}

/// Marks a failure as such a limit, and says when it resets if the provider did.
#[must_use]
pub fn as_limit(error: RuneError) -> RuneError {
    let error = error.with_invariant(LIMIT);
    let Some(wait) = resets_in(&error).filter(|wait| *wait >= NAMED_RESET_MS) else {
        return error;
    };
    let resets = format!("the limit resets in {}", in_words(wait));
    let hint = match error.hint() {
        Some(hint) => format!("{hint}; {resets}"),
        None => resets,
    };
    error.with_hint(hint)
}

/// In how many milliseconds the limit `error` reports resets. `None` when it is
/// no such limit, or the provider did not say.
#[must_use]
pub fn resets_in(error: &RuneError) -> Option<u64> {
    let detail = error.detail();
    // The vendor asks not to take any delay for the time this one resets.
    let unsaid = detail.provider_code.as_deref() == Some(crate::chatgpt::LIMIT_REACHED);
    detail.retry_after_ms.filter(|_| is_limit(error) && !unsaid)
}

/// Says how long a wait is, to the minute: `3 h 20 min`.
#[must_use]
pub fn in_words(millis: u64) -> String {
    let minutes = millis.div_ceil(60_000);
    let (days, hours) = (minutes / 1_440, minutes % 1_440 / 60);
    let rest = minutes % 60;
    let parts = [(days, "d"), (hours, "h"), (rest, "min")];
    parts
        .iter()
        .filter(|(count, _)| *count > 0)
        .take(2)
        .map(|(count, unit)| format!("{count} {unit}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Reads from an error's body in how many milliseconds a limit resets, for the
/// endpoints that say so there rather than in a header.
#[must_use]
pub fn reset_in(body: &serde_json::Value, now: jiff::Timestamp) -> Option<u64> {
    let error = body.get("error").unwrap_or(body);
    if let Some(seconds) = error.get("resets_in_seconds").and_then(as_number) {
        return Some(seconds.saturating_mul(1_000));
    }
    let at = [
        "/resets_at",
        "/reset_at",
        "/metadata/headers/X-RateLimit-Reset",
    ]
    .iter()
    .find_map(|path| error.pointer(path));
    let Some(at) = at else {
        return regained(error.get("message")?.as_str()?)?
            .duration_since(now)
            .as_millis()
            .try_into()
            .ok();
    };
    let at = match as_number(at) {
        // A moment in seconds has ten digits until the year 2286.
        Some(moment) if moment < 100_000_000_000 => moment.saturating_mul(1_000),
        Some(moment) => moment,
        None => at
            .as_str()?
            .parse::<jiff::Timestamp>()
            .ok()?
            .as_millisecond()
            .try_into()
            .ok()?,
    };
    at.checked_sub(u64::try_from(now.as_millisecond()).ok()?)
}

/// Reads the moment out of "You will regain access on 2026-09-01 at 00:00 UTC.",
/// the only place where Anthropic names the end of a spending limit
/// (<https://platform.claude.com/docs/en/api/rate-limits>).
fn regained(message: &str) -> Option<jiff::Timestamp> {
    let (_, moment) = message.split_once("regain access on ")?;
    let (moment, _) = moment.split_once(" UTC")?;
    let (day, time) = moment.split_once(" at ")?;
    format!("{day}T{time}:00Z").parse().ok()
}

/// A whole number, also one written as text.
fn as_number(value: &serde_json::Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

/// The failure a stream reports when it names a limit of the account.
pub(crate) fn limit_in_stream(
    error: &serde_json::Value,
    code: Option<&str>,
    message: &str,
) -> Option<NetError> {
    let lower = format!("{} {message}", code.unwrap_or_default()).to_lowercase();
    let has = |phrases: &[&str]| phrases.iter().any(|phrase| lower.contains(phrase));
    let (kind, hint) = if has(PLAN) {
        (FailureKind::PlanInactive, PLAN_HINT)
    } else if has(QUOTA) {
        (FailureKind::QuotaExceeded, QUOTA_HINT)
    } else {
        return None;
    };
    let found = NetError::new(kind, message).with_hint(hint);
    Some(match reset_in(error, crate::transport::now_timestamp()) {
        Some(millis) => found.with_retry_after(millis),
        None => found,
    })
}

/// The failure of a request whose answer ended with the provider declining.
#[must_use]
pub fn refusal(category: Option<&str>) -> RuneError {
    NetError::new(FailureKind::ContentFiltered, refusal_words(category)).to_rune_error()
}

/// Whether an endpoint's words say it declined on policy grounds.
pub(crate) fn is_policy(text: &str) -> bool {
    let lower = text.to_lowercase();
    POLICY.iter().any(|phrase| lower.contains(phrase))
}

/// Names what a refusal's body says it was for, when it says so.
pub(crate) fn refusal_hint(body: &serde_json::Value) -> String {
    let error = body.get("error").unwrap_or(body);
    let category = error
        .pointer("/innererror/content_filter_result")
        .and_then(crate::stream::filtered);
    refusal_words(category.as_deref())
}

/// Says that a provider declined, and for what when it is known.
#[must_use]
pub fn refusal_words(category: Option<&str>) -> String {
    let said = "the provider refused this request on policy grounds";
    // The name is the endpoint's own text, and it is shown in a terminal.
    let name: String = category
        .unwrap_or_default()
        .chars()
        .filter(|ch| !ch.is_control())
        .take(60)
        .collect();
    if name.is_empty() {
        said.to_owned()
    } else {
        format!("{said} (category: {name})")
    }
}

const POLICY: &[&str] = &[
    "content_policy",
    "content policy",
    "content management policy",
    "content filtering policy",
    "violating our usage polic",
    "safety system",
    "content_filter",
    "flagged by",
    "unsafe or sensitive content",
];

fn case_insensitive_set(patterns: &[&str]) -> regex::RegexSet {
    regex::RegexSet::new(patterns.iter().map(|pattern| format!("(?i){pattern}")))
        .unwrap_or_else(|err| unreachable!("a fixed pattern failed to compile: {err}"))
}

static OVERFLOW: std::sync::LazyLock<regex::RegexSet> =
    std::sync::LazyLock::new(|| case_insensitive_set(OVERFLOW_PATTERNS));
static NOT_OVERFLOW: std::sync::LazyLock<regex::RegexSet> =
    std::sync::LazyLock::new(|| case_insensitive_set(NOT_OVERFLOW_PATTERNS));

/// Returns true when a failure says the request is longer than the model's
/// context window.
///
/// `text` is what the endpoint said; for an HTTP failure, the explanation and
/// the raw body joined with a space. A rate limit or server fault is never an
/// overflow, whatever its wording, because shortening the conversation would
/// not help it.
#[must_use]
pub fn is_overflow(status: Option<u16>, code: Option<&str>, text: &str) -> bool {
    if status.is_some_and(|status| status == 429 || (500..600).contains(&status)) {
        return false;
    }
    if code.is_some_and(|code| OVERFLOW_CODES.contains(&code)) {
        return true;
    }
    if OVERFLOW.is_match(text) && !NOT_OVERFLOW.is_match(text) {
        return true;
    }
    matches!(status, Some(400 | 413)) && text.trim().is_empty()
}

/// Extracts an error code and a readable explanation from a response body.
///
/// Endpoints disagree on the shape: OpenAI and its imitators nest the message
/// under `error`, some put a bare code in `error`, and a proxy in front of an
/// endpoint can answer with HTML instead of JSON. A body that is not one of the
/// recognized shapes still contributes its opening text, because an unexplained
/// status is the least useful thing to hand back and any clue beats none.
#[must_use]
fn describe_body(body: &str) -> Option<(Option<String>, String)> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return None;
    }

    let lower = trimmed.to_ascii_lowercase();
    if trimmed.starts_with('<') && (lower.contains("<html") || lower.contains("<!doctype")) {
        return Some((
            None,
            "an HTML page came back instead of a model API response, so a gateway or proxy answered"
                .to_owned(),
        ));
    }

    if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) {
        let error = value.get("error").unwrap_or(&value);
        let code = ["code", "type"]
            .iter()
            .find_map(|key| error.get(*key).and_then(serde_json::Value::as_str))
            .map(str::to_owned);

        let message = error
            .get("message")
            .and_then(serde_json::Value::as_str)
            .or_else(|| error.as_str())
            .or_else(|| value.get("message").and_then(serde_json::Value::as_str));

        if let Some(message) = message {
            return Some((code, collapse(message)));
        }
    }

    // Not a shape that is understood. The opening of the body is still more
    // use than nothing, and the limit keeps an HTML error page from filling
    // the terminal.
    Some((None, collapse(&truncate_chars(trimmed, 300))))
}

/// Collapses whitespace so an explanation stays on one line.
fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Truncates to a character count, marking that it was cut.
fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let kept: String = text.chars().take(limit).collect();
    format!("{kept}...")
}

impl std::fmt::Display for FailureKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::fmt::Display for NetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.kind, self.message)?;
        if let Some(status) = self.status {
            write!(f, " (http {status})")?;
        }
        if let Some(hint) = &self.hint {
            write!(f, ": {hint}")?;
        }
        Ok(())
    }
}

impl std::error::Error for NetError {}

impl From<NetError> for RuneError {
    fn from(err: NetError) -> Self {
        err.to_rune_error()
    }
}

/// Result alias for the transport layer.
pub type NetResult<T> = StdResult<T, NetError>;

impl From<std::io::Error> for NetError {
    fn from(err: std::io::Error) -> Self {
        let kind = match err.kind() {
            std::io::ErrorKind::TimedOut => FailureKind::Timeout,
            std::io::ErrorKind::Interrupted => FailureKind::Cancelled,
            _ => FailureKind::Network,
        };
        Self::new(kind, err.to_string())
    }
}

impl From<serde_json::Error> for NetError {
    fn from(err: serde_json::Error) -> Self {
        Self::new(FailureKind::Decode, err.to_string())
    }
}

impl From<RuneError> for NetError {
    fn from(err: RuneError) -> Self {
        // Each code maps back onto the kind whose `code` it is, so a failure a
        // reducer reports keeps the retry decision its kind carries.
        let kind = match err.code() {
            ErrorCode::IncompleteStream => FailureKind::IncompleteStream,
            ErrorCode::ProtocolViolation => FailureKind::ProtocolViolation,
            ErrorCode::Timeout => FailureKind::Timeout,
            ErrorCode::Cancelled => FailureKind::Cancelled,
            ErrorCode::PermissionDenied => FailureKind::PolicyDenied,
            ErrorCode::TooLarge
                if err.detail().provider_code.as_deref() == Some("context_overflow") =>
            {
                FailureKind::ContextTooLong
            }
            ErrorCode::TooLarge | ErrorCode::InvalidField => FailureKind::InvalidRequest,
            ErrorCode::RequestRejected if is_refusal(&err) => FailureKind::ContentFiltered,
            ErrorCode::LimitExceeded if is_limit(&err) => FailureKind::QuotaExceeded,
            ErrorCode::RequestRejected
                if err.detail().invariant.as_deref() == Some(crate::stream::SPOILED) =>
            {
                FailureKind::SpoiledAnswer
            }
            ErrorCode::RequestRejected => FailureKind::ProviderError,
            _ => FailureKind::Decode,
        };
        let mut error = Self::new(kind, err.message().to_owned());
        if matches!(
            kind,
            FailureKind::ContentFiltered | FailureKind::QuotaExceeded
        ) {
            // It has all there is to say, the time a limit resets included.
            error.hint = err.hint().map(str::to_owned);
        }
        error
    }
}

/// Parses a date as HTTP headers write it.
#[must_use]
pub fn parse_date(raw: &str) -> Option<jiff::Timestamp> {
    jiff::fmt::rfc2822::DateTimeParser::new()
        .parse_timestamp(raw.trim())
        .ok()
}

/// Parses a `Retry-After` header value into milliseconds.
///
/// The header is a number of seconds, whole or decimal, or an HTTP date. A
/// date already past means the retry may go at once.
#[must_use]
pub fn parse_retry_after(raw: &str, now: jiff::Timestamp) -> Option<u64> {
    let trimmed = raw.trim();
    if let Some(millis) = parse_decimal(trimmed, 1000) {
        return Some(millis);
    }
    let ahead = parse_date(trimmed)?
        .as_millisecond()
        .saturating_sub(now.as_millisecond());
    Some(u64::try_from(ahead).unwrap_or(0))
}

/// Parses a `retry-after-ms` header value, a whole or decimal number of
/// milliseconds.
#[must_use]
pub fn parse_retry_after_ms(raw: &str) -> Option<u64> {
    parse_decimal(raw.trim(), 1)
}

/// Parses an `x-should-retry` header value; anything but `true` or `false`
/// says nothing.
#[must_use]
pub fn parse_should_retry(raw: &str) -> Option<bool> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("true") {
        Some(true)
    } else if trimmed.eq_ignore_ascii_case("false") {
        Some(false)
    } else {
        None
    }
}

/// Reads a non-negative decimal number and scales it to milliseconds, rounding
/// a fraction of a millisecond up so a retry never goes early.
fn parse_decimal(text: &str, millis_per_unit: u64) -> Option<u64> {
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    let digits = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
    if whole.is_empty() || !digits(whole) || !digits(fraction) || text.ends_with('.') {
        return None;
    }
    let whole_millis = whole
        .parse::<u64>()
        .unwrap_or(u64::MAX)
        .saturating_mul(millis_per_unit);
    // Up to nine fractional digits are kept; finer ones only round up.
    let kept = &fraction[..fraction.len().min(9)];
    let scale = 10_u64.pow(u32::try_from(kept.len()).unwrap_or(0));
    let numerator = kept
        .parse::<u64>()
        .unwrap_or(0)
        .saturating_mul(millis_per_unit);
    let mut fraction_millis = numerator.checked_div(scale).unwrap_or(0);
    let remainder = numerator.checked_rem(scale).unwrap_or(0);
    if remainder != 0 || fraction[kept.len()..].bytes().any(|byte| byte != b'0') {
        fraction_millis = fraction_millis.saturating_add(1);
    }
    Some(whole_millis.saturating_add(fraction_millis))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The workspace error used for a truncated stream.
    fn incomplete_error() -> RuneError {
        RuneError::new(ErrorCode::IncompleteStream, "ended early")
    }

    #[test]
    fn failure_kinds_have_distinct_names() {
        let all = [
            FailureKind::InvalidRequest,
            FailureKind::Unauthorized,
            FailureKind::QuotaExceeded,
            FailureKind::PlanInactive,
            FailureKind::RateLimited,
            FailureKind::ModelNotFound,
            FailureKind::ModelNotAllowed,
            FailureKind::ContextTooLong,
            FailureKind::Unavailable,
            FailureKind::Timeout,
            FailureKind::Network,
            FailureKind::Unreachable,
            FailureKind::Decode,
            FailureKind::IncompleteStream,
            FailureKind::ProtocolViolation,
            FailureKind::ProviderError,
            FailureKind::ContentFiltered,
            FailureKind::PolicyDenied,
            FailureKind::Cancelled,
        ];
        let mut seen = std::collections::HashSet::new();
        for kind in all {
            assert!(seen.insert(kind.as_str()), "duplicate {kind:?}");
        }
    }

    #[test]
    fn retryable_kinds_are_the_transient_ones() {
        for kind in [
            FailureKind::RateLimited,
            FailureKind::Unavailable,
            FailureKind::Timeout,
            FailureKind::Network,
            FailureKind::Unreachable,
            FailureKind::IncompleteStream,
            FailureKind::ProviderError,
        ] {
            assert!(kind.is_retryable(), "{kind:?} should be retryable");
        }
        for kind in [
            FailureKind::InvalidRequest,
            FailureKind::Unauthorized,
            FailureKind::Cancelled,
            FailureKind::ModelNotFound,
            FailureKind::ContentFiltered,
            FailureKind::PolicyDenied,
        ] {
            assert!(!kind.is_retryable(), "{kind:?} must not be retried");
        }
    }

    #[test]
    fn a_cancellation_is_never_retried() {
        // Retrying a cancellation would resurrect work the user stopped.
        assert!(!FailureKind::Cancelled.is_retryable());
    }

    #[test]
    fn a_limit_that_is_reached_says_when_it_resets() {
        let now: jiff::Timestamp = "2026-12-23T10:00:00Z".parse().expect("time");
        let at = now.as_second() + 9_000;
        for body in [
            serde_json::json!({"error": {"resets_in_seconds": 9_000}}),
            serde_json::json!({"error": {"resets_at": at}}),
            serde_json::json!({"error": {"reset_at": "2026-12-23T12:30:00Z"}}),
            serde_json::json!({"type": "error", "error": {"message":
                "You have reached your API usage limits: your organization has crossed its \
                 monthly API usage threshold. You will regain access on 2026-12-23 at 12:30 UTC."}}),
            serde_json::json!({"error": {"metadata": {"headers":
                {"X-RateLimit-Reset": (at * 1_000).to_string()}}}}),
        ] {
            assert_eq!(reset_in(&body, now), Some(9_000_000), "{body}");
        }
        for body in [
            serde_json::json!({"error": {"message": "x"}}),
            serde_json::json!({"error": {"resets_at": now.as_second() - 5}}),
            serde_json::json!({"error": {"resets_at": "soon"}}),
        ] {
            assert_eq!(reset_in(&body, now), None, "{body}");
        }

        let used_up = NetError::classify_status(429, r#"{"error":{"message":"usage limit"}}"#);
        let said = |wait| {
            let error = used_up.clone().with_retry_after(wait).to_rune_error();
            assert!(is_limit(&error));
            error.hint().expect("hint").to_owned()
        };
        assert!(said(9_000_000).ends_with("; the limit resets in 2 h 30 min"));
        assert!(said(200_000_000).ends_with("in 2 d 7 h"));
        assert_eq!(said(5_000), QUOTA_HINT);
        // A failure that passed through the shared error type stays one.
        let restored = NetError::from(used_up.with_retry_after(9_000_000).to_rune_error());
        let again = restored.to_rune_error();
        assert!(is_limit(&again));
        assert_eq!(
            again.hint().map(|hint| hint.matches("resets").count()),
            Some(1)
        );

        for code in [
            "organization_usage_limit_exceeded",
            "api_key_spend_limit_exceeded",
        ] {
            let body = format!(r#"{{"error":{{"code":"{code}","message":"429"}}}}"#);
            let error = NetError::classify_status(429, &body).to_rune_error();
            assert!(is_limit(&error), "{code}");
        }
        let slow = NetError::classify_status(429, r#"{"error":{"message":"slow down"}}"#);
        assert!(!is_limit(&slow.to_rune_error()));
    }

    #[test]
    fn a_providers_refusal_is_told_from_other_rejections() {
        let named = NetError::classify_status(
            400,
            r#"{"error":{"code":"content_filter","message":"x","innererror":{"content_filter_result":{"violence":{"filtered":true},"hate":{"filtered":false}}}}}"#,
        );
        assert_eq!(
            named.hint(),
            Some("the provider refused this request on policy grounds (category: violence)")
        );
        let unnamed = NetError::classify_status(
            400,
            r#"{"error":{"message":"Output blocked by content filtering policy"}}"#,
        );
        for refusal in [&named, &unnamed] {
            assert!(!refusal.is_retryable());
            assert!(is_refusal(&refusal.to_rune_error()));
            // A failure that passed through the shared error type stays one.
            let restored = NetError::from(refusal.to_rune_error());
            assert_eq!(restored.kind(), FailureKind::ContentFiltered);
            assert_eq!(restored.hint(), refusal.hint());
        }
        let other = NetError::classify_status(400, r#"{"error":{"message":"bad field"}}"#);
        assert!(!is_refusal(&other.to_rune_error()));
        assert_eq!(other.hint(), None);
        for (status, body, kind) in [
            (425, "", FailureKind::Unavailable),
            (499, "", FailureKind::Unavailable),
            (
                400,
                "The model is temporarily unavailable",
                FailureKind::Unavailable,
            ),
            (
                400,
                r#"{"error":{"message":"plugin_request_too_large"}}"#,
                FailureKind::InvalidRequest,
            ),
            (
                400,
                "decoded body exceeds the limit",
                FailureKind::ContextTooLong,
            ),
        ] {
            let error = NetError::classify_status(status, body);
            assert_eq!(error.kind(), kind, "{status} {body}");
        }
        let no_tools = r#"{"error":{"message":"m does not support tools"}}"#;
        let no_tools = NetError::classify_status(400, no_tools);
        assert_eq!(no_tools.hint(), Some(NO_TOOLS_HINT));
        assert!(!no_tools.is_retryable());
        assert_eq!(
            refusal_words(Some("a\u{1b}[2Jb")),
            "the provider refused this request on policy grounds (category: a[2Jb)"
        );
    }

    #[test]
    fn a_policy_refusal_preserves_its_nonretryable_kind_and_hint() {
        let error = NetError::new(FailureKind::PolicyDenied, "outbound requests are disabled")
            .with_hint("remove the offline setting to reach a provider");
        assert!(!error.is_retryable());
        assert!(!error.kind().is_request_fault());
        assert_eq!(error.kind().as_str(), "policy_denied");
        let converted = error.to_rune_error();
        assert_eq!(converted.code(), ErrorCode::PermissionDenied);
        assert_eq!(converted.message(), error.message());
        assert_eq!(
            converted.detail().hint.as_deref(),
            Some("remove the offline setting to reach a provider")
        );
        let restored = NetError::from(converted);
        assert_eq!(restored.kind(), FailureKind::PolicyDenied);
        assert!(!restored.is_retryable());
    }

    #[test]
    fn request_faults_are_distinguished_from_endpoint_faults() {
        assert!(FailureKind::ContextTooLong.is_request_fault());
        assert!(FailureKind::InvalidRequest.is_request_fault());
        assert!(!FailureKind::Unavailable.is_request_fault());
    }

    #[test]
    fn status_classification_covers_the_documented_cases() {
        let cases = [
            (400, "bad input", FailureKind::InvalidRequest),
            (401, "", FailureKind::Unauthorized),
            (403, "", FailureKind::Unauthorized),
            (402, "", FailureKind::QuotaExceeded),
            (404, "", FailureKind::ModelNotFound),
            (408, "", FailureKind::Timeout),
            (413, "", FailureKind::ContextTooLong),
            (422, "", FailureKind::InvalidRequest),
            (429, "", FailureKind::RateLimited),
            (500, "", FailureKind::Unavailable),
            (502, "", FailureKind::Unavailable),
            (503, "", FailureKind::Unavailable),
            (504, "", FailureKind::Timeout),
        ];
        for (status, body, expected) in cases {
            let error = NetError::classify_status(status, body);
            assert_eq!(error.kind(), expected, "status {status}");
            assert_eq!(error.status(), Some(status));
        }
    }

    #[test]
    fn a_400_mentioning_context_length_is_classified_as_such() {
        let error =
            NetError::classify_status(400, "This model's maximum context length is 8192 tokens");
        assert_eq!(error.kind(), FailureKind::ContextTooLong);
        assert!(error.to_rune_error().detail().hint.is_some());
    }

    #[test]
    fn only_an_empty_refusal_marks_its_overflow_as_inferred() {
        assert!(NetError::classify_status(400, "").overflow_is_inferred());
        assert!(NetError::classify_status(413, "  ").overflow_is_inferred());
        let stated =
            NetError::classify_status(400, r#"{"error":{"message":"context window exceeded"}}"#);
        assert_eq!(stated.kind(), FailureKind::ContextTooLong);
        assert!(!stated.overflow_is_inferred());
        assert!(
            !NetError::classify_status(400, r#"{"error":{"message":"bad field"}}"#)
                .overflow_is_inferred()
        );
    }

    #[test]
    fn every_known_failure_is_classified() {
        use FailureKind::{
            ContentFiltered, ContextTooLong, InvalidRequest, ModelNotFound, ProviderError,
            QuotaExceeded, RateLimited, Timeout, Unauthorized, Unavailable,
        };
        let cases: [(u16, &str, FailureKind); 48] = [
            (
                400,
                r#"{"error":{"message":"This model's maximum context length is 128000 tokens"}}"#,
                ContextTooLong,
            ),
            (
                400,
                r#"{"error":{"message":"prompt is too long: 210000 tokens > 200000 maximum"}}"#,
                ContextTooLong,
            ),
            (
                400,
                r#"{"error":{"code":"context_length_exceeded","message":"x"}}"#,
                ContextTooLong,
            ),
            (
                400,
                r#"{"error":{"message":"Input is too long for requested model."}}"#,
                ContextTooLong,
            ),
            (
                400,
                r#"{"error":{"message":"input token count (1200000) exceeds the maximum number of tokens allowed"}}"#,
                ContextTooLong,
            ),
            (
                400,
                r#"{"message":"The input (140000 tokens) is longer than the model's context length (131072 tokens)."}"#,
                ContextTooLong,
            ),
            (
                400,
                r#"{"error":"prompt has 9000 tokens, but the configured context size is 8192 tokens"}"#,
                ContextTooLong,
            ),
            (
                400,
                r#"{"error":{"message":"Requested input length 40000 exceeds maximum input length 32768"}}"#,
                ContextTooLong,
            ),
            (
                400,
                r#"{"error":{"message":"the request exceeds the available context size, try increasing it"}}"#,
                ContextTooLong,
            ),
            (
                400,
                r#"{"error":{"message":"Range of input length should be [1, 98304]"}}"#,
                ContextTooLong,
            ),
            (
                400,
                r#"{"error":{"message":"Please reduce the length of the messages or completion."}}"#,
                ContextTooLong,
            ),
            (
                400,
                r#"{"error":{"message":"context window exceeded"}}"#,
                ContextTooLong,
            ),
            (
                400,
                r#"{"error":{"type":"request_too_large","message":"x"}}"#,
                ContextTooLong,
            ),
            (413, "", ContextTooLong),
            (400, "", ContextTooLong),
            (
                413,
                r#"{"error":{"message":"Request Entity Too Large"}}"#,
                InvalidRequest,
            ),
            (
                429,
                r#"{"error":{"message":"too many tokens per minute"}}"#,
                RateLimited,
            ),
            (
                429,
                r#"{"error":{"message":"prompt is too long"}}"#,
                RateLimited,
            ),
            (
                400,
                r#"{"error":{"message":"Too many tokens, please wait before trying again."}}"#,
                InvalidRequest,
            ),
            (
                400,
                r#"{"error":{"message":"max_tokens must be less than or equal to 4096"}}"#,
                InvalidRequest,
            ),
            (
                400,
                r#"{"message":"Throttling error: too many tokens"}"#,
                InvalidRequest,
            ),
            (
                400,
                r#"{"error":{"message":"Your request was rejected by the safety system"}}"#,
                ContentFiltered,
            ),
            (
                400,
                r#"{"error":{"code":"content_policy_violation","message":"x"}}"#,
                ContentFiltered,
            ),
            (
                402,
                r#"{"error":{"message":"Insufficient credits"}}"#,
                QuotaExceeded,
            ),
            (
                429,
                r#"{"error":{"code":"insufficient_quota","message":"You exceeded your current quota"}}"#,
                QuotaExceeded,
            ),
            (
                429,
                r#"{"error":{"message":"Insufficient Balance"}}"#,
                QuotaExceeded,
            ),
            (
                429,
                r#"{"error":{"message":"budget exceeded for this key"}}"#,
                QuotaExceeded,
            ),
            (
                429,
                r#"{"error":{"message":"usage limit reached for this plan"}}"#,
                QuotaExceeded,
            ),
            (
                429,
                r#"{"error":{"code":"1310","message":"Weekly/Monthly Limit Exhausted. Your limit will reset at 2026-12-28 10:00:00"}}"#,
                QuotaExceeded,
            ),
            (
                400,
                r#"{"error":{"type":"invalid_request_error","message":"Input token length too long"}}"#,
                ContextTooLong,
            ),
            (
                400,
                r#"{"error":{"code":"1301","message":"System detected potentially unsafe or sensitive content in input or generation."}}"#,
                ContentFiltered,
            ),
            (
                400,
                r#"{"error":{"message":"Your credit balance is too low to access the API"}}"#,
                QuotaExceeded,
            ),
            (
                401,
                r#"{"error":{"message":"Invalid authentication"}}"#,
                Unauthorized,
            ),
            (403, r#"{"error":{"message":"forbidden"}}"#, Unauthorized),
            (
                400,
                r#"{"error":{"message":"Incorrect API key provided: sk-...."}}"#,
                Unauthorized,
            ),
            (
                400,
                r#"{"error":{"message":"API key not valid. Please pass a valid API key."}}"#,
                Unauthorized,
            ),
            (
                429,
                r#"{"error":{"type":"rate_limit_error","message":"Rate limit reached"}}"#,
                RateLimited,
            ),
            (408, "", Timeout),
            (504, "<html><body>Gateway Timeout</body></html>", Timeout),
            (409, r#"{"error":{"message":"conflict"}}"#, Unavailable),
            (
                500,
                r#"{"error":{"message":"internal error, prompt is too long"}}"#,
                Unavailable,
            ),
            (502, "<!DOCTYPE html><html>bad gateway</html>", Unavailable),
            (503, r#"{"error":{"message":"overloaded"}}"#, Unavailable),
            (
                529,
                r#"{"type":"error","error":{"type":"overloaded_error"}}"#,
                Unavailable,
            ),
            (
                404,
                r#"{"error":{"message":"model not found"}}"#,
                ModelNotFound,
            ),
            (422, r#"{"detail":"unprocessable"}"#, InvalidRequest),
            (
                400,
                r#"{"error":{"message":"unknown field `foo`"}}"#,
                InvalidRequest,
            ),
            (302, "", ProviderError),
        ];
        for (status, body, expected) in cases {
            let error = NetError::classify_status(status, body);
            assert_eq!(error.kind(), expected, "{status} {body}");
            assert_eq!(error.status(), Some(status));
            let refused = refusal_words(None);
            let hint = match expected {
                ContextTooLong => Some(OVERFLOW_HINT),
                InvalidRequest if status == 413 => Some(BODY_TOO_LARGE_HINT),
                QuotaExceeded => Some(QUOTA_HINT),
                Unauthorized if status == 403 => Some(FORBIDDEN_HINT),
                Unauthorized => Some(AUTH_HINT),
                ModelNotFound => Some(MODEL_HINT),
                ContentFiltered => Some(refused.as_str()),
                _ => None,
            };
            assert_eq!(error.hint(), hint, "{status} {body}");
        }
    }

    #[test]
    fn an_account_problem_is_told_apart_from_a_wrong_key() {
        /// What the person has to do about a refusal.
        #[derive(Clone, Copy)]
        enum Next {
            StoreKey,
            FixKey,
            Renew,
            AddCredit,
            PickModel,
            CheckAccount,
        }
        // Bodies in the shape each provider documents, with made-up names.
        let cases: &[(&str, u16, &str, Next)] = &[
            (
                "anthropic wrong key",
                401,
                r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"},"request_id":"req_1"}"#,
                Next::FixKey,
            ),
            (
                "anthropic no key",
                401,
                r#"{"type":"error","error":{"type":"authentication_error","message":"x-api-key header is required"}}"#,
                Next::StoreKey,
            ),
            (
                "anthropic no credit",
                400,
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits."}}"#,
                Next::AddCredit,
            ),
            (
                "anthropic disabled organization",
                400,
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"This organization has been disabled."}}"#,
                Next::Renew,
            ),
            (
                "anthropic permission",
                403,
                r#"{"type":"error","error":{"type":"permission_error","message":"Your API key does not have permission to use the specified resource."}}"#,
                Next::CheckAccount,
            ),
            (
                "anthropic unknown model",
                404,
                r#"{"type":"error","error":{"type":"not_found_error","message":"model: claude-none"}}"#,
                Next::PickModel,
            ),
            (
                "openai wrong key",
                401,
                r#"{"error":{"message":"Incorrect API key provided: [redacted]. You can find your API key at https://platform.openai.com/account/api-keys.","type":"invalid_request_error","param":null,"code":"invalid_api_key"}}"#,
                Next::FixKey,
            ),
            (
                "openai no key",
                401,
                r#"{"error":{"message":"You didn't provide an API key. You need to provide your API key in an Authorization header using Bearer auth.","type":"invalid_request_error","param":null,"code":null}}"#,
                Next::StoreKey,
            ),
            (
                "openai no credit",
                429,
                r#"{"error":{"message":"You exceeded your current quota, please check your plan and billing details.","type":"insufficient_quota","param":null,"code":"insufficient_quota"}}"#,
                Next::AddCredit,
            ),
            (
                "openai billing",
                429,
                r#"{"error":{"message":"Your account is not active, please check your billing details on our website.","type":"billing_not_active","param":null,"code":"billing_not_active"}}"#,
                Next::Renew,
            ),
            (
                "openai model access",
                403,
                r#"{"error":{"message":"Project `proj_example` does not have access to model `gpt-example`","type":"invalid_request_error","param":null,"code":"model_not_found"}}"#,
                Next::PickModel,
            ),
            (
                "openai unknown model",
                404,
                r#"{"error":{"message":"The model `gpt-example` does not exist or you do not have access to it.","type":"invalid_request_error","param":null,"code":"model_not_found"}}"#,
                Next::PickModel,
            ),
            (
                "gemini wrong key",
                400,
                r#"{"error":{"code":400,"message":"API key not valid. Please pass a valid API key.","status":"INVALID_ARGUMENT"}}"#,
                Next::FixKey,
            ),
            (
                "gemini no key",
                403,
                r#"{"error":{"code":403,"message":"Method doesn't allow unregistered callers (callers without established identity). Please use API Key or other form of API consumer identity to call this API.","status":"PERMISSION_DENIED"}}"#,
                Next::StoreKey,
            ),
            (
                "gemini leaked key",
                403,
                r#"{"error":{"code":403,"message":"Your API key was reported as leaked. Please use another API key.","status":"PERMISSION_DENIED"}}"#,
                Next::FixKey,
            ),
            (
                "deepseek wrong key",
                401,
                r#"{"error":{"message":"Authentication Fails, Your api key is invalid","type":"authentication_error","param":null,"code":"invalid_request_error"}}"#,
                Next::FixKey,
            ),
            (
                "deepseek no credit",
                402,
                r#"{"error":{"message":"Insufficient Balance","type":"unknown_error","param":null,"code":"invalid_request_error"}}"#,
                Next::AddCredit,
            ),
            (
                "zai lapsed plan",
                429,
                r#"{"error":{"code":"1309","message":"Your GLM Coding Plan package has expired and is temporarily unavailable. You can resume by renewing the subscription on the official website."}}"#,
                Next::Renew,
            ),
            (
                "zai model outside the plan",
                403,
                r#"{"error":{"code":"1311","message":"The current subscription plan does not yet include access to GLM-Example"}}"#,
                Next::PickModel,
            ),
            (
                "moonshot suspended for balance",
                429,
                r#"{"error":{"message":"Your account is suspended, please check your plan and billing details","type":"exceeded_current_quota_error"}}"#,
                Next::AddCredit,
            ),
            (
                "xai no credit",
                403,
                r#"{"code":"The caller does not have permission to execute the specified operation","error":"Your newly created team doesn't have any credits yet. You can purchase credits on https://console.x.ai."}"#,
                Next::AddCredit,
            ),
            (
                "xai wrong key",
                400,
                r#"{"code":"Client specified an invalid argument","error":"Incorrect API key provided: [redacted]. You can obtain an API key from https://console.x.ai."}"#,
                Next::FixKey,
            ),
            (
                "groq blocked model",
                403,
                r#"{"error":{"message":"The model `example` is blocked at the project level.","type":"permissions_error","code":"model_permission_blocked_project"}}"#,
                Next::PickModel,
            ),
            (
                "openrouter no key",
                401,
                r#"{"error":{"message":"No auth credentials found","code":401}}"#,
                Next::StoreKey,
            ),
            (
                "openrouter no credit",
                402,
                r#"{"error":{"message":"Insufficient credits. Add more using https://openrouter.ai/credits","code":402}}"#,
                Next::AddCredit,
            ),
            (
                "openrouter key limit",
                403,
                r#"{"error":{"message":"Key limit exceeded (total limit).","code":403}}"#,
                Next::AddCredit,
            ),
            (
                "gateway lapsed subscription",
                403,
                r#"{"type":"error","error":{"type":"SubscriptionError","message":"This model needs an active subscription."}}"#,
                Next::Renew,
            ),
            (
                "gateway without a card",
                403,
                r#"{"error":{"message":"AI Gateway requires a valid credit card on file to service requests.","type":"customer_verification_required"}}"#,
                Next::Renew,
            ),
            ("bare 401", 401, "", Next::FixKey),
            ("bare 403", 403, "", Next::CheckAccount),
        ];
        for (name, status, body, next) in cases {
            let error = NetError::classify_status(*status, body);
            let (kind, hint): (FailureKind, &str) = match next {
                Next::StoreKey => (FailureKind::Unauthorized, NO_KEY_HINT),
                Next::FixKey => (FailureKind::Unauthorized, AUTH_HINT),
                Next::CheckAccount => (FailureKind::Unauthorized, FORBIDDEN_HINT),
                Next::Renew => (FailureKind::PlanInactive, PLAN_HINT),
                Next::AddCredit => (FailureKind::QuotaExceeded, QUOTA_HINT),
                Next::PickModel if *status == 404 => (FailureKind::ModelNotFound, MODEL_HINT),
                Next::PickModel => (FailureKind::ModelNotAllowed, MODEL_ACCESS_HINT),
            };
            assert_eq!(error.kind(), kind, "{name}: {error}");
            assert_eq!(error.hint(), Some(hint), "{name}");
            assert!(!error.is_retryable(), "{name}");
            // Another key helps only where this one was refused or missing.
            let another = matches!(next, Next::StoreKey | Next::FixKey);
            assert_eq!(error.refuses_key(), another, "{name}");
        }
    }

    /// Inside a session only its own commands work, and the line under the
    /// failure names the one that helps.
    #[test]
    fn a_hint_inside_a_session_sends_nobody_out_of_it() {
        for hint in [
            QUOTA_HINT,
            PLAN_HINT,
            AUTH_HINT,
            NO_KEY_HINT,
            FORBIDDEN_HINT,
            MODEL_ACCESS_HINT,
            MODEL_HINT,
            NOT_FOUND_HINT,
            crate::chatgpt::SIGN_IN_AGAIN,
        ] {
            let said = hint_in_session(hint).unwrap_or_default();
            assert!(
                !said.contains("`rune ") && !said.contains("--model"),
                "{hint}
{said}"
            );
        }
        assert_eq!(hint_in_session(AUTH_HINT), None);
        assert_eq!(hint_in_session(MODEL_HINT), None);
        // When the limit resets is still said.
        let limited = NetError::new(FailureKind::QuotaExceeded, "out")
            .with_hint(QUOTA_HINT)
            .with_retry_after(7_200_000)
            .to_rune_error();
        assert_eq!(
            limited.hint().and_then(hint_in_session).as_deref(),
            Some(
                "the account behind this key is out of credit or quota; add credit on the provider's billing page; the limit resets in 2 h"
            )
        );
        assert_eq!(
            hint_in_session("checked `X_KEY`; run `rune connect groq` to store one").as_deref(),
            Some("checked `X_KEY`; run `/connect groq` to store one")
        );
        assert_eq!(hint_in_session("start it").as_deref(), Some("start it"));
    }

    #[test]
    fn a_missing_address_is_not_reported_as_a_missing_model() {
        let error = NetError::classify_status(404, "404 page not found");
        assert_eq!(error.hint(), Some(NOT_FOUND_HINT));
    }

    #[test]
    fn an_html_page_is_reported_as_a_proxy_answer() {
        let page = "\n  <!DOCTYPE html>\n<html><head><title>401</title></head><body>Unauthorized by the proxy</body></html>";
        let error = NetError::classify_status(401, page);
        assert_eq!(error.kind(), FailureKind::Unauthorized);
        assert_eq!(
            error.message(),
            "the endpoint returned HTTP 401: an HTML page came back instead of a model API response, so a gateway or proxy answered"
        );
        assert!(!error.message().contains("proxy</body>"));
        assert_eq!(error.hint(), Some(AUTH_HINT));
        assert_eq!(error.provider_code(), None);
    }

    #[test]
    fn an_unauthorized_error_hints_at_the_credential() {
        let error = NetError::classify_status(401, "");
        assert!(error.to_rune_error().detail().hint.is_some());
    }

    #[test]
    fn every_retry_after_form_is_read() {
        let now: jiff::Timestamp = "2026-10-21T07:27:40Z".parse().expect("time");
        // Seconds, whole and decimal.
        assert_eq!(parse_retry_after("5", now), Some(5000));
        assert_eq!(parse_retry_after(" 12 ", now), Some(12_000));
        assert_eq!(parse_retry_after("0", now), Some(0));
        assert_eq!(parse_retry_after("1.5", now), Some(1500));
        assert_eq!(parse_retry_after("0.0001", now), Some(1));
        // An HTTP date 20 s ahead, and one already past.
        assert_eq!(
            parse_retry_after("Wed, 21 Oct 2026 07:28:00 GMT", now),
            Some(20_000)
        );
        assert_eq!(
            parse_retry_after("Wed, 21 Oct 2026 07:00:00 GMT", now),
            Some(0)
        );
        // Milliseconds, whole and decimal.
        assert_eq!(parse_retry_after_ms("1500"), Some(1500));
        assert_eq!(parse_retry_after_ms(" 250.5 "), Some(251));
        assert_eq!(parse_retry_after_ms("0"), Some(0));
        // Nonsense says nothing.
        for raw in ["soon", "-1", "", "1.", ".5", "+3", "1e3", "inf", "1.2.3"] {
            assert_eq!(parse_retry_after(raw, now), None, "{raw}");
            assert_eq!(parse_retry_after_ms(raw), None, "{raw}");
        }
        // A huge value saturates instead of overflowing.
        assert_eq!(
            parse_retry_after(&u64::MAX.to_string(), now),
            Some(u64::MAX)
        );
        // The retry verdict is read without regard to case.
        assert_eq!(parse_should_retry("true"), Some(true));
        assert_eq!(parse_should_retry(" FALSE "), Some(false));
        assert_eq!(parse_should_retry("yes"), None);
    }

    #[test]
    fn converting_to_the_workspace_error_preserves_the_code_and_hint() {
        let error = NetError::classify_status(429, "").with_hint("slow down");
        let converted = error.to_rune_error();
        assert_eq!(converted.code(), ErrorCode::RateLimited);
        assert_eq!(converted.detail().hint.as_deref(), Some("slow down"));
    }

    #[test]
    fn converting_preserves_optional_provider_metadata_without_a_status() {
        let error = NetError::new(FailureKind::ProviderError, "failed")
            .with_provider_code("rate_limit_exceeded")
            .with_retry_after(0);
        let converted = RuneError::from(error);
        let detail = serde_json::to_value(converted.detail()).expect("detail");
        assert_eq!(
            detail,
            serde_json::json!({
                "provider_code": "rate_limit_exceeded",
                "retry_after_ms": 0
            })
        );
        assert!(!converted.detail().is_empty());

        let plain = NetError::new(FailureKind::Network, "failed").to_rune_error();
        assert!(plain.detail().is_empty());
        assert_eq!(
            serde_json::to_value(plain.detail()).expect("detail"),
            serde_json::json!({})
        );
    }

    #[test]
    fn converting_redacts_provider_codes_attached_by_a_caller() {
        let error = NetError::new(FailureKind::ProviderError, "failed")
            .with_provider_code("sk-fixture-secret-code");
        let converted = error.to_rune_error();
        assert_eq!(
            converted.detail().provider_code.as_deref(),
            Some("[redacted]")
        );
    }

    #[test]
    fn builder_methods_accumulate() {
        let error = NetError::new(FailureKind::RateLimited, "slow")
            .with_status(429)
            .with_retry_after(2000)
            .with_provider_code("rate_limit_exceeded")
            .with_hint("wait");
        assert_eq!(error.status(), Some(429));
        assert_eq!(error.retry_after_ms(), Some(2000));
        assert_eq!(error.provider_code(), Some("rate_limit_exceeded"));
        assert!(error.to_string().contains("wait"));
    }

    #[test]
    fn io_errors_map_to_transport_kinds() {
        let timed_out = std::io::Error::new(std::io::ErrorKind::TimedOut, "slow");
        assert_eq!(NetError::from(timed_out).kind(), FailureKind::Timeout);

        let interrupted = std::io::Error::new(std::io::ErrorKind::Interrupted, "stopped");
        assert_eq!(NetError::from(interrupted).kind(), FailureKind::Cancelled);

        let other = std::io::Error::other("?");
        assert_eq!(NetError::from(other).kind(), FailureKind::Network);
    }

    #[test]
    fn a_workspace_incomplete_stream_error_maps_to_that_kind() {
        assert_eq!(
            NetError::from(incomplete_error()).kind(),
            FailureKind::IncompleteStream
        );
    }

    #[test]
    fn a_workspace_error_maps_back_onto_the_kind_it_came_from() {
        for kind in [
            FailureKind::InvalidRequest,
            FailureKind::IncompleteStream,
            FailureKind::ProtocolViolation,
            FailureKind::ProviderError,
            FailureKind::Timeout,
            FailureKind::Cancelled,
            FailureKind::PolicyDenied,
        ] {
            let converted = NetError::from(RuneError::new(kind.code(), "failed"));
            assert_eq!(converted.kind(), kind);
        }
    }
}

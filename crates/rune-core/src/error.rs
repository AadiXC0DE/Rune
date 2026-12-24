//! Error taxonomy.
//!
//! Every error carries a stable machine-readable code, a human message, and,
//! where a specific field or invariant is at fault, a structured detail naming
//! it. Codes are part of the public surface: they appear in `--json` output and
//! in documentation, so they never change once released.

use std::fmt;
use std::sync::Arc;

/// Stable machine-readable error code.
///
/// Serializes to `snake_case` because the codes appear in JSON output consumed
/// by scripts.
#[derive(
    Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ErrorCode {
    /// A field carries a value that is malformed, out of range, or empty.
    InvalidField,
    /// A required field is absent.
    MissingField,
    /// An input is larger than the configured or hard bound.
    TooLarge,
    /// A configuration layer could not be parsed.
    InvalidConfiguration,
    /// A configuration key is not accepted in the scope where it appeared.
    KeyNotAllowedInScope,
    /// A path is outside every permitted root.
    PathOutsideWorkspace,
    /// A path or file failed a safety check such as symlink or permission mode.
    UnsafePath,
    /// A file changed between being read and being written.
    StalePreimage,
    /// A requested match is ambiguous.
    AmbiguousMatch,
    /// A requested resource does not exist.
    NotFound,
    /// A resource already exists.
    AlreadyExists,
    /// Another process or turn holds a lock.
    Locked,
    /// A credential is absent or unusable.
    AuthenticationRequired,
    /// The remote endpoint rejected the request.
    RequestRejected,
    /// The remote endpoint rate limited the request.
    RateLimited,
    /// An I/O operation failed without a more specific classification.
    IoFailure,
    /// A network request failed or timed out.
    TransportFailure,
    /// A response stream ended without a terminal event.
    IncompleteStream,
    /// A stream carried a frame that violates the protocol.
    ProtocolViolation,
    /// An operation exceeded its deadline.
    Timeout,
    /// The operation was cancelled by the user or by the caller.
    Cancelled,
    /// A configured limit was reached.
    LimitExceeded,
    /// A permission policy or the operating system denied the action.
    PermissionDenied,
    /// The action requires approval that could not be collected.
    InputRequired,
    /// A stored record violates an invariant.
    CorruptRecord,
    /// A stored record uses a schema version this build cannot read.
    UnsupportedVersion,
    /// The requested capability is unavailable in this runtime or platform.
    Unsupported,
    /// The model requested a tool call in a path that cannot execute tools.
    UnsupportedToolCall,
    /// The model's answer does not match the schema it was asked for.
    OutputMismatch,
    /// The run ended by itself, but its goal is not met, or nobody can say.
    GoalNotMet,
    /// An operation is not valid in the current state.
    InvalidState,
    /// An internal invariant failed. Indicates a defect, not user input.
    Internal,
}

impl ErrorCode {
    /// Returns the stable wire representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidField => "invalid_field",
            Self::MissingField => "missing_field",
            Self::TooLarge => "too_large",
            Self::InvalidConfiguration => "invalid_configuration",
            Self::KeyNotAllowedInScope => "key_not_allowed_in_scope",
            Self::PathOutsideWorkspace => "path_outside_workspace",
            Self::UnsafePath => "unsafe_path",
            Self::StalePreimage => "stale_preimage",
            Self::AmbiguousMatch => "ambiguous_match",
            Self::NotFound => "not_found",
            Self::AlreadyExists => "already_exists",
            Self::Locked => "locked",
            Self::AuthenticationRequired => "authentication_required",
            Self::RequestRejected => "request_rejected",
            Self::RateLimited => "rate_limited",
            Self::IoFailure => "io_failure",
            Self::TransportFailure => "transport_failure",
            Self::IncompleteStream => "incomplete_stream",
            Self::ProtocolViolation => "protocol_violation",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
            Self::LimitExceeded => "limit_exceeded",
            Self::PermissionDenied => "permission_denied",
            Self::InputRequired => "input_required",
            Self::CorruptRecord => "corrupt_record",
            Self::UnsupportedVersion => "unsupported_version",
            Self::Unsupported => "unsupported",
            Self::UnsupportedToolCall => "unsupported_tool_call",
            Self::OutputMismatch => "output_mismatch",
            Self::GoalNotMet => "goal_not_met",
            Self::InvalidState => "invalid_state",
            Self::Internal => "internal",
        }
    }

    /// Returns every code, for documentation consistency checks.
    #[must_use]
    pub const fn all() -> &'static [Self] {
        &[
            Self::InvalidField,
            Self::MissingField,
            Self::TooLarge,
            Self::InvalidConfiguration,
            Self::KeyNotAllowedInScope,
            Self::PathOutsideWorkspace,
            Self::UnsafePath,
            Self::StalePreimage,
            Self::AmbiguousMatch,
            Self::NotFound,
            Self::AlreadyExists,
            Self::Locked,
            Self::AuthenticationRequired,
            Self::RequestRejected,
            Self::RateLimited,
            Self::IoFailure,
            Self::TransportFailure,
            Self::IncompleteStream,
            Self::ProtocolViolation,
            Self::Timeout,
            Self::Cancelled,
            Self::LimitExceeded,
            Self::PermissionDenied,
            Self::InputRequired,
            Self::CorruptRecord,
            Self::UnsupportedVersion,
            Self::Unsupported,
            Self::UnsupportedToolCall,
            Self::OutputMismatch,
            Self::GoalNotMet,
            Self::InvalidState,
            Self::Internal,
        ]
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Structured context describing exactly what failed.
///
/// The point of this type is that a caller never has to guess which field or
/// which invariant caused a failure.
#[derive(Clone, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub struct ErrorDetail {
    /// Field or symbol at fault, when the failure is attributable to one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    /// Invariant that was violated, when one applies.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invariant: Option<String>,
    /// Repair hint shown to a user or returned to the model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// Observed value, already redacted of secrets.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed: Option<String>,
    /// Provider error code, already redacted of secrets.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_code: Option<String>,
    /// Delay requested by the provider before retrying, in milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
}

impl ErrorDetail {
    /// Returns an empty detail.
    #[must_use]
    pub const fn none() -> Self {
        Self {
            field: None,
            invariant: None,
            hint: None,
            observed: None,
            provider_code: None,
            retry_after_ms: None,
        }
    }

    /// Returns true when no context is attached.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.field.is_none()
            && self.invariant.is_none()
            && self.hint.is_none()
            && self.observed.is_none()
            && self.provider_code.is_none()
            && self.retry_after_ms.is_none()
    }
}

/// The error type used across every crate in the workspace.
///
/// Deliberately not `#[non_exhaustive]`: callers inside the workspace match on
/// the code, and adding a code is a deliberate act that updates
/// its wire representation and enumeration. Equality compares the code,
/// message, and detail; underlying I/O causes are diagnostic context.
#[derive(Clone, Debug)]
pub struct RuneError {
    code: ErrorCode,
    message: String,
    /// Boxed so the error stays small on the success path. The detail is
    /// present on most failures but rarely observed, so paying for it inline in
    /// every `Result` would be the wrong trade.
    detail: Box<ErrorDetail>,
    /// Shared so cloning retains the original typed cause and its error chain.
    io_source: Option<Arc<std::io::Error>>,
}

impl RuneError {
    /// Builds an error from a code and message.
    #[must_use]
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            detail: Box::new(ErrorDetail::none()),
            io_source: None,
        }
    }

    /// Builds an error attributable to a specific field.
    #[must_use]
    pub fn invalid_field(field: impl Into<String>, message: impl Into<String>) -> Self {
        let field = field.into();
        Self {
            code: ErrorCode::InvalidField,
            message: message.into(),
            detail: Box::new(ErrorDetail {
                field: Some(field),
                ..ErrorDetail::none()
            }),
            io_source: None,
        }
    }

    /// Builds an error for a missing required field.
    #[must_use]
    pub fn missing_field(field: impl Into<String>) -> Self {
        let field = field.into();
        Self {
            code: ErrorCode::MissingField,
            message: format!("required field `{field}` is missing"),
            detail: Box::new(ErrorDetail {
                field: Some(field),
                ..ErrorDetail::none()
            }),
            io_source: None,
        }
    }

    /// Builds an error for a violated invariant.
    #[must_use]
    pub fn invariant(invariant: impl Into<String>, message: impl Into<String>) -> Self {
        let invariant = invariant.into();
        Self {
            code: ErrorCode::CorruptRecord,
            message: message.into(),
            detail: Box::new(ErrorDetail {
                invariant: Some(invariant),
                ..ErrorDetail::none()
            }),
            io_source: None,
        }
    }

    /// Builds an error for a value with more bytes than `limit`.
    ///
    /// The message says how far over the limit the value is, so whoever sent
    /// it knows how much to cut rather than guessing.
    #[must_use]
    pub fn too_large(field: impl Into<String>, observed: usize, limit: usize) -> Self {
        Self::too_many(field, observed, limit, "bytes")
    }

    /// Builds an error for a value holding more of `unit` than `limit`, such
    /// as `questions` or `tool calls`.
    #[must_use]
    pub fn too_many(field: impl Into<String>, observed: usize, limit: usize, unit: &str) -> Self {
        let field = field.into();
        let over = observed.saturating_sub(limit);
        Self {
            code: ErrorCode::TooLarge,
            message: format!("`{field}` holds {observed} {unit}, {over} over the limit of {limit}"),
            detail: Box::new(ErrorDetail {
                field: Some(field),
                observed: Some(observed.to_string()),
                hint: Some(format!("reduce to at most {limit} {unit}")),
                ..ErrorDetail::none()
            }),
            io_source: None,
        }
    }

    /// Retains the original I/O cause, including its kind and OS error code.
    ///
    /// Use this when adding operation or path context to an I/O failure.
    #[must_use]
    pub fn with_io_source(mut self, source: std::io::Error) -> Self {
        self.io_source = Some(Arc::new(source));
        self
    }

    /// Attaches a repair hint.
    #[must_use]
    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.detail.hint = Some(hint.into());
        self
    }

    /// Attaches the observed value.
    #[must_use]
    pub fn with_observed(mut self, observed: impl Into<String>) -> Self {
        self.detail.observed = Some(observed.into());
        self
    }

    /// Attaches the provider's error code, already redacted of secrets.
    #[must_use]
    pub fn with_provider_code(mut self, code: impl Into<String>) -> Self {
        self.detail.provider_code = Some(code.into());
        self
    }

    /// Attaches the retry delay requested by the provider, in milliseconds.
    #[must_use]
    pub fn with_retry_after(mut self, millis: u64) -> Self {
        self.detail.retry_after_ms = Some(millis);
        self
    }

    /// Attaches the violated invariant.
    #[must_use]
    pub fn with_invariant(mut self, invariant: impl Into<String>) -> Self {
        self.detail.invariant = Some(invariant.into());
        self
    }

    /// Returns the stable code.
    #[must_use]
    pub const fn code(&self) -> ErrorCode {
        self.code
    }

    /// Returns the human-readable message.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Returns the structured detail.
    #[must_use]
    pub const fn detail(&self) -> &ErrorDetail {
        &self.detail
    }

    /// Returns true when the failure is attributable to a specific field.
    #[must_use]
    pub fn field(&self) -> Option<&str> {
        self.detail.field.as_deref()
    }

    /// Returns what the caller can do about the failure, when known.
    #[must_use]
    pub fn hint(&self) -> Option<&str> {
        self.detail.hint.as_deref()
    }
}

impl fmt::Display for RuneError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)?;
        if let Some(field) = &self.detail.field {
            write!(f, " (field `{field}`)")?;
        }
        if let Some(invariant) = &self.detail.invariant {
            write!(f, " (invariant `{invariant}`)")?;
        }
        // The hint is not appended here. A caller that shows an error to a
        // person prints it on its own line, and one that sends it to a machine
        // reads it from the detail, so appending it would duplicate it in the
        // first case and bury it in the second.
        Ok(())
    }
}

impl PartialEq for RuneError {
    fn eq(&self, other: &Self) -> bool {
        self.code == other.code && self.message == other.message && self.detail == other.detail
    }
}

impl Eq for RuneError {}

impl std::error::Error for RuneError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.io_source
            .as_deref()
            .map(|source| -> &(dyn std::error::Error + 'static) { source })
    }
}

/// Result alias used across the workspace.
pub type Result<T, E = RuneError> = std::result::Result<T, E>;

impl RuneError {
    /// Whether the system reported this and nobody added a word to it.
    #[must_use]
    pub const fn is_from_io(&self) -> bool {
        self.io_source.is_some()
    }
}

impl From<std::io::Error> for RuneError {
    fn from(err: std::io::Error) -> Self {
        let code = match err.kind() {
            std::io::ErrorKind::NotFound => ErrorCode::NotFound,
            std::io::ErrorKind::AlreadyExists => ErrorCode::AlreadyExists,
            std::io::ErrorKind::TimedOut => ErrorCode::Timeout,
            std::io::ErrorKind::Interrupted => ErrorCode::Cancelled,
            std::io::ErrorKind::PermissionDenied => ErrorCode::PermissionDenied,
            std::io::ErrorKind::Unsupported => ErrorCode::Unsupported,
            std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::NotConnected
            | std::io::ErrorKind::AddrInUse
            | std::io::ErrorKind::AddrNotAvailable
            | std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::HostUnreachable
            | std::io::ErrorKind::NetworkUnreachable
            | std::io::ErrorKind::NetworkDown => ErrorCode::TransportFailure,
            _ => ErrorCode::IoFailure,
        };
        Self::new(code, err.to_string()).with_io_source(err)
    }
}

impl From<serde_json::Error> for RuneError {
    fn from(err: serde_json::Error) -> Self {
        Self::new(ErrorCode::InvalidField, err.to_string())
    }
}

impl From<toml::de::Error> for RuneError {
    fn from(err: toml::de::Error) -> Self {
        Self::new(ErrorCode::InvalidConfiguration, err.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_code_has_a_distinct_wire_name() {
        let mut seen = std::collections::HashSet::new();
        for code in ErrorCode::all() {
            assert!(seen.insert(code.as_str()), "duplicate wire name: {code:?}");
        }
        assert_eq!(seen.len(), ErrorCode::all().len());
    }

    #[test]
    fn a_hint_is_readable_back_out() {
        let err = RuneError::new(ErrorCode::AuthenticationRequired, "no credential")
            .with_hint("run `rune connect`");
        assert_eq!(err.hint(), Some("run `rune connect`"));
        assert!(err.to_string().contains("no credential"));
        assert!(
            !err.to_string().contains("run `rune connect`"),
            "the hint is appended to the message, so a caller that prints it              separately shows it twice"
        );
    }

    #[test]
    fn an_error_without_a_hint_reports_none() {
        assert!(RuneError::new(ErrorCode::Internal, "boom").hint().is_none());
    }

    #[test]
    fn code_wire_names_are_snake_case() {
        for code in ErrorCode::all() {
            let name = code.as_str();
            assert!(!name.is_empty());
            assert!(
                name.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'),
                "not snake_case: {name}"
            );
            assert!(!name.starts_with('_') && !name.ends_with('_'));
        }
    }

    #[test]
    fn code_serde_matches_wire_name() {
        for code in ErrorCode::all() {
            let json = serde_json::to_string(code).expect("serialize");
            assert_eq!(json, format!("\"{}\"", code.as_str()));
        }
    }

    #[test]
    fn invalid_field_carries_the_field_name() {
        let err = RuneError::invalid_field("path", "must be absolute");
        assert_eq!(err.code(), ErrorCode::InvalidField);
        assert_eq!(err.field(), Some("path"));
        assert!(err.to_string().contains("path"));
    }

    #[test]
    fn too_large_reports_observed_limit_and_excess() {
        let err = RuneError::too_large("content", 5000, 4096);
        assert_eq!(err.code(), ErrorCode::TooLarge);
        assert_eq!(err.detail().observed.as_deref(), Some("5000"));
        assert_eq!(
            err.message(),
            "`content` holds 5000 bytes, 904 over the limit of 4096"
        );
        assert_eq!(
            err.detail().hint.as_deref(),
            Some("reduce to at most 4096 bytes")
        );
    }

    #[test]
    fn too_many_counts_in_its_own_unit() {
        let err = RuneError::too_many("questions", 5, 4, "questions");
        assert_eq!(err.code(), ErrorCode::TooLarge);
        assert_eq!(err.field(), Some("questions"));
        assert_eq!(
            err.message(),
            "`questions` holds 5 questions, 1 over the limit of 4"
        );
        assert_eq!(
            err.detail().hint.as_deref(),
            Some("reduce to at most 4 questions")
        );
        assert!(!err.to_string().contains("bytes"), "{err}");
    }

    #[test]
    fn invariant_errors_name_the_invariant() {
        let err = RuneError::invariant("tool_call_pairing", "unpaired call");
        assert_eq!(err.detail().invariant.as_deref(), Some("tool_call_pairing"));
    }

    #[test]
    fn detail_serializes_only_present_fields() {
        let err = RuneError::invalid_field("path", "bad");
        let json = serde_json::to_value(err.detail()).expect("serialize");
        let object = json.as_object().expect("object");
        assert!(object.contains_key("field"));
        assert!(!object.contains_key("invariant"));
        assert!(!object.contains_key("provider_code"));
        assert!(!object.contains_key("retry_after_ms"));
    }

    #[test]
    fn provider_metadata_is_optional_in_stored_error_details() {
        let old: ErrorDetail =
            serde_json::from_str(r#"{"observed":"http 429"}"#).expect("old detail");
        assert_eq!(old.provider_code, None);
        assert_eq!(old.retry_after_ms, None);
        for error in [
            RuneError::new(ErrorCode::RateLimited, "slow")
                .with_provider_code("rate_limit_exceeded"),
            RuneError::new(ErrorCode::RateLimited, "slow").with_retry_after(0),
        ] {
            assert!(!error.detail().is_empty());
            let json = serde_json::to_string(error.detail()).expect("serialize");
            let restored: ErrorDetail = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(&restored, error.detail());
        }
    }

    #[test]
    fn io_errors_map_to_specific_codes() {
        let not_found = std::io::Error::new(std::io::ErrorKind::NotFound, "gone");
        assert_eq!(RuneError::from(not_found).code(), ErrorCode::NotFound);

        let denied = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "no");
        assert_eq!(RuneError::from(denied).code(), ErrorCode::PermissionDenied);

        let unsupported = std::io::Error::new(std::io::ErrorKind::Unsupported, "unavailable");
        assert_eq!(RuneError::from(unsupported).code(), ErrorCode::Unsupported);

        let other = std::io::Error::other("?");
        assert_eq!(RuneError::from(other).code(), ErrorCode::IoFailure);
    }

    #[test]
    fn io_causes_keep_their_type_and_survive_cloning() {
        use std::error::Error as _;

        let inner = RuneError::new(ErrorCode::InvalidState, "fixture write failed");
        let err = RuneError::from(std::io::Error::other(inner.clone()))
            .with_hint("check the filesystem")
            .with_observed("fixture.txt");
        let cloned = err.clone();
        let source = err
            .source()
            .expect("I/O cause")
            .downcast_ref::<std::io::Error>()
            .expect("typed I/O cause");
        assert_eq!(source.kind(), std::io::ErrorKind::Other);
        assert_eq!(
            source
                .get_ref()
                .expect("inner cause")
                .downcast_ref::<RuneError>(),
            Some(&inner)
        );
        assert!(std::ptr::eq(
            source,
            cloned
                .source()
                .expect("cloned cause")
                .downcast_ref::<std::io::Error>()
                .expect("cloned typed cause")
        ));
        assert_eq!(err, cloned);
        assert_eq!(err.hint(), Some("check the filesystem"));
        assert_eq!(err.detail().observed.as_deref(), Some("fixture.txt"));
    }

    #[test]
    fn network_io_failures_keep_the_transport_code_and_cause() {
        use std::error::Error as _;

        for kind in [
            std::io::ErrorKind::ConnectionRefused,
            std::io::ErrorKind::ConnectionReset,
            std::io::ErrorKind::BrokenPipe,
            std::io::ErrorKind::NetworkUnreachable,
        ] {
            let err = RuneError::from(std::io::Error::new(kind, "fixture network failure"));
            assert_eq!(err.code(), ErrorCode::TransportFailure);
            assert_eq!(
                err.source()
                    .expect("cause")
                    .downcast_ref::<std::io::Error>()
                    .expect("typed cause")
                    .kind(),
                kind
            );
        }
    }

    #[test]
    fn errors_without_io_causes_preserve_diagnostic_equality() {
        use std::error::Error as _;

        let err = RuneError::new(ErrorCode::IoFailure, "fixture");
        assert!(err.source().is_none());
        assert_eq!(
            err.clone().with_io_source(std::io::Error::other("cause")),
            err
        );
    }

    #[test]
    fn error_stays_small_on_the_success_path() {
        // Every fallible call carries this type, so its size is a real cost.
        let size = size_of::<RuneError>();
        assert!(size <= 48, "RuneError grew to {size} bytes");
    }

    #[test]
    fn error_is_a_std_error() {
        fn assert_error<E: std::error::Error>(_: &E) {}
        let err = RuneError::new(ErrorCode::Internal, "boom");
        assert_error(&err);
    }
}

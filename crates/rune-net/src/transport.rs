//! HTTP transport and streaming dispatch.
//!
//! Provider and web network calls run here. Remote MCP has a separate client,
//! and spawned processes can make their own calls. The client is blocking: a
//! streaming read loop needs no executor, and keeping one out of the process
//! means command dispatch and configuration never link an async runtime.
//!
//! The client itself sits behind [`Fetch`], and every request path here takes
//! `&dyn Fetch` rather than a concrete client. A target where this blocking
//! client cannot compile supplies its own implementation of the trait instead
//! of a second request path.
//!
//! Every request is bounded in time, every response body is bounded in bytes,
//! and every failure maps onto the taxonomy the retry policy reads.

use std::fmt;
use std::io::Read;
use std::time::{Duration, Instant};

use rune_core::error::Result;

use crate::error::{FailureKind, NetError, NetResult};
use crate::fetch::{Fetch, FetchRequest};
use crate::message::Message;
use crate::provider::{Provider, RequestPlan, summarize_plan};
use crate::redact;
use crate::sse::{Decoder, Event};
use crate::stream::ProviderEvent;
use crate::trace::{TraceEntry, TraceSink};

#[cfg(not(target_family = "wasm"))]
mod interrupt;

/// Longest accepted endpoint URL.
pub const MAX_URL_BYTES: usize = 2048;

/// Largest non-streaming response body accepted.
pub const MAX_RESPONSE_BYTES: u64 = 32 * 1024 * 1024;

/// Connection setup budget.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Time to wait for a response head or initial stream output before failing.
///
/// Configurable through the `provider_head_timeout_ms` limit. The default is
/// generous because a cold local model can take a long time to produce its
/// first byte, which is a failure mode other harnesses get wrong by timing out
/// too early.
pub const DEFAULT_HEAD_TIMEOUT: Duration = Duration::from_secs(120);

/// Time budgets for one provider request attempt.
#[derive(Clone, Copy, Debug)]
pub struct RequestTimeouts {
    /// Time allowed for the response head and initial stream output.
    pub head: Duration,
    /// Time the stream may stay silent once output has started; a stream that
    /// sends nothing for this long is treated as cut.
    pub idle: Duration,
    /// Total time allowed, including sending the request and reading its body.
    /// `None` disables the total deadline.
    pub total: Option<Duration>,
}

impl RequestTimeouts {
    /// Resolves the provider time budgets from configuration: a provider's
    /// own `head_timeout_ms` wins over the `provider_head_timeout_ms` limit.
    #[must_use]
    pub fn from_settings(
        limits: &rune_core::budget::BudgetSet,
        provider_head_timeout_ms: Option<u64>,
    ) -> Self {
        use rune_core::budget::LimitName;

        Self {
            head: Duration::from_millis(provider_head_timeout_ms.unwrap_or_else(|| {
                limits
                    .get(LimitName::ProviderHeadTimeoutMs)
                    .value()
                    .unwrap_or(120_000)
            })),
            idle: Duration::from_millis(
                limits
                    .get(LimitName::ProviderIdleTimeoutMs)
                    .value()
                    .unwrap_or(DEFAULT_IDLE_TIMEOUT_MS),
            ),
            total: limits
                .get(LimitName::ProviderRequestTimeoutMs)
                .value()
                .map(Duration::from_millis),
        }
    }
}

/// Silence allowed after a stream starts when nothing configures it.
const DEFAULT_IDLE_TIMEOUT_MS: u64 = 300_000;

impl From<Duration> for RequestTimeouts {
    /// Preserves the head-only budget accepted by earlier transport callers.
    fn from(head: Duration) -> Self {
        Self {
            head,
            idle: Duration::from_millis(DEFAULT_IDLE_TIMEOUT_MS),
            total: None,
        }
    }
}

/// How a request is authenticated.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AuthStyle {
    /// No authentication header, for explicitly anonymous loopback endpoints.
    Anonymous,
    /// `Authorization: Bearer <value>`.
    Bearer,
    /// `x-api-key: <value>`, used by one dialect.
    ApiKeyHeader,
    /// `x-goog-api-key: <value>`, used by the native Gemini API.
    GoogleApiKeyHeader,
}

impl AuthStyle {
    /// Returns the header name, or an empty string for anonymous requests.
    #[must_use]
    pub const fn header(self) -> &'static str {
        match self {
            Self::Anonymous => "",
            Self::Bearer => "authorization",
            Self::ApiKeyHeader => "x-api-key",
            Self::GoogleApiKeyHeader => "x-goog-api-key",
        }
    }

    /// Renders the header value.
    #[must_use]
    pub fn value(self, credential: &str) -> String {
        match self {
            Self::Anonymous => String::new(),
            Self::Bearer => format!("Bearer {credential}"),
            Self::ApiKeyHeader | Self::GoogleApiKeyHeader => credential.to_owned(),
        }
    }
}

/// Everything needed to reach one endpoint.
///
/// Debug formatting redacts the credential value.
#[derive(Clone)]
pub struct Endpoint {
    /// Base URL without a trailing slash.
    pub base_url: String,
    /// Credential value.
    pub credential: String,
    /// How the credential is presented.
    pub auth: AuthStyle,
    /// Headers sent with every request, after the authentication header.
    ///
    /// A gateway that routes by conversation needs a header naming the
    /// conversation, and one that expects a client to identify itself needs a
    /// user agent. Both are facts about the endpoint rather than about a
    /// dialect, so they live here rather than in the request builder.
    pub headers: Vec<(String, String)>,
    /// Whether outbound requests are refused, except to a loopback host.
    pub offline: bool,
    /// The private address the user agreed to reach over plain HTTP, when they
    /// did. See [`validate_url_agreed`].
    pub plain_http: Option<String>,
    /// Where each request and its response are recorded, when tracing is on.
    pub trace: Option<std::sync::Arc<TraceSink>>,
    /// Asked for the credential before each request, for one that runs out and
    /// is replaced while the endpoint is in use. `credential` is then only the
    /// first of them.
    pub renewed: Option<CurrentCredential>,
    /// What tells a named account from the provider's usual one, `@work`.
    /// Never sent: what one account's reasoning is encrypted for, another
    /// cannot read, so it says whose an answer is.
    pub account: String,
}

/// Returns the credential to use now.
pub type CurrentCredential = std::sync::Arc<dyn Fn() -> Result<String> + Send + Sync>;

impl fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Endpoint")
            .field("base_url", &self.base_url)
            .field("credential", &"[REDACTED]")
            .field("auth", &self.auth)
            .field(
                "headers",
                &self
                    .headers
                    .iter()
                    .map(|(name, value)| {
                        let shown = if redact::is_secret_header(name) {
                            "[REDACTED]"
                        } else {
                            value.as_str()
                        };
                        (name.as_str(), shown)
                    })
                    .collect::<Vec<_>>(),
            )
            .field("offline", &self.offline)
            .field("plain_http", &self.plain_http)
            .field("trace", &if self.trace.is_some() { "on" } else { "off" })
            .field("renewed", &self.renewed.is_some())
            .field("account", &self.account)
            .finish()
    }
}

impl Endpoint {
    /// Builds an explicitly anonymous loopback endpoint without a credential.
    pub fn anonymous(base_url: impl Into<String>) -> Result<Self> {
        Self::anonymous_agreed(base_url, None)
    }

    /// Builds an anonymous endpoint that may also be the private address the
    /// user agreed to reach over plain HTTP.
    pub fn anonymous_agreed(base_url: impl Into<String>, plain_http: Option<&str>) -> Result<Self> {
        let mut endpoint = Self::new(base_url, "").with_auth(AuthStyle::Anonymous);
        endpoint.plain_http = plain_http.map(str::to_owned);
        endpoint.validate()?;
        Ok(endpoint)
    }

    /// Builds an endpoint.
    #[must_use]
    pub fn new(base_url: impl Into<String>, credential: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            credential: credential.into(),
            auth: AuthStyle::Bearer,
            headers: Vec::new(),
            offline: false,
            plain_http: None,
            trace: None,
            renewed: None,
            account: String::new(),
        }
    }

    /// Adds a header sent with every request.
    #[must_use]
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Adds a header only when a value is present.
    #[must_use]
    pub fn with_header_when(self, name: &str, value: Option<impl Into<String>>) -> Self {
        match value {
            Some(value) => self.with_header(name, value),
            None => self,
        }
    }

    /// Sets the authentication style.
    #[must_use]
    pub const fn with_auth(mut self, auth: AuthStyle) -> Self {
        self.auth = auth;
        self
    }

    /// Refuses every request to a host other than loopback when set.
    #[must_use]
    pub const fn offline(mut self, offline: bool) -> Self {
        self.offline = offline;
        self
    }

    /// Validates the base URL and anonymous loopback restrictions.
    pub fn validate(&self) -> Result<()> {
        use rune_core::error::RuneError;

        validate_url_agreed(&self.base_url, self.plain_http.as_deref())?;
        if self.auth == AuthStyle::Anonymous {
            let agreed =
                self.plain_http.is_some() && self.plain_http == private_http_host(&self.base_url);
            if !is_loopback_url(&self.base_url) && !agreed {
                return Err(RuneError::invalid_field(
                    "anonymous",
                    "anonymous endpoints must use a loopback host",
                ));
            }
            if !self.credential.is_empty() {
                return Err(RuneError::invalid_field(
                    "credential",
                    "an anonymous endpoint must not have a credential",
                ));
            }
        }
        Ok(())
    }

    /// Adds authentication only for credential-bearing endpoints.
    pub(crate) fn authenticate(&self, request: FetchRequest) -> NetResult<FetchRequest> {
        if self.auth == AuthStyle::Anonymous {
            self.validate().map_err(|err| {
                NetError::new(FailureKind::InvalidRequest, err.message().to_owned())
            })?;
            Ok(request)
        } else {
            let value = match &self.renewed {
                Some(current) => {
                    let credential = current().map_err(NetError::from_rune_error)?;
                    self.auth.value(&credential)
                }
                None => self.auth.value(&self.credential),
            };
            Ok(request.with_header(self.auth.header(), value))
        }
    }

    /// Joins a request path onto the base URL.
    #[must_use]
    pub fn url_for(&self, path: &str) -> String {
        format!("{}{}", self.base_url.trim_end_matches('/'), path)
    }
}

/// Validates an endpoint URL.
///
/// Requires HTTPS, except for a loopback address, where plain HTTP is the only
/// thing a local server provides. The authority must contain a host. Control
/// characters are refused even at the boundaries, before trimming whitespace.
pub fn validate_url(url: &str) -> Result<()> {
    validate_url_agreed(url, None)
}

/// [`validate_url`], also accepting plain HTTP to the private address `agreed`,
/// which the user allowed for this connection knowing that nothing sent there
/// is encrypted.
pub fn validate_url_agreed(url: &str, agreed: Option<&str>) -> Result<()> {
    use rune_core::error::{ErrorCode, RuneError};

    if url.chars().any(char::is_control) {
        return Err(RuneError::invalid_field(
            "base_url",
            "contains a control character",
        ));
    }

    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err(RuneError::missing_field("base_url"));
    }
    if trimmed.len() > MAX_URL_BYTES {
        return Err(RuneError::too_large(
            "base_url",
            trimmed.len(),
            MAX_URL_BYTES,
        ));
    }

    let lower = trimmed.to_ascii_lowercase();
    let rest = if let Some(rest) = lower.strip_prefix("https://") {
        rest
    } else if let Some(rest) = lower.strip_prefix("http://") {
        let private = private_http_host(trimmed);
        if private.is_some() && private.as_deref() == agreed {
            rest
        } else if let Some(host) = private {
            return Err(RuneError::invalid_field(
                "base_url",
                format!("plain HTTP to {host} would send your key and your code unencrypted"),
            )
            .with_hint(
                "use an https:// URL, or accept that for this connection with `rune connect NAME --url URL --plain-http`",
            ));
        } else if is_loopback_host(host_of(rest)) {
            rest
        } else if is_house_name(host_of(rest)) {
            return Err(RuneError::invalid_field(
                "base_url",
                "http:// needs the number of the server and not its name, as in http://192.168.1.20:8000; a name can point elsewhere tomorrow",
            )
            .with_hint("use an https:// URL, or the number of the server"));
        } else {
            return Err(RuneError::invalid_field(
                "base_url",
                "http:// is only accepted for this machine, or for a number of your own network such as 192.168.1.20 when you agree",
            )
            .with_hint("use an https:// URL, or a local endpoint"));
        }
    } else {
        return Err(RuneError::invalid_field(
            "base_url",
            "must start with https://, or with http:// for a server on this machine",
        ));
    };

    if host_of(rest).is_empty() {
        return Err(RuneError::invalid_field("base_url", "has no host"));
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err(RuneError::invalid_field("base_url", "contains whitespace"));
    }
    if trimmed.contains('@') {
        return Err(
            RuneError::invalid_field("base_url", "must not embed credentials")
                .with_hint("supply the credential separately"),
        );
    }
    if trimmed.contains('#') {
        return Err(RuneError::invalid_field(
            "base_url",
            "must not have a fragment",
        ));
    }

    let _ = ErrorCode::InvalidField;
    Ok(())
}

/// Extracts the host from the part of a URL after the scheme.
///
/// A bracketed IPv6 literal is returned with its brackets removed, because the
/// colons inside it are not a port separator.
pub(crate) fn host_of(after_scheme: &str) -> &str {
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    // Strip any user information, which is rejected separately.
    let authority = authority.rsplit('@').next().unwrap_or(authority);

    if let Some(rest) = authority.strip_prefix('[') {
        // A bracketed literal ends at the closing bracket.
        return rest.split(']').next().unwrap_or(rest);
    }

    authority.split(':').next().unwrap_or(authority)
}

/// Whether a name can only be one of the user's own network.
fn is_house_name(host: &str) -> bool {
    !host.contains('.')
        || [".local", ".lan", ".home", ".internal", ".home.arpa"]
            .iter()
            .any(|end| host.ends_with(end))
}

/// Returns true when a host is a loopback address.
pub(crate) fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

/// Returns the address a plain HTTP URL names when it is one on a private
/// network: 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16 or fc00::/7.
///
/// Only a written address counts. A name can stand for a private address now
/// and a public one at the next request. Link-local and shared provider
/// addresses do not count: other people's machines answer there too.
#[must_use]
pub fn private_http_host(url: &str) -> Option<String> {
    let lower = url.trim().to_ascii_lowercase();
    let host = host_of(lower.strip_prefix("http://")?);
    is_private_host(host).then(|| host.to_owned())
}

fn is_private_host(host: &str) -> bool {
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(address)) => address.is_private(),
        Ok(std::net::IpAddr::V6(address)) => address.is_unique_local(),
        Err(_) => false,
    }
}

/// Returns true when a URL names this machine or an address on a private
/// network, where a model server is one the user runs.
#[must_use]
pub fn is_own_network_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    let host = host_of(lower.split_once("://").map_or("", |(_, rest)| rest));
    is_loopback_host(host) || is_private_host(host)
}

/// Returns true when a URL names a loopback host.
///
/// Offline mode still reaches a model server on this machine, so the offline
/// checks ask this rather than refusing every endpoint.
#[must_use]
pub fn is_loopback_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    let rest = lower.split_once("://").map_or("", |(_, rest)| rest);
    is_loopback_host(host_of(rest))
}

/// Outcome of one streaming request.
#[derive(Clone, Debug, Default)]
pub struct StreamOutcome {
    /// Every event in arrival order.
    pub events: Vec<ProviderEvent>,
    /// Final usage, with unreported counts absent.
    pub usage: crate::stream::Usage,
    /// Provider state to store with the assistant message.
    pub replay: Option<String>,
    /// The `dialect:model` that answered, once whoever asked has noted it.
    pub origin: Option<String>,
    /// Normalized stop reason.
    pub finish: Option<crate::stream::FinishReason>,
    /// What the provider named as the reason, when it declined on policy grounds.
    pub refusal: Option<String>,
    /// Whether this is what arrived before the stream was cut.
    pub interrupted: bool,
    /// Whether the endpoint refused the reasoning of earlier answers, so that the
    /// request was sent again without it.
    pub reasoning_refused: bool,
}

impl StreamOutcome {
    /// Returns the concatenated assistant text.
    #[must_use]
    pub fn text(&self) -> String {
        let mut out = String::new();
        for event in &self.events {
            if let ProviderEvent::TextDelta { delta } = event {
                out.push_str(delta);
            }
        }
        out
    }

    /// Returns the concatenated reasoning text.
    #[must_use]
    pub fn reasoning(&self) -> String {
        let mut out = String::new();
        for event in &self.events {
            if let ProviderEvent::ReasoningDelta { delta } = event {
                out.push_str(delta);
            }
        }
        out
    }

    /// Returns the completed tool calls.
    #[must_use]
    pub fn tool_calls(&self) -> Vec<(String, String, String)> {
        self.events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::ToolCallEnd { id, arguments } => {
                    let name = self
                        .events
                        .iter()
                        .find_map(|candidate| match candidate {
                            ProviderEvent::ToolCallStart { id: start, name } if start == id => {
                                Some(name.clone())
                            }
                            _ => None,
                        })
                        .unwrap_or_default();
                    Some((id.to_string(), name, arguments.clone()))
                }
                _ => None,
            })
            .collect()
    }
}

/// Builds the HTTP agent used for every request.
///
/// One agent per process, so connections are reused rather than re-established.
#[cfg(not(target_family = "wasm"))]
#[must_use]
pub fn agent() -> ureq::Agent {
    use ureq::unversioned::resolver::DefaultResolver;
    use ureq::unversioned::transport::{
        ConnectProxyConnector, Connector, RustlsConnector, SocksConnector, TcpConnector,
    };

    let config = ureq::Agent::config_builder()
        .timeout_connect(Some(CONNECT_TIMEOUT))
        // Callers supply each request's total budget through FetchRequest.
        .timeout_global(None)
        .http_status_as_error(false)
        .proxy(env_proxy(&|name| std::env::var(name).ok()))
        .tls_config(crate::roots::Roots::from_environment().tls_config())
        .build();
    // Match ureq's SOCKS, CONNECT, TCP and rustls chain, adding cancellable
    // socket reads below TLS so a silent response can release its reader.
    let connector =
        ().chain(SocksConnector::default())
            .chain(ConnectProxyConnector::default())
            .chain(TcpConnector::default())
            .chain(interrupt::StreamConnector)
            .chain(RustlsConnector::default());
    ureq::Agent::with_parts(config, connector, DefaultResolver::default())
}

/// Variables naming a proxy, in the order they are read.
///
/// Every model endpoint is HTTPS except a loopback one, which never uses a
/// proxy, so the HTTPS names come first whatever the target scheme.
pub const PROXY_VARIABLES: &[&str] = &[
    "HTTPS_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
    "HTTP_PROXY",
    "http_proxy",
];

/// The first non-empty proxy variable and its value.
#[cfg(not(target_family = "wasm"))]
fn proxy_variable(lookup: &dyn Fn(&str) -> Option<String>) -> Option<(&'static str, String)> {
    PROXY_VARIABLES.iter().find_map(|name| {
        lookup(name)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .map(|value| (*name, value))
    })
}

/// The proxy named in the environment, with loopback hosts and `NO_PROXY` exempt.
///
/// A value that is not a proxy URL is ignored; [`proxy_warning`] says so.
#[cfg(not(target_family = "wasm"))]
#[must_use]
pub fn env_proxy(lookup: &dyn Fn(&str) -> Option<String>) -> Option<ureq::Proxy> {
    let (_, value) = proxy_variable(lookup)?;
    let parsed = ureq::Proxy::new(&value).ok()?;
    let mut builder = ureq::Proxy::builder(parsed.protocol())
        .host(parsed.host())
        .port(parsed.port());
    if let Some(username) = parsed.username() {
        builder = builder.username(username);
    }
    if let Some(password) = parsed.password() {
        builder = builder.password(password);
    }
    let listed = ["NO_PROXY", "no_proxy"]
        .iter()
        .find_map(|name| lookup(name).filter(|value| !value.trim().is_empty()))
        .unwrap_or_default();
    for host in listed
        .split(',')
        .map(str::trim)
        .filter(|host| !host.is_empty())
        .chain(["localhost", "127.0.0.1", "::1", "[::1]"])
    {
        builder = builder.no_proxy(host);
    }
    builder.build().ok()
}

/// The startup warning for a proxy variable that is not a proxy URL.
#[cfg(not(target_family = "wasm"))]
#[must_use]
pub fn proxy_warning(lookup: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let (name, value) = proxy_variable(lookup)?;
    ureq::Proxy::new(&value)
        .is_err()
        .then(|| format!("ignoring {name}: not a proxy URL"))
}

/// Adds headers to a request of either typestate.
///
/// `get` and `post` produce different builder types, so the headers are applied
/// through a generic helper rather than a value both branches could share.
#[cfg(not(target_family = "wasm"))]
fn with_headers<Any>(
    mut builder: ureq::RequestBuilder<Any>,
    headers: &[(String, String)],
) -> ureq::RequestBuilder<Any> {
    for (name, value) in headers {
        builder = builder.header(name, value);
    }
    builder
}

/// Applies a request's own bounds and redirect policy to a request of either
/// typestate.
///
/// A whole-request timeout bounds the exchange; leaving it unset keeps a
/// streamed generation open, and the head timeout bounds the wait for the
/// endpoint to start answering instead. Each is applied only when given, so a
/// client that carries its own bound keeps it.
#[cfg(not(target_family = "wasm"))]
fn with_bounds<Any>(
    builder: ureq::RequestBuilder<Any>,
    request: &FetchRequest,
) -> ureq::RequestBuilder<Any> {
    let mut config = builder.config();
    if let Some(timeout) = request.timeout {
        config = config.timeout_global(Some(timeout));
    }
    if let Some(head_timeout) = request.head_timeout {
        config = config.timeout_recv_response(Some(head_timeout));
    }
    // A proxy would be handed what the user agreed to send across their own
    // network and no further.
    if private_http_host(&request.url).is_some() {
        config = config.proxy(None);
    }
    if !request.follow_redirects {
        // No redirect is followed, and the redirect response is returned.
        config = config.max_redirects(0);
    }
    config.build()
}

/// Performs one request over a client.
///
/// The single place a request becomes a client call, so the pooled transport
/// and the plain client cannot drift apart in how they set headers, apply a
/// timeout, or read the media type.
#[cfg(not(target_family = "wasm"))]
fn send_over(
    client: &ureq::Agent,
    request: &FetchRequest,
) -> NetResult<crate::fetch::FetchResponse> {
    use crate::fetch::{FetchResponse, Method};

    let response = match request.method {
        Method::Get => with_bounds(
            with_headers(client.get(&request.url), &request.headers),
            request,
        )
        .call(),
        Method::Post => with_bounds(
            with_headers(client.post(&request.url), &request.headers),
            request,
        )
        .send(&request.body),
    }
    .map_err(|err| {
        refused_locally(&err, &request.url)
            .unwrap_or_else(|| classify_transport_error(&err, &request.url))
    })?;

    let status = response.status().as_u16();
    let header = |name: &str| {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    };
    let content_type =
        header("content-type").unwrap_or_else(|| "application/octet-stream".to_owned());
    let retry_after = header("retry-after");
    let retry_after_ms = header("retry-after-ms");
    let date = header("date");
    let should_retry = header("x-should-retry");
    let location = header("location");
    Ok(FetchResponse {
        status,
        content_type,
        retry_after,
        retry_after_ms,
        date,
        should_retry,
        location,
        body: Box::new(response.into_body().into_reader()),
    })
}

/// The built-in [`Fetch`], over a pooled blocking client.
///
/// One instance per process keeps the connection pool alive across requests.
/// Created with [`UreqFetch::new`] and passed by reference, so every request
/// reuses the same pool.
///
/// Absent on a target where the client cannot build. Such a target supplies its
/// own [`Fetch`] and reaches every function here through the trait.
#[cfg(not(target_family = "wasm"))]
#[derive(Debug)]
pub struct UreqFetch {
    client: ureq::Agent,
}

#[cfg(not(target_family = "wasm"))]
impl UreqFetch {
    /// Builds the transport over its own pooled client.
    #[must_use]
    pub fn new() -> Self {
        Self { client: agent() }
    }
}

#[cfg(not(target_family = "wasm"))]
impl Default for UreqFetch {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(not(target_family = "wasm"))]
impl Fetch for UreqFetch {
    fn send(&self, request: FetchRequest) -> NetResult<crate::fetch::FetchResponse> {
        send_over(&self.client, &request)
    }
}

#[cfg(not(target_family = "wasm"))]
impl Fetch for ureq::Agent {
    /// Sends over a client the caller already holds.
    ///
    /// A client built per request reuses no connection, so this is for a caller
    /// holding one already. A caller with none uses [`UreqFetch`].
    fn send(&self, request: FetchRequest) -> NetResult<crate::fetch::FetchResponse> {
        send_over(self, &request)
    }
}

/// Sends a streaming request and reduces the response.
///
/// Returns a retryable error for a transient failure and a permanent one for a
/// rejected request, which is the distinction the caller acts on.
pub fn stream_completion(
    client: &dyn Fetch,
    endpoint: &Endpoint,
    provider: &dyn Provider,
    plan: &RequestPlan,
    timeouts: impl Into<RequestTimeouts>,
    cancel: &dyn Fn() -> bool,
) -> NetResult<StreamOutcome> {
    stream_completion_observed(
        client,
        endpoint,
        provider,
        plan,
        timeouts,
        cancel,
        &mut |_| {},
    )
}

/// Sends a streaming request and reports each event as it is decoded.
///
/// The observer is called while the body is still arriving, which is what makes
/// a response appear as it is produced rather than once it has finished. It sees
/// every event the reducer produces, in order, and its return value is ignored:
/// presenting a delta must never be able to fail a request.
pub fn stream_completion_observed(
    client: &dyn Fetch,
    endpoint: &Endpoint,
    provider: &dyn Provider,
    plan: &RequestPlan,
    timeouts: impl Into<RequestTimeouts>,
    cancel: &dyn Fn() -> bool,
    observe: &mut dyn FnMut(&ProviderEvent),
) -> NetResult<StreamOutcome> {
    stream_completion_encoded(
        client, endpoint, provider, plan, None, timeouts, cancel, observe,
    )
}

/// Like [`stream_completion_observed`], sending `encoded` as the body when it
/// is given.
///
/// `encoded` must be exactly the JSON text `provider.build_request(plan)`
/// serializes to. A caller that already serialized the request, to measure
/// it, passes that text here so a long conversation is not serialized twice
/// for every request.
///
/// Some models accept the reasoning they wrote only behind the very text they wrote
/// it for. When the endpoint refuses it, because the instructions or the tools are
/// others now, the request is sent once more without any.
#[allow(clippy::too_many_arguments)]
pub fn stream_completion_encoded(
    client: &dyn Fetch,
    endpoint: &Endpoint,
    provider: &dyn Provider,
    plan: &RequestPlan,
    encoded: Option<String>,
    timeouts: impl Into<RequestTimeouts>,
    cancel: &dyn Fn() -> bool,
    observe: &mut dyn FnMut(&ProviderEvent),
) -> NetResult<StreamOutcome> {
    let timeouts = timeouts.into();
    let sent = stream_once(
        client, endpoint, provider, plan, encoded, timeouts, cancel, observe,
    );
    let refused = sent.as_ref().is_err_and(NetError::refuses_reasoning);
    let Some(bare) = refused
        .then(|| crate::normalize::without_reasoning(plan))
        .flatten()
    else {
        return sent;
    };
    let mut outcome = stream_once(
        client, endpoint, provider, &bare, None, timeouts, cancel, observe,
    )?;
    outcome.reasoning_refused = true;
    Ok(outcome)
}

/// Where Anthropic's API is told which betas a request uses.
const BETA_HEADER: &str = "anthropic-beta";

#[allow(clippy::too_many_arguments)]
fn stream_once(
    client: &dyn Fetch,
    endpoint: &Endpoint,
    provider: &dyn Provider,
    plan: &RequestPlan,
    encoded: Option<String>,
    timeouts: RequestTimeouts,
    cancel: &dyn Fn() -> bool,
    observe: &mut dyn FnMut(&ProviderEvent),
) -> NetResult<StreamOutcome> {
    if endpoint.offline && !is_loopback_url(&endpoint.base_url) {
        return Err(
            NetError::new(FailureKind::PolicyDenied, "outbound requests are disabled")
                .with_hint("remove the offline setting to reach a provider"),
        );
    }

    // A body encoded before normalising no longer matches the request.
    let normalized = crate::normalize::for_request(plan, provider.name());
    let encoded = encoded.filter(|_| matches!(normalized, std::borrow::Cow::Borrowed(_)));
    let plan: &RequestPlan = &normalized;

    provider
        .validate(plan)
        .map_err(|err| NetError::new(FailureKind::InvalidRequest, err.message().to_owned()))?;

    let encoded = if let Some(encoded) = encoded {
        encoded
    } else {
        let body = provider
            .build_request(plan)
            .map_err(|err| NetError::new(FailureKind::InvalidRequest, err.message().to_owned()))?;
        serde_json::to_string(&body)?
    };

    let path = provider
        .completion_path(plan)
        .map_err(|err| NetError::new(FailureKind::InvalidRequest, err.message().to_owned()))?;
    let url = endpoint.url_for(&path);

    let mut request = endpoint.authenticate(
        FetchRequest::post(url, encoded.into_bytes())
            .with_head_timeout(Some(timeouts.head))
            .with_timeout(timeouts.total)
            .with_redirects(false)
            .with_header("content-type", "application/json")
            .with_header("accept", "text/event-stream"),
    )?;

    // The endpoint's own headers come after the dialect's, so an endpoint that
    // names a header the dialect also sets wins rather than being overwritten.
    let mut beta = (provider.name() == crate::anthropic::NAME)
        .then(|| crate::anthropic::beta(plan))
        .flatten();
    for (name, mut value) in provider
        .extra_headers()
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .chain(endpoint.headers.iter().cloned())
    {
        // One header lists them all, so the request's own joins the user's.
        if name.eq_ignore_ascii_case(BETA_HEADER)
            && let Some(beta) = beta.take()
        {
            value = format!("{value},{beta}");
        }
        // A process can hold several conversations, and each goes by its own name.
        let value = match &plan.conversation {
            Some(name) if value == crate::providers::conversation_id() => name.clone(),
            _ => value,
        };
        request = request.with_header(name, value);
    }
    if let Some(beta) = beta {
        request = request.with_header(BETA_HEADER, beta);
    }

    let mut trace = begin_trace(endpoint, &request);
    let started = Instant::now();
    let response = send(client, request, cancel)?;
    if let Some(entry) = trace.as_mut() {
        entry.status(response.status);
    }
    check_request_timeout(started, timeouts.total)?;
    refuse_redirect(response.status)?;

    if response.status >= 400 {
        let now = response
            .date
            .as_deref()
            .and_then(crate::error::parse_date)
            .unwrap_or_else(now_timestamp);
        // The finer `retry-after-ms` wins when both are sent.
        let retry_after = response
            .retry_after_ms
            .as_deref()
            .and_then(crate::error::parse_retry_after_ms)
            .or_else(|| {
                response
                    .retry_after
                    .as_deref()
                    .and_then(|raw| crate::error::parse_retry_after(raw, now))
            });
        let should_retry = response
            .should_retry
            .as_deref()
            .and_then(crate::error::parse_should_retry);
        let text = read_bounded_text(response.body, 64 * 1024);
        if let Some(mut entry) = trace {
            entry.chunk(text.as_bytes());
            entry.finish();
        }
        check_request_timeout(started, timeouts.total)?;
        let sanitized = redact::redact(&text);
        let mut error = NetError::classify_status(response.status, &sanitized);
        let retry_after = retry_after.or_else(|| {
            let limited = matches!(
                error.kind(),
                FailureKind::RateLimited | FailureKind::QuotaExceeded | FailureKind::PlanInactive
            );
            let body = limited.then(|| serde_json::from_str(&text).ok())??;
            crate::error::reset_in(&body, now)
        });
        if error.hint().is_none() {
            // From 500 on the fault is the server's, whatever was asked.
            error = error.with_hint(if response.status >= 500 {
                "the provider has a problem of its own; try again later or use another model"
                    .to_owned()
            } else {
                format!("provider `{}` rejected the request", provider.name())
            });
        }
        // The endpoint's own delay is used when it named one. Otherwise none is
        // attached, and the caller's backoff decides.
        if let Some(millis) = retry_after {
            error = error.with_retry_after(millis);
        }
        if let Some(verdict) = should_retry {
            error = error.with_should_retry(verdict);
        }
        if provider.reasoning_source() == crate::chatgpt::NAME {
            error = crate::chatgpt::explained(error, &text, &endpoint.account);
        }
        return Err(error);
    }
    // Some servers call every answer that, a stream of events too.
    let kind = response.content_type.trim_start().to_ascii_lowercase();
    let head = kind.starts_with("text/html").then(Head::default);
    let body = match &head {
        Some(head) => head.of(response.body),
        None => response.body,
    };
    let read = read_stream_started(
        body,
        provider,
        Some(plan),
        timeouts,
        started,
        cancel,
        observe,
        trace,
    );
    if let Some(page) = head.and_then(|head| head.page()) {
        let base = endpoint.base_url.as_str();
        let address = host_of(base.split_once("://").map_or(base, |(_, rest)| rest));
        return Err(a_web_page(address, Box::new(std::io::Cursor::new(page))));
    }
    read
}

/// Sends a request that `cancel` can interrupt while its answer is awaited.
pub(crate) fn send(
    client: &dyn Fetch,
    request: FetchRequest,
    cancel: &dyn Fn() -> bool,
) -> NetResult<crate::fetch::FetchResponse> {
    #[cfg(not(target_family = "wasm"))]
    return interrupt::send_cancellable(client, request, cancel);
    #[cfg(target_family = "wasm")]
    {
        if cancel() {
            return Err(cancelled());
        }
        client.send(request)
    }
}

/// Records a request about to be sent, when the endpoint is traced.
fn begin_trace(endpoint: &Endpoint, request: &FetchRequest) -> Option<TraceEntry> {
    endpoint
        .trace
        .as_ref()
        .map(|sink| sink.begin(&request.url, &request.headers, &request.body))
}

/// One response to an outbound request that is not a model completion.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Fetched {
    /// HTTP status of the final response.
    pub status: u16,
    /// Media type as reported, parameters included.
    pub content_type: String,
    /// The `Location` header, when the response carried one.
    pub location: Option<String>,
    /// Response body.
    pub body: Vec<u8>,
}

/// Largest body any outbound tool request will hold.
pub const MAX_FETCH_BYTES: u64 = 16 * 1024 * 1024;

/// A user agent used by the tool-facing client.
///
/// Names the program and its version so a server that rate limits or blocks can
/// see who is asking, rather than receiving an unnamed scraper.
pub const TOOL_USER_AGENT: &str = concat!(
    "Mozilla/5.0 (compatible; rune/",
    env!("CARGO_PKG_VERSION"),
    "; +https://github.com/AadiXC0DE/Rune)"
);

/// Fetches a URL this build chose, following any redirect.
///
/// Lives here rather than with its callers because every outbound request has
/// to pass through this module: it is the one place where the address, scheme,
/// and credential refusals are enforced, and a second client elsewhere would be
/// a way around them.
///
/// The chain is followed without being seen, so an address a model or a user
/// supplied goes through [`fetch_hop_checked`] instead, whose caller vets every
/// hop and its resolved addresses.
///
/// Absent on a target where the built-in client cannot build. Such a target
/// reaches the endpoint through [`stream_completion`] and its own [`Fetch`], or
/// not at all.
#[cfg(not(target_family = "wasm"))]
pub fn fetch_url(url: &str, accept: &str, timeout: Duration) -> NetResult<Fetched> {
    fetch(url, accept, timeout, true)
}

/// Fetches one URL for a tool, without following a redirect.
///
/// A redirect comes back as it is, with its status and `Location`. A client
/// that followed the chain itself would have requested every address on it
/// before the tool could check one, so a public page redirecting to a private
/// address would be fetched; the tool follows the chain instead, checking each
/// address before it is requested.
/// For a user-supplied URL, use [`fetch_hop_checked`] to vet DNS results as well.
#[cfg(not(target_family = "wasm"))]
pub fn fetch_hop(url: &str, accept: &str, timeout: Duration) -> NetResult<Fetched> {
    fetch(url, accept, timeout, false)
}

/// Fetches one hop after checking every resolved destination address.
///
/// Resolution consumes the same timeout as the request. The client receives
/// only the checked socket addresses, so it cannot resolve the hostname again
/// unchecked. The original URL is retained for the Host header and TLS peer
/// verification. A proxy is refused unless NO_PROXY bypasses it, because a
/// proxy may resolve the target independently of the vetted DNS result.
#[cfg(not(target_family = "wasm"))]
pub fn fetch_hop_checked(
    url: &str,
    accept: &str,
    timeout: Duration,
    check_address: impl FnMut(std::net::IpAddr) -> Result<()>,
) -> Result<Fetched> {
    use ureq::unversioned::{resolver::DefaultResolver, transport::DefaultConnector};

    fetch_hop_checked_with(
        url,
        accept,
        timeout,
        check_address,
        &DefaultResolver::default(),
        DefaultConnector::default(),
        agent().config().clone(),
    )
}

#[cfg(not(target_family = "wasm"))]
#[derive(Debug)]
struct PinnedResolver {
    uri: ureq::http::Uri,
    addresses: ureq::unversioned::resolver::ResolvedSocketAddrs,
}

#[cfg(not(target_family = "wasm"))]
impl ureq::unversioned::resolver::Resolver for PinnedResolver {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        _config: &ureq::config::Config,
        _timeout: ureq::unversioned::transport::NextTimeout,
    ) -> std::result::Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        if uri.authority() != self.uri.authority() || uri.scheme() != self.uri.scheme() {
            return Err(ureq::Error::HostNotFound);
        }
        Ok(self.addresses.clone())
    }
}

#[cfg(not(target_family = "wasm"))]
fn fetch_hop_checked_with(
    url: &str,
    accept: &str,
    timeout: Duration,
    mut check_address: impl FnMut(std::net::IpAddr) -> Result<()>,
    resolver: &impl ureq::unversioned::resolver::Resolver,
    connector: impl ureq::unversioned::transport::Connector,
    config: ureq::config::Config,
) -> Result<Fetched> {
    use rune_core::error::{ErrorCode, RuneError};
    use ureq::unversioned::transport::NextTimeout;

    let started = Instant::now();
    let uri = url
        .parse::<ureq::http::Uri>()
        .map_err(|error| RuneError::invalid_field("url", error.to_string()))?;
    if config.proxy().is_some_and(|proxy| !proxy.is_no_proxy(&uri)) {
        return Err(RuneError::new(
            ErrorCode::Unsupported,
            "web fetch cannot pin the destination through a proxy",
        )
        .with_hint("use NO_PROXY for this host to connect to its vetted address directly"));
    }
    let addresses = resolver
        .resolve(
            &uri,
            &config,
            NextTimeout {
                after: timeout.into(),
                reason: ureq::Timeout::Resolve,
            },
        )
        .map_err(|error| classify_transport_error(&error, url).to_rune_error())?;
    if addresses.is_empty() {
        return Err(classify_transport_error(&ureq::Error::HostNotFound, url).to_rune_error());
    }
    for address in &addresses {
        check_address(address.ip())?;
    }
    let remaining = timeout.saturating_sub(started.elapsed());
    if remaining.is_zero() {
        return Err(RuneError::new(
            ErrorCode::Timeout,
            "the web fetch timeout ran out while resolving the destination",
        ));
    }
    let client = ureq::Agent::with_parts(config, connector, PinnedResolver { uri, addresses });
    fetch_over(&client, url, accept, remaining, false).map_err(|error| error.to_rune_error())
}

/// Performs one bounded GET and holds its body.
#[cfg(not(target_family = "wasm"))]
fn fetch(url: &str, accept: &str, timeout: Duration, follow_redirects: bool) -> NetResult<Fetched> {
    fetch_over(&UreqFetch::new(), url, accept, timeout, follow_redirects)
}

#[cfg(not(target_family = "wasm"))]
fn fetch_over(
    client: &dyn Fetch,
    url: &str,
    accept: &str,
    timeout: Duration,
    follow_redirects: bool,
) -> NetResult<Fetched> {
    send_for_tool(
        client,
        FetchRequest::get(url)
            .with_header("user-agent", TOOL_USER_AGENT)
            .with_header("accept", accept)
            .with_timeout(Some(timeout))
            .with_redirects(follow_redirects),
    )
}

/// Sends one request to a service's API for a tool and holds the answer,
/// whatever its status.
///
/// The request names this program and never follows a redirect: it may carry a
/// key in a header, which belongs to the address it was made for and no other.
#[cfg(not(target_family = "wasm"))]
pub fn call_service(request: FetchRequest) -> NetResult<Fetched> {
    validate_url(&request.url)
        .map_err(|err| NetError::new(FailureKind::InvalidRequest, err.message().to_owned()))?;
    send_for_tool(
        &UreqFetch::new(),
        request
            .with_header("user-agent", TOOL_USER_AGENT)
            .with_redirects(false),
    )
}

/// Performs one bounded request and holds its body.
#[cfg(not(target_family = "wasm"))]
fn send_for_tool(client: &dyn Fetch, request: FetchRequest) -> NetResult<Fetched> {
    let response = client.send(request)?;

    let mut body = Vec::new();
    // One byte past the bound, so an oversized body is refused rather than
    // silently truncated into a decode failure.
    let limit = MAX_FETCH_BYTES.saturating_add(1);
    let mut reader = response.body.take(limit);
    reader.read_to_end(&mut body).map_err(NetError::from)?;
    if u64::try_from(body.len()).unwrap_or(u64::MAX) > MAX_FETCH_BYTES {
        return Err(NetError::new(
            FailureKind::InvalidRequest,
            "the response body is too large",
        )
        .with_hint("the tool refused to hold more than its body bound"));
    }

    Ok(Fetched {
        status: response.status,
        content_type: response.content_type,
        location: response.location,
        body,
    })
}

/// Asks an HTML results endpoint for a query.
///
/// Returns the answer as it came, status included, rather than parsed results:
/// what a result is, and which answers are a refusal, belongs with the tool.
/// What lives here is the request, so this module remains the only place that
/// opens a connection.
#[cfg(not(target_family = "wasm"))]
pub fn search_html(query: &str, endpoint: &str, timeout: Duration) -> NetResult<Fetched> {
    let escaped = percent_encode_query(query);
    let separator = if endpoint.contains('?') { '&' } else { '?' };
    fetch_url(
        &format!("{endpoint}{separator}q={escaped}"),
        "text/html,application/xhtml+xml;q=0.9,*/*;q=0.8",
        timeout,
    )
}

/// Escapes a query for a URL.
///
/// A space becomes `+`, which a search endpoint reads as a space, and every
/// other reserved byte is percent-encoded so a term carrying an ampersand or a
/// hash reaches the endpoint as one term rather than as several parameters.
#[must_use]
pub fn percent_encode_query(query: &str) -> String {
    let mut out = String::with_capacity(query.len());
    for byte in query.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(*byte));
            }
            b' ' => out.push('+'),
            other => {
                use std::fmt::Write as _;
                let _ = write!(out, "%{other:02X}");
            }
        }
    }
    out
}

/// Fetches the models an endpoint offers.
///
/// This is the one non-streaming request in this module. It exists because a
/// user cannot choose a model they cannot see: the identifier has to come from
/// the endpoint that will serve it, since the same name means different things
/// at different hosts and no compiled table can be complete.
///
/// A failure is returned rather than swallowed, because an empty list and an
/// unreachable endpoint are different answers and only one of them means the
/// provider has no models.
///
/// A listing served in pages is read to its end and returned as one document,
/// all within `timeout`. A page that fails fails the listing: a partial one
/// would say that a model the endpoint serves is not there.
pub fn list_models(
    client: &dyn Fetch,
    endpoint: &Endpoint,
    provider: &dyn Provider,
    timeout: Duration,
) -> NetResult<String> {
    if endpoint.offline && !is_loopback_url(&endpoint.base_url) {
        return Err(
            NetError::new(FailureKind::PolicyDenied, "outbound requests are disabled")
                .with_hint("remove the offline setting to reach a provider"),
        );
    }

    let path = provider.models_path().ok_or_else(|| {
        NetError::new(
            FailureKind::InvalidRequest,
            format!(
                "provider `{}` does not expose a model list",
                provider.name()
            ),
        )
        .with_hint("the model is used as given; check the provider's documentation")
    })?;

    let started = Instant::now();
    let first = list_page(client, endpoint, provider, path, timeout)?;
    let Ok(mut listing) = serde_json::from_str::<serde_json::Value>(&first) else {
        return Ok(first);
    };
    let Some(mut cursor) = next_page(&listing) else {
        return Ok(first);
    };
    let separator = if path.contains('?') { '&' } else { '?' };
    for _ in 1..MAX_LISTING_PAGES {
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(NetError::new(
                FailureKind::Timeout,
                "the model list did not arrive in time",
            ));
        }
        let page = format!("{path}{separator}{cursor}");
        let body = list_page(client, endpoint, provider, &page, remaining)?;
        let mut page: serde_json::Value = serde_json::from_str(&body).map_err(|err| {
            NetError::new(
                FailureKind::ProtocolViolation,
                format!("a page of the model list was not JSON: {err}"),
            )
        })?;
        let next = next_page(&page);
        for key in ["data", "models"] {
            if let (Some(all), Some(more)) = (
                listing
                    .get_mut(key)
                    .and_then(serde_json::Value::as_array_mut),
                page.get_mut(key).and_then(serde_json::Value::as_array_mut),
            ) {
                all.append(more);
            }
        }
        match next {
            // The same cursor again would ask for the same page for ever.
            Some(next) if next != cursor => cursor = next,
            _ => break,
        }
    }
    Ok(listing.to_string())
}

/// Most pages read from one model listing.
const MAX_LISTING_PAGES: usize = 50;

/// Largest page of a model listing. A gateway that describes several hundred
/// models sends about a megabyte.
const MAX_LISTING_BYTES: u64 = 8 * 1024 * 1024;

/// Returns whether something accepts connections at a loopback URL.
///
/// The connection is closed again without a byte being sent, so this says that
/// a server is running and nothing about which. Any other address is not tried.
#[cfg(not(target_family = "wasm"))]
#[must_use]
pub fn is_listening(url: &str, wait: Duration) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split('/').next().unwrap_or(rest);
    authority
        .parse::<std::net::SocketAddr>()
        .is_ok_and(|address| {
            address.ip().is_loopback()
                && std::net::TcpStream::connect_timeout(&address, wait).is_ok()
        })
}

/// Returns the query that asks for the page after this one, when there is one:
/// `after_id` from Anthropic's `last_id`, or `pageToken` from Gemini's
/// `nextPageToken`.
fn next_page(listing: &serde_json::Value) -> Option<String> {
    let text = |key: &str| {
        listing
            .get(key)
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty())
    };
    if listing.get("has_more").and_then(serde_json::Value::as_bool) == Some(true) {
        return text("last_id").map(|id| format!("after_id={}", percent_encode_query(id)));
    }
    text("nextPageToken").map(|token| format!("pageToken={}", percent_encode_query(token)))
}

/// Refuses an answer that sends the request on.
///
/// A redirect is followed with the headers of the request, and for several
/// providers the key is in one that nothing takes off on the way. It was given for
/// the configured address, so it goes to no other.
fn refuse_redirect(status: u16) -> NetResult<()> {
    if !(300..400).contains(&status) {
        return Ok(());
    }
    Err(NetError::new(
        FailureKind::InvalidRequest,
        format!("the endpoint answered HTTP {status} and sends requests on to another address"),
    )
    .with_hint(
        "Rune does not send a key on; set base_url to the address the provider names in its documentation",
    ))
}

/// Fetches one page of a model listing.
fn list_page(
    client: &dyn Fetch,
    endpoint: &Endpoint,
    provider: &dyn Provider,
    path: &str,
    timeout: Duration,
) -> NetResult<String> {
    let mut request = endpoint.authenticate(
        FetchRequest::get(endpoint.url_for(path))
            .with_redirects(false)
            .with_header("accept", "application/json"),
    )?;
    for (name, value) in provider
        .extra_headers()
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .chain(endpoint.headers.iter().cloned())
    {
        request = request.with_header(name, value);
    }

    // Each request supplies its own total budget. A listing is a small
    // document, so it gets the caller's listing budget here.
    let request = request.with_timeout(Some(timeout));
    let trace = begin_trace(endpoint, &request);
    let response = client.send(request)?;
    refuse_redirect(response.status)?;

    let text = read_bounded_text(response.body, MAX_LISTING_BYTES);
    if let Some(mut entry) = trace {
        entry.status(response.status);
        entry.chunk(text.as_bytes());
        entry.finish();
    }
    if response.status >= 400 {
        let mut error = NetError::classify_status(response.status, &redact::redact(&text));
        if error.hint().is_none() {
            error = error.with_hint(format!(
                "provider `{}` refused to list its models",
                provider.name()
            ));
        }
        if provider.reasoning_source() == crate::chatgpt::NAME {
            error = crate::chatgpt::explained(error, &text, &endpoint.account);
        }
        return Err(error);
    }
    Ok(text)
}

/// Reports events a reducer appended since a recorded length.
///
/// The reducer owns where an event lands in the vec, so what it appended is
/// read back rather than predicted.
fn report_new(events: &[ProviderEvent], before: usize, observe: &mut dyn FnMut(&ProviderEvent)) {
    for event in events.get(before..).unwrap_or_default() {
        observe(event);
    }
}

/// Largest piece of a streamed body read at once.
///
/// The decoder accepts any chunk boundary, so the body is read in pieces of a
/// fixed size rather than by line: a body that never sends a line break then
/// meets the decoder's bounds instead of growing one line without end.
const STREAM_CHUNK_BYTES: usize = 16 * 1024;

/// Chunks read ahead of the decoder before the reading thread waits.
#[cfg(not(target_family = "wasm"))]
const STREAM_CHUNKS_AHEAD: usize = 8;

/// Longest wait between checks for cancellation and stream deadlines.
#[cfg(not(target_family = "wasm"))]
const STREAM_POLL: Duration = Duration::from_millis(50);

/// Reads and reduces a streaming response body.
///
/// The body is read as it arrives, so each frame is reduced and reported as
/// soon as it is complete. Collecting the body first would hold the whole
/// answer back until the response ended, which is the behavior this path
/// exists to avoid. A cancellation is noticed while the endpoint is silent,
/// not only when it next sends something.
///
/// Public because a host that reaches an endpoint through its own [`Fetch`],
/// including one that runs where the built-in client cannot compile, reduces
/// the body with the same decoder, limits, and time budgets rather than a
/// second implementation that can disagree with this one.
/// The total budget starts here; `stream_completion_observed` also counts the
/// time spent sending the request and waiting for its response head.
pub fn read_stream(
    body: Box<dyn Read + Send>,
    provider: &dyn Provider,
    timeouts: impl Into<RequestTimeouts>,
    cancel: &dyn Fn() -> bool,
    observe: &mut dyn FnMut(&ProviderEvent),
) -> NetResult<StreamOutcome> {
    read_stream_started(
        body,
        provider,
        None,
        timeouts.into(),
        Instant::now(),
        cancel,
        observe,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn read_stream_started(
    body: Box<dyn Read + Send>,
    provider: &dyn Provider,
    plan: Option<&RequestPlan>,
    timeouts: RequestTimeouts,
    started: Instant,
    cancel: &dyn Fn() -> bool,
    observe: &mut dyn FnMut(&ProviderEvent),
    trace: Option<TraceEntry>,
) -> NetResult<StreamOutcome> {
    let mut state = StreamState::new(provider, plan, observe, timeouts, started, trace);
    let result = feed(body, &mut state, cancel).and_then(|()| state.finish());
    result.map_err(|err| state.attach_partial(err))
}

/// Feeds a body to the decoder on a thread of its own.
///
/// The body is read on a helper thread while this one checks cancellation and
/// deadlines between bounded handovers. The built-in socket transport polls
/// the helper's stop signal below TLS; ending decoding stops and joins that
/// reader, releasing the connection even when the endpoint is silent. An
/// arbitrary host-supplied blocking reader still needs its host to interrupt it.
#[cfg(not(target_family = "wasm"))]
fn feed(
    body: Box<dyn Read + Send>,
    state: &mut StreamState<'_>,
    cancel: &dyn Fn() -> bool,
) -> NetResult<()> {
    use rune_core::channel::RecvTimeoutError;

    let chunks = interrupt::StreamReader::spawn(body).map_err(NetError::from)?;

    loop {
        if cancel() {
            return Err(cancelled());
        }
        state.check_request_timeout()?;
        let wait = state
            .head_wait_remaining()
            .or_else(|| state.idle_wait_remaining())
            .map_or(STREAM_POLL, |remaining| STREAM_POLL.min(remaining));
        let chunk = chunks.recv_timeout(wait);
        state.check_request_timeout()?;
        match chunk {
            Ok(chunk) => {
                state.push(&chunk.map_err(NetError::from)?)?;
                if state.is_done() {
                    return Ok(());
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                state.check_head_timeout()?;
                state.check_idle_timeout()?;
            }
            // The helper has reached the end of the body.
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
    }
}

/// Feeds a body to the decoder where there are no threads to read it on.
///
/// Each read blocks until the endpoint sends something, so a cancellation is
/// noticed between reads rather than during one.
#[cfg(target_family = "wasm")]
fn feed(
    mut body: Box<dyn Read + Send>,
    state: &mut StreamState<'_>,
    cancel: &dyn Fn() -> bool,
) -> NetResult<()> {
    let mut buffer = vec![0_u8; STREAM_CHUNK_BYTES];
    loop {
        if cancel() {
            return Err(cancelled());
        }
        state.check_request_timeout()?;
        let count = match body.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(count) => count,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(NetError::from(err)),
        };
        state.push(buffer.get(..count).unwrap_or_default())?;
        if state.is_done() {
            return Ok(());
        }
    }
}

/// The error for a request the caller cancelled.
fn cancelled() -> NetError {
    NetError::new(FailureKind::Cancelled, "the request was cancelled")
}

/// Checks a total budget without restarting it when a chunk arrives.
fn check_request_timeout(started: Instant, total: Option<Duration>) -> NetResult<()> {
    if total.is_some_and(|timeout| started.elapsed() >= timeout) {
        return Err(NetError::new(
            FailureKind::Timeout,
            "the provider request exceeded its total timeout",
        )
        .with_hint("raise provider_request_timeout_ms to allow a longer generation"));
    }
    Ok(())
}

/// The decoding half of a streamed read.
///
/// Kept apart from the reading so the threaded and the plain read loops share
/// one set of framing, limits, and termination rules.
struct StreamState<'a> {
    decoder: Decoder,
    reducer: Box<dyn crate::stream::StreamReducer>,
    outcome: StreamOutcome,
    frames: Vec<Event>,
    observe: &'a mut dyn FnMut(&ProviderEvent),
    head_timeout: Duration,
    /// Read only where a reader thread can poll for silence.
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    idle_timeout: Duration,
    started: Instant,
    request_timeout: Option<Duration>,
    request_started: Instant,
    /// Whether any event has been decoded, which ends the wait for output.
    saw_event: bool,
    /// When the endpoint last sent any bytes, keep-alive lines included.
    last_output: Instant,
    /// Receives the raw bytes as they arrive, when the request is traced.
    trace: Option<TraceEntry>,
}

impl<'a> StreamState<'a> {
    fn new(
        provider: &dyn Provider,
        plan: Option<&RequestPlan>,
        observe: &'a mut dyn FnMut(&ProviderEvent),
        timeouts: RequestTimeouts,
        request_started: Instant,
        trace: Option<TraceEntry>,
    ) -> Self {
        Self {
            decoder: Decoder::new(provider.limits()),
            reducer: plan.map_or_else(|| provider.reducer(), |plan| provider.reducer_for(plan)),
            outcome: StreamOutcome::default(),
            frames: Vec::new(),
            observe,
            head_timeout: timeouts.head,
            idle_timeout: timeouts.idle,
            started: Instant::now(),
            request_timeout: timeouts.total,
            request_started,
            saw_event: false,
            last_output: Instant::now(),
            trace,
        }
    }

    /// Decodes one chunk, reducing and reporting every event it completes.
    fn push(&mut self, chunk: &[u8]) -> NetResult<()> {
        if let Some(entry) = self.trace.as_mut() {
            entry.chunk(chunk);
        }
        self.last_output = Instant::now();
        self.check_request_timeout()?;
        self.decoder
            .push(chunk, &mut self.frames)
            .map_err(NetError::from)?;
        self.reduce_frames()?;

        // Judged after the chunk is decoded, because the line that completes
        // the first event is that event arriving, not more waiting. What
        // remains is an endpoint holding the connection open with keep-alive
        // lines and nothing else.
        self.check_head_timeout()
    }

    /// A partial first event may finish after the deadline, as before.
    fn head_wait_remaining(&self) -> Option<Duration> {
        if self.saw_event || !self.decoder.is_idle() {
            return None;
        }
        Some(self.head_timeout.saturating_sub(self.started.elapsed()))
    }

    /// Once output has started, how long the endpoint may still stay silent.
    /// A first event that began arriving counts as output, so a stream that
    /// stalls part way through it is not left to the total deadline.
    #[cfg(not(target_family = "wasm"))]
    fn idle_wait_remaining(&self) -> Option<Duration> {
        (self.saw_event || !self.decoder.is_idle())
            .then(|| self.idle_timeout.saturating_sub(self.last_output.elapsed()))
    }

    /// Fails a stream that started and then went silent, as an incomplete
    /// stream, so what it sent is kept and the request can be tried again
    /// instead of waiting for the total timeout.
    #[cfg(not(target_family = "wasm"))]
    fn check_idle_timeout(&self) -> NetResult<()> {
        if self.idle_wait_remaining() == Some(Duration::ZERO) {
            return Err(NetError::new(
                FailureKind::IncompleteStream,
                format!(
                    "the endpoint sent nothing for {} s after the stream started",
                    self.idle_timeout.as_secs_f64().round()
                ),
            )
            .with_hint("raise the provider_idle_timeout_ms limit for a model that pauses longer"));
        }
        Ok(())
    }

    fn check_head_timeout(&self) -> NetResult<()> {
        if self.head_wait_remaining() == Some(Duration::ZERO) {
            return Err(NetError::new(
                FailureKind::Timeout,
                "the endpoint produced no output within the head timeout",
            )
            .with_hint(
                "raise `head_timeout_ms` under [providers.<name>], or the \
                 provider_head_timeout_ms limit, for a slow local model",
            ));
        }
        Ok(())
    }

    /// Returns true once the stream has said it is done.
    fn is_done(&self) -> bool {
        self.decoder.is_done()
    }

    fn check_request_timeout(&self) -> NetResult<()> {
        check_request_timeout(self.request_started, self.request_timeout)
    }

    /// Hands every decoded event to the reducer.
    fn reduce_frames(&mut self) -> NetResult<()> {
        for event in self.frames.drain(..) {
            self.saw_event = true;
            // Every payload reaches the reducer, including the terminator,
            // because the reducer is the authority on what a terminal payload
            // means for its dialect and it is the one that checks the stream
            // ended legally.
            if event.is_empty() && event.name.is_none() {
                continue;
            }
            let before = self.outcome.events.len();
            let applied = self
                .reducer
                .apply(Some(&event.data), &mut self.outcome.events);
            // Told first: a frame that breaks the answer off can say what it cost.
            report_new(&self.outcome.events, before, &mut *self.observe);
            applied.map_err(NetError::from)?;
        }
        Ok(())
    }

    /// Attaches what arrived so far to a failure that cut the stream.
    ///
    /// Calls whose arguments are already whole are closed first. A cancelled
    /// or refused stream keeps nothing.
    fn attach_partial(&mut self, err: NetError) -> NetError {
        if !matches!(
            err.kind(),
            FailureKind::IncompleteStream
                | FailureKind::Network
                | FailureKind::Timeout
                | FailureKind::Unreachable
        ) {
            return err;
        }
        // The user's total deadline is final: what arrived before it is not
        // continued in another request.
        if self.check_request_timeout().is_err() {
            return err;
        }
        let mut events = std::mem::take(&mut self.outcome.events);
        self.reducer.salvage(&mut events);
        tell_calls_apart(&mut events);
        let partial = StreamOutcome {
            events,
            usage: self.reducer.usage(),
            replay: self.reducer.replay(),
            origin: None,
            finish: None,
            refusal: None,
            interrupted: false,
            reasoning_refused: false,
        };
        err.with_partial(partial)
    }

    /// Ends the stream and returns what it produced.
    fn finish(&mut self) -> NetResult<StreamOutcome> {
        if let Some(entry) = self.trace.take() {
            entry.finish();
        }
        self.check_request_timeout()?;
        // An event still open at the end was cut with the connection, so one
        // that does not parse is a dropped stream, which is retried, rather
        // than a malformed one.
        let cut_mid_frame = !self.decoder.is_idle();
        self.decoder
            .finish(&mut self.frames)
            .map_err(NetError::from)?;
        match self.reduce_frames() {
            Err(err) if cut_mid_frame && err.kind() == FailureKind::ProtocolViolation => {
                return Err(NetError::from(crate::stream::incomplete_stream()));
            }
            result => result?,
        }

        // Signals end of transport. A reducer that never saw a legal terminator
        // reports an incomplete stream, which is retryable, rather than allowing
        // a truncated response to look like a success.
        let before = self.outcome.events.len();
        self.reducer
            .apply(None, &mut self.outcome.events)
            .map_err(NetError::from)?;
        report_new(&self.outcome.events, before, &mut *self.observe);

        tell_calls_apart(&mut self.outcome.events);

        self.outcome.finish = Some(self.reducer.finish().map_err(NetError::from)?);
        self.outcome.usage = self.reducer.usage();
        self.outcome.replay = self.reducer.replay();
        self.outcome.refusal = self.reducer.refusal();
        Ok(std::mem::take(&mut self.outcome))
    }
}

/// Sees to it that every call of an answer has an identifier of its own.
fn tell_calls_apart(events: &mut [ProviderEvent]) {
    for ends in [false, true] {
        crate::message::tell_apart(events.iter_mut().filter_map(|event| match event {
            ProviderEvent::ToolCallStart { id, .. } if !ends => Some(id),
            ProviderEvent::ToolCallEnd { id, .. } if ends => Some(id),
            _ => None,
        }));
    }
}

/// The beginning of a body, kept while it is read.
#[derive(Clone, Default)]
struct Head(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl Head {
    /// Most bytes that are kept.
    const MOST: usize = 64 * 1024;

    /// The body, which leaves its beginning here as it is read.
    fn of(&self, body: Box<dyn Read + Send>) -> Box<dyn Read + Send> {
        struct Kept(Box<dyn Read + Send>, Head);
        impl Read for Kept {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                let count = self.0.read(buffer)?;
                let mut held = self
                    .1
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let room = Head::MOST.saturating_sub(held.len()).min(count);
                held.extend_from_slice(buffer.get(..room).unwrap_or_default());
                Ok(count)
            }
        }
        Box::new(Kept(body, self.clone()))
    }

    /// What was read, when it begins as a page does.
    fn page(&self) -> Option<Vec<u8>> {
        let held = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let first = held.iter().find(|byte| !byte.is_ascii_whitespace());
        (first == Some(&b'<')).then(|| held.clone())
    }
}

/// The error for a page of the web in place of an answer: a network that wants a
/// sign-in, a proxy, or an address that is not the one of the model. Asking again
/// brings the same page.
fn a_web_page(address: &str, body: Box<dyn Read + Send>) -> NetError {
    let text = read_bounded_text(body, 64 * 1024);
    let lower = text.to_ascii_lowercase();
    let title = lower
        .find("<title")
        .and_then(|at| Some((at, lower.get(at..)?.find('>')?)))
        .and_then(|(at, open)| {
            let from = at.saturating_add(open).saturating_add(1);
            let to = from.saturating_add(lower.get(from..)?.find("</title")?);
            let title = text.get(from..to)?.split_whitespace();
            let title = title.collect::<Vec<_>>().join(" ");
            (!title.is_empty()).then(|| title.chars().take(80).collect::<String>())
        });
    let named = title.map_or_else(String::new, |title| format!(", \"{title}\""));
    NetError::new(
        FailureKind::Decode,
        format!("{address} answered with a web page{named}, not with a model's answer"),
    )
    .with_hint(
        "a network that wants you to sign in, a proxy or a wrong address does that; open the \
         address in a browser to see",
    )
}

/// Reads a body up to a byte limit, lossily decoding it.
fn read_bounded_text(body: Box<dyn Read + Send>, limit: u64) -> String {
    let mut reader = body.take(limit);
    let mut buffer = Vec::new();
    let _ = reader.read_to_end(&mut buffer);
    String::from_utf8_lossy(&buffer).into_owned()
}

/// Asks one address that needs the key, below that of the provider, to learn whether the
/// key is taken. For a provider whose list of models is open to anybody.
///
/// # Errors
///
/// Fails when the request does; [`NetError::refuses_key`] says whether for the key.
pub fn check_key(
    client: &dyn Fetch,
    endpoint: &Endpoint,
    provider: &dyn Provider,
    path: &str,
    timeout: Duration,
) -> NetResult<()> {
    list_page(client, endpoint, provider, path, timeout).map(|_| ())
}

/// The error for a refused connection to a server on this machine.
///
/// Nothing listens at the address, and a local server does not start by being
/// waited for, so the request is not retried and the hint says what to start.
/// A remote host that refuses may be restarting, so it is left to the retry
/// policy.
#[cfg(not(target_family = "wasm"))]
fn refused_locally(err: &ureq::Error, url: &str) -> Option<NetError> {
    let ureq::Error::Io(io) = err else {
        return None;
    };
    if io.kind() != std::io::ErrorKind::ConnectionRefused || !is_loopback_url(url) {
        return None;
    }
    Some(
        NetError::new(
            FailureKind::Network,
            format!("nothing is listening at {}", authority(url)),
        )
        .with_platform(redact::redact(&err.to_string()))
        .with_should_retry(false)
        .with_hint("start the local model server, or check `base_url`"),
    )
}

/// The host of a URL, with the port when it names one.
#[must_use]
pub fn authority(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let place = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    place.rsplit_once('@').map_or(place, |(_, place)| place)
}

/// The proxy a request to `url` goes through, with the variable that names it.
#[cfg(not(target_family = "wasm"))]
fn proxy_before(url: &str, lookup: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    // One is never given what goes across the user's own network.
    if private_http_host(url).is_some() {
        return None;
    }
    let uri = url.parse::<ureq::http::Uri>().ok()?;
    let (name, _) = proxy_variable(lookup)?;
    let proxy = env_proxy(lookup)?;
    (!proxy.is_no_proxy(&uri))
        .then(|| format!("the proxy {}:{} (from {name})", proxy.host(), proxy.port()))
}

/// What a connection for `url` is made to: the proxy before it, or else its host.
#[must_use]
pub fn first_stop(url: &str) -> String {
    #[cfg(not(target_family = "wasm"))]
    if let Some(proxy) = proxy_before(url, &|name| std::env::var(name).ok()) {
        return proxy;
    }
    authority(url).to_owned()
}

/// Maps a transport failure onto the taxonomy.
///
/// A failed connection is said in plain words with the host it was for. What
/// the platform said about it goes along as detail.
#[cfg(not(target_family = "wasm"))]
fn classify_transport_error(err: &ureq::Error, url: &str) -> NetError {
    let proxy = proxy_before(url, &|name| std::env::var(name).ok());
    classify_behind(err, url, proxy.as_deref())
}

/// [`classify_transport_error`] for a request that goes through this proxy, if any.
#[cfg(not(target_family = "wasm"))]
fn classify_behind(err: &ureq::Error, url: &str, proxy: Option<&str>) -> NetError {
    let said = redact::redact(&err.to_string());
    let host = authority(url);
    if let Some((message, hint)) = refused_on_the_way(err, &said, host) {
        return NetError::new(FailureKind::Network, message)
            .with_platform(said)
            .with_hint(hint)
            .with_should_retry(false);
    }
    if let ureq::Error::ConnectProxyFailed(answer) = err {
        let proxy = proxy.unwrap_or("the proxy");
        let status = answer
            .split(|ch: char| !ch.is_ascii_digit())
            .find(|word| word.len() == 3)
            .map(|status| format!(": it answered {status}"))
            .unwrap_or_default();
        return NetError::new(
            FailureKind::Network,
            format!("{proxy} did not connect to {host}{status}"),
        )
        .with_platform(said)
        .with_hint(PROXY_HINT);
    }
    let (kind, connected) = match err {
        ureq::Error::HostNotFound => (FailureKind::Unreachable, false),
        ureq::Error::ConnectionFailed => (FailureKind::Network, false),
        ureq::Error::Io(io) if is_unreachable(io) => (FailureKind::Unreachable, false),
        ureq::Error::Io(io) if io.kind() == std::io::ErrorKind::ConnectionRefused => {
            (FailureKind::Network, false)
        }
        ureq::Error::Io(_) => (FailureKind::Network, true),
        ureq::Error::Timeout(ureq::Timeout::Resolve | ureq::Timeout::Connect) => {
            (FailureKind::Timeout, false)
        }
        ureq::Error::Timeout(_) => {
            let through = proxy.map_or_else(String::new, |proxy| format!(" through {proxy}"));
            let message = format!("{host} did not answer in time{through}");
            return NetError::new(FailureKind::Timeout, message).with_platform(said);
        }
        ureq::Error::RedirectFailed => return NetError::new(FailureKind::InvalidRequest, said),
        _ => return NetError::new(FailureKind::Network, said),
    };
    if connected {
        return NetError::new(kind, format!("the connection to {host} broke")).with_platform(said);
    }
    let (first, hint) = match proxy {
        Some(proxy) => (proxy, PROXY_HINT),
        None => (host, UNREACHED_HINT),
    };
    NetError::new(kind, format!("cannot reach {first}"))
        .with_platform(said)
        .never_connected()
        .with_hint(hint)
}

/// What to do when the proxy is what does not work.
const PROXY_HINT: &str = "check that the proxy runs and that the variable names the right one; NO_PROXY lists hosts \
     that are reached without it";

/// What to do when nothing says why an endpoint was not reached.
pub const UNREACHED_HINT: &str = "check the network, the address, and the proxy if you use one";

/// What went wrong and what to do when the connection was refused for what it is: the
/// certificate of the endpoint, or the proxy before it. Trying again changes nothing.
#[cfg(not(target_family = "wasm"))]
fn refused_on_the_way(err: &ureq::Error, said: &str, host: &str) -> Option<(String, &'static str)> {
    if let ureq::Error::ConnectProxyFailed(_) = err {
        return if said.contains("407") {
            Some((
                format!("the proxy on the way to {host} wants a name and a password"),
                "put them into the variable that names the proxy, as in \
                 HTTPS_PROXY=http://name:password@proxy.example:8080",
            ))
        } else if said.contains("403") {
            Some((
                format!("the proxy refuses connections to {host}"),
                "ask who runs the proxy to allow this host, or name it in NO_PROXY",
            ))
        } else {
            None
        };
    }
    let said = said.to_lowercase();
    let (_, why) = said.split_once("invalid peer certificate")?;
    let has = |words: &[&str]| words.iter().any(|word| why.contains(word));
    Some(if has(&["expired", "not valid yet", "notvalidyet"]) {
        (
            format!("the certificate of {host} is not valid today"),
            "check the date and time of this computer; if they are right, the certificate has \
                 run out",
        )
    } else if has(&["not valid for", "notvalidforname"]) {
        (
            format!("the certificate {host} shows is for another name"),
            "check the address",
        )
    } else if has(&["unknownissuer", "unknown issuer"]) {
        (
            format!("the certificate of {host} is from an authority this computer does not know"),
            "a company proxy or a server of your own can be the reason: name the file with its \
                 certificate in SSL_CERT_FILE",
        )
    } else if has(&["causedasendentity"]) {
        (
            format!("the certificate of {host} is signed by itself"),
            "give the server one from an authority of your own, and name the file of that \
                 authority in SSL_CERT_FILE",
        )
    } else {
        (
            format!("the certificate of {host} is not accepted"),
            "check the address; `rune doctor` shows which certificates are trusted",
        )
    })
}

/// The current time, for reading a `Retry-After` date or pricing a request.
#[must_use]
pub fn now_timestamp() -> jiff::Timestamp {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        });
    jiff::Timestamp::from_millisecond(millis).unwrap_or(jiff::Timestamp::UNIX_EPOCH)
}

/// Returns true for an I/O failure that means no route to the endpoint, as
/// opposed to an endpoint that answered and refused.
///
/// A name that did not resolve has no kind of its own: Windows gives one of its
/// socket error numbers, and elsewhere there is only the standard library's text.
#[cfg(not(target_family = "wasm"))]
fn is_unreachable(io: &std::io::Error) -> bool {
    matches!(
        io.kind(),
        std::io::ErrorKind::NetworkUnreachable
            | std::io::ErrorKind::HostUnreachable
            | std::io::ErrorKind::NetworkDown
    ) || (cfg!(windows) && matches!(io.raw_os_error(), Some(11_001..=11_004)))
        || io
            .to_string()
            .starts_with("failed to lookup address information")
}

/// Builds a request plan's message list for a one-shot request.
///
/// Kept here so the agent and the one-shot runner construct the same shape and
/// a difference between them is a test failure rather than a surprise.
#[must_use]
pub fn one_shot_messages(prompt: &str) -> Vec<Message> {
    vec![Message::user(prompt)]
}

/// Renders a plan summary for a failed-request diagnostic.
#[must_use]
pub fn diagnostic_for(plan: &RequestPlan, error: &NetError) -> serde_json::Value {
    serde_json::json!({
        "failure": error.kind().as_str(),
        "message": redact::redact(error.message()),
        "status": error.status(),
        "request": summarize_plan(plan),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether a request to `url` goes through the proxy `env` names.
    fn proxied(env: &[(&str, &str)], url: &str) -> bool {
        let lookup = |name: &str| {
            env.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_owned())
        };
        let uri: ureq::http::Uri = url.parse().expect("uri");
        env_proxy(&lookup).is_some_and(|proxy| !proxy.is_no_proxy(&uri))
    }

    /// Environment, target URL, and whether the request is proxied.
    type ProxyVector = (&'static [(&'static str, &'static str)], &'static str, bool);

    /// The vectors the MCP client's copy of the proxy rules is checked against too.
    const PROXY_VECTORS: &[ProxyVector] = &[
        (
            &[("HTTPS_PROXY", "http://127.0.0.1:3128")],
            "https://api.example.test/v1",
            true,
        ),
        (
            &[("HTTPS_PROXY", "http://127.0.0.1:3128")],
            "http://127.0.0.1:11434/v1",
            false,
        ),
        (
            &[
                ("HTTPS_PROXY", "http://127.0.0.1:3128"),
                ("NO_PROXY", "other.test, api.example.test"),
            ],
            "https://api.example.test/v1",
            false,
        ),
        (
            &[("HTTP_PROXY", "http://127.0.0.1:3128")],
            "https://api.example.test/v1",
            true,
        ),
        (
            &[("ALL_PROXY", "socks5://127.0.0.1:1080")],
            "https://api.example.test/v1",
            true,
        ),
    ];

    #[test]
    fn env_proxy_prefers_https_and_exempts_loopback() {
        for (env, url, expected) in PROXY_VECTORS {
            assert_eq!(proxied(env, url), *expected, "{env:?} {url}");
        }

        let env = [
            ("HTTP_PROXY", "http://127.0.0.1:1"),
            ("HTTPS_PROXY", "http://user:pass@127.0.0.1:3128"),
            ("ALL_PROXY", "socks5://127.0.0.1:1080"),
            ("NO_PROXY", "api.example.test"),
        ];
        let lookup = |name: &str| {
            env.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_owned())
        };
        let proxy = env_proxy(&lookup).expect("proxy");
        assert_eq!(proxy.protocol(), ureq::ProxyProtocol::Http);
        assert_eq!(proxy.port(), 3128);
        assert_eq!(proxy.username(), Some("user"));
        assert_eq!(proxy.password(), Some("pass"));
        for url in [
            "http://127.0.0.1:8080/v1",
            "http://localhost:8080/v1",
            "http://[::1]:8080/v1",
            "https://api.example.test/v1",
        ] {
            let uri: ureq::http::Uri = url.parse().expect("uri");
            assert!(proxy.is_no_proxy(&uri), "{url} was proxied");
        }
        let socks = env_proxy(&|name: &str| {
            (name == "ALL_PROXY").then(|| "socks5://127.0.0.1:1080".to_owned())
        })
        .expect("socks");
        assert_eq!(socks.protocol(), ureq::ProxyProtocol::Socks5);

        let bad = |name: &str| (name == "https_proxy").then(|| "http://".to_owned());
        assert!(env_proxy(&bad).is_none());
        assert_eq!(
            proxy_warning(&bad).as_deref(),
            Some("ignoring https_proxy: not a proxy URL")
        );
        assert!(proxy_warning(&lookup).is_none());
        assert!(env_proxy(&|_| None).is_none());
    }

    #[test]
    fn a_credential_header_is_redacted_in_debug_output() {
        let endpoint = Endpoint::new("https://api.example.test", "sk-hidden")
            .with_header("Authorization", "Bearer user-secret")
            .with_header("X-Title", "my-tool");
        let shown = format!("{endpoint:?}");
        assert!(!shown.contains("user-secret"), "{shown}");
        assert!(shown.contains("my-tool"), "{shown}");
    }

    #[test]
    fn a_provider_head_timeout_wins_over_the_limit() {
        let mut limits = rune_core::budget::BudgetSet::new();
        assert_eq!(
            RequestTimeouts::from_settings(&limits, None).head,
            Duration::from_secs(120)
        );
        limits
            .set(
                rune_core::budget::LimitName::ProviderHeadTimeoutMs,
                rune_core::budget::Budget::Bounded(5_000),
                rune_core::config::Layer::User,
            )
            .expect("limit");
        assert_eq!(
            RequestTimeouts::from_settings(&limits, None).head,
            Duration::from_secs(5)
        );
        assert_eq!(
            RequestTimeouts::from_settings(&limits, Some(600_000)).head,
            Duration::from_secs(600)
        );
    }

    /// A client that fails the test if a request reaches it.
    ///
    /// Used where the point of the test is that no request is attempted, so a
    /// transport is needed to call the function but none may be touched.
    struct NoFetch;

    impl Fetch for NoFetch {
        fn send(&self, _request: FetchRequest) -> NetResult<crate::fetch::FetchResponse> {
            unreachable!("the request should have been refused before any client call")
        }
    }

    /// A dialect with the default capabilities, which accept no explicit effort.
    struct NoEffortDialect;

    impl Provider for NoEffortDialect {
        fn name(&self) -> &'static str {
            "no-effort"
        }

        fn build_request(&self, plan: &RequestPlan) -> Result<serde_json::Value> {
            self.validate(plan)?;
            Ok(serde_json::json!({"model": plan.model}))
        }

        fn request_path(&self) -> &'static str {
            "/v1/fixture"
        }

        fn reducer(&self) -> Box<dyn crate::stream::StreamReducer> {
            crate::gemini::Gemini.reducer()
        }
    }

    #[test]
    fn unsupported_capability_selections_never_reach_the_http_client() {
        use rune_core::config::Effort;
        let endpoint = Endpoint::new("https://fixture.invalid", "unused");
        let selections: [(&dyn Provider, Effort, bool, &str); 4] = [
            (&NoEffortDialect, Effort::High, false, "effort"),
            (&crate::gemini::Gemini, Effort::High, true, "fast_mode"),
            (
                &crate::anthropic::Anthropic,
                Effort::Auto,
                true,
                "fast_mode",
            ),
            (
                &crate::chat_completions::ChatCompletions,
                Effort::Auto,
                true,
                "fast_mode",
            ),
        ];
        for (dialect, effort, fast_mode, field) in selections {
            let mut plan = RequestPlan::new("fixture");
            plan.effort = effort;
            plan.fast_mode = fast_mode;
            let error = stream_completion(
                &NoFetch,
                &endpoint,
                dialect,
                &plan,
                Duration::from_secs(1),
                &|| false,
            )
            .expect_err("unsupported selection");
            assert_eq!(error.kind(), FailureKind::InvalidRequest);
            assert!(error.message().contains(field), "{error}");
        }
    }

    /// A response body that serves scripted parts, each after its own delay.
    struct PacedBody {
        parts: std::collections::VecDeque<(Duration, Vec<u8>)>,
    }

    impl PacedBody {
        fn body(parts: Vec<(Duration, &[u8])>) -> Box<dyn Read + Send> {
            Box::new(Self {
                parts: parts
                    .into_iter()
                    .map(|(delay, bytes)| (delay, bytes.to_vec()))
                    .collect(),
            })
        }
    }

    impl Read for PacedBody {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let Some((delay, bytes)) = self.parts.front_mut() else {
                return Ok(0);
            };
            std::thread::sleep(std::mem::take(delay));
            let count = bytes.len().min(buf.len());
            buf[..count].copy_from_slice(&bytes[..count]);
            bytes.drain(..count);
            if bytes.is_empty() {
                self.parts.pop_front();
            }
            Ok(count)
        }
    }

    /// One complete chat answer, split before the blank line that ends its
    /// first event.
    const ANSWER_HEAD: &[u8] = b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"late\"},\"finish_reason\":\"stop\"}]}\n";
    const ANSWER_TAIL: &[u8] = b"\ndata: [DONE]\n\n";

    const DELTA: &[u8] =
        b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"still streaming\"}}]}\n\n";

    #[test]
    fn the_beta_for_a_new_effort_joins_the_ones_the_user_set() {
        use rune_core::config::Effort;

        /// Keeps the beta headers of the request and answers nothing.
        struct Headers(std::sync::Mutex<Vec<String>>);
        impl Fetch for Headers {
            fn send(&self, request: FetchRequest) -> NetResult<crate::fetch::FetchResponse> {
                let betas = request
                    .headers
                    .iter()
                    .filter(|(name, _)| name.eq_ignore_ascii_case(BETA_HEADER));
                self.0
                    .lock()
                    .expect("headers")
                    .extend(betas.map(|(_, value)| value.clone()));
                Err(NetError::new(FailureKind::InvalidRequest, "no answer"))
            }
        }
        let ours = "mid-conversation-output-config-2026-07-01";
        for (users, changed, sent) in [
            (None, false, vec![]),
            (None, true, vec![ours.to_owned()]),
            (Some("other-beta"), false, vec!["other-beta".to_owned()]),
            (Some("other-beta"), true, vec![format!("other-beta,{ours}")]),
        ] {
            let mut plan = RequestPlan::new("claude-opus-5-6");
            (plan.compat, plan.traits) = crate::compat::resolve(
                "anthropic",
                Some("https://api.anthropic.com"),
                "claude-opus-5-6",
            );
            plan.effort = Effort::Low;
            for (text, effort) in [("one", Effort::High), ("two", Effort::Low)] {
                let mut message = Message::user(text);
                message.effort = changed.then_some(effort);
                plan.messages.push(message);
            }
            let mut endpoint = Endpoint::new("https://api.anthropic.com", "fixture-key");
            endpoint
                .headers
                .extend(users.map(|value| ("Anthropic-Beta".to_owned(), value.to_owned())));
            let client = Headers(std::sync::Mutex::default());
            stream_completion(
                &client,
                &endpoint,
                &crate::anthropic::Anthropic,
                &plan,
                Duration::from_secs(5),
                &|| false,
            )
            .expect_err("nothing answered");
            assert_eq!(
                client.0.into_inner().expect("headers"),
                sent,
                "{users:?} {changed}"
            );
        }
    }

    /// A client whose head and body each consume part of the request budget.
    struct PacedFetch {
        expected_timeout: Option<Duration>,
    }

    impl Fetch for PacedFetch {
        fn send(&self, request: FetchRequest) -> NetResult<crate::fetch::FetchResponse> {
            assert_eq!(request.timeout, self.expected_timeout);
            assert_eq!(request.head_timeout, Some(DEFAULT_HEAD_TIMEOUT));
            std::thread::sleep(Duration::from_millis(100));
            Ok(crate::fetch::FetchResponse {
                status: 200,
                content_type: "text/event-stream".to_owned(),
                retry_after: None,
                retry_after_ms: None,
                date: None,
                should_retry: None,
                location: None,
                body: PacedBody::body(vec![
                    (Duration::ZERO, DELTA),
                    (Duration::from_millis(50), DELTA),
                    (Duration::from_millis(100), ANSWER_HEAD),
                    (Duration::ZERO, ANSWER_TAIL),
                ]),
            })
        }
    }

    #[test]
    fn the_total_deadline_includes_the_head_and_does_not_reset_on_output() {
        let mut observed = Vec::new();
        let started = Instant::now();
        let err = stream_completion_observed(
            &PacedFetch {
                expected_timeout: Some(Duration::from_millis(200)),
            },
            &Endpoint::new("https://api.example.com", "k"),
            &crate::chat_completions::ChatCompletions,
            &RequestPlan::new("m"),
            RequestTimeouts {
                head: DEFAULT_HEAD_TIMEOUT,
                idle: DEFAULT_HEAD_TIMEOUT,
                total: Some(Duration::from_millis(200)),
            },
            &|| false,
            &mut |event| observed.push(event.clone()),
        )
        .expect_err("the late completion must time out");
        assert_eq!(err.kind(), FailureKind::Timeout, "{err}");
        assert_eq!(
            err.to_rune_error().code(),
            rune_core::error::ErrorCode::Timeout
        );
        assert!(err.message().contains("total timeout"), "{err}");
        assert!(started.elapsed() < Duration::from_millis(500));
        assert!(
            observed
                .iter()
                .any(|event| matches!(event, ProviderEvent::TextDelta { .. })),
            "the request must start streaming before timing out"
        );
    }

    #[test]
    fn disabling_the_total_deadline_keeps_a_longer_completion() {
        let mut limits = rune_core::budget::BudgetSet::new();
        limits
            .set(
                rune_core::budget::LimitName::ProviderRequestTimeoutMs,
                rune_core::budget::Budget::Unbounded,
                rune_core::config::Layer::User,
            )
            .expect("disable total deadline");
        let outcome = stream_completion(
            &PacedFetch {
                expected_timeout: None,
            },
            &Endpoint::new("https://api.example.com", "k"),
            &crate::chat_completions::ChatCompletions,
            &RequestPlan::new("m"),
            RequestTimeouts::from_settings(&limits, None),
            &|| false,
        )
        .expect("completion with no total deadline");
        assert_eq!(outcome.text(), "still streamingstill streaminglate");
    }

    #[test]
    fn a_first_event_completed_after_the_head_timeout_is_kept() {
        // The endpoint answered, and only the line that closes its first
        // event arrived after the head timeout.
        let body = PacedBody::body(vec![
            (Duration::ZERO, ANSWER_HEAD),
            (Duration::from_millis(150), ANSWER_TAIL),
        ]);
        let outcome = read_stream(
            body,
            &crate::chat_completions::ChatCompletions,
            Duration::from_millis(50),
            &|| false,
            &mut |_| {},
        )
        .expect("the delivered answer is kept");
        assert_eq!(outcome.text(), "late");
    }

    #[test]
    fn an_endpoint_sending_only_keep_alives_past_the_head_timeout_times_out() {
        let body = PacedBody::body(vec![
            (Duration::ZERO, b": keep-alive\n\n"),
            (Duration::from_millis(150), b": keep-alive\n\n"),
            (Duration::ZERO, ANSWER_HEAD),
            (Duration::ZERO, ANSWER_TAIL),
        ]);
        let err = read_stream(
            body,
            &crate::chat_completions::ChatCompletions,
            Duration::from_millis(50),
            &|| false,
            &mut |_| {},
        )
        .expect_err("timed out");
        assert_eq!(err.kind(), FailureKind::Timeout);
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn a_stream_that_goes_silent_after_starting_is_cut_and_keeps_its_text() {
        // One event, then nothing: the request fails as an incomplete stream
        // well before any total deadline, with the delivered text kept.
        struct StartedThenSilent {
            sent: bool,
            wait: std::sync::mpsc::Receiver<()>,
        }
        impl Read for StartedThenSilent {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if !self.sent {
                    self.sent = true;
                    let head = br#"data: {"choices":[{"index":0,"delta":{"content":"partial"}}]}

"#;
                    buf[..head.len()].copy_from_slice(head);
                    return Ok(head.len());
                }
                let _ = self.wait.recv();
                Ok(0)
            }
        }
        let (_release, released) = std::sync::mpsc::channel::<()>();
        let started = Instant::now();
        let err = read_stream(
            Box::new(StartedThenSilent {
                sent: false,
                wait: released,
            }),
            &crate::chat_completions::ChatCompletions,
            RequestTimeouts {
                head: Duration::from_secs(30),
                idle: Duration::from_millis(150),
                total: None,
            },
            &|| false,
            &mut |_| {},
        )
        .expect_err("a silent stream is cut");
        assert_eq!(err.kind(), FailureKind::IncompleteStream, "{err}");
        assert!(err.message().contains("sent nothing"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));
        let partial = err.partial().expect("the delivered text is kept");
        assert_eq!(partial.text(), "partial");
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn a_stream_that_stalls_inside_its_first_event_is_cut() {
        // Half an event, then nothing: neither the head deadline (the event
        // has begun) nor the total deadline is left to end it.
        struct HalfThenSilent {
            sent: bool,
            wait: std::sync::mpsc::Receiver<()>,
        }
        impl Read for HalfThenSilent {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if !self.sent {
                    self.sent = true;
                    let head = br#"data: {"choices":[{"index":0,"#;
                    buf[..head.len()].copy_from_slice(head);
                    return Ok(head.len());
                }
                let _ = self.wait.recv();
                Ok(0)
            }
        }
        let (_release, released) = std::sync::mpsc::channel::<()>();
        let started = Instant::now();
        let err = read_stream(
            Box::new(HalfThenSilent {
                sent: false,
                wait: released,
            }),
            &crate::chat_completions::ChatCompletions,
            RequestTimeouts {
                head: Duration::from_millis(100),
                idle: Duration::from_millis(150),
                total: None,
            },
            &|| false,
            &mut |_| {},
        )
        .expect_err("a stalled stream is cut");
        assert_eq!(err.kind(), FailureKind::IncompleteStream, "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    /// A response body that sends nothing until the test releases it.
    struct SilentBody(std::sync::mpsc::Receiver<()>);

    impl Read for SilentBody {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            let _ = self.0.recv();
            Ok(0)
        }
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn the_head_deadline_expires_during_a_blocked_body_read() {
        for initial in [b"".as_slice(), b": keep-alive\n\n"] {
            let (release, released) = std::sync::mpsc::channel::<()>();
            let (report, reported) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let started = Instant::now();
                let body = std::io::Cursor::new(initial).chain(SilentBody(released));
                let result = read_stream(
                    Box::new(body),
                    &crate::chat_completions::ChatCompletions,
                    Duration::from_millis(75),
                    &|| false,
                    &mut |_| {},
                );
                let _ = report.send((result, started.elapsed()));
            });
            let result = reported.recv_timeout(Duration::from_secs(2));
            drop(release);
            let (result, elapsed) = result.expect("the head deadline interrupted the stream wait");
            let err = result.expect_err("head timeout");
            assert_eq!(err.kind(), FailureKind::Timeout, "{err}");
            assert!(err.message().contains("head timeout"), "{err}");
            assert!(elapsed >= Duration::from_millis(75), "{elapsed:?}");
            assert!(elapsed < Duration::from_millis(500), "{elapsed:?}");
        }
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn the_head_deadline_ends_when_the_first_event_arrives() {
        let body = PacedBody::body(vec![
            (Duration::ZERO, DELTA),
            (Duration::from_millis(150), ANSWER_HEAD),
            (Duration::ZERO, ANSWER_TAIL),
        ]);
        let outcome = read_stream(
            body,
            &crate::chat_completions::ChatCompletions,
            Duration::from_millis(50),
            &|| false,
            &mut |_| {},
        )
        .expect("silence after the first event does not hit the head deadline");
        assert_eq!(outcome.text(), "still streaminglate");
    }

    #[test]
    fn the_total_deadline_expires_during_a_blocked_body_read() {
        let (release, released) = std::sync::mpsc::channel::<()>();
        let (report, reported) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = read_stream(
                Box::new(SilentBody(released)),
                &crate::chat_completions::ChatCompletions,
                RequestTimeouts {
                    head: DEFAULT_HEAD_TIMEOUT,
                    idle: DEFAULT_HEAD_TIMEOUT,
                    total: Some(Duration::from_millis(100)),
                },
                &|| false,
                &mut |_| {},
            );
            let _ = report.send(result);
        });
        let result = reported.recv_timeout(Duration::from_secs(2));
        drop(release);
        let err = result
            .expect("the total deadline interrupted the stream wait")
            .expect_err("total timeout");
        assert_eq!(err.kind(), FailureKind::Timeout, "{err}");
        assert!(err.message().contains("total timeout"), "{err}");
    }

    #[test]
    fn a_silent_stream_can_be_cancelled() {
        // A reasoning model that is thinking, or a stalled proxy, sends
        // nothing at all, and the user must still be able to stop it.
        let (release, released) = std::sync::mpsc::channel::<()>();
        let (report, reported) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let started = Instant::now();
            let result = read_stream(
                Box::new(SilentBody(released)),
                &crate::chat_completions::ChatCompletions,
                DEFAULT_HEAD_TIMEOUT,
                &|| started.elapsed() > Duration::from_millis(100),
                &mut |_| {},
            );
            let _ = report.send(result.map(|_| ()));
        });

        let result = reported.recv_timeout(Duration::from_secs(10));
        drop(release);
        let err = result
            .expect("the read returned while the endpoint was silent")
            .expect_err("cancelled");
        assert_eq!(err.kind(), FailureKind::Cancelled);
    }

    /// A body of one repeated byte with no line break, counting what it served.
    struct EndlessLine {
        served: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        limit: usize,
    }

    impl Read for EndlessLine {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            use std::sync::atomic::Ordering;
            let served = self.served.load(Ordering::SeqCst);
            let count = buf.len().min(self.limit.saturating_sub(served));
            buf[..count].fill(b'a');
            self.served.fetch_add(count, Ordering::SeqCst);
            Ok(count)
        }
    }

    #[test]
    fn a_body_without_a_line_break_is_refused_without_reading_it_all() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let served = std::sync::Arc::new(AtomicUsize::new(0));
        let body = Box::new(EndlessLine {
            served: std::sync::Arc::clone(&served),
            limit: 64 * 1024 * 1024,
        });
        let err = read_stream(
            body,
            &crate::chat_completions::ChatCompletions,
            DEFAULT_HEAD_TIMEOUT,
            &|| false,
            &mut |_| {},
        )
        .expect_err("refused");
        assert_eq!(err.kind(), FailureKind::InvalidRequest, "{err}");
        let read = served.load(Ordering::SeqCst);
        assert!(read < 4 * 1024 * 1024, "read {read} bytes before refusing");
    }

    fn read_bytes(bytes: &'static [u8]) -> NetResult<StreamOutcome> {
        read_stream(
            Box::new(std::io::Cursor::new(bytes)),
            &crate::chat_completions::ChatCompletions,
            DEFAULT_HEAD_TIMEOUT,
            &|| false,
            &mut |_| {},
        )
    }

    #[test]
    fn a_connection_cut_inside_a_frame_is_an_incomplete_stream() {
        let err = read_bytes(
            b"data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"}}]}\n\ndata: {\"choices\":[{\"ind",
        )
        .expect_err("cut");
        assert_eq!(err.kind(), FailureKind::IncompleteStream, "{err}");
    }

    #[test]
    fn a_whole_frame_that_does_not_parse_is_a_protocol_violation() {
        let err =
            read_bytes(b"data: {\"choices\":[{\"ind\n\ndata: [DONE]\n\n").expect_err("malformed");
        assert_eq!(err.kind(), FailureKind::ProtocolViolation, "{err}");
    }

    /// A local endpoint that accepts one connection and never answers it.
    ///
    /// The connection stays open until the returned sender is dropped, so a
    /// client waits on it rather than seeing it close.
    #[cfg(not(target_family = "wasm"))]
    fn mute_endpoint() -> (String, std::sync::mpsc::Sender<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let (hold, held) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            let connection = listener.accept();
            let _ = held.recv();
            drop(connection);
        });
        (format!("http://127.0.0.1:{port}"), hold)
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn a_classification_hint_survives_the_transport() {
        use std::io::{BufRead as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut reader = std::io::BufReader::new(stream.try_clone().expect("clone"));
            let mut length = 0_usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).expect("request head") == 0 || line.trim().is_empty()
                {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().expect("content length");
                }
            }
            reader
                .read_exact(&mut vec![0_u8; length])
                .expect("request body");
            let body = r#"{"error":{"code":"insufficient_quota","message":"You exceeded your current quota"}}"#;
            write!(
                stream,
                "HTTP/1.1 429 Too Many Requests\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
            .expect("response");
        });
        let mut plan = RequestPlan::new("m");
        plan.messages = vec![Message::user("hi")];
        let err = stream_completion(
            &UreqFetch::new(),
            &Endpoint::new(format!("http://{address}"), "k"),
            &crate::chat_completions::ChatCompletions,
            &plan,
            Duration::from_secs(5),
            &|| false,
        )
        .expect_err("refused");
        server.join().expect("fixture server");
        assert_eq!(err.kind(), FailureKind::QuotaExceeded, "{err}");
        assert!(!err.is_retryable());
        assert!(
            err.hint()
                .is_some_and(|hint| hint.contains("out of credit or quota")),
            "{err}"
        );
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn an_endpoint_that_never_answers_times_out_at_the_head_timeout() {
        let (base, hold) = mute_endpoint();
        let (report, reported) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut plan = RequestPlan::new("m");
            plan.messages = vec![Message::user("hi")];
            let result = stream_completion(
                &UreqFetch::new(),
                &Endpoint::new(base, "k"),
                &crate::chat_completions::ChatCompletions,
                &plan,
                Duration::from_millis(200),
                &|| false,
            );
            let _ = report.send(result.map(|_| ()));
        });

        let result = reported.recv_timeout(Duration::from_secs(10));
        drop(hold);
        let err = result
            .expect("the request gave up on the endpoint")
            .expect_err("timed out");
        assert_eq!(err.kind(), FailureKind::Timeout, "{err}");
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn an_endpoint_that_sends_headers_then_stays_silent_hits_the_head_deadline() {
        use std::io::{BufRead as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        let (hold, held) = std::sync::mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .expect("read timeout");
            let mut reader = std::io::BufReader::new(stream.try_clone().expect("clone"));
            let mut length = 0_usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).expect("request head") == 0 || line.trim().is_empty()
                {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().expect("content length");
                }
            }
            reader
                .read_exact(&mut vec![0_u8; length])
                .expect("request body");
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                      transfer-encoding: chunked\r\nconnection: close\r\n\r\n",
                )
                .expect("response headers");
            stream.flush().expect("flush headers");
            let _ = held.recv();
        });
        let (report, reported) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let started = Instant::now();
            let result = stream_completion(
                &UreqFetch::new(),
                &Endpoint::new(format!("http://{address}"), "k"),
                &crate::chat_completions::ChatCompletions,
                &RequestPlan::new("m"),
                Duration::from_millis(200),
                &|| false,
            );
            let _ = report.send((result, started.elapsed()));
        });
        let result = reported.recv_timeout(Duration::from_secs(2));
        drop(hold);
        server.join().expect("server");
        let (result, elapsed) = result.expect("the request returned while the body was still open");
        let err = result.expect_err("head timeout");
        assert_eq!(err.kind(), FailureKind::Timeout, "{err}");
        assert!(err.message().contains("head timeout"), "{err}");
        assert!(elapsed >= Duration::from_millis(200), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn the_total_deadline_also_bounds_waiting_for_response_headers() {
        let (base, hold) = mute_endpoint();
        let started = Instant::now();
        let (report, reported) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = stream_completion(
                &UreqFetch::new(),
                &Endpoint::new(base, "k"),
                &crate::chat_completions::ChatCompletions,
                &RequestPlan::new("m"),
                RequestTimeouts {
                    head: DEFAULT_HEAD_TIMEOUT,
                    idle: DEFAULT_HEAD_TIMEOUT,
                    total: Some(Duration::from_millis(200)),
                },
                &|| false,
            );
            let _ = report.send(result);
        });
        let result = reported.recv_timeout(Duration::from_secs(2));
        drop(hold);
        let err = result
            .expect("the request returned before its head timeout")
            .expect_err("the total deadline bounds the HTTP client");
        assert_eq!(err.kind(), FailureKind::Timeout, "{err}");
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn a_request_waiting_for_response_headers_can_be_cancelled() {
        // An overloaded endpoint can hold a request for minutes before it
        // answers, and stopping the turn must not wait for the head timeout.
        let (base, hold) = mute_endpoint();
        let (report, reported) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let started = Instant::now();
            let result = stream_completion(
                &UreqFetch::new(),
                &Endpoint::new(base, "k"),
                &crate::chat_completions::ChatCompletions,
                &RequestPlan::new("m"),
                DEFAULT_HEAD_TIMEOUT,
                &|| started.elapsed() > Duration::from_millis(200),
            );
            let _ = report.send((result, started.elapsed()));
        });
        let result = reported.recv_timeout(Duration::from_secs(5));
        drop(hold);
        let (result, elapsed) = result.expect("the cancelled request returned");
        let err = result.expect_err("cancelled");
        assert_eq!(err.kind(), FailureKind::Cancelled, "{err}");
        assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn a_refused_local_connection_is_not_retried_and_says_what_to_start() {
        // Bind and release a port, so nothing listens on it.
        let address = std::net::TcpListener::bind("127.0.0.1:0")
            .expect("bind")
            .local_addr()
            .expect("address");
        let err = stream_completion(
            &UreqFetch::new(),
            &Endpoint::new(format!("http://{address}/v1"), "k"),
            &crate::chat_completions::ChatCompletions,
            &RequestPlan::new("m"),
            DEFAULT_HEAD_TIMEOUT,
            &|| false,
        )
        .expect_err("refused");
        assert_eq!(err.should_retry(), Some(false), "{err}");
        assert_eq!(
            err.message(),
            format!("nothing is listening at {address}"),
            "{err}"
        );
        assert_eq!(
            err.hint(),
            Some("start the local model server, or check `base_url`"),
            "{err}"
        );
        // A remote refusal is left to the retry policy.
        let remote = ureq::Error::Io(std::io::Error::from(std::io::ErrorKind::ConnectionRefused));
        assert!(refused_locally(&remote, "https://api.example.com/v1").is_none());
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn a_request_cancelled_before_it_is_sent_never_reaches_the_endpoint() {
        let fetch = CountingFetch::default();
        let err = stream_completion(
            &fetch,
            &Endpoint::new("http://127.0.0.1:9", "k"),
            &crate::chat_completions::ChatCompletions,
            &RequestPlan::new("m"),
            DEFAULT_HEAD_TIMEOUT,
            &|| true,
        )
        .expect_err("cancelled");
        assert_eq!(err.kind(), FailureKind::Cancelled, "{err}");
        assert_eq!(fetch.sent.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// A client that counts the requests it was asked to send and fails each.
    #[derive(Default)]
    struct CountingFetch {
        sent: std::sync::atomic::AtomicUsize,
    }

    impl Fetch for CountingFetch {
        fn send(&self, _request: FetchRequest) -> NetResult<crate::fetch::FetchResponse> {
            self.sent.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(NetError::new(FailureKind::Network, "counted"))
        }
    }

    /// A client that answers every request with one canned status.
    struct CannedFetch {
        status: u16,
        retry_after: Option<&'static str>,
    }

    impl Fetch for CannedFetch {
        fn send(&self, _request: FetchRequest) -> NetResult<crate::fetch::FetchResponse> {
            Ok(crate::fetch::FetchResponse {
                status: self.status,
                content_type: "application/json".to_owned(),
                retry_after: self.retry_after.map(str::to_owned),
                retry_after_ms: None,
                date: None,
                should_retry: None,
                location: None,
                body: Box::new(std::io::Cursor::new(b"{}".to_vec())),
            })
        }
    }

    /// Streams one completion over a canned client.
    fn complete_over(client: &dyn Fetch) -> NetResult<StreamOutcome> {
        let mut plan = RequestPlan::new("m");
        plan.messages = vec![Message::user("hi")];
        stream_completion(
            client,
            &Endpoint::new("https://api.example.com", "k"),
            &crate::chat_completions::ChatCompletions,
            &plan,
            DEFAULT_HEAD_TIMEOUT,
            &|| false,
        )
    }

    #[test]
    fn a_rate_limit_waits_as_long_as_the_endpoint_asked() {
        let err = complete_over(&CannedFetch {
            status: 429,
            retry_after: Some("7"),
        })
        .expect_err("rate limited");
        assert_eq!(err.kind(), FailureKind::RateLimited);
        assert_eq!(err.retry_after_ms(), Some(7_000));
    }

    #[test]
    fn a_rate_limit_without_a_delay_leaves_the_backoff_to_the_caller() {
        for retry_after in [None, Some("soon")] {
            let err = complete_over(&CannedFetch {
                status: 429,
                retry_after,
            })
            .expect_err("rate limited");
            assert_eq!(err.retry_after_ms(), None, "{retry_after:?}");
        }
    }

    #[test]
    fn an_unavailable_endpoint_that_names_a_delay_is_honored() {
        let err = complete_over(&CannedFetch {
            status: 503,
            retry_after: Some("2"),
        })
        .expect_err("unavailable");
        assert_eq!(err.retry_after_ms(), Some(2_000));
    }

    /// A local endpoint that reads one request and sends one raw response.
    #[cfg(not(target_family = "wasm"))]
    fn answering_endpoint(response: String) -> String {
        use std::io::{BufRead as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut reader = std::io::BufReader::new(stream.try_clone().expect("clone"));
            let mut length = 0_usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0_u8; length];
            let _ = reader.read_exact(&mut body);
            let _ = stream.write_all(response.as_bytes());
        });
        format!("http://127.0.0.1:{port}")
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn the_retry_after_header_reaches_the_response() {
        let base = answering_endpoint(
            "HTTP/1.1 429 Too Many Requests\r\nretry-after: 3\r\ncontent-length: 0\r\n\
             connection: close\r\n\r\n"
                .to_owned(),
        );
        let response = UreqFetch::new()
            .send(FetchRequest::get(format!("{base}/v1/models")))
            .expect("answered");
        assert_eq!(response.status, 429);
        assert_eq!(response.retry_after.as_deref(), Some("3"));
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn an_unresolved_host_or_a_down_network_is_unreachable() {
        use std::io::{Error, ErrorKind};
        let kind =
            |err: ureq::Error| classify_transport_error(&err, "https://api.example.com/v1").kind();
        assert_eq!(kind(ureq::Error::HostNotFound), FailureKind::Unreachable);
        for io in [
            ErrorKind::NetworkUnreachable,
            ErrorKind::HostUnreachable,
            ErrorKind::NetworkDown,
        ] {
            assert_eq!(
                kind(ureq::Error::Io(Error::from(io))),
                FailureKind::Unreachable
            );
        }
        assert_eq!(
            kind(ureq::Error::Io(Error::from(ErrorKind::ConnectionRefused))),
            FailureKind::Network
        );
        assert_eq!(kind(ureq::Error::ConnectionFailed), FailureKind::Network);
    }

    /// Whatever kept a connection from being made is said with the host and in
    /// plain words; the platform's own text is in the detail.
    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn what_the_way_refuses_is_explained_and_not_tried_again() {
        let url = "https://api.example.com/v1";
        let io = |said: &str| ureq::Error::Io(std::io::Error::other(said.to_owned()));
        let proxy = |said: &str| ureq::Error::ConnectProxyFailed(said.to_owned());
        for (error, said, hint) in [
            (
                io("invalid peer certificate: UnknownIssuer"),
                "from an authority",
                "SSL_CERT_FILE",
            ),
            (
                io("invalid peer certificate: certificate expired: verification time 5 (UNIX)"),
                "not valid today",
                "date and time",
            ),
            (
                io("invalid peer certificate: certificate not valid for name \"a.b\""),
                "another name",
                "address",
            ),
            (
                io("invalid peer certificate: Other(OtherError(CaUsedAsEndEntity))"),
                "signed by itself",
                "SSL_CERT_FILE",
            ),
            (
                io("invalid peer certificate: BadSignature"),
                "not accepted",
                "rune doctor",
            ),
            (
                proxy("proxy server responded 407/407"),
                "wants a name and a password",
                "HTTPS_PROXY=",
            ),
            (
                proxy("proxy server responded 403/Forbidden"),
                "refuses connections to api.example.com",
                "NO_PROXY",
            ),
        ] {
            let failed = classify_transport_error(&error, url);
            assert!(failed.message().contains(said), "{failed}");
            assert!(
                failed.hint().is_some_and(|own| own.contains(hint)),
                "{failed:?}"
            );
            assert_eq!(failed.should_retry(), Some(false), "{failed}");
        }
        let busy = classify_transport_error(&proxy("proxy server responded 503/busy"), url);
        assert_eq!(busy.should_retry(), None);
    }

    #[test]
    fn a_proxy_that_fails_is_named_and_not_the_host_behind_it() {
        use std::io::{Error, ErrorKind};
        let env = |name: &str| match name {
            "HTTPS_PROXY" => Some("http://me:secret@proxy.corp:3128".to_owned()),
            "NO_PROXY" => Some("inside.corp".to_owned()),
            _ => None,
        };
        let url = "https://api.example.com/v1/models";
        let proxy = proxy_before(url, &env);
        let named = "the proxy proxy.corp:3128 (from HTTPS_PROXY)";
        assert_eq!(proxy.as_deref(), Some(named));
        for direct in [
            "https://inside.corp/v1",
            "http://127.0.0.1:1234/v1",
            "http://192.168.1.20:8000/v1",
        ] {
            assert_eq!(proxy_before(direct, &env), None, "{direct}");
        }
        assert_eq!(proxy_before(url, &|_| None), None);

        let refused = ureq::Error::Io(Error::from(ErrorKind::ConnectionRefused));
        let failed = classify_behind(&refused, url, proxy.as_deref());
        assert_eq!(failed.message(), format!("cannot reach {named}"));
        assert_eq!(failed.retry_name(), "unreachable");
        assert!(failed.hint().is_some_and(|hint| hint.contains("NO_PROXY")));
        let answered =
            ureq::Error::ConnectProxyFailed("proxy server responded 502/Bad Gateway".to_owned());
        let failed = classify_behind(&answered, url, proxy.as_deref());
        assert_eq!(
            failed.message(),
            format!("{named} did not connect to api.example.com: it answered 502")
        );
        assert_eq!(failed.should_retry(), None);
    }

    #[test]
    fn a_failed_connection_names_the_host_in_plain_words() {
        use std::io::{Error, ErrorKind};
        let url = "https://api.example.com/v1/models?limit=5";
        let unresolved = if cfg!(windows) {
            Error::from_raw_os_error(11_001)
        } else {
            Error::other("failed to lookup address information: Name or service not known")
        };
        let refused = Error::from(ErrorKind::ConnectionRefused);
        for (io, kind) in [
            (unresolved, FailureKind::Unreachable),
            (
                Error::from(ErrorKind::NetworkUnreachable),
                FailureKind::Unreachable,
            ),
            (refused, FailureKind::Network),
        ] {
            let said = io.to_string();
            let failed = classify_behind(&ureq::Error::Io(io), url, None);
            assert_eq!(failed.message(), "cannot reach api.example.com", "{said}");
            assert_eq!(failed.kind(), kind, "{said}");
            assert_eq!(failed.retry_name(), "unreachable", "{said}");
            let error = failed.to_rune_error();
            let observed = error.detail().observed.clone().unwrap_or_default();
            assert!(observed.contains(&said), "{observed}");
        }
        let broken = classify_transport_error(
            &ureq::Error::Io(Error::from(ErrorKind::ConnectionReset)),
            url,
        );
        assert_eq!(
            broken.message(),
            "the connection to api.example.com broke",
            "{broken}"
        );
        assert_eq!(broken.retry_name(), "network");
        assert_eq!(
            authority("http://user:word@127.0.0.1:11434?x=/"),
            "127.0.0.1:11434"
        );
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn retry_headers_reach_the_error() {
        let base = answering_endpoint(
            "HTTP/1.1 503 Service Unavailable\r\nretry-after: 30\r\nretry-after-ms: 1500\r\n\
             x-should-retry: False\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                .to_owned(),
        );
        let mut plan = RequestPlan::new("m");
        plan.messages = vec![Message::user("hi")];
        let err = stream_completion(
            &UreqFetch::new(),
            &Endpoint::new(base, "k"),
            &crate::chat_completions::ChatCompletions,
            &plan,
            DEFAULT_HEAD_TIMEOUT,
            &|| false,
        )
        .expect_err("unavailable");
        assert_eq!(err.kind(), FailureKind::Unavailable);
        // The millisecond header wins over the coarser one.
        assert_eq!(err.retry_after_ms(), Some(1500));
        assert_eq!(err.should_retry(), Some(false));
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn a_traced_endpoint_records_a_rejected_request_without_its_credential() {
        let body = r#"{"error":"bad key traced-credential-value"}"#;
        let base = answering_endpoint(format!(
            "HTTP/1.1 401 Unauthorized\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        ));
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = camino::Utf8PathBuf::from_path_buf(temp.path().join("trace")).expect("utf8");
        let mut endpoint = Endpoint::new(base, "traced-credential-value");
        endpoint.trace = Some(
            TraceSink::open(&dir, vec![endpoint.credential.clone()]).expect("trace directory"),
        );
        let mut plan = RequestPlan::new("m");
        plan.messages = vec![Message::user("hi")];
        let err = stream_completion(
            &UreqFetch::new(),
            &endpoint,
            &crate::chat_completions::ChatCompletions,
            &plan,
            DEFAULT_HEAD_TIMEOUT,
            &|| false,
        )
        .expect_err("rejected");
        assert_eq!(err.kind(), FailureKind::Unauthorized);

        let request = std::fs::read_to_string(dir.join("0001-request.json")).expect("request");
        let response = std::fs::read_to_string(dir.join("0001-response.txt")).expect("response");
        assert!(!request.contains("traced-credential-value"), "{request}");
        assert!(!response.contains("traced-credential-value"), "{response}");
        let parsed: serde_json::Value = serde_json::from_str(&request).expect("json");
        assert!(
            parsed["url"]
                .as_str()
                .expect("url")
                .ends_with("/chat/completions")
        );
        assert_eq!(parsed["headers"]["authorization"], "[REDACTED]");
        assert_eq!(parsed["body"]["model"], "m");
        assert!(response.starts_with("status: 401\n\n"), "{response}");
        assert!(response.contains("bad key [REDACTED]"), "{response}");
        assert!(format!("{endpoint:?}").contains("trace: \"on\""));
    }

    /// A local endpoint that counts the requests it receives and answers none.
    #[cfg(not(target_family = "wasm"))]
    fn counting_endpoint() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = std::sync::Arc::clone(&hits);
        std::thread::spawn(move || {
            for connection in listener.incoming() {
                if connection.is_err() {
                    break;
                }
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });
        (format!("http://127.0.0.1:{port}"), hits)
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn a_tool_fetch_returns_a_redirect_instead_of_following_it() {
        let (target, hits) = counting_endpoint();
        let base = answering_endpoint(format!(
            "HTTP/1.1 302 Found\r\nlocation: {target}/latest/meta-data/\r\n\
             content-length: 0\r\nconnection: close\r\n\r\n"
        ));
        let fetched =
            fetch_hop(&format!("{base}/page"), "*/*", Duration::from_secs(5)).expect("answered");
        assert_eq!(fetched.status, 302);
        assert_eq!(
            fetched.location.as_deref(),
            Some(format!("{target}/latest/meta-data/").as_str())
        );
        // Give a followed redirect time to land before counting.
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the redirect target was requested"
        );
    }

    /// A key in a header of its own is not taken off by whatever follows a
    /// redirect, so none is followed.
    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn a_key_is_not_sent_on_to_where_an_endpoint_points() {
        let (target, hits) = counting_endpoint();
        for status in [301, 302, 307, 308] {
            let base = answering_endpoint(format!(
                "HTTP/1.1 {status} Moved\r\nlocation: {target}/v1/models\r\n\
                 content-length: 0\r\nconnection: close\r\n\r\n"
            ));
            let endpoint = Endpoint::new(base, "a-secret-key");
            let error = list_models(
                &UreqFetch::new(),
                &endpoint,
                &crate::anthropic::Anthropic,
                Duration::from_secs(5),
            )
            .expect_err("not followed");
            assert!(error.message().contains(&status.to_string()), "{error}");
            assert!(
                error.hint().is_some_and(|hint| hint.contains("base_url")),
                "{error:?}"
            );
        }
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[cfg(not(target_family = "wasm"))]
    #[derive(Debug)]
    struct ChangingResolver {
        answers: Vec<Vec<std::net::SocketAddr>>,
        calls: std::sync::atomic::AtomicUsize,
    }

    #[cfg(not(target_family = "wasm"))]
    impl ureq::unversioned::resolver::Resolver for ChangingResolver {
        fn resolve(
            &self,
            uri: &ureq::http::Uri,
            _config: &ureq::config::Config,
            _timeout: ureq::unversioned::transport::NextTimeout,
        ) -> std::result::Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error>
        {
            assert_eq!(uri.host(), Some("public.example"));
            let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut addresses = self.empty();
            for address in &self.answers[call] {
                addresses.push(*address);
            }
            Ok(addresses)
        }
    }

    #[cfg(not(target_family = "wasm"))]
    fn refuse_test_private_address(address: std::net::IpAddr) -> Result<()> {
        use rune_core::error::{ErrorCode, RuneError};

        if address.is_loopback()
            || match address {
                std::net::IpAddr::V4(address) => address.is_private() || address.is_link_local(),
                std::net::IpAddr::V6(address) => {
                    address.is_unique_local()
                        || address.is_unicast_link_local()
                        || address.to_ipv4_mapped().is_some_and(|address| {
                            address.is_loopback() || address.is_private() || address.is_link_local()
                        })
                }
            }
        {
            return Err(RuneError::new(
                ErrorCode::PermissionDenied,
                format!("refused resolved address {address}"),
            ));
        }
        Ok(())
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn resolved_private_destinations_are_refused_before_connecting() {
        use ureq::unversioned::transport::DefaultConnector;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let loopback = listener.local_addr().expect("address");
        let public = "93.184.216.34:80".parse().expect("public address");
        for addresses in [
            vec![loopback],
            vec!["[::1]:80".parse().expect("IPv6 loopback")],
            vec!["10.0.0.1:80".parse().expect("private")],
            vec!["169.254.169.254:80".parse().expect("link local")],
            vec!["[fd00::1]:80".parse().expect("unique local")],
            vec!["[fe80::1]:80".parse().expect("IPv6 link local")],
            vec!["[::ffff:127.0.0.1]:80".parse().expect("mapped loopback")],
            vec![public, loopback],
            vec![loopback, public],
        ] {
            let resolver = ChangingResolver {
                answers: vec![addresses.clone()],
                calls: std::sync::atomic::AtomicUsize::new(0),
            };
            let error = fetch_hop_checked_with(
                "http://public.example/fixture",
                "*/*",
                Duration::from_secs(2),
                refuse_test_private_address,
                &resolver,
                DefaultConnector::default(),
                ureq::Agent::config_builder().proxy(None).build(),
            )
            .expect_err("private DNS must be refused");
            assert_eq!(
                error.code(),
                rune_core::error::ErrorCode::PermissionDenied,
                "{addresses:?}: {error}"
            );
            assert_eq!(
                listener.accept().expect_err("no connection").kind(),
                std::io::ErrorKind::WouldBlock
            );
        }
    }

    /// Routes an asserted public destination to a local HTTP fixture. The
    /// production resolver and request code run unchanged; only TCP routing
    /// is replaced, so the test does not need a live public server.
    #[cfg(not(target_family = "wasm"))]
    #[derive(Debug)]
    struct FixtureConnector {
        vetted: Vec<std::net::SocketAddr>,
        fixture: std::net::SocketAddr,
    }

    #[cfg(not(target_family = "wasm"))]
    impl ureq::unversioned::transport::Connector for FixtureConnector {
        type Out = Box<dyn ureq::unversioned::transport::Transport>;

        fn connect(
            &self,
            details: &ureq::unversioned::transport::ConnectionDetails<'_>,
            chained: Option<()>,
        ) -> std::result::Result<Option<Self::Out>, ureq::Error> {
            use ureq::unversioned::transport::{ConnectionDetails, DefaultConnector};

            assert_eq!(details.uri.host(), Some("public.example"));
            assert_eq!(&*details.addrs, self.vetted.as_slice());
            // Even another resolver call must return the pinned result.
            let pinned = details
                .resolver
                .resolve(details.uri, details.config, details.timeout)?;
            assert_eq!(&*pinned, self.vetted.as_slice());
            let mut addresses = details.resolver.empty();
            addresses.push(self.fixture);
            let routed = ConnectionDetails {
                uri: details.uri,
                addrs: addresses,
                config: details.config,
                request_level: details.request_level,
                resolver: details.resolver,
                now: details.now,
                timeout: details.timeout,
                current_time: details.current_time.clone(),
                run_connector: details.run_connector.clone(),
            };
            DefaultConnector::default().connect(&routed, chained)
        }
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn a_public_fetch_connects_to_vetted_addresses_without_another_dns_lookup() {
        use std::io::{BufRead as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let fixture_address = listener.local_addr().expect("address");
        let fixture = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "fixture was not called");
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("fixture accept: {error}"),
                }
            };
            // `accept` inherits `O_NONBLOCK` from a nonblocking listener on
            // macOS, unlike Linux; the read timeout below is the real bound, so
            // the accepted socket must be blocking before it is read.
            stream
                .set_nonblocking(false)
                .expect("blocking request socket");
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .expect("read timeout");
            stream
                .set_write_timeout(Some(Duration::from_secs(2)))
                .expect("write timeout");
            let mut request = String::new();
            let mut reader = std::io::BufReader::new(&stream);
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).expect("request") > 0);
                request.push_str(&line);
                if line == "\r\n" {
                    break;
                }
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 12\r\nConnection: close\r\n\r\nR020_WEB_OK\n")
                .expect("response");
            request
        });
        let public = "93.184.216.34:8080".parse().expect("public address");
        let resolver = ChangingResolver {
            // A second lookup would change to the local server. It must never
            // happen, even if the connector asks to resolve again.
            answers: vec![vec![public], vec![fixture_address]],
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let mut vetted = Vec::new();
        let response = fetch_hop_checked_with(
            "http://public.example:8080/fixture",
            "text/plain",
            Duration::from_secs(2),
            |address| {
                vetted.push(address);
                refuse_test_private_address(address)
            },
            &resolver,
            FixtureConnector {
                vetted: vec![public],
                fixture: fixture_address,
            },
            // An explicit NO_PROXY bypass must still permit a vetted request.
            ureq::Agent::config_builder()
                .proxy(Some(
                    ureq::Proxy::builder(ureq::ProxyProtocol::Http)
                        .host("127.0.0.1")
                        .port(1)
                        .no_proxy("public.example")
                        .build()
                        .expect("proxy"),
                ))
                .build(),
        )
        .expect("vetted fetch");
        assert_eq!(response.status, 200);
        assert_eq!(response.body, b"R020_WEB_OK\n");
        assert_eq!(vetted, vec![public.ip()]);
        assert_eq!(resolver.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        let request = fixture.join().expect("fixture thread");
        assert!(
            request.starts_with("GET /fixture HTTP/1.1\r\n"),
            "{request}"
        );
        assert!(
            request
                .to_ascii_lowercase()
                .contains("\r\nhost: public.example:8080\r\n"),
            "{request}"
        );
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn a_checked_fetch_refuses_empty_dns_and_proxy_resolution() {
        use ureq::unversioned::transport::DefaultConnector;

        let resolver = ChangingResolver {
            answers: vec![vec![]],
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let error = fetch_hop_checked_with(
            "http://public.example/fixture",
            "*/*",
            Duration::from_secs(2),
            |_| panic!("no address to check"),
            &resolver,
            DefaultConnector::default(),
            ureq::Agent::config_builder().proxy(None).build(),
        )
        .expect_err("empty DNS");
        assert_eq!(error.code(), rune_core::error::ErrorCode::TransportFailure);
        let error = fetch_hop_checked_with(
            "http://public.example/fixture",
            "*/*",
            Duration::from_secs(2),
            |_| panic!("proxy must be refused before resolution"),
            &resolver,
            DefaultConnector::default(),
            ureq::Agent::config_builder()
                .proxy(Some(ureq::Proxy::new("http://127.0.0.1:1").expect("proxy")))
                .build(),
        )
        .expect_err("unchecked proxy DNS");
        assert_eq!(error.code(), rune_core::error::ErrorCode::Unsupported);
        assert_eq!(resolver.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn a_checked_https_fetch_keeps_the_original_tls_peer_name() {
        use ureq::unversioned::transport::{ConnectionDetails, Connector, Transport};

        #[derive(Debug)]
        struct TlsPeerConnector;

        impl Connector for TlsPeerConnector {
            type Out = Box<dyn Transport>;

            fn connect(
                &self,
                details: &ConnectionDetails<'_>,
                _chained: Option<()>,
            ) -> std::result::Result<Option<Self::Out>, ureq::Error> {
                assert!(details.needs_tls());
                assert_eq!(details.uri.host(), Some("public.example"));
                assert_eq!(
                    details.addrs[0],
                    "93.184.216.34:443".parse().expect("public")
                );
                Err(ureq::Error::ConnectionFailed)
            }
        }

        let resolver = ChangingResolver {
            answers: vec![vec!["93.184.216.34:443".parse().expect("public")]],
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let error = fetch_hop_checked_with(
            "https://public.example/fixture",
            "*/*",
            Duration::from_secs(2),
            refuse_test_private_address,
            &resolver,
            TlsPeerConnector,
            ureq::Agent::config_builder().proxy(None).build(),
        )
        .expect_err("fixture stops before TLS handshake");
        assert_eq!(error.code(), rune_core::error::ErrorCode::TransportFailure);
        assert_eq!(resolver.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn checking_resolved_addresses_consumes_the_fetch_timeout() {
        use ureq::unversioned::transport::DefaultConnector;

        let resolver = ChangingResolver {
            answers: vec![vec!["93.184.216.34:80".parse().expect("public")]],
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let error = fetch_hop_checked_with(
            "http://public.example/fixture",
            "*/*",
            Duration::from_millis(10),
            |_| {
                std::thread::sleep(Duration::from_millis(20));
                Ok(())
            },
            &resolver,
            DefaultConnector::default(),
            ureq::Agent::config_builder().proxy(None).build(),
        )
        .expect_err("deadline expired before connecting");
        assert_eq!(error.code(), rune_core::error::ErrorCode::Timeout);
        assert!(error.message().contains("resolving"), "{error}");
    }

    #[test]
    fn https_is_accepted() {
        validate_url("https://api.example.com").expect("accepted");
        validate_url("https://api.example.com/v1").expect("accepted");
    }

    #[test]
    fn plain_http_is_rejected_for_a_remote_host() {
        let err = validate_url("http://api.example.com").expect_err("rejected");
        assert_eq!(err.code(), rune_core::error::ErrorCode::InvalidField);
        assert!(err.detail().hint.is_some());
    }

    #[test]
    fn plain_http_is_accepted_for_loopback() {
        for url in [
            "http://127.0.0.1:11434/v1",
            "http://localhost:8080",
            "http://[::1]:11434/v1",
            "http://localhost/v1",
        ] {
            validate_url(url).unwrap_or_else(|err| panic!("rejected {url}: {err}"));
        }
    }

    #[test]
    fn plain_http_needs_a_private_address_and_the_user_s_agreement_to_it() {
        for (url, host) in [
            ("http://192.168.1.20:11434/v1", "192.168.1.20"),
            ("HTTP://10.0.0.7/v1", "10.0.0.7"),
            ("http://172.31.255.1", "172.31.255.1"),
            ("http://[fd12:3456::1]:8000/v1", "fd12:3456::1"),
        ] {
            let refused = validate_url(url).expect_err(url);
            assert!(refused.message().contains("unencrypted"), "{refused}");
            assert!(
                refused
                    .hint()
                    .is_some_and(|hint| hint.contains("--plain-http")),
                "{refused}"
            );
            validate_url_agreed(url, Some(host)).expect(url);
            validate_url_agreed(url, Some("192.168.9.9")).expect_err("another address");
            Endpoint::anonymous(url).expect_err("not agreed");
            Endpoint::anonymous_agreed(url, Some(host)).expect(url);
        }
        // Agreement changes nothing for an address anyone else could answer at.
        for (url, host) in [
            ("http://example.com/v1", "example.com"),
            ("http://8.8.8.8/v1", "8.8.8.8"),
            ("http://172.32.0.1/v1", "172.32.0.1"),
            ("http://100.64.0.1/v1", "100.64.0.1"),
            ("http://169.254.169.254/v1", "169.254.169.254"),
            ("http://0.0.0.0/v1", "0.0.0.0"),
            ("http://homeserver.local/v1", "homeserver.local"),
            (
                "http://192.168.1.20.example.com/v1",
                "192.168.1.20.example.com",
            ),
            ("http://192.168.1.20.example.com/v1", "192.168.1.20"),
            ("http://192.168.1.20@example.com/v1", "192.168.1.20"),
            ("http://example.com/192.168.1.20", "192.168.1.20"),
            ("http://[::ffff:192.168.1.20]/v1", "::ffff:192.168.1.20"),
            ("http://[fe80::1]/v1", "fe80::1"),
            ("http://[2001:db8::1]/v1", "2001:db8::1"),
        ] {
            validate_url_agreed(url, Some(host)).expect_err(url);
            Endpoint::anonymous_agreed(url, Some(host)).expect_err(url);
        }
        // Without encryption between, an anonymous server elsewhere stays out.
        Endpoint::anonymous_agreed("https://192.168.1.20/v1", Some("192.168.1.20"))
            .expect_err("a secure private address takes no consent");
    }

    #[test]
    fn a_non_loopback_http_url_is_still_rejected_after_the_host_fix() {
        for url in [
            "http://10.0.0.1:8080",
            "http://example.com",
            "http://[2001:db8::1]:8080",
        ] {
            assert!(validate_url(url).is_err(), "accepted {url}");
        }
    }

    #[test]
    fn the_host_extractor_handles_brackets_userinfo_and_ports() {
        assert_eq!(host_of("example.com/v1"), "example.com");
        assert_eq!(host_of("example.com:8443/v1"), "example.com");
        assert_eq!(host_of("[::1]:11434/v1"), "::1");
        assert_eq!(host_of("[2001:db8::1]/x"), "2001:db8::1");
        assert_eq!(host_of("user:pass@example.com/v1"), "example.com");
    }

    #[test]
    fn a_url_without_a_scheme_is_rejected() {
        assert!(validate_url("api.example.com").is_err());
        assert!(validate_url("ftp://example.com").is_err());
    }

    #[test]
    fn an_empty_url_is_a_missing_field() {
        let err = validate_url("   ").expect_err("rejected");
        assert_eq!(err.code(), rune_core::error::ErrorCode::MissingField);
    }

    #[test]
    fn an_oversized_url_is_rejected() {
        let url = format!("https://example.com/{}", "x".repeat(MAX_URL_BYTES));
        let err = validate_url(&url).expect_err("rejected");
        assert_eq!(err.code(), rune_core::error::ErrorCode::TooLarge);
    }

    #[test]
    fn anonymous_endpoints_accept_only_loopback_without_a_credential() {
        for url in [
            "http://127.0.0.1:8000/v1",
            "http://localhost/v1",
            "https://[::1]/v1",
        ] {
            let endpoint = Endpoint::anonymous(url).expect("anonymous loopback");
            assert_eq!(endpoint.auth, AuthStyle::Anonymous);
            assert!(endpoint.credential.is_empty());
        }
        for url in [
            "https://example.com/v1",
            "https://localhost.example/v1",
            "http://192.168.1.1/v1",
        ] {
            assert!(Endpoint::anonymous(url).is_err(), "{url}");
        }
        let mut endpoint = Endpoint::anonymous("http://localhost/v1").expect("endpoint");
        endpoint.credential = "secret".to_owned();
        assert!(endpoint.validate().is_err());
    }

    #[test]
    fn embedded_credentials_are_rejected() {
        let err = validate_url("https://user:pass@example.com").expect_err("rejected");
        assert!(err.message().contains("credentials"));
        assert!(err.detail().hint.is_some());
    }

    #[test]
    fn a_url_without_a_host_is_rejected() {
        assert!(validate_url("https://").is_err());
    }

    #[test]
    fn a_url_with_an_empty_authority_or_host_is_rejected() {
        for url in [
            "https:///",
            "https:///v1",
            "https://?broken",
            "https://:443/v1",
            "https://[]:443/v1",
        ] {
            let err = validate_url(url).expect_err(url);
            assert_eq!(err.code(), rune_core::error::ErrorCode::InvalidField);
            assert!(err.message().contains("has no host"), "{err}");
            assert!(Endpoint::new(url, "k").validate().is_err());
        }
    }

    #[test]
    fn url_controls_are_rejected_even_at_trimmed_boundaries() {
        for control in ('\u{0}'..='\u{9f}').filter(|ch| ch.is_control()) {
            for url in [
                format!("https://example.com{control}header"),
                format!("{control}https://example.com"),
                format!("https://example.com{control}"),
            ] {
                let err = validate_url(&url).expect_err("control character rejected");
                assert_eq!(err.code(), rune_core::error::ErrorCode::InvalidField);
                assert!(err.message().contains("control character"), "{err}");
            }
        }
    }

    #[test]
    fn url_whitespace_is_rejected_inside_the_url() {
        for whitespace in [' ', '\u{a0}', '\u{2003}', '\u{2028}'] {
            let url = format!("https://example.com/v1{whitespace}broken");
            let err = validate_url(&url).expect_err("whitespace rejected");
            assert_eq!(err.code(), rune_core::error::ErrorCode::InvalidField);
        }
    }

    #[test]
    fn valid_authorities_paths_and_queries_remain_accepted() {
        for url in [
            "https://example.com:8443/v1?key=value",
            "https://[2001:db8::1]:443/v1",
            "HTTPS://EXAMPLE.COM/v1",
            "http://LOCALHOST:8080/v1",
            "https://example.com/v1%20path?key=%0A",
            " https://example.com/v1 ",
        ] {
            validate_url(url).unwrap_or_else(|err| panic!("rejected {url}: {err}"));
        }
    }

    #[test]
    fn a_url_with_a_fragment_is_rejected() {
        assert!(validate_url("https://example.com/v1#frag").is_err());
    }

    #[test]
    fn endpoint_debug_redacts_the_credential() {
        let secret = "this-is-a-real-secret";
        for auth in [AuthStyle::Bearer, AuthStyle::ApiKeyHeader] {
            let endpoint = Endpoint::new("https://example.com", secret)
                .with_auth(auth)
                .with_header("user-agent", "rune-test")
                .offline(true);

            for rendered in [format!("{endpoint:?}"), format!("{endpoint:#?}")] {
                assert!(!rendered.contains(secret), "{rendered}");
                assert!(rendered.contains("[REDACTED]"), "{rendered}");
                assert!(rendered.contains("https://example.com"), "{rendered}");
                assert!(rendered.contains(&format!("{auth:?}")), "{rendered}");
                assert!(rendered.contains("user-agent"), "{rendered}");
                assert!(rendered.contains("rune-test"), "{rendered}");
                assert!(rendered.contains("offline: true"), "{rendered}");
            }
            assert_eq!(endpoint.credential, secret);
        }
    }

    #[test]
    fn the_path_is_joined_onto_the_base_without_doubling_a_separator() {
        let endpoint = Endpoint::new("https://api.example.com/", "k");
        assert_eq!(
            endpoint.url_for("/v1/messages"),
            "https://api.example.com/v1/messages"
        );
        let endpoint = Endpoint::new("https://api.example.com", "k");
        assert_eq!(
            endpoint.url_for("/v1/messages"),
            "https://api.example.com/v1/messages"
        );
    }

    #[test]
    fn the_bearer_style_renders_a_bearer_header() {
        assert_eq!(AuthStyle::Bearer.header(), "authorization");
        assert_eq!(AuthStyle::Bearer.value("abc"), "Bearer abc");
    }

    #[test]
    fn the_api_key_style_uses_its_own_header() {
        assert_eq!(AuthStyle::ApiKeyHeader.header(), "x-api-key");
        assert_eq!(AuthStyle::ApiKeyHeader.value("abc"), "abc");
    }

    #[test]
    fn an_offline_endpoint_refuses_before_any_network_call() {
        let endpoint = Endpoint::new("https://api.example.com", "k").offline(true);
        let provider = crate::chat_completions::ChatCompletions;
        let plan = RequestPlan::new("m");
        let err = stream_completion(
            &NoFetch,
            &endpoint,
            &provider,
            &plan,
            DEFAULT_HEAD_TIMEOUT,
            &|| false,
        )
        .expect_err("refused");
        assert_eq!(err.kind(), FailureKind::PolicyDenied);
        assert!(!err.is_retryable());
        assert!(err.message().contains("disabled"));
    }

    #[test]
    fn an_offline_loopback_endpoint_is_still_reached() {
        /// Records the URLs it is asked for and answers none of them.
        struct Recording(std::sync::Mutex<Vec<String>>);

        impl Fetch for Recording {
            fn send(&self, request: FetchRequest) -> NetResult<crate::fetch::FetchResponse> {
                if let Ok(mut urls) = self.0.lock() {
                    urls.push(request.url.clone());
                }
                Err(NetError::new(FailureKind::Network, "connection refused"))
            }
        }

        for base in [
            "http://127.0.0.1:11434/v1",
            "http://localhost:8080/v1",
            "http://[::1]:8080/v1",
        ] {
            let endpoint = Endpoint::new(base, "k").offline(true);
            let client = Recording(std::sync::Mutex::new(Vec::new()));
            let err = stream_completion(
                &client,
                &endpoint,
                &crate::chat_completions::ChatCompletions,
                &RequestPlan::new("m"),
                DEFAULT_HEAD_TIMEOUT,
                &|| false,
            )
            .expect_err("the fixture answers nothing");
            assert_ne!(err.kind(), FailureKind::PolicyDenied, "{base}: {err:?}");
            let err = list_models(
                &client,
                &endpoint,
                &crate::chat_completions::ChatCompletions,
                DEFAULT_HEAD_TIMEOUT,
            )
            .expect_err("the fixture answers nothing");
            assert_ne!(err.kind(), FailureKind::PolicyDenied, "{base}: {err:?}");
            let urls = client.0.lock().expect("urls");
            assert_eq!(urls.len(), 2, "{base}: {urls:?}");
            assert!(urls.iter().all(|url| url.starts_with(base)), "{urls:?}");
        }
        assert!(!is_loopback_url("https://api.deepseek.com"));
        assert!(!is_loopback_url("http://127.0.0.1.example.com/v1"));
    }

    #[test]
    fn a_local_server_is_noticed_without_sending_it_anything() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        let url = format!("http://{address}/v1");
        let wait = Duration::from_secs(5);
        assert!(is_listening(&url, wait));
        let (mut stream, _) = listener.accept().expect("the connection");
        let mut sent = Vec::new();
        stream.read_to_end(&mut sent).expect("read");
        assert_eq!(sent, Vec::<u8>::new());
        drop(stream);
        drop(listener);
        assert!(!is_listening(&url, Duration::from_millis(250)));
        assert!(!is_listening("http://192.0.2.1:80/v1", wait));
    }

    #[test]
    fn an_offline_model_list_is_a_policy_refusal_before_any_network_call() {
        let endpoint = Endpoint::new("https://api.example.com", "k").offline(true);
        let err = list_models(
            &NoFetch,
            &endpoint,
            &crate::chat_completions::ChatCompletions,
            DEFAULT_HEAD_TIMEOUT,
        )
        .expect_err("refused");
        assert_eq!(err.kind(), FailureKind::PolicyDenied);
        assert!(!err.is_retryable());
        assert_eq!(
            err.to_rune_error().code(),
            rune_core::error::ErrorCode::PermissionDenied
        );
        assert_eq!(err.message(), "outbound requests are disabled");
        assert_eq!(
            err.to_rune_error().detail().hint.as_deref(),
            Some("remove the offline setting to reach a provider")
        );
    }

    #[test]
    fn an_invalid_url_is_reported_before_a_request_is_attempted() {
        let endpoint = Endpoint::new("http://remote.example.com", "k");
        assert!(endpoint.validate().is_err());
    }

    #[test]
    fn usage_is_absent_when_the_provider_reported_none() {
        let outcome = StreamOutcome::default();
        assert!(outcome.usage.is_empty());
        assert!(outcome.finish.is_none());
        assert!(outcome.text().is_empty());
    }

    #[test]
    fn the_outcome_text_concatenates_only_deltas() {
        let outcome = StreamOutcome {
            events: vec![
                ProviderEvent::TextDelta {
                    delta: "one ".to_owned(),
                },
                ProviderEvent::ReasoningDelta {
                    delta: "hidden".to_owned(),
                },
                ProviderEvent::TextDelta {
                    delta: "two".to_owned(),
                },
            ],
            ..StreamOutcome::default()
        };
        assert_eq!(outcome.text(), "one two");
    }

    #[test]
    fn tool_calls_pair_arguments_with_the_name_from_the_start_event() {
        let id = rune_core::id::ToolCallId::new("c1").expect("id");
        let outcome = StreamOutcome {
            events: vec![
                ProviderEvent::ToolCallStart {
                    id: id.clone(),
                    name: "read_file".to_owned(),
                },
                ProviderEvent::ToolCallEnd {
                    id,
                    arguments: "{}".to_owned(),
                },
            ],
            ..StreamOutcome::default()
        };
        let calls = outcome.tool_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1, "read_file");
        assert_eq!(calls[0].2, "{}");
    }

    #[test]
    fn the_diagnostic_carries_the_failure_and_a_request_summary() {
        let plan = RequestPlan::new("m");
        let error = NetError::classify_status(429, "");
        let value = diagnostic_for(&plan, &error);
        assert_eq!(value["failure"], "rate_limited");
        assert_eq!(value["status"], 429);
        assert_eq!(value["request"]["model"], "m");
    }

    #[test]
    fn a_diagnostic_never_carries_a_credential() {
        let plan = RequestPlan::new("m");
        let error = NetError::new(
            FailureKind::Unauthorized,
            "rejected key sk-abcdefghijklmnopqrst",
        );
        let rendered = diagnostic_for(&plan, &error).to_string();
        assert!(!rendered.contains("sk-abcdefghijklmnopqrst"), "{rendered}");
    }

    #[test]
    fn the_one_shot_message_shape_is_a_single_user_turn() {
        let messages = one_shot_messages("hello");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].role, crate::message::Role::User);
        assert_eq!(messages[0].text(), "hello");
    }
}

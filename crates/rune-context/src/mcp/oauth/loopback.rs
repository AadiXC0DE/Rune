//! Bounded loopback callback and public-client code exchange. No remote body,
//! callback, state, verifier, or token is included in diagnostics.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

use camino::Utf8PathBuf;
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::paths;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use ureq::http::Uri;

use super::super::client::http_agent;
use super::AuthorizationMetadata;

const MAX_CALLBACK_BYTES: usize = 8 * 1024;
const MAX_TOKEN_BYTES: u64 = 64 * 1024;
const CALLBACK_PATH: &str = "/oauth/callback";

/// A pending public-client login. The host opens `authorization_url()` in its
/// browser, then calls `complete`. Invalid callbacks may be retried until the
/// original deadline. A state-matched callback consumes the flow before any
/// exchange, including on server rejection or storage failure. Drop closes the
/// listener. This type cannot be cloned or serialized.
pub struct LoopbackAuthorization {
    metadata: AuthorizationMetadata,
    client_id: String,
    listener: Option<TcpListener>,
    redirect_uri: String,
    authorization_url: String,
    state: String,
    verifier: String,
    deadline: Instant,
}

impl fmt::Debug for LoopbackAuthorization {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoopbackAuthorization")
            .field("consumed", &self.listener.is_none())
            .finish_non_exhaustive()
    }
}

impl LoopbackAuthorization {
    /// Binds an ephemeral loopback port before constructing the authorization
    /// URL. Metadata must already have passed preflight. The client must be
    /// registered for a loopback redirect with a variable port.
    pub fn start(
        metadata: &AuthorizationMetadata,
        client_id: &str,
        scope: &str,
        timeout: Duration,
    ) -> Result<Self> {
        if client_id.is_empty() || client_id.len() > MAX_CALLBACK_BYTES {
            return Err(oauth_error(
                "client_id",
                "expected a bounded, nonempty client identifier",
            ));
        }
        if scope.len() > MAX_CALLBACK_BYTES {
            return Err(oauth_error("scope", "OAuth scope is too large"));
        }
        let deadline = Instant::now()
            .checked_add(timeout)
            .filter(|_| !timeout.is_zero())
            .ok_or_else(|| oauth_error("timeout", "expected a positive, finite OAuth timeout"))?;
        let state = random_secret()?;
        let verifier = random_secret()?;
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .or_else(|_| TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, 0)))
            .map_err(|_| oauth_error("callback", "could not bind an OAuth loopback listener"))?;
        listener.set_nonblocking(true).map_err(|_| callback_io())?;
        let address = listener.local_addr().map_err(|_| callback_io())?;
        let redirect_uri = format!("http://{address}{CALLBACK_PATH}");
        let challenge = challenge(&verifier);
        let parameters = [
            ("response_type", "code"),
            ("client_id", client_id),
            ("redirect_uri", redirect_uri.as_str()),
            ("resource", metadata.resource()),
            ("scope", scope),
            ("state", state.as_str()),
            ("code_challenge", challenge.as_str()),
            ("code_challenge_method", "S256"),
        ];
        // Refuse endpoint query parameters that could shadow security fields.
        if let Some(query) = metadata
            .authorization_endpoint()
            .split_once('?')
            .map(|(_, q)| q)
        {
            let existing = parse_form(query)?;
            if parameters
                .iter()
                .any(|(key, _)| existing.contains_key(*key))
            {
                return Err(oauth_error(
                    "authorization_endpoint",
                    "OAuth endpoint query shadows authorization parameters",
                ));
            }
        }
        let separator = if metadata.authorization_endpoint().contains('?') {
            '&'
        } else {
            '?'
        };
        let authorization_url = format!(
            "{}{separator}{}",
            metadata.authorization_endpoint(),
            parameters
                .iter()
                .map(|(k, v)| format!("{k}={}", encode(v)))
                .collect::<Vec<_>>()
                .join("&")
        );
        Ok(Self {
            metadata: metadata.clone(),
            client_id: client_id.to_owned(),
            listener: Some(listener),
            redirect_uri,
            authorization_url,
            state,
            verifier,
            deadline,
        })
    }

    /// Browser navigation URL. Contains state, but never the PKCE verifier.
    pub fn authorization_url(&self) -> &str {
        &self.authorization_url
    }

    /// The exact redirect URI sent in both authorization and token requests.
    pub fn redirect_uri(&self) -> &str {
        &self.redirect_uri
    }

    /// Receives one callback, checks state, exchanges its code with the original
    /// verifier, and atomically stores tokens. Neither success nor errors expose
    /// secrets. A second completion after a matched callback is always refused.
    pub fn complete(&mut self, store: &OAuthTokenStore) -> Result<()> {
        let listener = self
            .listener
            .as_ref()
            .ok_or_else(|| oauth_error("callback", "OAuth callback already consumed"))?;
        let (mut stream, _) = loop {
            remaining(self.deadline)?;
            match listener.accept() {
                Ok(connection) => break connection,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5).min(remaining(self.deadline)?));
                }
                Err(_) => return Err(callback_io()),
            }
        };
        // A listener set nonblocking hands back a nonblocking socket on macOS,
        // where `accept` inherits `O_NONBLOCK` from it; Linux does not. The
        // callback read below is bounded by the socket timeout, not by a poll,
        // so the socket must be blocking or a browser callback that has not
        // arrived yet would be refused with a spurious `WouldBlock` instead of
        // being waited for.
        stream.set_nonblocking(false).map_err(|_| callback_io())?;
        let parameters = self.read_callback(&mut stream);
        let parameters = match parameters {
            Ok(parameters) => parameters,
            Err(error) => {
                respond(&mut stream, false);
                return Err(error);
            }
        };
        if parameters.get("state") != Some(&self.state) {
            respond(&mut stream, false);
            return Err(oauth_error("state", "OAuth callback state does not match"));
        }
        // Consume before exchange. A code must never be sent twice, even if the
        // response is lost or persistence fails after the server issues tokens.
        self.listener.take();
        self.state.clear();
        // An answer of another server, or an error it reports, is not acted on:
        // the code would go to the wrong place.
        let foreign = match parameters.get("iss") {
            Some(issuer) => issuer != self.metadata.issuer(),
            None => self.metadata.names_itself,
        };
        let result = if foreign {
            Err(oauth_error(
                "issuer",
                "OAuth callback does not come from the authorization server that was asked",
            ))
        } else if parameters.contains_key("error") {
            Err(oauth_error(
                "authorization",
                "OAuth authorization was rejected",
            ))
        } else if let Some(code) = parameters.get("code").filter(|code| !code.is_empty()) {
            self.exchange(code)
                .and_then(|tokens| store.save(&self.metadata, &self.client_id, &tokens))
        } else {
            Err(oauth_error(
                "code",
                "OAuth callback requires an authorization code",
            ))
        };
        self.verifier.clear();
        respond(&mut stream, result.is_ok());
        result
    }

    fn read_callback(&self, stream: &mut TcpStream) -> Result<BTreeMap<String, String>> {
        let host = self
            .redirect_uri
            .strip_prefix("http://")
            .and_then(|rest| rest.split('/').next())
            .ok_or_else(callback_io)?;
        let (path, parameters) = read_request(stream, host, MAX_CALLBACK_BYTES, self.deadline)?;
        if path != CALLBACK_PATH {
            return Err(oauth_error(
                "callback",
                "OAuth callback has an unexpected target",
            ));
        }
        Ok(parameters)
    }

    fn exchange(&self, code: &str) -> Result<OAuthTokens> {
        let agent = http_agent();
        let mut response = agent
            .post(self.metadata.token_endpoint())
            .config()
            .timeout_global(Some(remaining(self.deadline)?))
            .max_redirects(0)
            .build()
            .header("Accept", "application/json")
            .send_form([
                ("grant_type", "authorization_code"),
                ("client_id", self.client_id.as_str()),
                ("code", code),
                ("redirect_uri", self.redirect_uri.as_str()),
                ("resource", self.metadata.resource()),
                ("code_verifier", self.verifier.as_str()),
            ])
            .map_err(|_| oauth_error("token_exchange", "OAuth token exchange failed"))?;
        if response.status() != ureq::http::StatusCode::OK {
            return Err(oauth_error("token_exchange", "OAuth token exchange failed"));
        }
        let body = response
            .body_mut()
            .with_config()
            .limit(MAX_TOKEN_BYTES)
            .read_to_vec()
            .map_err(|_| {
                oauth_error(
                    "token_response",
                    "could not read bounded OAuth token response",
                )
            })?;
        let tokens = OAuthTokens(
            serde_json::from_slice(&body)
                .map_err(|_| oauth_error("token_response", "invalid OAuth token response"))?,
        );
        tokens.validate()?;
        Ok(tokens)
    }
}

/// Reads one request to a sign-in's own listener and returns its path and
/// parameters.
///
/// Only a GET addressed to `host`, the listener's own address, is taken: a page
/// open in the browser can send requests here too. At most `most` bytes are read,
/// and the time is bounded also for a sender that trickles.
///
/// # Errors
///
/// Fails for every other request, without repeating what it said.
pub fn read_request(
    stream: &mut TcpStream,
    host: &str,
    most: usize,
    deadline: Instant,
) -> Result<(String, BTreeMap<String, String>)> {
    let mut bytes = Vec::new();
    // Read only a bounded header. Refresh the socket timeout against the
    // absolute deadline so a trickling sender cannot keep the flow alive.
    while !bytes.ends_with(b"\r\n\r\n") {
        if bytes.len() >= most {
            return Err(oauth_error("callback", "OAuth callback is too large"));
        }
        stream
            .set_read_timeout(Some(remaining(deadline)?))
            .map_err(|_| callback_io())?;
        let mut byte = [0];
        stream.read_exact(&mut byte).map_err(|_| callback_io())?;
        bytes.push(byte[0]);
    }
    let header = std::str::from_utf8(&bytes).map_err(|_| callback_io())?;
    let mut lines = header.split("\r\n");
    let mut request = lines.next().unwrap_or_default().split_whitespace();
    if request.next() != Some("GET") {
        return Err(oauth_error("callback", "OAuth callback requires GET"));
    }
    let target = request.next().ok_or_else(callback_io)?;
    if request.next() != Some("HTTP/1.1") || request.next().is_some() {
        return Err(callback_io());
    }
    let uri: Uri = target.parse().map_err(|_| callback_io())?;
    if uri.scheme().is_some() || uri.authority().is_some() {
        return Err(oauth_error(
            "callback",
            "OAuth callback has an unexpected target",
        ));
    }
    let hosts = lines
        .filter_map(|line| line.split_once(':'))
        .filter(|(key, _)| key.eq_ignore_ascii_case("host"))
        .map(|(_, value)| value.trim())
        .collect::<Vec<_>>();
    if hosts.as_slice() != [host] {
        return Err(oauth_error(
            "callback",
            "OAuth callback host does not match the listener",
        ));
    }
    let parameters = parse_form(uri.query().unwrap_or_default())?;
    Ok((uri.path().to_owned(), parameters))
}

/// Tokens are deliberately not serializable through the public API and have a
/// redacted Debug representation. Only explicit accessors expose credentials.
pub struct OAuthTokens(StoredTokens);

#[derive(Deserialize, Serialize)]
struct StoredTokens {
    access_token: String,
    token_type: String,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
}

impl fmt::Debug for OAuthTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("OAuthTokens(<redacted>)")
    }
}

impl OAuthTokens {
    /// Exchanges the refresh token for new tokens at the token endpoint. A
    /// response without a refresh token keeps the current one.
    pub fn refresh(&self, metadata: &AuthorizationMetadata, client_id: &str) -> Result<Self> {
        let refresh = self
            .refresh_token()
            .ok_or_else(|| oauth_error("refresh_token", "no OAuth refresh token is stored"))?;
        let mut response = http_agent()
            .post(metadata.token_endpoint())
            .config()
            .timeout_global(Some(EXCHANGE_TIMEOUT))
            .max_redirects(0)
            .build()
            .header("Accept", "application/json")
            .send_form([
                ("grant_type", "refresh_token"),
                ("client_id", client_id),
                ("refresh_token", refresh),
                ("resource", metadata.resource()),
            ])
            .map_err(|_| oauth_error("token_refresh", "OAuth token refresh failed"))?;
        if response.status() != ureq::http::StatusCode::OK {
            return Err(RuneError::new(
                ErrorCode::AuthenticationRequired,
                "the OAuth refresh token was rejected",
            ));
        }
        let mut stored: StoredTokens = read_json(response.body_mut())
            .map_err(|_| oauth_error("token_response", "invalid OAuth token response"))?;
        if stored.refresh_token.is_none() {
            stored.refresh_token = Some(refresh.to_owned());
        }
        let tokens = Self(stored);
        tokens.validate()?;
        Ok(tokens)
    }

    pub fn access_token(&self) -> &str {
        &self.0.access_token
    }
    pub fn refresh_token(&self) -> Option<&str> {
        self.0.refresh_token.as_deref()
    }
    /// Reported lifetime at exchange, not a refreshed remaining lifetime.
    pub fn expires_in(&self) -> Option<u64> {
        self.0.expires_in
    }

    fn validate(&self) -> Result<()> {
        if !self.0.token_type.eq_ignore_ascii_case("bearer")
            || self.0.access_token.is_empty()
            || self
                .0
                .access_token
                .bytes()
                .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
            || self.0.refresh_token.as_ref().is_some_and(String::is_empty)
        {
            return Err(oauth_error(
                "token_response",
                "expected nonempty OAuth bearer credentials",
            ));
        }
        Ok(())
    }
}

/// A host-selected private directory, outside project configuration and session
/// artifacts. Separate atomic files bind tokens to resource, issuer, and client.
#[derive(Debug)]
pub struct OAuthTokenStore {
    directory: Utf8PathBuf,
    system: Option<SystemStore>,
}

/// Functions reading, writing and removing one secret by account name.
#[derive(Clone, Copy)]
struct SystemStore {
    read: fn(&str) -> Option<String>,
    write: fn(&str, &str) -> bool,
    remove: fn(&str) -> bool,
}

impl fmt::Debug for SystemStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SystemStore")
    }
}

impl OAuthTokenStore {
    pub fn new(directory: impl Into<Utf8PathBuf>) -> Self {
        Self {
            directory: directory.into(),
            system: None,
        }
    }

    /// Keeps tokens in a platform secret store through the given functions,
    /// under the account `mcp-oauth:{binding digest}`, instead of in files.
    pub fn with_system_store(
        directory: impl Into<Utf8PathBuf>,
        read: fn(&str) -> Option<String>,
        write: fn(&str, &str) -> bool,
        remove: fn(&str) -> bool,
    ) -> Self {
        Self {
            directory: directory.into(),
            system: Some(SystemStore {
                read,
                write,
                remove,
            }),
        }
    }

    fn account(metadata: &AuthorizationMetadata, client_id: &str) -> String {
        format!("mcp-oauth:{}", Self::digest(metadata, client_id))
    }

    fn digest(metadata: &AuthorizationMetadata, client_id: &str) -> String {
        let binding =
            serde_json::json!([metadata.resource(), metadata.issuer(), client_id]).to_string();
        format!("{:x}", Sha256::digest(binding.as_bytes()))
    }

    /// Removes the stored tokens of one binding. Removing nothing succeeds.
    pub fn remove(&self, metadata: &AuthorizationMetadata, client_id: &str) -> Result<()> {
        if let Some(system) = self.system {
            (system.remove)(&Self::account(metadata, client_id));
            return Ok(());
        }
        match std::fs::remove_file(self.path(metadata, client_id)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }

    /// Reads only a bounded, regular private file, refusing widened permissions
    /// and links. Hosts must opt in to using its explicit credential accessors.
    pub fn load(
        &self,
        metadata: &AuthorizationMetadata,
        client_id: &str,
    ) -> Result<Option<OAuthTokens>> {
        let text = if let Some(system) = self.system {
            (system.read)(&Self::account(metadata, client_id))
        } else {
            if !self.directory.try_exists()? {
                return Ok(None);
            }
            paths::create_dir_private(&self.directory)?;
            paths::read_private(&self.path(metadata, client_id), MAX_TOKEN_BYTES)?
        };
        let Some(text) = text else {
            return Ok(None);
        };
        let tokens = OAuthTokens(
            serde_json::from_str(&text)
                .map_err(|_| oauth_error("token_store", "invalid stored OAuth tokens"))?,
        );
        tokens.validate()?;
        Ok(Some(tokens))
    }

    fn path(&self, metadata: &AuthorizationMetadata, client_id: &str) -> Utf8PathBuf {
        self.directory
            .join(format!("{}.json", Self::digest(metadata, client_id)))
    }

    /// Stores tokens for one binding, replacing earlier ones.
    pub fn save(
        &self,
        metadata: &AuthorizationMetadata,
        client_id: &str,
        tokens: &OAuthTokens,
    ) -> Result<()> {
        let encoded = serde_json::to_string(&tokens.0)
            .map_err(|_| oauth_error("token_store", "could not encode OAuth tokens"))?;
        if encoded.len() as u64 > MAX_TOKEN_BYTES {
            return Err(oauth_error(
                "token_store",
                "stored OAuth tokens are too large",
            ));
        }
        if let Some(system) = self.system {
            if (system.write)(&Self::account(metadata, client_id), &encoded) {
                return Ok(());
            }
            return Err(oauth_error(
                "token_store",
                "could not write OAuth tokens to the system secret store",
            ));
        }
        paths::create_dir_private(&self.directory)?;
        let path = self.path(metadata, client_id);
        let _lock = paths::lock_private(&path.with_extension("lock"))?;
        paths::write_private_atomic(&path, &encoded)
    }
}

/// Longest wait for a registration or refresh response.
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(30);

/// Registers Rune as a public client with a loopback redirect and returns the
/// client identifier the server assigned.
pub fn register_client(metadata: &AuthorizationMetadata) -> Result<String> {
    let endpoint = metadata
        .registration_endpoint()
        .ok_or_else(|| oauth_error("registration_endpoint", "no registration endpoint"))?;
    let body = serde_json::json!({
        "client_name": "Rune",
        // A server that knows this field takes a client without it for a website,
        // and refuses the redirect to this machine.
        "application_type": "native",
        "redirect_uris": ["http://127.0.0.1/oauth/callback"],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
    });
    let mut response = http_agent()
        .post(endpoint)
        .config()
        .timeout_global(Some(EXCHANGE_TIMEOUT))
        .max_redirects(0)
        .build()
        .header("Accept", "application/json")
        .header("Content-Type", "application/json")
        .send(body.to_string())
        .map_err(|_| oauth_error("registration", "OAuth client registration failed"))?;
    if !response.status().is_success() {
        return Err(oauth_error(
            "registration",
            "OAuth client registration failed",
        ));
    }
    let reply: serde_json::Value = read_json(response.body_mut())
        .map_err(|_| oauth_error("registration", "invalid OAuth registration response"))?;
    reply
        .get("client_id")
        .and_then(serde_json::Value::as_str)
        .filter(|id| !id.is_empty() && id.len() <= MAX_CALLBACK_BYTES)
        .map(str::to_owned)
        .ok_or_else(|| {
            oauth_error(
                "registration",
                "the OAuth registration response has no client_id",
            )
        })
}

/// Reads a bounded JSON body.
fn read_json<T: serde::de::DeserializeOwned>(body: &mut ureq::Body) -> Result<T> {
    let bytes = body
        .with_config()
        .limit(MAX_TOKEN_BYTES)
        .read_to_vec()
        .map_err(|_| oauth_error("response", "could not read a bounded OAuth response"))?;
    serde_json::from_slice(&bytes).map_err(|_| oauth_error("response", "invalid OAuth response"))
}

fn oauth_error(field: &str, message: &str) -> RuneError {
    RuneError::invalid_field(field, message)
}
fn callback_io() -> RuneError {
    oauth_error("callback", "could not read OAuth loopback callback")
}
fn remaining(deadline: Instant) -> Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|v| !v.is_zero())
        .ok_or_else(|| RuneError::new(ErrorCode::Timeout, "OAuth authorization deadline expired"))
}
fn respond(stream: &mut TcpStream, success: bool) {
    let status = if success { "200 OK" } else { "400 Bad Request" };
    if stream
        .set_write_timeout(Some(Duration::from_millis(100)))
        .is_err()
    {
        return;
    }
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Length: 0\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n"
    );
}
/// A fresh random value for one sign-in, 256 bits in base64url.
pub fn random_secret() -> Result<String> {
    let mut bytes = [0; 32];
    getrandom::getrandom(&mut bytes)
        .map_err(|_| oauth_error("entropy", "OS entropy unavailable for OAuth"))?;
    Ok(base64url(&bytes))
}
/// The S256 challenge of a PKCE verifier.
pub fn challenge(verifier: &str) -> String {
    base64url(&Sha256::digest(verifier.as_bytes()).into())
}
fn base64url(bytes: &[u8; 32]) -> String {
    super::super::stateless::base64(bytes, *b"-_", false)
}
/// Encodes one value for a query or a form.
pub fn encode(value: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}
fn decode(value: &str) -> Result<String> {
    let mut out = Vec::new();
    let mut bytes = value.bytes();
    while let Some(byte) = bytes.next() {
        out.push(match byte {
            b'+' => b' ',
            b'%' => {
                let high = bytes
                    .next()
                    .and_then(|v| char::from(v).to_digit(16))
                    .ok_or_else(callback_io)?;
                let low = bytes
                    .next()
                    .and_then(|v| char::from(v).to_digit(16))
                    .ok_or_else(callback_io)?;
                ((high << 4) | low) as u8
            }
            _ => byte,
        });
    }
    String::from_utf8(out).map_err(|_| callback_io())
}
fn parse_form(query: &str) -> Result<BTreeMap<String, String>> {
    let mut values = BTreeMap::new();
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if values.insert(decode(key)?, decode(value)?).is_some() {
            return Err(oauth_error("callback", "duplicate OAuth parameter"));
        }
    }
    Ok(values)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_matches_rfc7636_appendix_b() {
        assert_eq!(
            challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn a_system_store_holds_tokens_by_binding() {
        use std::sync::{LazyLock, Mutex};
        static SECRETS: LazyLock<Mutex<BTreeMap<String, String>>> =
            LazyLock::new(|| Mutex::new(BTreeMap::new()));
        fn read(account: &str) -> Option<String> {
            SECRETS.lock().expect("lock").get(account).cloned()
        }
        fn write(account: &str, value: &str) -> bool {
            SECRETS
                .lock()
                .expect("lock")
                .insert(account.to_owned(), value.to_owned());
            true
        }
        fn remove(account: &str) -> bool {
            SECRETS.lock().expect("lock").remove(account).is_some()
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let directory = Utf8PathBuf::from_path_buf(dir.path().join("tokens")).expect("utf8");
        let store = OAuthTokenStore::with_system_store(directory.clone(), read, write, remove);
        let metadata = AuthorizationMetadata {
            resource: "https://mcp.example.test/mcp".to_owned(),
            issuer: "https://auth.example.test".to_owned(),
            authorization_endpoint: "https://auth.example.test/authorize".to_owned(),
            token_endpoint: "https://auth.example.test/token".to_owned(),
            registration_endpoint: None,
            names_itself: false,
        };
        assert!(store.load(&metadata, "client").expect("load").is_none());
        let tokens = OAuthTokens(StoredTokens {
            access_token: "access".to_owned(),
            token_type: "Bearer".to_owned(),
            refresh_token: Some("refresh".to_owned()),
            expires_in: None,
        });
        store.save(&metadata, "client", &tokens).expect("save");
        let accounts: Vec<String> = SECRETS.lock().expect("lock").keys().cloned().collect();
        assert_eq!(accounts.len(), 1);
        assert!(accounts[0].starts_with("mcp-oauth:"), "{accounts:?}");
        let loaded = store
            .load(&metadata, "client")
            .expect("load")
            .expect("stored");
        assert_eq!(loaded.access_token(), "access");
        assert_eq!(loaded.refresh_token(), Some("refresh"));
        // Another client is another binding.
        assert!(store.load(&metadata, "other").expect("load").is_none());
        // Nothing reached the file system.
        assert!(!directory.exists());
        store.remove(&metadata, "client").expect("remove");
        assert!(SECRETS.lock().expect("lock").is_empty());
    }
}

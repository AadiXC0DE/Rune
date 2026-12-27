//! Web search services that take the user's own key.
//!
//! The keyless search page turns away requests it takes for automated ones, and
//! on some networks that is every request. A service with a documented API and a
//! key answers programs on purpose. Its key is kept where the provider keys are,
//! sent in a header and never in an address.

use std::time::Duration;

use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::paths::Paths;
use rune_net::auth::{self, Credential, CredentialSource};
use rune_net::fetch::FetchRequest;
use rune_tools::web::{SearchFilters, SearchResult};
use serde_json::{Value, json};

/// Longest a search may take.
pub const SEARCH_TIMEOUT: Duration = Duration::from_secs(20);

/// Most results either service returns for one request.
const MAX_RESULTS: usize = 20;

/// Most of a service's own explanation that is repeated in an error.
const MAX_DETAIL_CHARS: usize = 300;

/// A search service Rune can use with the user's key.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Service {
    Brave,
    Tavily,
}

impl Service {
    /// Every service, in the order they are preferred.
    pub const ALL: [Self; 2] = [Self::Brave, Self::Tavily];

    /// The name `rune connect` takes, under which the key is stored.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Brave => "brave",
            Self::Tavily => "tavily",
        }
    }

    /// The service's own name.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Brave => "Brave Search",
            Self::Tavily => "Tavily",
        }
    }

    /// Where the user makes a key.
    #[must_use]
    pub const fn keys_page(self) -> &'static str {
        match self {
            Self::Brave => "https://api-dashboard.search.brave.com/app/keys",
            Self::Tavily => "https://app.tavily.com",
        }
    }

    /// The service a name on the command line means, when it means one.
    #[must_use]
    pub fn named(name: &str) -> Option<Self> {
        let name = name.trim();
        Self::ALL
            .into_iter()
            .find(|service| service.name().eq_ignore_ascii_case(name))
    }

    /// Runs one search.
    ///
    /// # Errors
    ///
    /// Fails when the service cannot be reached, refuses the key, or has no
    /// searches left for it. The error names which.
    pub fn search(
        self,
        key: &str,
        query: &str,
        filters: &SearchFilters,
        max: usize,
    ) -> Result<Vec<SearchResult>> {
        let answer = rune_net::transport::call_service(self.request(key, query, filters, max))
            .map_err(|err| err.to_rune_error())?;
        if answer.status != 200 {
            return Err(self.refusal(answer.status, &answer.body, key));
        }
        let mut results = self.results(&answer.body)?;
        results.retain(|result| filters.accepts(&result.url));
        results.truncate(max);
        Ok(results)
    }

    fn request(self, key: &str, query: &str, filters: &SearchFilters, max: usize) -> FetchRequest {
        let filtered = !filters.allowed_domains.is_empty() || !filters.blocked_domains.is_empty();
        let request = match self {
            Self::Brave => {
                // One host can be asked for in the query itself. Anything else
                // is filtered here, so a full page is asked for to filter from.
                let query = match filters.allowed_domains.as_slice() {
                    [only] => format!("{query} site:{only}"),
                    _ => query.to_owned(),
                };
                let count = if filtered {
                    MAX_RESULTS
                } else {
                    max.clamp(1, MAX_RESULTS)
                };
                FetchRequest::get(format!(
                    "{}?q={}&count={count}&result_filter=web&text_decorations=false",
                    address("https://api.search.brave.com", "/res/v1/web/search"),
                    rune_net::transport::percent_encode_query(&query),
                ))
                .with_header("x-subscription-token", key)
            }
            Self::Tavily => {
                let body = json!({
                    "query": query,
                    "max_results": max.clamp(1, MAX_RESULTS),
                    "search_depth": "basic",
                    "chunks_per_source": 1,
                    "include_domains": filters.allowed_domains,
                    "exclude_domains": filters.blocked_domains,
                });
                FetchRequest::post(
                    address("https://api.tavily.com", "/search"),
                    body.to_string().into_bytes(),
                )
                .with_header("content-type", "application/json")
                .with_header("authorization", format!("Bearer {key}"))
            }
        };
        request
            .with_header("accept", "application/json")
            .with_timeout(Some(SEARCH_TIMEOUT))
    }

    /// Reads the results out of a successful answer. A service that found
    /// nothing leaves the list out or sends it empty.
    fn results(self, body: &[u8]) -> Result<Vec<SearchResult>> {
        let answer: Value = serde_json::from_slice(body).map_err(|err| {
            RuneError::new(
                ErrorCode::ProtocolViolation,
                format!("the answer from {} is not JSON: {err}", self.label()),
            )
        })?;
        let (list, snippet) = match self {
            Self::Brave => (answer.pointer("/web/results"), "description"),
            Self::Tavily => (answer.pointer("/results"), "content"),
        };
        let text = |entry: &Value, field: &str| {
            entry
                .get(field)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        Ok(list
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|entry| SearchResult {
                title: text(entry, "title"),
                url: text(entry, "url"),
                snippet: text(entry, snippet),
            })
            .filter(|result| result.url.starts_with("http"))
            .collect())
    }

    /// The error for an answer that is not a result, in terms of what the user
    /// can do about it.
    fn refusal(self, status: u16, body: &[u8], key: &str) -> RuneError {
        let answer: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let code = answer
            .pointer("/error/code")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let said: String = ["/error/detail", "/detail/error"]
            .into_iter()
            .find_map(|field| answer.pointer(field).and_then(Value::as_str))
            .unwrap_or(code)
            .replace(key, rune_net::redact::REDACTED_CREDENTIAL)
            .chars()
            .filter(|ch| !ch.is_control())
            .take(MAX_DETAIL_CHARS)
            .collect();
        let because = if said.is_empty() {
            format!("HTTP {status}")
        } else {
            format!("HTTP {status}, {said}")
        };
        let (label, name) = (self.label(), self.name());
        // Brave answers an unknown key with the status of a malformed request,
        // so its code decides where there is one.
        let key_refused = matches!(status, 401 | 403)
            || code.starts_with("SUBSCRIPTION_TOKEN")
            || code.starts_with("API_KEY");
        // Tavily has statuses of its own for a plan that is used up.
        if matches!(status, 402 | 429 | 432..=434) {
            RuneError::new(
                ErrorCode::RateLimited,
                format!("{label} has no searches left for this key right now ({because})"),
            )
            .with_hint(format!(
                "tell the user to check the plan at {}",
                self.keys_page()
            ))
        } else if key_refused {
            RuneError::new(
                ErrorCode::AuthenticationRequired,
                format!("{label} refused the key ({because})"),
            )
            .with_hint(format!(
                "tell the user to store a working key with `rune connect {name}`"
            ))
        } else {
            RuneError::new(
                ErrorCode::TransportFailure,
                format!("{label} did not answer the search ({because})"),
            )
        }
    }
}

/// A service's address. Debug builds read `RUNE_WEB_SEARCH_URL`, so a test can
/// answer in place of every search service.
pub fn address(host: &str, path: &str) -> String {
    #[cfg(debug_assertions)]
    if let Some(url) = std::env::var("RUNE_WEB_SEARCH_URL")
        .ok()
        .filter(|url| !url.is_empty())
    {
        return format!("{url}{path}");
    }
    format!("{host}{path}")
}

/// The service to search with and its key, when the user has one.
///
/// A key stored with `rune connect` decides before one that is only exported:
/// the user chose it for Rune.
#[must_use]
pub fn configured(paths: &Paths) -> Option<(Service, Credential)> {
    let stored = auth::stored_providers(paths).unwrap_or_default();
    let known = crate::connections::Connections::load(paths);
    let found = Service::ALL
        .into_iter()
        .filter(|service| stored.iter().any(|name| name == service.name()))
        // The key of a server that somebody gave this name is none of the service's.
        .filter(|service| known.address(service.name()).is_none())
        .find_map(|service| {
            let key = auth::resolve(paths, service.name(), None).ok()??;
            Some((service, key))
        })
        .or_else(|| {
            Service::ALL.into_iter().find_map(|service| {
                let key = exported(paths, service)?;
                Some((service, Credential::new(key, CredentialSource::Environment)))
            })
        })?;
    rune_net::redact::remember_secret(found.1.expose());
    Some(found)
}

fn exported(paths: &Paths, service: Service) -> Option<String> {
    auth::exported(paths, service.name(), None).map(|(_, key)| key.expose().trim().to_owned())
}

/// The stored key `rune auth logout [name]` removes: that of the provider in
/// use, or of the provider or the search service named.
///
/// # Errors
///
/// Fails for a name of neither, so a mistyped one is not taken for a removal.
pub fn credential_named(
    settings: &rune_core::config::Settings,
    paths: &Paths,
    named: Option<&str>,
) -> Result<String> {
    let provider = settings.provider.to_string();
    match named {
        None => Ok(provider),
        Some(name) if name.eq_ignore_ascii_case(&provider) => Ok(provider),
        Some(name) if crate::chatgpt::signs_in(name) => {
            Ok(crate::connect_flow::connection_name(name))
        }
        Some(name) => {
            if let Some(service) = Service::named(name) {
                return Ok(service.name().to_owned());
            }
            // A stored name is taken as it is before it is read as an alias.
            let stored = auth::stored_providers(paths)?;
            if let Some(stored) = stored
                .iter()
                .find(|stored| stored.eq_ignore_ascii_case(name))
            {
                return Ok(stored.clone());
            }
            let known = crate::connect_flow::connection_name(name);
            if stored.contains(&known)
                || rune_net::providers::lookup(&known).is_some()
                || crate::connections::Connections::load(paths).has(&known)
            {
                return Ok(known);
            }
            if rune_core::secrets::holds_key(name) {
                return Err(crate::connect_flow::unknown_provider(name));
            }
            Err(RuneError::invalid_field(
                "name",
                format!("`{name}` is neither a provider nor a search service"),
            )
            .with_hint("run `rune auth` to see what is connected"))
        }
    }
}

/// Stores a key for a search service, after one search has shown it works.
///
/// The key comes from the service's variable when it is exported and is asked
/// for otherwise. A machine caller is never asked.
///
/// # Errors
///
/// Fails, storing nothing, when there is no key or the service refuses it.
pub fn connect(
    settings: &rune_core::config::Settings,
    paths: &Paths,
    service: Service,
    json: bool,
) -> Result<()> {
    let (name, label) = (service.name(), service.label());
    let given = exported(paths, service).is_none();
    let key = match exported(paths, service) {
        Some(key) => key,
        None if json => auth::resolve(paths, name, None)?
            .ok_or_else(|| auth::missing_credential_error(name, None))?
            .expose()
            .to_owned(),
        None => {
            println!();
            println!(
                "Paste your {label} API key. Make one at {}",
                service.keys_page()
            );
            let kept = crate::connect_flow::KEPT_IN;
            println!("It is kept in {kept} and never printed again.");
            println!();
            crate::connect_flow::Answers::secret(
                &mut crate::connect_flow::StandardInput,
                "API key: ",
            )?
        }
    };
    if key.is_empty() {
        return Err(
            RuneError::new(ErrorCode::AuthenticationRequired, "no key was given")
                .with_hint("run this again and paste the key"),
        );
    }
    let checked = !settings.offline;
    if checked {
        service
            .search(&key, "web search", &SearchFilters::default(), 1)
            .map_err(|err| {
                RuneError::new(err.code(), format!("nothing was saved: {}", err.message()))
                    .with_hint(format!("keys and plans are at {}", service.keys_page()))
            })?;
    }
    // An exported key stays where it is.
    if given {
        crate::provider_setup::connect(paths, name, &key)?;
    }
    if json {
        let value = json!({ "search_service": name, "checked": checked });
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else if checked {
        println!("connected {name}; one search was made to check the key");
        println!("web_search uses {label} from now on.");
    } else {
        println!("saved {name} without checking it (offline)");
    }
    if !given && !json {
        println!("The key is read from its variable each time and is not saved.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_goes_in_a_header_and_never_in_the_address() {
        let key = "fixture-search-key";
        for service in Service::ALL {
            let request = service.request(key, "rust", &SearchFilters::default(), 5);
            assert!(!request.url.contains(key), "{}", request.url);
            assert!(!String::from_utf8_lossy(&request.body).contains(key));
            assert_eq!(
                request
                    .headers
                    .iter()
                    .filter(|(_, value)| value.contains(key))
                    .count(),
                1
            );
        }
    }

    #[test]
    fn a_refusal_names_the_key_the_plan_or_neither() {
        let refused = |service: Service, status, body: &str| {
            service.refusal(status, body.as_bytes(), "fixture-search-key")
        };
        let brave = r#"{"type":"ErrorResponse","error":{"code":"SUBSCRIPTION_TOKEN_INVALID","detail":"The token fixture-search-key is unknown","status":422}}"#;
        let error = refused(Service::Brave, 422, brave);
        assert_eq!(error.code(), ErrorCode::AuthenticationRequired);
        assert!(!error.message().contains("fixture-search-key"), "{error}");
        // The same status for a bad query says nothing about the key.
        let long =
            r#"{"error":{"code":"VALIDATION","detail":"the query is too long","status":422}}"#;
        let error = refused(Service::Brave, 422, long);
        assert_eq!(error.code(), ErrorCode::TransportFailure);
        assert!(error.message().contains("the query is too long"), "{error}");

        let tavily = r#"{"detail":{"error":"Unauthorized: missing or invalid API key."}}"#;
        assert_eq!(
            refused(Service::Tavily, 401, tavily).code(),
            ErrorCode::AuthenticationRequired
        );
        assert_eq!(
            refused(Service::Tavily, 432, "{}").code(),
            ErrorCode::RateLimited
        );
        assert_eq!(
            refused(Service::Tavily, 500, "<html>").code(),
            ErrorCode::TransportFailure
        );
    }
}

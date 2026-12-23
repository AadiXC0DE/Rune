//! Outbound clients for the web tools.
//!
//! The tools crate defines what a fetch and a search are and refuses to depend
//! on the transport, so the clients that actually reach the network are built
//! here, where both crates are visible. Every request goes through
//! `rune_net::transport`, which is the one place that opens a connection and
//! where the address, scheme, and credential refusals live.

use std::sync::Arc;
use std::time::Duration;

use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::paths::Paths;
use rune_tools::inventory::WebBackends;
use rune_tools::web::{FetchBackend, Fetched, SearchBackend, SearchFilters, SearchResult};

use crate::search_service::{self, Service};

/// The host of the search page that needs no key.
const SEARCH_PAGE: &str = "https://lite.duckduckgo.com";

/// How long a refusal by the search page counts against offering the tool. The
/// page refuses by network and by rate, and both can change within a day.
const REFUSAL_STANDS: Duration = Duration::from_hours(24);

/// Fetches a URL over the network.
#[derive(Debug, Default)]
pub struct NetworkFetch;

impl FetchBackend for NetworkFetch {
    fn get(&self, url: &str, timeout: Duration) -> Result<Fetched> {
        self.get_with_private_access(url, timeout, false)
    }

    fn get_with_private_access(
        &self,
        url: &str,
        timeout: Duration,
        allow_private: bool,
    ) -> Result<Fetched> {
        // One hop only: the tool follows a redirect itself, after checking
        // where it points. The transport pins the vetted DNS result as well.
        let fetched = rune_net::transport::fetch_hop_checked(
            url,
            "text/html,application/json,text/plain;q=0.9,*/*;q=0.8",
            timeout,
            |address| {
                if !allow_private && rune_tools::web::is_local_host(&address.to_string()) {
                    return Err(RuneError::new(
                        ErrorCode::PermissionDenied,
                        format!(
                            "the destination resolves to `{address}`, a loopback, private, or link-local address"
                        ),
                    )
                    .with_hint("request allow_private: true and separate user approval to reach the local network"));
                }
                Ok(())
            },
        )?;
        Ok(Fetched {
            status: fetched.status,
            content_type: fetched.content_type,
            body: fetched.body,
            location: fetched.location,
        })
    }
}

/// Searches the web: with the service the user has a key for, and through the
/// keyless search page otherwise.
#[derive(Debug)]
pub struct NetworkSearch {
    paths: Paths,
    /// Decided once, because the tools a session offers may not change while it
    /// runs: they lead every request the provider caches.
    offered: bool,
}

impl NetworkSearch {
    /// Builds the backend, offering it unless there is no key and the page
    /// refused Rune within the last day.
    #[must_use]
    pub fn new(paths: &Paths) -> Self {
        Self {
            paths: paths.clone(),
            offered: search_service::configured(paths).is_some() || refused_ago(paths).is_none(),
        }
    }

    fn search_page(
        &self,
        query: &str,
        filters: &SearchFilters,
        max: usize,
    ) -> Result<Vec<SearchResult>> {
        let endpoint = search_service::address(SEARCH_PAGE, "/lite/");
        let page =
            rune_net::transport::search_html(query, &endpoint, search_service::SEARCH_TIMEOUT)
                .map_err(|err| err.to_rune_error())?;
        let text = String::from_utf8_lossy(&page.body);
        if is_refusal(page.status, &text) {
            record_refusal(&self.paths);
            return Err(RuneError::new(
                ErrorCode::RequestRejected,
                "the search service refused this request because it looks automated; that says \
                 nothing about whether results exist, and another search now would be refused too",
            )
            .with_hint(format!(
                "tell the user that web search needs a key here: `rune connect {}` or `rune \
                 connect {}` stores one, and the next search uses it. A page whose address is \
                 known can still be read with web_fetch",
                Service::Brave.name(),
                Service::Tavily.name(),
            )));
        }
        if page.status != 200 {
            return Err(RuneError::new(
                ErrorCode::TransportFailure,
                format!("the search page answered HTTP {}", page.status),
            ));
        }
        clear_refusal(&self.paths);
        Ok(rune_tools::web::parse_results(&text, filters, max))
    }
}

impl SearchBackend for NetworkSearch {
    fn search(
        &self,
        query: &str,
        filters: &SearchFilters,
        max: usize,
    ) -> Result<Vec<SearchResult>> {
        // Looked up for each search, so a key stored after a refusal is used
        // without starting a new session.
        match search_service::configured(&self.paths) {
            Some((service, key)) => service.search(key.expose().trim(), query, filters, max),
            None => self.search_page(query, filters, max),
        }
    }

    fn is_configured(&self) -> bool {
        self.offered
    }
}

/// Whether the search page turned the request away instead of answering it.
///
/// It does so with a challenge for a person to solve, sent with a status that
/// is a success: 202, not an error.
fn is_refusal(status: u16, page: &str) -> bool {
    matches!(status, 202 | 401 | 403 | 418 | 429) || page.contains("anomaly-modal")
}

/// When the search page last refused Rune.
fn refusal_file(paths: &Paths) -> camino::Utf8PathBuf {
    paths.state_root.join("web-search-refused.json")
}

/// Notes a refusal for later sessions. One that cannot be written costs them a
/// refused search, not this one its error.
fn record_refusal(paths: &Paths) {
    let record = serde_json::json!({ "refused_at": crate::upgrade::unix_now() });
    let _ = rune_core::paths::create_dir_private(&paths.state_root).and_then(|()| {
        rune_core::paths::write_private_atomic(&refusal_file(paths), &record.to_string())
    });
}

fn clear_refusal(paths: &Paths) {
    let _ = std::fs::remove_file(refusal_file(paths));
}

/// How long ago the search page refused Rune, while that still counts.
#[must_use]
pub fn refused_ago(paths: &Paths) -> Option<Duration> {
    let text = std::fs::read_to_string(refusal_file(paths)).ok()?;
    let record: serde_json::Value = serde_json::from_str(&text).ok()?;
    // A time ahead of the clock is one nothing can be concluded from.
    let ago = crate::upgrade::unix_now().checked_sub(record.get("refused_at")?.as_u64()?)?;
    Some(Duration::from_secs(ago)).filter(|ago| *ago < REFUSAL_STANDS)
}

/// Builds the clients the web tools run on, when the run may reach the network.
///
/// Returns `None` when the run is offline or the web tools are not enabled, so
/// the registry keeps both tools refusing every call.
#[must_use]
pub fn backends(settings: &rune_core::config::Settings, paths: &Paths) -> Option<WebBackends> {
    if settings.offline || !settings.web_tools {
        return None;
    }
    Some(WebBackends {
        fetch: Arc::new(NetworkFetch),
        search: Arc::new(NetworkSearch::new(paths)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead as _, Write as _};

    use camino::Utf8Path;
    use rune_core::config::{EnvironmentOverrides, Settings, load};
    use rune_policy::decision::Outcome;
    use rune_tools::contract::ExecutionContext;

    fn paths_in(root: &Utf8Path) -> Paths {
        Paths {
            config_root: root.join("config"),
            state_root: root.join("state"),
            data_root: root.join("data"),
        }
    }

    #[test]
    fn a_hostname_resolving_to_loopback_is_refused_before_http() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let port = listener.local_addr().expect("address").port();
        let error = NetworkFetch
            .get(
                &format!("http://localhost:{port}/fixture"),
                Duration::from_secs(2),
            )
            .expect_err("resolved loopback must be refused");
        assert_eq!(error.code(), ErrorCode::PermissionDenied);
        assert!(error.message().contains("resolves to"), "{error}");
        assert_eq!(
            listener.accept().expect_err("no connection").kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn a_fixture_fetch_is_refused_with_the_web_tools_off() {
        let dir = tempfile::tempdir().expect("tempdir");
        let workspace = Utf8Path::from_path(dir.path()).expect("utf8 path");
        let paths = paths_in(workspace);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind fixture");
        listener.set_nonblocking(true).expect("nonblocking fixture");
        let url = format!("http://{}/fixture", listener.local_addr().expect("address"));
        // The host supplies separate private authority for this local fixture.
        // The web opt-in is still required independently.
        let arguments = serde_json::json!({ "url": url, "allow_private": true });
        let context = ExecutionContext::new(workspace.to_owned()).with_private_network_access(true);
        let env = EnvironmentOverrides::from_lookup(|key| {
            (key == "RUNE_WEB_TOOLS").then(|| "false".to_owned())
        });
        let settings = load(None, None, &env);
        let rules = crate::permissions::validated(&settings).expect("rules");
        assert_eq!(
            rules
                .evaluate("web_fetch", "domain:127.0.0.1", Outcome::Allow)
                .outcome,
            Outcome::Deny
        );
        assert!(backends(&settings, &paths).is_none());
        let registry = rune_tools::inventory::builtin_with_web(
            &rune_tools::workspace::FileLimits::default(),
            &settings.limits,
            workspace,
            backends(&settings, &paths),
        )
        .expect("registry");
        // Even a caller that already permitted the tool cannot bypass the setting.
        let refused = registry
            .call("web_fetch", &arguments, &context)
            .expect("call");
        assert!(refused.is_error, "{refused:?}");
        assert!(
            refused.text.contains("no network access is configured"),
            "{refused:?}"
        );
        assert_eq!(
            listener
                .accept()
                .expect_err("default opened no connection")
                .kind(),
            std::io::ErrorKind::WouldBlock
        );

        let user = workspace.join("config.toml");
        std::fs::write(
            &user,
            "web_tools = true\n[limits]\nweb_fetch_timeout_ms = 2000\n",
        )
        .expect("write opt-in");
        let settings = load(None, Some(&user), &EnvironmentOverrides::default());
        assert!(
            settings.diagnostics.is_empty(),
            "{:?}",
            settings.diagnostics
        );
        let rules = crate::permissions::validated(&settings).expect("rules");
        assert_eq!(
            rules
                .evaluate("web_fetch", "domain:127.0.0.1", Outcome::Deny)
                .outcome,
            Outcome::Ask
        );
        let registry = rune_tools::inventory::builtin_with_web(
            &rune_tools::workspace::FileLimits::default(),
            &settings.limits,
            workspace,
            backends(&settings, &paths),
        )
        .expect("registry");
        let error = registry
            .call(
                "web_fetch",
                &arguments,
                &ExecutionContext::new(workspace.to_owned()),
            )
            .expect("private denial is returned as a tool failure");
        assert!(
            error.is_error,
            "web enablement and model opt-in granted private authority"
        );
        assert!(error.text.contains("separate user decision"), "{error:?}");
        assert_eq!(
            listener.accept().expect_err("no private connection").kind(),
            std::io::ErrorKind::WouldBlock
        );
        let fixture = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "fixture was not called"
                        );
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("fixture accept failed: {error}"),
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
            let mut reader = std::io::BufReader::new(&stream);
            let mut request = String::new();
            reader.read_line(&mut request).expect("request line");
            loop {
                let mut header = String::new();
                assert!(
                    reader.read_line(&mut header).expect("header") > 0,
                    "incomplete request"
                );
                if header == "\r\n" {
                    break;
                }
            }
            let body = "R018_WEB_OK\n";
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
                .expect("fixture response");
            request
        });
        let fetched = registry
            .call("web_fetch", &arguments, &context)
            .expect("call");
        let request = fixture.join().expect("fixture thread");
        assert_eq!(request, "GET /fixture HTTP/1.1\r\n");
        assert!(!fetched.is_error, "{fetched:?}");
        assert!(fetched.text.contains("R018_WEB_OK"), "{fetched:?}");
    }

    #[test]
    fn an_offline_run_gets_no_clients() {
        let paths = paths_in(Utf8Path::new("/nonexistent/rune-web"));
        let settings = Settings {
            web_tools: true,
            offline: true,
            ..Settings::default()
        };
        assert!(
            backends(&settings, &paths).is_none(),
            "offline reached the network"
        );
    }

    #[test]
    fn a_run_without_the_web_tools_gets_no_clients() {
        let paths = paths_in(Utf8Path::new("/nonexistent/rune-web"));
        // The setting is the switch: a default run must not be able to fetch,
        // whatever the policy layer would have said.
        let settings = Settings {
            web_tools: false,
            offline: false,
            ..Settings::default()
        };
        assert!(backends(&settings, &paths).is_none());
    }

    #[test]
    fn an_enabled_run_gets_both_clients() {
        let paths = paths_in(Utf8Path::new("/nonexistent/rune-web"));
        let settings = Settings {
            web_tools: true,
            offline: false,
            ..Settings::default()
        };
        let built = backends(&settings, &paths).expect("clients");
        // Both are present, so neither tool is left refusing.
        let _ = &built.fetch;
        let _ = &built.search;
    }

    #[test]
    fn a_refusal_counts_for_a_day() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = paths_in(Utf8Path::from_path(dir.path()).expect("utf8 path"));
        assert_eq!(refused_ago(&paths), None);
        record_refusal(&paths);
        assert!(refused_ago(&paths).is_some());
        let now = crate::upgrade::unix_now();
        for (refused_at, counts) in [
            (now.saturating_sub(23 * 3600), true),
            (now.saturating_sub(25 * 3600), false),
            (now.saturating_add(3600), false),
        ] {
            let record = serde_json::json!({ "refused_at": refused_at }).to_string();
            std::fs::write(refusal_file(&paths), record).expect("record");
            assert_eq!(refused_ago(&paths).is_some(), counts, "{refused_at}");
        }
        record_refusal(&paths);
        clear_refusal(&paths);
        assert_eq!(refused_ago(&paths), None);
    }

    #[test]
    fn a_search_query_is_escaped() {
        assert_eq!(
            rune_net::transport::percent_encode_query("a b&c#d"),
            "a+b%26c%23d"
        );
    }

    #[test]
    #[ignore = "reaches the network; run with --ignored to check the real endpoint"]
    fn a_live_search_returns_results() {
        // The parser is tested against a recorded page in the tools crate, which
        // cannot catch the endpoint changing its markup. This reaches the real
        // one, and is ignored by default because the suite must not need the
        // network.
        let dir = tempfile::tempdir().expect("tempdir");
        let backend = NetworkSearch::new(&paths_in(
            Utf8Path::from_path(dir.path()).expect("utf8 path"),
        ));
        let results = backend
            .search("rust programming language", &SearchFilters::default(), 3)
            .expect("the live search ran");
        assert!(!results.is_empty());
        for result in &results {
            println!("{} | {}", result.title, result.url);
        }
    }
}

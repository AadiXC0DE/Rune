//! Local Ollama discovery. Inference uses the existing Chat Completions dialect.
//!
//! `/api/tags` supplies identifiers, `/api/show` the window a model can have and
//! `/api/ps` the one it was loaded with.
//! Only the selected endpoint is contacted; published catalogs are not used.

use std::time::{Duration, Instant};

use serde_json::Value;

use crate::catalog::{Catalog, ModelMetadata};
use crate::error::{FailureKind, NetError, NetResult};
use crate::fetch::{Fetch, FetchRequest};
use crate::transport::Endpoint;

/// Imports a catalog from an Ollama endpoint whose base URL ends in `/v1`.
///
/// The listing and all detail requests share one timeout budget. Missing
/// capacity stays unknown and carries an explicit compiled-default source.
pub fn fetch_catalog(
    client: &dyn Fetch,
    endpoint: &Endpoint,
    timeout: Duration,
) -> NetResult<Catalog> {
    if endpoint.offline && !crate::transport::is_loopback_url(&endpoint.base_url) {
        return Err(NetError::new(
            FailureKind::PolicyDenied,
            "outbound requests are disabled",
        ));
    }
    endpoint
        .validate()
        .map_err(|err| NetError::new(FailureKind::InvalidRequest, err.message().to_owned()))?;
    let base = endpoint.base_url.trim_end_matches('/');
    let root = base.strip_suffix("/v1").ok_or_else(|| {
        NetError::new(
            FailureKind::InvalidRequest,
            "the Ollama endpoint must end in `/v1`",
        )
    })?;
    let started = Instant::now();
    let tags = request_json(
        client,
        endpoint,
        FetchRequest::get(format!("{root}/api/tags")),
        started,
        timeout,
    )?;
    let entries = tags
        .get("models")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            NetError::new(
                FailureKind::ProtocolViolation,
                "Ollama's model list must contain a `models` array",
            )
        })?;
    let mut catalog = Catalog::new("ollama");
    catalog.endpoint = Some(endpoint.base_url.clone());
    for entry in entries {
        let id = entry
            .get("name")
            .or_else(|| entry.get("model"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| {
                NetError::new(
                    FailureKind::ProtocolViolation,
                    "an Ollama model has no identifier",
                )
            })?;
        let body = serde_json::to_vec(&serde_json::json!({"model": id})).map_err(|err| {
            NetError::new(
                FailureKind::InvalidRequest,
                format!("Ollama request: {err}"),
            )
        })?;
        let show = request_json(
            client,
            endpoint,
            FetchRequest::post(format!("{root}/api/show"), body)
                .with_header("content-type", "application/json"),
            started,
            timeout,
        )?;
        if !show.is_object() {
            return Err(NetError::new(
                FailureKind::ProtocolViolation,
                "Ollama's model details must be an object",
            ));
        }
        let mut model = ModelMetadata::new(id);
        let (window, source) = context_window(&show);
        model.context_window = window;
        model.context_source = Some(source);
        if show
            .get("capabilities")
            .and_then(Value::as_array)
            .is_some_and(|list| !list.iter().any(|name| name == "tools"))
        {
            model.capabilities.tools = false;
        }
        catalog.models.push(model);
    }
    // What is loaded now counts for more than what a model could take. A
    // version that does not say leaves the details standing.
    if let Ok(list) = request_json(
        client,
        endpoint,
        FetchRequest::get(format!("{root}/api/ps")),
        started,
        timeout,
    ) {
        for model in &mut catalog.models {
            if let Some(window) = running(&list, &model.id).and_then(loaded_window) {
                model.context_window = Some(window);
                model.context_source = Some(LOADED_SOURCE.to_owned());
            }
        }
    }
    Ok(catalog)
}

/// The name of a copy of a model with another window, such as `qwen3:8b-64k`.
#[must_use]
pub fn copy_name(id: &str, window: u64) -> String {
    let size = window / 1024;
    if id.rsplit('/').next().is_some_and(|name| name.contains(':')) {
        format!("{id}-{size}k")
    } else {
        format!("{id}:{size}k")
    }
}

/// Makes a copy of a model that is loaded with `window` tokens, or with what the model
/// was made for when that is less. The copy shares the files of the model.
///
/// # Errors
///
/// Fails when the model was made for no more than it has, and when Ollama refuses.
pub fn copy_with_window(
    client: &dyn Fetch,
    endpoint: &Endpoint,
    id: &str,
    window: u64,
    timeout: Duration,
) -> NetResult<ModelMetadata> {
    let started = Instant::now();
    let root = endpoint.base_url.trim_end_matches('/');
    let root = root.strip_suffix("/v1").unwrap_or(root);
    let ask = |path: &str, body: &Value| {
        let request = FetchRequest::post(format!("{root}{path}"), body.to_string().into_bytes())
            .with_header("content-type", "application/json");
        request_json(client, endpoint, request, started, timeout)
    };
    let show = ask("/api/show", &serde_json::json!({"model": id}))?;
    // What it is loaded with is left out: that is what is to change.
    let made_for = context_window(&serde_json::json!({"model_info": show.get("model_info")})).0;
    let window = made_for.map_or(window, |most| most.min(window));
    if window < 32_000 {
        return Err(NetError::new(
            FailureKind::InvalidRequest,
            format!("{id} was made for {window} tokens at most; choose a larger model"),
        ));
    }
    let name = copy_name(id, window);
    let made = ask(
        "/api/create",
        &serde_json::json!({
            "model": name,
            "from": id,
            "parameters": {"num_ctx": window},
            "stream": false,
        }),
    )?;
    if made.get("status").and_then(Value::as_str) != Some("success") {
        return Err(NetError::new(
            FailureKind::ProtocolViolation,
            "Ollama did not say that it is done",
        ));
    }
    let mut copy = ModelMetadata::new(name);
    copy.context_window = Some(window);
    copy.capabilities.tools = show
        .get("capabilities")
        .and_then(Value::as_array)
        .is_none_or(|list| list.iter().any(|name| name == "tools"));
    Ok(copy)
}

/// Asks for one JSON document within what is left of the shared budget.
fn request_json(
    client: &dyn Fetch,
    endpoint: &Endpoint,
    request: FetchRequest,
    started: Instant,
    timeout: Duration,
) -> NetResult<Value> {
    crate::served::describe(
        client,
        endpoint,
        request,
        timeout.saturating_sub(started.elapsed()),
        "Ollama's answer",
        &|| false,
    )
}

/// Where the window of a loaded model comes from.
pub(crate) const LOADED_SOURCE: &str = "ollama:/api/ps:context_length";

/// Returns the entry of `model` in the list of loaded models. A name without a
/// tag means the tag `latest`.
pub(crate) fn running<'a>(list: &'a Value, model: &str) -> Option<&'a Value> {
    let full = |name: &str| {
        let bare = name.rsplit('/').next().unwrap_or(name);
        if bare.contains(':') {
            name.to_owned()
        } else {
            format!("{name}:latest")
        }
    };
    list.get("models")?.as_array()?.iter().find(|entry| {
        ["name", "model"]
            .iter()
            .filter_map(|key| entry.get(*key).and_then(Value::as_str))
            .any(|name| full(name) == full(model))
    })
}

/// Returns the window a loaded model was given.
pub(crate) fn loaded_window(entry: &Value) -> Option<u64> {
    entry
        .get("context_length")
        .and_then(Value::as_u64)
        .filter(|window| *window > 0)
}

/// Returns the window a model's details state, and the field that states it.
pub(crate) fn context_window(show: &Value) -> (Option<u64>, String) {
    // A model's explicit num_ctx takes precedence over its architecture limit.
    if let Some(parameters) = show.get("parameters").and_then(Value::as_str) {
        for line in parameters.lines() {
            let mut fields = line.split_whitespace();
            if fields.next() == Some("num_ctx")
                && let Some(window) = fields.next().and_then(|value| value.parse::<u64>().ok())
                && window > 0
                && fields.next().is_none()
            {
                return (
                    Some(window),
                    "ollama:/api/show:parameters.num_ctx".to_owned(),
                );
            }
        }
    }
    if let Some(info) = show.get("model_info").and_then(Value::as_object)
        && let Some(architecture) = info.get("general.architecture").and_then(Value::as_str)
    {
        let key = format!("{architecture}.context_length");
        if let Some(window) = info.get(&key).and_then(Value::as_u64).filter(|n| *n > 0) {
            return (Some(window), format!("ollama:/api/show:model_info.{key}"));
        }
    }
    (
        None,
        "compiled_default (Ollama did not report a window)".to_owned(),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::fetch::{FetchResponse, Method};

    struct Fixture {
        responses: Mutex<std::collections::VecDeque<(u16, String)>>,
        requests: Mutex<Vec<FetchRequest>>,
    }

    impl Fixture {
        fn new(responses: &[(u16, &str)]) -> Self {
            Self {
                responses: Mutex::new(
                    responses
                        .iter()
                        .map(|(status, body)| (*status, (*body).to_owned()))
                        .collect(),
                ),
                requests: Mutex::new(Vec::new()),
            }
        }
    }

    impl Fetch for Fixture {
        fn send(&self, request: FetchRequest) -> NetResult<FetchResponse> {
            // The only allowed destination is the explicitly selected server.
            assert!(request.url.starts_with("http://127.0.0.1:11434/proxy/api/"));
            assert!(!request.follow_redirects);
            assert!(
                request
                    .timeout
                    .is_some_and(|timeout| timeout <= Duration::from_secs(5))
            );
            assert!(
                !request
                    .headers
                    .iter()
                    .any(|(name, _)| name == "authorization")
            );
            self.requests.lock().expect("requests").push(request);
            let (status, body) = self
                .responses
                .lock()
                .expect("responses")
                .pop_front()
                .expect("unexpected request");
            Ok(FetchResponse {
                status,
                content_type: "application/json".to_owned(),
                retry_after: None,
                retry_after_ms: None,
                date: None,
                should_retry: None,
                location: None,
                body: Box::new(std::io::Cursor::new(body.into_bytes())),
            })
        }
    }

    fn endpoint() -> Endpoint {
        Endpoint::anonymous("http://127.0.0.1:11434/proxy/v1/").expect("local endpoint")
    }

    #[test]
    fn a_copy_is_made_only_of_a_model_with_room_for_more() {
        assert_eq!(copy_name("qwen3:8b", 65_536), "qwen3:8b-64k");
        assert_eq!(copy_name("me/coder", 65_536), "me/coder:64k");
        let make = |fixture: &Fixture| {
            copy_with_window(fixture, &endpoint(), "m:1b", 65_536, Duration::from_secs(5))
        };
        let small = r#"{"model_info":{"general.architecture":"a","a.context_length":8192}}"#;
        let fixture = Fixture::new(&[(200, small)]);
        let said = make(&fixture).expect_err("nothing to gain");
        assert!(
            said.message()
                .contains("m:1b was made for 8192 tokens at most"),
            "{said:?}"
        );
        assert_eq!(fixture.requests.lock().expect("requests").len(), 1);

        // One that was made for less than a copy usually gets has all of it.
        let show = r#"{"model_info":{"general.architecture":"a","a.context_length":40960},
            "parameters":"num_ctx 4096"}"#;
        let fixture = Fixture::new(&[(200, show), (200, r#"{"status":"success"}"#)]);
        let copy = make(&fixture).expect("a copy");
        assert_eq!(
            (copy.id.as_str(), copy.context_window),
            ("m:1b-40k", Some(40_960))
        );
        let fixture = Fixture::new(&[(200, show), (400, r#"{"error":"no space left"}"#)]);
        assert!(make(&fixture).is_err());
    }

    #[test]
    fn imports_two_tagged_models_with_endpoint_and_context_provenance() {
        let fixture = Fixture::new(&[
            (
                200,
                r#"{"models":[{"name":"llama:latest"},{"model":"team/qwen:8b"}]}"#,
            ),
            (
                200,
                r#"{"model_info":{"general.architecture":"llama","llama.context_length":8192}}"#,
            ),
            (
                200,
                r#"{"parameters":"stop \"num_ctx 3\"\nnum_ctx 32768\n", "model_info":{"general.architecture":"qwen","qwen.context_length":131072}}"#,
            ),
            // A version that cannot say what it loaded.
            (404, "not found"),
        ]);
        let catalog = fetch_catalog(&fixture, &endpoint(), Duration::from_secs(5)).expect("import");
        assert_eq!(catalog.source, crate::catalog::CatalogSource::Endpoint);
        assert_eq!(
            catalog.endpoint.as_deref(),
            Some(endpoint().base_url.as_str())
        );
        assert_eq!(catalog.models.len(), 2);
        assert_eq!(catalog.models[0].id, "llama:latest");
        assert_eq!(catalog.models[0].usable_context(), 8192);
        assert_eq!(
            catalog.models[0].context_source.as_deref(),
            Some("ollama:/api/show:model_info.llama.context_length")
        );
        assert_eq!(catalog.models[1].id, "team/qwen:8b");
        assert_eq!(catalog.models[1].usable_context(), 32768);
        assert_eq!(
            catalog.models[1].context_source.as_deref(),
            Some("ollama:/api/show:parameters.num_ctx")
        );
        assert!(crate::models_dev::catalog_key("ollama").is_none());
        let requests = fixture.requests.lock().expect("requests");
        assert_eq!(requests.len(), 4);
        assert_eq!(requests[0].method, Method::Get);
        assert!(requests[0].url.ends_with("/proxy/api/tags"));
        for (request, model) in requests
            .iter()
            .skip(1)
            .take(2)
            .zip(["llama:latest", "team/qwen:8b"])
        {
            assert_eq!(request.method, Method::Post);
            assert!(request.url.ends_with("/proxy/api/show"));
            assert_eq!(
                serde_json::from_slice::<Value>(&request.body).expect("body"),
                serde_json::json!({"model": model})
            );
        }
        let json = catalog.to_json();
        assert_eq!(json["endpoint"], endpoint().base_url);
        assert_eq!(json["models"][1]["context_window"], 32768);
        let roundtrip: Catalog = serde_json::from_value(json).expect("catalog JSON");
        assert_eq!(roundtrip.models, catalog.models);
    }

    #[test]
    fn a_loaded_model_lists_the_window_it_was_loaded_with() {
        const SHOW: &str =
            r#"{"model_info":{"general.architecture":"q","q.context_length":131072}}"#;
        let fixture = Fixture::new(&[
            (200, r#"{"models":[{"name":"a:latest"},{"name":"b:8b"}]}"#),
            (200, SHOW),
            (200, SHOW),
            (
                200,
                r#"{"models":[{"name":"b:8b","model":"b:8b","context_length":4096}]}"#,
            ),
        ]);
        let catalog = fetch_catalog(&fixture, &endpoint(), Duration::from_secs(5)).expect("import");
        assert_eq!(catalog.models[0].context_window, Some(131_072));
        assert_eq!(catalog.models[1].context_window, Some(4096));
        assert_eq!(
            catalog.models[1].context_source.as_deref(),
            Some(LOADED_SOURCE)
        );
    }

    #[test]
    fn missing_invalid_and_zero_windows_remain_unknown() {
        for show in [
            "{}",
            r#"{"parameters":"num_ctx 0\nnum_ctx -1\nnum_ctx invalid\nnum_ctx 18446744073709551616"}"#,
            r#"{"model_info":{"general.architecture":"llama","llama.context_length":0}}"#,
            r#"{"model_info":{"general.architecture":"llama","llama.context_length":"8192"}}"#,
            r#"{"model_info":{"general.architecture":"llama","other.context_length":8192}}"#,
        ] {
            let fixture = Fixture::new(&[
                (200, r#"{"models":[{"name":"unknown:latest"}]}"#),
                (200, show),
                (200, r#"{"models":[]}"#),
            ]);
            let catalog =
                fetch_catalog(&fixture, &endpoint(), Duration::from_secs(5)).expect("import");
            let model = &catalog.models[0];
            assert_eq!(model.context_window, None, "{show}");
            assert_eq!(
                model.usable_context(),
                crate::catalog::DEFAULT_CONTEXT_WINDOW
            );
            assert!(
                model
                    .context_source
                    .as_deref()
                    .expect("source")
                    .starts_with("compiled_default")
            );
        }
    }

    #[test]
    fn offline_invalid_endpoint_and_expired_budget_make_no_requests() {
        let fixture = Fixture::new(&[]);
        // Offline still reaches a loopback server, so the refusal is shown on
        // a remote one.
        let remote = Endpoint::new("https://ollama.example.com/v1", "key").offline(true);
        let error = fetch_catalog(&fixture, &remote, Duration::from_secs(5)).expect_err("offline");
        assert_eq!(error.kind(), FailureKind::PolicyDenied);
        let invalid = Endpoint::new("http://127.0.0.1:11434", "key");
        assert_eq!(
            fetch_catalog(&fixture, &invalid, Duration::from_secs(5))
                .expect_err("path")
                .kind(),
            FailureKind::InvalidRequest
        );
        assert_eq!(
            fetch_catalog(&fixture, &endpoint(), Duration::ZERO)
                .expect_err("timeout")
                .kind(),
            FailureKind::Timeout
        );
        assert!(fixture.requests.lock().expect("requests").is_empty());
    }

    #[test]
    fn failures_and_malformed_details_are_reported_without_a_catalog() {
        for (status, body, expected) in [
            (404, "not found", FailureKind::ModelNotFound),
            (302, "redirect", FailureKind::ProtocolViolation),
            (200, "not JSON", FailureKind::ProtocolViolation),
            (200, "[]", FailureKind::ProtocolViolation),
        ] {
            let fixture =
                Fixture::new(&[(200, r#"{"models":[{"name":"missing"}]}"#), (status, body)]);
            assert_eq!(
                fetch_catalog(&fixture, &endpoint(), Duration::from_secs(5))
                    .expect_err("bad detail")
                    .kind(),
                expected
            );
        }
        for body in ["{}", r#"{"models":[{}]}"#] {
            let fixture = Fixture::new(&[(200, body)]);
            assert_eq!(
                fetch_catalog(&fixture, &endpoint(), Duration::from_secs(5))
                    .expect_err("bad listing")
                    .kind(),
                FailureKind::ProtocolViolation
            );
        }
        let oversized = " ".repeat(1024 * 1024 + 1);
        let fixture = Fixture::new(&[(200, &oversized)]);
        assert_eq!(
            fetch_catalog(&fixture, &endpoint(), Duration::from_secs(5))
                .expect_err("oversized")
                .kind(),
            FailureKind::ProtocolViolation
        );
    }
}

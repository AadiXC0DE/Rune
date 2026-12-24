//! Model listings that arrive in pages, replayed per dialect without a network.
#![allow(clippy::expect_used, clippy::panic)]

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

use rune_net::catalog::from_endpoint_listing;
use rune_net::error::{FailureKind, NetResult};
use rune_net::fetch::{Fetch, FetchRequest, FetchResponse};
use rune_net::provider::Provider;
use rune_net::transport::{AuthStyle, Endpoint, list_models};

/// Answers requests in order and keeps what was asked.
struct Replay {
    answers: Mutex<VecDeque<(u16, String)>>,
    requests: Mutex<Vec<FetchRequest>>,
}

impl Replay {
    fn new(answers: &[(u16, &str)]) -> Self {
        Self {
            answers: Mutex::new(
                answers
                    .iter()
                    .map(|(status, body)| (*status, (*body).to_owned()))
                    .collect(),
            ),
            requests: Mutex::new(Vec::new()),
        }
    }

    fn urls(&self) -> Vec<String> {
        self.requests
            .lock()
            .expect("requests")
            .iter()
            .map(|request| request.url.clone())
            .collect()
    }
}

impl Fetch for Replay {
    fn send(&self, request: FetchRequest) -> NetResult<FetchResponse> {
        self.requests.lock().expect("requests").push(request);
        let (status, body) = self
            .answers
            .lock()
            .expect("answers")
            .pop_front()
            .expect("an unexpected request");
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

fn ids(provider: &str, body: &str) -> Vec<String> {
    from_endpoint_listing(provider, body)
        .expect("a listing")
        .models
        .into_iter()
        .map(|model| model.id)
        .collect()
}

const ANTHROPIC_FIRST: &str = r#"{"data":[{"type":"model","id":"claude-a","display_name":"Claude A","created_at":"2026-12-21T00:00:00Z","max_input_tokens":1000000,"max_tokens":128000,"capabilities":{"image_input":{"supported":true}}}],"has_more":true,"first_id":"claude-a","last_id":"claude-a"}"#;
const ANTHROPIC_LAST: &str = r#"{"data":[{"type":"model","id":"claude-b","display_name":"Claude B"}],"has_more":false,"first_id":"claude-b","last_id":"claude-b"}"#;

#[test]
fn anthropic_lists_every_page_with_the_headers_its_requests_carry() {
    let replay = Replay::new(&[(200, ANTHROPIC_FIRST), (200, ANTHROPIC_LAST)]);
    let endpoint =
        Endpoint::new("https://api.anthropic.com", "sk-key").with_auth(AuthStyle::ApiKeyHeader);
    let body = list_models(
        &replay,
        &endpoint,
        &rune_net::anthropic::Anthropic,
        Duration::from_secs(5),
    )
    .expect("listed");

    assert_eq!(ids("anthropic", &body), ["claude-a", "claude-b"]);
    let catalog = from_endpoint_listing("anthropic", &body).expect("a listing");
    let first = catalog.get("claude-a").expect("the first page");
    assert_eq!(first.display_name.as_deref(), Some("Claude A"));
    assert_eq!(first.context_window, Some(1_000_000));
    assert_eq!(first.max_output_tokens, Some(128_000));
    assert_eq!(
        replay.urls(),
        [
            "https://api.anthropic.com/v1/models?limit=100",
            "https://api.anthropic.com/v1/models?limit=100&after_id=claude-a",
        ]
    );
    let version = rune_net::anthropic::Anthropic
        .extra_headers()
        .into_iter()
        .find(|(name, _)| *name == "anthropic-version")
        .expect("the dialect's version header")
        .1;
    for request in replay.requests.lock().expect("requests").iter() {
        let header = |wanted: &str| {
            request
                .headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(wanted))
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(header("x-api-key"), Some("sk-key"));
        assert_eq!(header("anthropic-version"), Some(version.as_str()));
        assert_eq!(header("authorization"), None);
        assert!(
            request
                .timeout
                .is_some_and(|timeout| timeout <= Duration::from_secs(5)),
            "a page may take longer than the whole listing"
        );
    }
}

#[test]
fn gemini_follows_its_page_token() {
    let replay = Replay::new(&[
        (
            200,
            r#"{"models":[{"name":"models/gemini-a"}],"nextPageToken":"a/b+c"}"#,
        ),
        (200, r#"{"models":[{"name":"models/gemini-b"}]}"#),
    ]);
    let endpoint = Endpoint::new("https://example.com/v1beta", "k");
    let body = list_models(
        &replay,
        &endpoint,
        &rune_net::gemini::Gemini,
        Duration::from_secs(5),
    )
    .expect("listed");
    assert_eq!(ids("gemini", &body), ["gemini-a", "gemini-b"]);
    assert_eq!(
        replay.urls()[1],
        "https://example.com/v1beta/models?pageToken=a%2Fb%2Bc"
    );
}

#[test]
fn a_single_page_is_one_request() {
    let body = r#"{"object":"list","data":[{"id":"one"}]}"#;
    let replay = Replay::new(&[(200, body)]);
    let endpoint = Endpoint::new("https://example.com/v1", "k");
    let listed = list_models(
        &replay,
        &endpoint,
        &rune_net::chat_completions::ChatCompletions,
        Duration::from_secs(5),
    )
    .expect("listed");
    assert_eq!(listed, body);
    assert_eq!(replay.urls(), ["https://example.com/v1/models"]);
}

#[test]
fn a_page_that_fails_fails_the_listing() {
    let replay = Replay::new(&[(200, ANTHROPIC_FIRST), (503, "{}")]);
    let endpoint = Endpoint::new("https://api.anthropic.com", "k");
    let err = list_models(
        &replay,
        &endpoint,
        &rune_net::anthropic::Anthropic,
        Duration::from_secs(5),
    )
    .expect_err("a partial list is not the list");
    assert_eq!(err.status(), Some(503));
}

#[test]
fn a_cursor_that_repeats_does_not_loop() {
    let replay = Replay::new(&[(200, ANTHROPIC_FIRST), (200, ANTHROPIC_FIRST)]);
    let endpoint = Endpoint::new("https://api.anthropic.com", "k");
    let listed = list_models(
        &replay,
        &endpoint,
        &rune_net::anthropic::Anthropic,
        Duration::from_secs(5),
    );
    assert!(listed.is_ok(), "{listed:?}");
    assert_eq!(replay.urls().len(), 2);
}

#[test]
fn a_listing_out_of_time_says_so() {
    let replay = Replay::new(&[(200, ANTHROPIC_FIRST)]);
    let endpoint = Endpoint::new("https://api.anthropic.com", "k");
    let err = list_models(
        &replay,
        &endpoint,
        &rune_net::anthropic::Anthropic,
        Duration::ZERO,
    )
    .expect_err("no time for the second page");
    assert_eq!(err.kind(), FailureKind::Timeout);
}

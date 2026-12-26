//! Using a ChatGPT plan by signing in, without an API key.
//!
//! [`sign_in`] asks the user in the browser, [`account`] keeps what came of it
//! and renews it, and `rune_net::chatgpt` shapes the requests. Everything here
//! follows what the vendor documents for programs that run on the user's own
//! machine.

use std::io::Read as _;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use rune_core::config::Settings;
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::paths::Paths;
use rune_net::chatgpt::{COVERED, NAME, USAGE_PAGE};
use rune_net::fetch::{Fetch as _, FetchRequest};
use rune_net::providers::{self, CredentialKind};
use serde_json::Value;

use crate::connect_flow;
use crate::provider_setup::{self, Answer};

pub mod account;
mod id_token;
pub mod sign_in;

/// Who signs users in, which every ID token has to name.
const ISSUER: &str = "https://auth.openai.com";

/// Where requests go.
const API: &str = "https://api.openai.com/v1";

/// How long one request of a sign-in may take.
const TIMEOUT: Duration = Duration::from_secs(20);

/// Largest answer read.
const MAX_ANSWER_BYTES: u64 = 256 * 1024;

/// The address of a stand-in for the service, which only a debug build looks
/// for. A released binary does not contain the name of the variable, so neither
/// a shell nor a project can send a sign-in or its tokens anywhere else.
fn stand_in() -> Option<String> {
    #[cfg(debug_assertions)]
    if let Ok(url) = std::env::var("RUNE_TEST_CHATGPT_URL")
        && rune_net::transport::is_loopback_url(&url)
    {
        return Some(url);
    }
    None
}

fn issuer() -> String {
    stand_in().unwrap_or_else(|| ISSUER.to_owned())
}

/// Said when a sign-in was ended here only.
pub const UNCONFIRMED: &str = "OpenAI could not be told, so the sign-in may work until it expires; to end it now, disconnect Rune in ChatGPT's settings";

/// The one address requests are sent to. A `base_url` does not change it: the
/// token is for this service alone.
#[must_use]
pub fn api_url() -> String {
    stand_in().map_or_else(|| API.to_owned(), |url| format!("{url}/v1"))
}

/// Whether a provider is used by signing in rather than with a key.
#[must_use]
pub fn signs_in(provider: &str) -> bool {
    providers::lookup(provider).is_some_and(|entry| entry.credential == CredentialKind::SignIn)
}

/// What the user is told once the plan is in use, as the vendor asks for.
#[must_use]
pub fn in_use_lines(paths: &Paths, name: &str) -> Vec<String> {
    let who =
        account::described(paths, name).map(|account| format!("signed in to ChatGPT as {account}"));
    who.into_iter()
        .chain([format!(
            "requests now use your ChatGPT plan; manage usage at {USAGE_PAGE}"
        )])
        .collect()
}

/// Says that a spending limit does nothing here, where a plan is used.
#[must_use]
pub fn spend_limit_note(settings: &Settings) -> Option<String> {
    rune_net::chatgpt::is_plan(settings.provider.as_str()).then(|| {
        format!(
            "session_spend_cents does not apply to {}: your plan covers these requests and they have no price",
            settings.provider
        )
    })
}

/// What a line with little room says of the cost: an amount, the plan, or both.
/// A plan is named before anything was sent, so it is known what will be used.
#[must_use]
pub fn short_cost(cost: Option<String>, provider: &str) -> Option<String> {
    const SHORT: &str = "ChatGPT plan";
    match cost {
        None if rune_net::chatgpt::is_plan(provider) => Some(SHORT.to_owned()),
        Some(cost) => Some(
            cost.replace(&format!(", the rest {COVERED}"), &format!(" + {SHORT}"))
                .replace(COVERED, SHORT),
        ),
        None => None,
    }
}

/// Asks for the plan's models, signing in first where nobody is and `ask`
/// allows it. A sign-in that the service no longer takes is made again once.
/// Offline there is no answer, and a sign-in has to be there already.
///
/// # Errors
///
/// Fails when nobody can be asked, when signing in did not work, and when the
/// service refuses. A key that may not list models can still be used; a plan
/// that refuses its list refuses the rest as well.
pub fn models(paths: &Paths, settings: &Settings, mut ask: bool) -> Result<Option<Answer>> {
    let name = settings.provider.as_str();
    if settings.offline && stand_in().is_none() {
        return account::check(paths, name).map(|()| None);
    }
    loop {
        let answer = account::token(paths, name).and_then(|token| {
            provider_setup::ask_for_models(settings, Some(&token), connect_flow::LISTING_WAIT)
        });
        let refused = match answer {
            Ok(Answer::Refused(err) | Answer::Unlisted(err)) | Err(err) => err,
            Ok(answer) => return Ok(Some(answer)),
        };
        if !ask || !needs_sign_in(&refused) {
            return Err(refused);
        }
        at_the_terminal(paths, settings, false)?;
        ask = false;
    }
}

/// Whether a failure is one that signing in again can end.
#[must_use]
pub fn needs_sign_in(err: &RuneError) -> bool {
    err.code() == ErrorCode::AuthenticationRequired
        && err.detail().observed.as_deref() != Some("http 403")
}

/// Signs in with questions and answers printed to the terminal.
///
/// # Errors
///
/// Fails when the user declined or stopped waiting, and when an answer could
/// not be trusted. Nothing is stored then.
pub fn at_the_terminal(paths: &Paths, settings: &Settings, new_account: bool) -> Result<()> {
    let waiting = sign_in::begin(paths, settings, new_account)?;
    println!();
    for line in waiting.what_to_do() {
        println!("{line}");
    }
    println!("Waiting for the browser. Ctrl+C stops.");
    let who = waiting.finish(paths, &AtomicBool::new(false))?;
    println!("signed in to ChatGPT as {who}");
    println!();
    Ok(())
}

/// What a sign-in address answered.
struct Said {
    status: u16,
    body: Value,
}

impl Said {
    /// The code of a refusal: `error` itself, or a field of it.
    fn error_code(&self) -> &str {
        let error = self.body.get("error").unwrap_or(&self.body);
        error
            .as_str()
            .or_else(|| error.get("code").and_then(Value::as_str))
            .or_else(|| error.get("type").and_then(Value::as_str))
            .filter(|code| is_code(code))
            .unwrap_or("no reason")
    }

    /// The status and the code, for a message.
    fn words(&self) -> String {
        format!("HTTP {}, {}", self.status, self.error_code())
    }
}

/// Whether a text is a code and not words, or worse, a value.
fn is_code(text: &str) -> bool {
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    !text.is_empty() && text.len() <= 60 && text.bytes().all(plain)
}

/// Posts a form. Nothing of what was sent or answered is in an error.
fn post(url: &str, fields: &[(&str, &str)]) -> Result<Said> {
    let form = fields
        .iter()
        .map(|(name, value)| format!("{name}={}", rune_context::mcp::oauth::encode(value)))
        .collect::<Vec<_>>()
        .join("&");
    send(
        FetchRequest::post(url, form.into_bytes())
            .with_header("content-type", "application/x-www-form-urlencoded"),
    )
}

fn get(url: &str) -> Result<Said> {
    send(FetchRequest::get(url))
}

fn send(request: FetchRequest) -> Result<Said> {
    let request = request
        .with_header("accept", "application/json")
        .with_timeout(Some(TIMEOUT))
        .with_redirects(false);
    let response = rune_net::transport::agent()
        .send(request)
        .map_err(|err| unreachable_service(err.message()))?;
    let mut text = String::new();
    response
        .body
        .take(MAX_ANSWER_BYTES)
        .read_to_string(&mut text)
        .map_err(|_| unreachable_service("its answer was cut off"))?;
    Ok(Said {
        status: response.status,
        body: serde_json::from_str(&text).unwrap_or(Value::Null),
    })
}

fn unreachable_service(why: &str) -> RuneError {
    RuneError::new(
        ErrorCode::TransportFailure,
        format!("OpenAI's sign-in could not be reached: {why}"),
    )
    .with_hint("check the network and try again")
}

/// Seconds since 1970.
fn now() -> u64 {
    u64::try_from(rune_net::transport::now_timestamp().as_second()).unwrap_or_default()
}

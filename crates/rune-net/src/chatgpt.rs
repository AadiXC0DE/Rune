//! Requests that a ChatGPT plan pays for.
//!
//! They go to the public Responses endpoint with the token of a sign-in in
//! place of an API key, and the endpoint takes less from them than it does from
//! a key: some fields and item kinds are refused, functions have to be grouped,
//! and failures have codes of their own. This module holds those differences,
//! as the vendor documents them.

use crate::error::{FailureKind, NetError};
use crate::provider::{Provider, ProviderCapabilities, RequestPlan};
use crate::responses::Responses;
use crate::stream::StreamReducer;
use rune_core::error::Result;

/// The provider's name in the configuration.
pub const NAME: &str = rune_core::config::CHATGPT_PRESET;

/// Where the user sees what is used, and sets how much Rune may use.
pub const USAGE_PAGE: &str = "https://chatgpt.com/settings/usage";

/// What stands where a cost would, since a plan's requests have no price.
pub const COVERED: &str = "covered by your ChatGPT plan";

/// The group the tools are sent in. This route takes functions only in one.
const TOOL_GROUP: &str = "rune";

/// Whether a plan pays for the requests to a provider, so that no price
/// applies to them.
#[must_use]
pub fn is_plan(provider: &str) -> bool {
    rune_core::config::account_of(provider) == NAME
}

/// The Responses dialect as a plan's requests have to speak it.
///
/// It keeps the dialect's own name, which is what the rest of Rune goes by.
/// Reasoning is encrypted for the account it was made for, so what a key paid
/// for is not sent here, nor the other way round.
#[derive(Clone, Copy, Debug, Default)]
pub struct Plan;

impl Provider for Plan {
    fn name(&self) -> &'static str {
        Responses.name()
    }

    fn reasoning_source(&self) -> &'static str {
        NAME
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            // Choosing how a request is served is refused here.
            fast_mode: false,
            ..Responses.capabilities()
        }
    }

    fn request_path(&self) -> &'static str {
        Responses.request_path()
    }

    fn models_path(&self) -> Option<&'static str> {
        Responses.models_path()
    }

    fn reducer(&self) -> Box<dyn StreamReducer> {
        Responses.reducer()
    }

    fn replay_is_signed(&self, replay: &str) -> bool {
        Responses.replay_is_signed(replay)
    }

    fn build_request(&self, plan: &RequestPlan) -> Result<serde_json::Value> {
        let mut body = Responses.build_request(plan)?;
        if let Some(tools) = body.get_mut("tools") {
            let functions = tools.take();
            *tools = serde_json::json!([{
                "type": "namespace",
                "name": TOOL_GROUP,
                "description": "The tools of this coding agent.",
                "tools": functions,
            }]);
        }
        // A call made earlier names the group its function is in now.
        let items = body
            .get_mut("input")
            .and_then(serde_json::Value::as_array_mut);
        for item in items.into_iter().flatten() {
            if item.get("type").and_then(serde_json::Value::as_str) == Some("function_call")
                && let Some(call) = item.as_object_mut()
            {
                call.insert("namespace".to_owned(), TOOL_GROUP.into());
            }
        }
        Ok(body)
    }
}

/// The code of a limit that is reached: the plan's, or the share of it that the
/// user lets this program use.
pub(crate) const LIMIT_REACHED: &str = "subscription_sharing_usage_limit_exceeded";

/// What a failure code of this route means and what helps.
pub(crate) fn meaning(code: &str) -> Option<(FailureKind, &'static str)> {
    Some(match code {
        LIMIT_REACHED => (
            FailureKind::QuotaExceeded,
            "the limit of your ChatGPT plan, or the one you set for Rune, is reached; see and change it at https://chatgpt.com/settings/usage",
        ),
        "subscription_sharing_user_not_eligible" => (
            FailureKind::Unauthorized,
            "this ChatGPT account, its plan or its workspace may not be used by other programs; signing in again does not change that, use another account or an API key",
        ),
        "subscription_sharing_usage_unavailable" | "subscription_sharing_user_unavailable" => (
            FailureKind::Unavailable,
            "OpenAI could not check your ChatGPT plan just now; you are still signed in, try again later",
        ),
        "subscription_sharing_unsupported_capability" => (
            FailureKind::InvalidRequest,
            "a ChatGPT plan does not cover something in this request; another model from `/model` may do, or an API key",
        ),
        "subscription_sharing_route_not_supported" => (
            FailureKind::InvalidRequest,
            "OpenAI does not take this kind of request on a ChatGPT plan; `rune upgrade` may have a newer Rune that sends another",
        ),
        "subscription_sharing_invalid_user" => (FailureKind::Unauthorized, SIGN_IN_AGAIN),
        "chatpass_v2_scope_not_authorized" | "chatpass_v2_invalid_authorization_context" => (
            FailureKind::Unauthorized,
            "Rune was not given permission to use your ChatGPT plan; allow it in ChatGPT's settings, or run `rune connect chatgpt --new-account` and allow it in the browser",
        ),
        _ => return None,
    })
}

pub(crate) const SIGN_IN_AGAIN: &str =
    "OpenAI did not accept the sign-in; run `rune connect chatgpt` to sign in again";

/// Says what helps after a refusal. One with a code has its words, and names the
/// part of the request it was about where `body` does. For one without, the
/// general advice for the status is about a key, and here there is none.
/// `account` is what tells a named account from the usual one, so that the
/// command in the advice signs in the right one.
pub(crate) fn explained(error: NetError, body: &str, account: &str) -> NetError {
    const COMMAND: &str = "rune connect chatgpt";
    let error = in_words(error, body);
    match error.hint() {
        Some(hint) if !account.is_empty() && hint.contains(COMMAND) => {
            let hint = hint.replace(COMMAND, &format!("{COMMAND}{account}"));
            error.with_hint(hint)
        }
        _ => error,
    }
}

fn in_words(error: NetError, body: &str) -> NetError {
    if let Some((_, hint)) = error.provider_code().and_then(meaning) {
        let body: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
        let part = body
            .pointer("/error/param")
            .and_then(serde_json::Value::as_str)
            .filter(|part| part.len() <= 80 && part.bytes().all(|byte| byte.is_ascii_graphic()));
        return match part {
            Some(part) => error.with_hint(format!("{hint} (refused: `{part}`)")),
            None => error,
        };
    }
    let hint = match (error.kind(), error.status()) {
        (FailureKind::Unauthorized, Some(403)) => {
            "OpenAI did not admit this request on your ChatGPT plan, for example because of the country it came from; an API key may do"
        }
        (FailureKind::Unauthorized, _) => SIGN_IN_AGAIN,
        (FailureKind::QuotaExceeded | FailureKind::PlanInactive, _) => {
            "see what is left of your ChatGPT plan at https://chatgpt.com/settings/usage"
        }
        (FailureKind::ModelNotFound | FailureKind::ModelNotAllowed, _) => {
            "your ChatGPT plan does not have that model; `rune models` lists the ones it has"
        }
        _ => return error,
    };
    error.with_hint(hint)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::{ContentPart, Message, ToolSpec};
    use rune_core::id::ToolCallId;
    use serde_json::{Value, json};

    fn plan() -> RequestPlan {
        let mut plan = RequestPlan::new("gpt-6.1-sol");
        plan.instructions = "Be brief.".to_owned();
        plan.tools = vec![ToolSpec {
            name: "read_file".to_owned(),
            description: "Reads a file.".to_owned(),
            input_schema: json!({"type": "object", "properties": {}}),
        }];
        let mut call = Message::assistant(vec![ContentPart::ToolCall {
            id: ToolCallId::new("call_1").expect("id"),
            name: "read_file".to_owned(),
            arguments: "{}".to_owned(),
        }]);
        call.replay = Some(r#"[{"type":"reasoning","id":"rs_1","encrypted_content":"x"}]"#.into());
        plan.messages = vec![Message::user("hello"), call];
        plan
    }

    #[test]
    fn only_the_grouping_of_tools_differs_from_a_request_with_a_key() {
        let mut own = Plan.build_request(&plan()).expect("own");
        let mut with_key = Responses.build_request(&plan()).expect("with a key");
        assert_eq!(
            own["tools"],
            json!([{
                "type": "namespace",
                "name": "rune",
                "description": "The tools of this coding agent.",
                "tools": with_key["tools"],
            }])
        );
        assert_eq!(own["input"][1]["type"], "reasoning");
        assert_eq!(own["input"][2]["namespace"], "rune");
        own["input"][2]
            .as_object_mut()
            .expect("call")
            .shift_remove("namespace");
        own["tools"] = Value::Null;
        with_key["tools"] = Value::Null;
        assert_eq!(own, with_key);
    }

    #[test]
    fn a_limit_never_names_a_time_the_vendor_did_not() {
        let error = |code: &str| {
            NetError::classify_status(
                429,
                &json!({"error": {"code": code, "message": "Limit reached."}}).to_string(),
            )
            .with_retry_after(7_200_000)
            .to_rune_error()
        };
        let own = error(LIMIT_REACHED);
        assert!(crate::error::is_limit(&own));
        let hint = own.hint().expect("hint");
        assert!(hint.contains(USAGE_PAGE), "{hint}");
        assert!(!hint.contains("resets"), "{hint}");
        let other = error("usage_limit_reached");
        assert!(other.hint().expect("hint").contains("resets in 2 h"));
    }

    #[test]
    fn a_failure_inside_a_stream_means_the_same_as_a_status() {
        for (code, limit, retried) in [
            (LIMIT_REACHED, true, false),
            ("subscription_sharing_usage_unavailable", false, true),
            ("subscription_sharing_unsupported_capability", false, false),
        ] {
            let (_, hint) = meaning(code).expect("known");
            let failure = crate::stream::stream_failure(
                &json!({"code": code, "message": "No."}),
                "it failed",
            );
            assert_eq!(failure.hint(), Some(hint), "{code}");
            assert_eq!(crate::error::is_limit(&failure), limit, "{code}");
            assert_eq!(
                NetError::from_rune_error(failure).is_retryable(),
                retried,
                "{code}"
            );
        }
    }
}

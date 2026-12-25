//! The protocol served before a model provider is connected.
//!
//! An editor that installs Rune from a list of agents starts it before the user
//! has connected a provider. Exiting at once would leave the editor with no
//! handshake and no way to help. Instead the connection is answered: the
//! handshake offers a login that runs in a terminal (`rune acp --login`, which
//! connects a provider and exits) when the client can run one, and every
//! session request is refused as needing authentication, so the client knows
//! to offer that login. The first session request after it is served: some
//! clients connect again then, and others go on with the connection they have.

use std::io::{BufRead, Write};

use serde_json::{Value, json};

use crate::jsonrpc::{FrameError, Message, Reader, Request, Response, RpcError, Writer};

/// The protocol's error code for a request that needs authentication first.
pub const AUTH_REQUIRED: i64 = -32000;

/// The identifier of the terminal login method.
pub const LOGIN_METHOD: &str = "rune-connect";

/// The argument the client appends to its launch command for the login.
pub const LOGIN_FLAG: &str = "--login";

/// A connection that can be served now, with what was said on it so far.
#[derive(Debug)]
pub struct Connected<T> {
    /// What `connected` returned.
    pub with: T,
    /// The parameters of the client's `initialize`.
    pub handshake: Value,
    /// The request that waits for an answer.
    pub request: Request,
}

/// Answers the protocol until the client closes the connection, or asks for a
/// session once `connected` returns something: the user has signed in meanwhile.
///
/// `reason` says why no provider is usable; it goes in each refusal so the
/// client can show it.
///
/// # Errors
///
/// Returns an error when writing to the client fails.
pub fn serve<R: BufRead, W: Write, T>(
    input: R,
    output: W,
    reason: &str,
    connected: impl Fn() -> Option<T>,
) -> rune_core::error::Result<Option<Connected<T>>> {
    let mut reader = Reader::new(input);
    let mut writer = Writer::new(output);
    let mut greeted = None;
    loop {
        let message = match reader.read_message() {
            Ok(Some(message)) => message,
            Ok(None) => return Ok(None),
            Err(FrameError::Io(_)) => return Ok(None),
            Err(error) => {
                let id = reader.take_rejected().id;
                let response = Response::failed(id, error.to_rpc_error());
                writer.write_message(&Message::Response(response))?;
                continue;
            }
        };
        let Message::Request(request) = message else {
            // Notifications and stray responses need no answer.
            continue;
        };
        let response = match request.method.as_str() {
            "initialize" => {
                let answer = handshake(&request.params);
                greeted = Some(request.params);
                Response::ok(request.id, answer)
            }
            method if method.starts_with("session/") || method == "authenticate" => {
                if let Some(handshake) = &greeted
                    && let Some(with) = connected()
                {
                    return Ok(Some(Connected {
                        with,
                        handshake: handshake.clone(),
                        request,
                    }));
                }
                Response::failed(Some(request.id), refusal(reason))
            }
            method => Response::failed(Some(request.id), RpcError::method_not_found(method)),
        };
        writer.write_message(&Message::Response(response))?;
    }
}

/// The handshake result, with the terminal login when the client can run it.
fn handshake(params: &Value) -> Value {
    // The same as with a provider, since the connection may be served later. All
    // of them take images.
    crate::server::welcome(true, &login_methods(params))
}

/// The ways to sign in that this client can offer: the login in a terminal, when
/// it can run one. With a provider they are offered too, to add another or to
/// replace a key.
pub(crate) fn login_methods(params: &Value) -> Value {
    let capabilities = params.get("clientCapabilities");
    // The protocol's flag, and the spelling some clients send under `_meta`.
    let terminal = capabilities
        .and_then(|value| value.pointer("/auth/terminal"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || capabilities
            .and_then(|value| value.pointer("/_meta/terminal-auth"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
    if terminal {
        json!([{
            "id": LOGIN_METHOD,
            "name": "Connect a model provider",
            "description": "Choose a provider and save its key, then reconnect.",
            "type": "terminal",
            "args": [LOGIN_FLAG],
        }])
    } else {
        json!([])
    }
}

/// The refusal sent for every session request.
fn refusal(reason: &str) -> RpcError {
    RpcError::new(AUTH_REQUIRED, "Authentication required").with_data(json!({
        "message": reason,
        "hint": "run `rune connect` (or `rune acp --login`) to choose a provider and save its key",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exchange(lines: &[Value]) -> Vec<Value> {
        let mut input = String::new();
        for line in lines {
            input.push_str(&line.to_string());
            input.push('\n');
        }
        let mut output = Vec::new();
        serve(
            input.as_bytes(),
            &mut output,
            "no provider is connected",
            || None::<()>,
        )
        .expect("served");
        String::from_utf8(output)
            .expect("utf-8")
            .lines()
            .map(|line| serde_json::from_str(line).expect("JSON"))
            .collect()
    }

    #[test]
    fn a_client_that_can_run_a_terminal_login_is_offered_one() {
        for capabilities in [
            json!({"auth": {"terminal": true}}),
            json!({"terminal": true, "_meta": {"terminal-auth": true}}),
        ] {
            let replies = exchange(&[json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"protocolVersion": 1, "clientCapabilities": capabilities},
            })]);
            let methods = &replies[0]["result"]["authMethods"];
            assert_eq!(methods[0]["type"], "terminal", "{replies:?}");
            assert_eq!(methods[0]["args"], json!([LOGIN_FLAG]));
            assert_eq!(methods[0]["id"], LOGIN_METHOD);
        }
    }

    #[test]
    fn a_client_without_terminal_login_gets_no_method() {
        let replies = exchange(&[json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": 1, "clientCapabilities": {}},
        })]);
        assert_eq!(replies[0]["result"]["authMethods"], json!([]));
        assert_eq!(replies[0]["result"]["agentInfo"]["name"], "rune");
    }

    #[test]
    fn session_requests_need_authentication_and_notifications_get_nothing() {
        let replies = exchange(&[
            json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {}}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {"cwd": "/w"}}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "session/prompt", "params": {}}),
            json!({"jsonrpc": "2.0", "id": 4, "method": "unknown/thing", "params": {}}),
        ]);
        assert_eq!(replies.len(), 3, "{replies:?}");
        for reply in &replies[..2] {
            assert_eq!(reply["error"]["code"], AUTH_REQUIRED, "{reply}");
            assert_eq!(
                reply["error"]["data"]["message"],
                "no provider is connected"
            );
        }
        assert_eq!(replies[2]["error"]["code"], -32601);
    }
}

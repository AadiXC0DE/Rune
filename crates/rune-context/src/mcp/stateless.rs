//! What revision 2026-07-28 asks of a request, and what tells its servers apart.
//!
//! That revision has no handshake. Each request says by itself which revision it
//! is written in, who sends it and what the sender can do, and over HTTP a part of
//! it is repeated in headers, so that what stands between client and server can
//! route it unread. A server that needs something from the client answers with
//! its questions, and is sent the same request again with the answers.

// Headers are for HTTP, which a target without sockets does not have.
#![cfg_attr(target_family = "wasm", allow(dead_code))]

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use super::protocol::{RpcError, STATELESS_VERSION};

/// Asks a server which revisions it speaks and what it offers.
pub(super) const DISCOVER: &str = "server/discover";

/// The extension that lets a server answer a call with a job.
const JOBS: &str = "io.modelcontextprotocol/tasks";

/// Refusals this revision added: the headers do not say what the request says,
/// the client lacks something the request needs, the revision is not spoken.
pub(super) const HEADER_MISMATCH: i64 = -32020;
pub(super) const MISSING_CAPABILITY: i64 = -32021;
pub(super) const UNSUPPORTED_REVISION: i64 = -32022;

/// Marks a parameter in a tool's schema whose value goes into a header too.
const MARK: &str = "x-mcp-header";

/// A header a tool asks for, and the way to the argument it repeats.
pub(super) type Mirrored = (String, Vec<String>);

/// Completes the parameters of a request with what each has to carry. A `local`
/// server is told that it may ask for the folder it works in. A remote one is not:
/// the path is none of its business.
pub(super) fn stamp(params: Option<&Value>, local: bool) -> Value {
    let mut params = params.cloned().unwrap_or_else(|| json!({}));
    let mut capabilities = json!({ "extensions": { JOBS: {} } });
    if local && let Some(capabilities) = capabilities.as_object_mut() {
        capabilities.insert("roots".to_owned(), json!({}));
    }
    if let Some(meta) = params
        .as_object_mut()
        .map(|params| params.entry("_meta").or_insert_with(|| json!({})))
        .and_then(Value::as_object_mut)
    {
        for (name, value) in [
            ("protocolVersion", json!(STATELESS_VERSION)),
            (
                "clientInfo",
                json!({ "name": "rune", "version": env!("CARGO_PKG_VERSION") }),
            ),
            ("clientCapabilities", capabilities),
        ] {
            meta.insert(format!("io.modelcontextprotocol/{name}"), value);
        }
    }
    params
}

/// What the refusal of a handshake says about the revision its server speaks.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Sign {
    /// It names this one among those it speaks.
    Certain,
    /// It uses what only this revision has, or mentions it.
    Likely,
    /// Nothing.
    None,
}

/// Reads the refusal of a handshake.
pub(super) fn sign(refusal: &RpcError) -> Sign {
    let data = refusal.data.as_ref();
    if let Some(spoken) = data
        .and_then(|data| data.get("supported"))
        .and_then(Value::as_array)
    {
        return if spoken.iter().any(|spoken| spoken == STATELESS_VERSION) {
            Sign::Certain
        } else {
            Sign::None
        };
    }
    let mentions = |text: &str| text.contains(STATELESS_VERSION);
    if (UNSUPPORTED_REVISION..=HEADER_MISMATCH).contains(&refusal.code)
        || mentions(&refusal.message)
        || data.is_some_and(|data| mentions(&data.to_string()))
    {
        Sign::Likely
    } else {
        Sign::None
    }
}

/// Whether the refusal of a handshake is about the server and not about the
/// request: every error but those for a request that cannot be read or served.
pub(super) fn is_about_itself(refusal: &RpcError) -> bool {
    const REQUEST: std::ops::RangeInclusive<i64> = -32602..=-32600;
    !REQUEST.contains(&refusal.code)
        && !(UNSUPPORTED_REVISION..=HEADER_MISMATCH).contains(&refusal.code)
}

/// Whether what a server says of itself includes this revision.
pub(super) fn is_spoken(discovered: &Value) -> bool {
    discovered
        .get("supportedVersions")
        .and_then(Value::as_array)
        .is_some_and(|spoken| spoken.iter().any(|spoken| spoken == STATELESS_VERSION))
}

/// Whether a refusal says that the request was turned away unread, so sending it
/// again once its cause is gone cannot run a tool twice.
pub(super) fn turned_away(refusal: &RpcError) -> bool {
    matches!(refusal.code, HEADER_MISMATCH | UNSUPPORTED_REVISION)
}

/// Answers the questions of a server that needs something before it goes on, each
/// under the key it was asked by. The first that cannot be answered is the error.
pub(super) fn answers(
    asked: &Value,
    answer: impl Fn(&str) -> Option<Value>,
) -> Result<Map<String, Value>, String> {
    asked
        .as_object()
        .into_iter()
        .flatten()
        .map(|(key, question)| {
            let method = super::progress::field(question, "method");
            answer(method)
                .map(|answer| (key.clone(), answer))
                .ok_or_else(|| super::progress::clean(method))
        })
        .collect()
}

/// The parameters a tool wants repeated in headers.
///
/// # Errors
///
/// Returns why when a mark is one the protocol does not allow. Such a tool must
/// not be offered: it could not be called in a way its server accepts.
pub(super) fn mirrored(schema: &Value) -> Result<Vec<Mirrored>, &'static str> {
    let mut found = Vec::new();
    find_marks(schema, Some(&[]), &mut found)?;
    Ok(found)
}

/// Looks through a schema for marks. `path` leads from the arguments to what the
/// schema describes, and is `None` where no fixed way leads.
fn find_marks(
    schema: &Value,
    path: Option<&[String]>,
    found: &mut Vec<Mirrored>,
) -> Result<(), &'static str> {
    if let Some(list) = schema.as_array() {
        return list
            .iter()
            .try_for_each(|schema| find_marks(schema, None, found));
    }
    let Some(object) = schema.as_object() else {
        return Ok(());
    };
    if let Some(mark) = object.get(MARK) {
        let name = mark.as_str().unwrap_or_default();
        let token = |byte: u8| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte);
        if name.is_empty() || !name.bytes().all(token) {
            return Err("it asks for a header whose name is not valid");
        }
        let path = path
            .filter(|path| !path.is_empty())
            .ok_or("it asks for a header from a place that is no parameter")?;
        let kinds = object.get("type").cloned().unwrap_or_default();
        let kinds = kinds.as_array().cloned().unwrap_or_else(|| vec![kinds]);
        let plain = |kind: &Value| {
            matches!(
                kind.as_str(),
                Some("string" | "integer" | "boolean" | "null")
            )
        };
        if !kinds.iter().all(plain) {
            return Err(
                "it asks for a header from a parameter that is no text, integer or boolean",
            );
        }
        let header = format!("mcp-param-{}", name.to_ascii_lowercase());
        if found.iter().any(|(known, _)| *known == header) {
            return Err("it asks for the same header twice");
        }
        found.push((header, path.to_vec()));
    }
    for (key, value) in object {
        match key.as_str() {
            // Data, in which the mark would be a word like any other.
            MARK | "default" | "const" | "enum" | "examples" => {}
            // Names of the server's choice, each with a schema.
            "properties" | "patternProperties" | "$defs" | "definitions" | "dependentSchemas" => {
                for (name, schema) in value.as_object().into_iter().flatten() {
                    let below = path.filter(|_| key == "properties").map(|path| {
                        let mut below = path.to_vec();
                        below.push(name.clone());
                        below
                    });
                    find_marks(schema, below.as_deref(), found)?;
                }
            }
            _ => find_marks(value, None, found)?,
        }
    }
    Ok(())
}

/// The headers that repeat a part of one request.
pub(super) fn headers(
    method: &str,
    params: &Value,
    mirrored: &BTreeMap<String, Vec<Mirrored>>,
) -> Vec<(String, String)> {
    let mut headers = vec![("mcp-method".to_owned(), method.to_owned())];
    let name = match method {
        "tools/call" => "name",
        "tasks/get" | "tasks/update" | "tasks/cancel" => "taskId",
        _ => return headers,
    };
    let name = super::progress::field(params, name);
    headers.push(("mcp-name".to_owned(), header_value(name)));
    let marks = mirrored.get(name).filter(|_| method == "tools/call");
    for (header, path) in marks.into_iter().flatten() {
        let argument = path.iter().try_fold(
            params.get("arguments").unwrap_or(&Value::Null),
            |at, key| at.get(key),
        );
        let text = match argument {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Bool(value)) => value.to_string(),
            Some(Value::Number(number)) => number.to_string(),
            _ => continue,
        };
        headers.push((header.clone(), header_value(&text)));
    }
    headers
}

/// A text as the value of a header: as it is where a header can hold it, and
/// otherwise in base64, marked as that.
fn header_value(text: &str) -> String {
    let holds = |byte: u8| matches!(byte, b'\t' | b' '..=b'~');
    if text.bytes().all(holds)
        && text.trim() == text
        && !(text.starts_with("=?base64?") && text.ends_with("?="))
    {
        return text.to_owned();
    }
    format!("=?base64?{}?=", base64(text.as_bytes(), *b"+/", true))
}

/// Encodes bytes in base64 whose last two digits are `last`, filled up with `=`
/// when `padded`.
pub(super) fn base64(bytes: &[u8], last: [u8; 2], padded: bool) -> String {
    const DIGITS: &[u8; 62] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let digit = |sextet: u8| {
        let sextet = usize::from(sextet & 63);
        let digit = DIGITS.iter().chain(&last).nth(sextet);
        char::from(digit.copied().unwrap_or(b'='))
    };
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let [a, b, c] = [0, 1, 2].map(|at| chunk.get(at).copied().unwrap_or(0));
        let digits = [a >> 2, (a << 4) | (b >> 4), (b << 2) | (c >> 6), c];
        for (at, sextet) in digits.into_iter().enumerate() {
            if at <= chunk.len() {
                out.push(digit(sextet));
            } else if padded {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refusal(code: i64, message: &str, data: Value) -> RpcError {
        RpcError {
            code,
            message: message.to_owned(),
            data: (!data.is_null()).then_some(data),
        }
    }

    #[test]
    fn a_request_says_its_revision_its_sender_and_what_that_can_do() {
        let params = json!({ "name": "a", "_meta": { "progressToken": 7 } });
        let stamped = stamp(Some(&params), true);
        assert_eq!(stamped["name"], "a");
        assert_eq!(
            stamped["_meta"],
            json!({
                "progressToken": 7,
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientInfo": {
                    "name": "rune", "version": env!("CARGO_PKG_VERSION")
                },
                "io.modelcontextprotocol/clientCapabilities": {
                    "extensions": { "io.modelcontextprotocol/tasks": {} }, "roots": {}
                },
            })
        );
        let remote = stamp(None, false);
        assert_eq!(
            remote["_meta"]["io.modelcontextprotocol/clientCapabilities"],
            json!({ "extensions": { "io.modelcontextprotocol/tasks": {} } })
        );
    }

    #[test]
    fn only_what_this_revision_brought_is_a_sign_of_it() {
        let both = json!({ "supported": ["2026-07-28", "2025-11-25"] });
        let old = json!({ "supported": ["2025-06-18"], "requested": "2025-11-25" });
        for (refused, expected) in [
            (refusal(-32022, "no", both.clone()), Sign::Certain),
            (refusal(-32602, "no", both), Sign::Certain),
            (refusal(-32022, "no", json!(null)), Sign::Likely),
            (
                refusal(-32020, "a header is missing", json!(null)),
                Sign::Likely,
            ),
            (
                refusal(-32601, "this server speaks 2026-07-28", json!(null)),
                Sign::Likely,
            ),
            (
                refusal(-32600, "no", json!({ "speaks": "2026-07-28" })),
                Sign::Likely,
            ),
            // It says what it speaks, and this is not among it.
            (refusal(-32602, "no", old.clone()), Sign::None),
            (refusal(-32022, "no", old), Sign::None),
            (refusal(-32601, "no such method", json!(null)), Sign::None),
            (refusal(-32001, "expired", json!(null)), Sign::None),
        ] {
            assert_eq!(sign(&refused), expected, "{refused:?}");
        }
    }

    #[test]
    fn text_a_header_cannot_hold_is_encoded() {
        // The examples of the specification.
        for (text, header) in [
            ("us-west1", "us-west1"),
            (" padded ", "=?base64?IHBhZGRlZCA=?="),
            ("line1\nline2", "=?base64?bGluZTEKbGluZTI=?="),
            ("=?base64?literal?=", "=?base64?PT9iYXNlNjQ/bGl0ZXJhbD89?="),
            ("Hello, \u{4e16}\u{754c}", "=?base64?SGVsbG8sIOS4lueVjA==?="),
            ("a b\tc", "a b\tc"),
            ("a\r\nx-other: 1", "=?base64?YQ0KeC1vdGhlcjogMQ==?="),
        ] {
            assert_eq!(header_value(text), header);
        }
    }

    #[test]
    fn marked_parameters_are_found_and_their_values_repeated() {
        let schema = json!({
            "type": "object",
            "properties": {
                "region": { "type": "string", "x-mcp-header": "Region" },
                "deep": { "type": "object", "properties": {
                    "count": { "type": "integer", "x-mcp-header": "Count" },
                    "sure": { "type": ["boolean", "null"], "x-mcp-header": "Sure" }
                } },
                // A parameter of that name, and data that reads like a mark.
                "x-mcp-header": { "type": "string", "default": { "x-mcp-header": "" } }
            }
        });
        let marks = BTreeMap::from([("run".to_owned(), mirrored(&schema).expect("valid"))]);
        let call = |arguments: Value| {
            let params = json!({ "name": "run", "arguments": arguments });
            headers("tools/call", &params, &marks)
                .into_iter()
                .map(|(name, value)| format!("{name}: {value}"))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            call(json!({ "region": "eu", "deep": { "count": -7, "sure": true } })),
            [
                "mcp-method: tools/call",
                "mcp-name: run",
                "mcp-param-region: eu",
                "mcp-param-count: -7",
                "mcp-param-sure: true"
            ]
        );
        // What is not given, or null, has no header.
        assert_eq!(
            call(json!({ "deep": { "sure": null } })),
            ["mcp-method: tools/call", "mcp-name: run"]
        );
        assert_eq!(
            headers("tasks/get", &json!({ "taskId": "run" }), &marks),
            [
                ("mcp-method".to_owned(), "tasks/get".to_owned()),
                ("mcp-name".to_owned(), "run".to_owned())
            ]
        );
        assert_eq!(headers("tools/list", &json!({}), &marks).len(), 1);
    }

    #[test]
    fn a_mark_the_protocol_does_not_allow_is_refused() {
        let marked = |kind: Value, name: Value| json!({ "type": kind, "x-mcp-header": name });
        let good = || marked(json!("string"), json!("A"));
        for schema in [
            json!({ "properties": { "a": marked(json!("string"), json!("")) } }),
            json!({ "properties": { "a": marked(json!("string"), json!(7)) } }),
            json!({ "properties": { "a": marked(json!("string"), json!("a b")) } }),
            json!({ "properties": { "a": marked(json!("string"), json!("a\r\nb")) } }),
            json!({ "properties": { "a": marked(json!("number"), json!("A")) } }),
            json!({ "properties": { "a": { "x-mcp-header": "A" } } }),
            json!({ "properties": { "a": good(), "b": marked(json!("string"), json!("a")) } }),
            json!({ "properties": { "a": { "type": "array", "items": good() } } }),
            json!({ "properties": { "a": { "anyOf": [good()] } } }),
            json!({ "$defs": { "a": good() }, "properties": { "a": { "$ref": "#/$defs/a" } } }),
            json!({ "type": "object", "x-mcp-header": "A" }),
        ] {
            assert!(mirrored(&schema).is_err(), "{schema}");
        }
    }

    #[test]
    fn a_question_that_cannot_be_answered_is_named() {
        let known = |method: &str| (method == "roots/list").then(|| json!({ "roots": [] }));
        let asked = json!({ "a": { "method": "roots/list" } });
        assert_eq!(
            Value::Object(answers(&asked, known).expect("answered")),
            json!({ "a": { "roots": [] } })
        );
        let asked = json!({ "a": { "method": "elicitation/\u{202e}create\n" } });
        assert_eq!(answers(&asked, known), Err("elicitation/create".to_owned()));
        assert!(
            answers(&Value::Null, known)
                .expect("nothing asked")
                .is_empty()
        );
    }
}

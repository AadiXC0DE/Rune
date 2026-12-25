//! JSON-RPC 2.0 framing for MCP.
//!
//! Every message is one line of compact JSON. The line cap is what keeps a
//! server from making the client hold an unbounded buffer, and it is enforced
//! while reading rather than after: a frame that exceeds the cap cannot be
//! recovered, because the newline that ends it has already been skipped, so the
//! reader refuses it and the caller discards the connection.

use std::io::BufRead;

use serde_json::{Value, json};

use rune_core::error::{ErrorCode, Result, RuneError};

use super::stateless;

/// Largest accepted frame, in bytes.
///
/// Sized for a tool call whose result carries a large document. A frame past
/// this is a server defect or an attack, and either way the client refuses it
/// instead of buffering it.
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// Revision requested at initialization. Every server answers with the revision
/// it will speak, and the answer is what this client accepts.
pub const DEFAULT_VERSION: &str = "2025-11-25";

/// The revision without a handshake: each request stands alone and says which
/// revision it is written in. It is spoken with servers that refuse a handshake.
pub const STATELESS_VERSION: &str = "2026-07-28";

/// Revisions this client agrees on in a handshake, newest first.
///
/// A server that selects anything outside this ladder is refused: proceeding on
/// an unknown revision would mean guessing at a wire shape, and a wire shape is
/// exactly what must not be guessed.
pub const SUPPORTED_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// Returns true when a revision is one this client agrees on in a handshake.
#[must_use]
pub fn is_supported(version: &str) -> bool {
    SUPPORTED_VERSIONS.contains(&version)
}

/// Renders a request frame, with its trailing newline.
#[must_use]
pub fn request(id: u64, method: &str, params: Option<&Value>) -> String {
    let mut frame = json!({ "jsonrpc": "2.0", "id": id, "method": method });
    if let Some(params) = params
        && let Some(object) = frame.as_object_mut()
    {
        object.insert("params".to_owned(), params.clone());
    }
    let mut text = frame.to_string();
    text.push('\n');
    text
}

/// Renders a notification frame, with its trailing newline.
#[must_use]
pub fn notification(method: &str, params: Option<&Value>) -> String {
    let mut frame = json!({ "jsonrpc": "2.0", "method": method });
    if let Some(params) = params
        && let Some(object) = frame.as_object_mut()
    {
        object.insert("params".to_owned(), params.clone());
    }
    let mut text = frame.to_string();
    text.push('\n');
    text
}

/// A failure reported by the server inside a response.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RpcError {
    /// JSON-RPC error code.
    pub code: i64,
    /// Message the server supplied.
    pub message: String,
    /// Optional structured detail.
    pub data: Option<Value>,
}

impl RpcError {
    /// Converts the failure into the workspace error type.
    ///
    /// The codes that mean something specific get their own mapping; anything
    /// else is a rejected request, which is what an application-level refusal
    /// amounts to.
    #[must_use]
    pub fn to_rune(&self) -> RuneError {
        let code = match self.code {
            -32601 => ErrorCode::Unsupported,
            -32602 => ErrorCode::InvalidField,
            stateless::MISSING_CAPABILITY => ErrorCode::Unsupported,
            stateless::UNSUPPORTED_REVISION => ErrorCode::UnsupportedVersion,
            _ => ErrorCode::RequestRejected,
        };
        let mut error = RuneError::new(code, self.message.clone());
        if let Some(spoken) = self.data.as_ref().and_then(|data| data.get("supported"))
            && code == ErrorCode::UnsupportedVersion
        {
            error = error.with_observed(spoken.to_string());
        }
        if let Some(text) = self.data.as_ref().and_then(Value::as_str)
            && !text.is_empty()
        {
            error = error.with_observed(text.to_owned());
        }
        error
    }
}

/// An incoming frame, reduced to the part this client acts on.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Incoming {
    /// A response to a request this client sent.
    Response {
        /// Identifier copied from the request.
        id: u64,
        /// Result, or the failure the server reported.
        outcome: std::result::Result<Value, RpcError>,
    },
    /// A request from the server, which must be answered: the server waits
    /// for the reply, and some wait before finishing the client's own call.
    Request {
        /// Identifier to answer with, a number or a string, kept as sent.
        id: Value,
        /// What the server asked for.
        method: String,
    },
    /// A report on a request that is still running, which needs no reply.
    Progress(Value),
    /// A frame that needs no reply from this client: a notification.
    Ignored,
}

/// Notification that a request is getting on.
const PROGRESS: &str = "notifications/progress";

/// JSON-RPC code for a method the receiver does not offer.
pub const METHOD_NOT_FOUND: i64 = -32601;

/// The answer to a server request: a result, or a code and a message.
///
/// `ping` is answered with an empty result and `roots/list` with
/// `directory`, the one the server was started in: the client's own when it is
/// `None`. Anything else was not advertised and is refused as an unknown method,
/// so the server stops waiting instead of hanging the call it interrupted.
pub fn answer(
    method: &str,
    directory: Option<&std::path::Path>,
) -> std::result::Result<Value, (i64, String)> {
    match method {
        "ping" => Ok(serde_json::json!({})),
        "roots/list" => {
            let roots = directory
                .map(std::path::Path::to_owned)
                .or_else(|| std::env::current_dir().ok())
                .map(|directory| {
                    let name = directory
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    vec![serde_json::json!({ "uri": file_uri(&directory), "name": name })]
                })
                .unwrap_or_default();
            Ok(serde_json::json!({ "roots": roots }))
        }
        other => Err((
            METHOD_NOT_FOUND,
            format!("this client does not offer `{other}`"),
        )),
    }
}

/// A `file://` URI for a local directory, with the characters a URI cannot
/// hold percent-encoded.
fn file_uri(path: &std::path::Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    let mut encoded = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            ' ' => encoded.push_str("%20"),
            '%' => encoded.push_str("%25"),
            '#' => encoded.push_str("%23"),
            '?' => encoded.push_str("%3F"),
            other => encoded.push(other),
        }
    }
    if encoded.starts_with('/') {
        format!("file://{encoded}")
    } else {
        format!("file:///{encoded}")
    }
}

/// Renders the reply to a server request, with its trailing newline.
#[must_use]
pub fn reply(id: &Value, answer: std::result::Result<Value, (i64, String)>) -> String {
    let frame = match answer {
        Ok(result) => serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err((code, message)) => serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message },
        }),
    };
    let mut text = frame.to_string();
    text.push('\n');
    text
}

/// Whether a line is meant as a protocol message, well formed or not.
///
/// Servers also print ordinary text on the stream the protocol uses: a start
/// banner, a log line, sometimes as JSON. Those lines are nobody's message,
/// while a message that is wrong is a fault worth reporting.
#[must_use]
pub fn is_message(text: &str) -> bool {
    let Ok(Value::Object(object)) = serde_json::from_str(text) else {
        return false;
    };
    let names = |field: &str| object.contains_key(field);
    names("jsonrpc") || names("id") && (names("result") || names("error") || names("method"))
}

/// Parses one frame.
pub fn parse_incoming(text: &str) -> Result<Incoming> {
    let value: Value = serde_json::from_str(text).map_err(|err| {
        RuneError::new(
            ErrorCode::ProtocolViolation,
            format!("a frame is not JSON: {err}"),
        )
    })?;
    let object = value.as_object().ok_or_else(|| {
        RuneError::new(ErrorCode::ProtocolViolation, "a frame is not a JSON object")
    })?;
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(RuneError::new(
            ErrorCode::ProtocolViolation,
            "a frame does not declare JSON-RPC 2.0",
        ));
    }
    // A frame naming a method is a request or a notification, never a
    // response, whatever its identifier looks like.
    if let Some(method) = object.get("method").and_then(Value::as_str) {
        return Ok(match object.get("id") {
            Some(id) if !id.is_null() => Incoming::Request {
                id: id.clone(),
                method: method.to_owned(),
            },
            _ if method == PROGRESS => {
                Incoming::Progress(object.get("params").cloned().unwrap_or_default())
            }
            _ => Incoming::Ignored,
        });
    }
    let Some(id) = object.get("id").and_then(number) else {
        return Ok(Incoming::Ignored);
    };
    if let Some(error) = object.get("error") {
        return Ok(Incoming::Response {
            id,
            outcome: Err(rpc_error(error)),
        });
    }
    let Some(result) = object.get("result") else {
        return Err(RuneError::new(
            ErrorCode::ProtocolViolation,
            format!("the response to `{id}` carries neither a result nor an error"),
        ));
    };
    Ok(Incoming::Response {
        id,
        outcome: Ok(result.clone()),
    })
}

/// A number this client gave out, as it comes back. Some servers keep every
/// identifier as text, and `"3"` is no other request than `3`.
fn number(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

/// Whether a line is a message of the protocol that was written wrongly: no JSON, and
/// with the word every message has.
///
/// A server that prints its own objects for a log is not meant.
#[must_use]
pub fn is_broken_message(text: &str) -> bool {
    let begun = text.trim_start().starts_with('{') && text.contains("jsonrpc");
    begun && serde_json::from_str::<serde::de::IgnoredAny>(text).is_err()
}

/// Reads the error object of a response.
pub(super) fn rpc_error(error: &Value) -> RpcError {
    RpcError {
        code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
        message: error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("the server reported an error without a message")
            .to_owned(),
        data: error.get("data").cloned(),
    }
}

/// The failure in the body of a refused HTTP request, which may name no request.
#[cfg_attr(target_family = "wasm", allow(dead_code))]
pub(super) fn refusal(body: &str) -> Option<RpcError> {
    let body: Value = serde_json::from_str(body).ok()?;
    body.get("jsonrpc")?;
    body.get("error").map(rpc_error)
}

/// Reads one frame, returning `None` at a clean end of input.
///
/// Blank lines are skipped: a server that separates frames with an empty line
/// is still speaking a legal stream, and the empty line carries no message.
/// Input that ends inside a frame is an error rather than a frame, because a
/// truncated message would otherwise be read as a complete one.
pub fn read_frame<R: BufRead>(reader: &mut R, cap: usize) -> Result<Option<String>> {
    read_line(reader, cap)?
        .map(|bytes| decode(&bytes))
        .transpose()
}

/// Reads one line as [`read_frame`] does, whatever its bytes are, so a caller
/// can pass over one that is not text and read on.
pub fn read_line<R: BufRead>(reader: &mut R, cap: usize) -> Result<Option<Vec<u8>>> {
    loop {
        let mut buffer: Vec<u8> = Vec::new();
        loop {
            let available = match reader.fill_buf() {
                Ok(available) => available,
                // A signal came while it waited; nothing was read.
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(frame_io_error(err)),
            };
            if available.is_empty() {
                if buffer.is_empty() {
                    return Ok(None);
                }
                return Err(RuneError::new(
                    ErrorCode::IncompleteStream,
                    "the server closed its output inside a frame",
                ));
            }
            let (chunk, consumed, terminated) =
                match available.iter().position(|byte| *byte == b'\n') {
                    Some(index) => (&available[..index], index.saturating_add(1), true),
                    None => (available, available.len(), false),
                };
            if buffer.len().saturating_add(chunk.len()) > cap {
                let observed = buffer.len().saturating_add(chunk.len());
                reader.consume(consumed);
                return Err(RuneError::too_large("frame", observed, cap).with_hint(
                    "the server sent one message larger than the frame cap; a stream cannot be resynchronised after it",
                ));
            }
            buffer.extend_from_slice(chunk);
            reader.consume(consumed);
            if terminated {
                break;
            }
        }
        if buffer.is_empty() {
            continue;
        }
        return Ok(Some(buffer));
    }
}

/// Decodes one frame as UTF-8 text.
fn decode(bytes: &[u8]) -> Result<String> {
    std::str::from_utf8(bytes)
        .map(str::to_owned)
        .map_err(|err| {
            RuneError::new(
                ErrorCode::ProtocolViolation,
                format!("a frame is not valid UTF-8: {err}"),
            )
        })
}

/// Maps a read failure onto the taxonomy.
fn frame_io_error(err: std::io::Error) -> RuneError {
    if err.kind() == std::io::ErrorKind::InvalidData {
        return RuneError::new(ErrorCode::ProtocolViolation, err.to_string());
    }
    RuneError::from(err)
}

/// Extracts the response to `id` from a body.
///
/// A streamable HTTP reply is either one JSON document or a short event stream
/// whose payloads are the equivalent frames, so both shapes are accepted.
pub fn response_from_body(body: &str, id: u64) -> Result<Value> {
    outcome_from_body(body, id)?.map_err(|error| error.to_rune())
}

/// What [`response_from_body`] returns, with the server's failure as it came.
pub(super) fn outcome_from_body(
    body: &str,
    id: u64,
) -> Result<std::result::Result<Value, RpcError>> {
    if let Ok(value) = serde_json::from_str::<Value>(body)
        && let Some(object) = value.as_object()
        && object.contains_key("jsonrpc")
    {
        return match parse_incoming(body)? {
            Incoming::Response { id: got, outcome } if got == id => Ok(outcome),
            _ => Err(unmatched(id)),
        };
    }
    for line in body.lines() {
        let Some(payload) = data_line(line) else {
            continue;
        };
        let Ok(Incoming::Response { id: got, outcome }) = parse_incoming(payload) else {
            continue;
        };
        if got == id {
            return Ok(outcome);
        }
    }
    Err(unmatched(id))
}

/// Returns the payload of an event stream data line.
pub(super) fn data_line(line: &str) -> Option<&str> {
    let line = line.trim_end_matches('\r');
    let payload = line
        .strip_prefix("data:")
        .or_else(|| line.strip_prefix("data :"))?
        .trim();
    (!payload.is_empty()).then_some(payload)
}

/// The error used when a reply carries no response to the request sent.
pub(super) fn unmatched(id: u64) -> RuneError {
    RuneError::new(
        ErrorCode::ProtocolViolation,
        format!("the reply carries no response to request {id}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_naming_a_method_is_a_request_whatever_its_id() {
        for (frame, id) in [
            (
                r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#,
                serde_json::json!(7),
            ),
            (
                r#"{"jsonrpc":"2.0","id":"r1","method":"roots/list"}"#,
                serde_json::json!("r1"),
            ),
        ] {
            let Incoming::Request { id: got, method } = parse_incoming(frame).expect("parsed")
            else {
                panic!("{frame} is a request");
            };
            assert_eq!(got, id);
            assert!(!method.is_empty());
        }
        let notification = r#"{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}"#;
        assert_eq!(
            parse_incoming(notification).expect("parsed"),
            Incoming::Ignored
        );
    }

    #[test]
    fn server_requests_get_a_result_or_method_not_found() {
        assert_eq!(answer("ping", None), Ok(serde_json::json!({})));
        let roots = answer("roots/list", None).expect("roots");
        let uri = roots["roots"][0]["uri"].as_str().expect("uri");
        assert!(uri.starts_with("file:///"), "{uri}");
        assert!(!uri.contains('\\') && !uri.contains(' '), "{uri}");
        let (code, _) = answer("sampling/createMessage", None).expect_err("not offered");
        assert_eq!(code, METHOD_NOT_FOUND);
        let encoded: Value =
            serde_json::from_str(&reply(&serde_json::json!("x"), answer("nope", None)))
                .expect("json");
        assert_eq!(encoded["id"], "x");
        assert_eq!(encoded["error"]["code"], METHOD_NOT_FOUND);
    }
    use rune_core::error::ErrorCode;
    use std::io::Cursor;

    /// Input whose every other read is broken off by a signal.
    struct Signalled(Cursor<Vec<u8>>, bool);

    impl std::io::Read for Signalled {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.1 = !self.1;
            if self.1 {
                return Err(std::io::ErrorKind::Interrupted.into());
            }
            let most = buf.len().min(4);
            self.0.read(&mut buf[..most])
        }
    }

    #[test]
    fn a_read_a_signal_breaks_off_is_repeated() {
        let input = Signalled(Cursor::new(b"{}\n{}\n".to_vec()), false);
        let mut reader = std::io::BufReader::new(input);
        for _ in 0..2 {
            let frame = read_frame(&mut reader, MAX_FRAME_BYTES).expect("read");
            assert_eq!(frame.as_deref(), Some("{}"));
        }
        assert_eq!(read_frame(&mut reader, MAX_FRAME_BYTES).expect("end"), None);
    }

    fn frames(text: &str, cap: usize) -> Vec<Result<Option<String>>> {
        let mut reader = Cursor::new(text.as_bytes().to_vec());
        let mut out = Vec::new();
        loop {
            let next = read_frame(&mut reader, cap);
            let done = matches!(next, Ok(None));
            out.push(next);
            if done || out.last().is_some_and(std::result::Result::is_err) {
                break;
            }
        }
        out
    }

    #[test]
    fn a_request_frame_carries_the_jsonrpc_version_and_id() {
        let frame = request(
            7,
            "initialize",
            Some(&json!({ "protocolVersion": DEFAULT_VERSION })),
        );
        assert!(frame.ends_with('\n'));
        let value: Value = serde_json::from_str(&frame).expect("parsed");
        assert_eq!(value["jsonrpc"], "2.0");
        assert_eq!(value["id"], 7);
        assert_eq!(value["method"], "initialize");
        assert_eq!(value["params"]["protocolVersion"], DEFAULT_VERSION);
    }

    #[test]
    fn a_request_without_params_omits_them() {
        let value: Value = serde_json::from_str(&request(1, "tools/list", None)).expect("parsed");
        assert!(value.get("params").is_none());
    }

    #[test]
    fn a_notification_frame_carries_no_id() {
        let value: Value =
            serde_json::from_str(&notification("notifications/initialized", None)).expect("parsed");
        assert!(value.get("id").is_none());
        assert_eq!(value["method"], "notifications/initialized");
    }

    #[test]
    fn the_default_version_is_the_newest_supported_one() {
        assert_eq!(SUPPORTED_VERSIONS[0], DEFAULT_VERSION);
        assert!(is_supported("2024-11-05"));
        assert!(!is_supported(STATELESS_VERSION));
    }

    #[test]
    fn frames_are_read_one_line_at_a_time() {
        let read = frames("{\"a\":1}\n{\"b\":2}\n", MAX_FRAME_BYTES);
        assert_eq!(read.len(), 3);
        assert_eq!(
            read[0].as_ref().expect("frame").as_deref(),
            Some("{\"a\":1}")
        );
        assert_eq!(
            read[1].as_ref().expect("frame").as_deref(),
            Some("{\"b\":2}")
        );
        assert!(matches!(read[2], Ok(None)));
    }

    #[test]
    fn a_trailing_line_without_a_newline_is_incomplete_rather_than_a_frame() {
        let mut reader = Cursor::new(b"{\"half\":true".to_vec());
        let error = read_frame(&mut reader, MAX_FRAME_BYTES).expect_err("refused");
        assert_eq!(error.code(), ErrorCode::IncompleteStream);
    }

    #[test]
    fn blank_lines_are_skipped() {
        let read = frames("\n\n{\"a\":1}\n", MAX_FRAME_BYTES);
        assert_eq!(
            read[0].as_ref().expect("frame").as_deref(),
            Some("{\"a\":1}")
        );
    }

    #[test]
    fn a_frame_over_the_cap_is_refused() {
        let text = format!("{}\n", "a".repeat(64));
        let error = frames(&text, 32)
            .into_iter()
            .find_map(std::result::Result::err)
            .expect("refused");
        assert_eq!(error.code(), ErrorCode::TooLarge);
        assert_eq!(error.field(), Some("frame"));
    }

    #[test]
    fn a_frame_of_exactly_the_cap_is_accepted() {
        let body = "a".repeat(32);
        let mut reader = Cursor::new(format!("{body}\n").into_bytes());
        let frame = read_frame(&mut reader, 32).expect("read").expect("frame");
        assert_eq!(frame.len(), 32);
    }

    #[test]
    fn a_frame_that_is_not_utf8_is_refused() {
        let mut reader = Cursor::new(vec![0xff, 0xfe, b'\n']);
        let error = read_frame(&mut reader, MAX_FRAME_BYTES).expect_err("refused");
        assert_eq!(error.code(), ErrorCode::ProtocolViolation);
    }

    #[test]
    fn a_line_that_is_nobodys_message_is_told_from_a_broken_message() {
        for stray in [
            "Server listening",
            "42",
            "[1]",
            r#"{"level":"info","message":"ready"}"#,
        ] {
            assert!(!is_message(stray), "{stray}");
        }
        for message in [
            r#"{"jsonrpc":"1.0","id":3}"#,
            r#"{"id":3,"result":{}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/progress"}"#,
        ] {
            assert!(is_message(message), "{message}");
        }
    }

    #[test]
    fn a_result_response_is_decoded() {
        let text = r#"{"jsonrpc":"2.0","id":3,"result":{"tools":[]}}"#;
        let Incoming::Response { id, outcome } = parse_incoming(text).expect("parsed") else {
            panic!("expected a response");
        };
        assert_eq!(id, 3);
        assert_eq!(outcome.expect("result")["tools"], json!([]));
    }

    #[test]
    fn an_error_response_carries_the_server_code_and_message() {
        let text = r#"{"jsonrpc":"2.0","id":3,"error":{"code":-32601,"message":"no such method"}}"#;
        let Incoming::Response { outcome, .. } = parse_incoming(text).expect("parsed") else {
            panic!("expected a response");
        };
        let error = outcome.expect_err("error");
        assert_eq!(error.code, -32601);
        assert_eq!(error.to_rune().code(), ErrorCode::Unsupported);
        assert_eq!(error.to_rune().message(), "no such method");
    }

    #[test]
    fn a_notification_is_ignored() {
        let text = r#"{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}"#;
        assert_eq!(parse_incoming(text).expect("parsed"), Incoming::Ignored);
        let text = r#"{"jsonrpc":"2.0","method":"notifications/progress","params":{"progress":1}}"#;
        assert_eq!(
            parse_incoming(text).expect("parsed"),
            Incoming::Progress(json!({ "progress": 1 }))
        );
    }

    #[test]
    fn a_frame_without_the_version_is_refused() {
        let text = r#"{"id":1,"result":{}}"#;
        assert_eq!(
            parse_incoming(text).expect_err("refused").code(),
            ErrorCode::ProtocolViolation
        );
    }

    #[test]
    fn a_response_with_neither_result_nor_error_is_refused() {
        let text = r#"{"jsonrpc":"2.0","id":1}"#;
        assert_eq!(
            parse_incoming(text).expect_err("refused").code(),
            ErrorCode::ProtocolViolation
        );
    }

    #[test]
    fn a_reply_body_is_accepted_as_one_document() {
        let body = r#"{"jsonrpc":"2.0","id":2,"result":{"ok":true}}"#;
        assert_eq!(
            response_from_body(body, 2).expect("parsed")["ok"],
            json!(true)
        );
    }

    #[test]
    fn a_reply_body_is_accepted_as_an_event_stream() {
        let body = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\ndata: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"ok\":true}}\n\n";
        assert_eq!(
            response_from_body(body, 2).expect("parsed")["ok"],
            json!(true)
        );
    }

    #[test]
    fn a_broken_message_is_told_from_a_log_line() {
        for broken in [
            r#"{"jsonrpc":"2.0","id":1,"#,
            "{'jsonrpc': '2.0'}",
            r#" {"jsonrpc":"2.0","id":1,"result":{"a":NaN}}"#,
        ] {
            assert!(is_broken_message(broken), "{broken}");
        }
        for log in [
            "listening",
            "[info] {x}",
            "{",
            "{deploy step 1}",
            r#"{"a":NaN}"#,
            "{ level: 'info' }",
            "{'level': 'info'}",
            r#"{"a":1}"#,
        ] {
            assert!(!is_broken_message(log), "{log}");
        }
    }

    #[test]
    fn a_reply_without_the_requested_id_is_refused() {
        let body = r#"{"jsonrpc":"2.0","id":9,"result":{}}"#;
        assert_eq!(
            response_from_body(body, 2).expect_err("refused").code(),
            ErrorCode::ProtocolViolation
        );
    }
}

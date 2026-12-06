//! Tools a client defines for a session and runs itself.
//!
//! A client lists them under `_meta.rune.tools` when it opens a session. The
//! model sees them beside the built-in tools, and a call is sent back to the
//! client as the request `_rune/tool/call`, whose answer becomes the result.

use rune_tools::ToolOutput;
use serde_json::Value;

use crate::jsonrpc::RpcError;
use crate::session::HostTool;

/// Most tools one session may define.
pub const MAX_HOST_TOOLS: usize = 64;

/// Longest description accepted, in bytes.
const MAX_DESCRIPTION_BYTES: usize = 4096;

/// Longest schema accepted, in bytes of compact JSON.
const MAX_SCHEMA_BYTES: usize = 16 * 1024;

/// The request a host tool call is sent as.
pub const CALL_METHOD: &str = "_rune/tool/call";

/// Reads the tools a session request defines, refusing the whole list when any
/// entry is malformed or takes a name already in use.
///
/// `reserved` holds the names the session already offers: the built-in tools
/// and the tools of its MCP servers.
pub fn parse(params: &Value, reserved: &[String]) -> Result<Vec<HostTool>, RpcError> {
    let Some(listed) = params.pointer("/_meta/rune/tools") else {
        return Ok(Vec::new());
    };
    let entries = listed
        .as_array()
        .ok_or_else(|| invalid("_meta.rune.tools must be an array"))?;
    if entries.len() > MAX_HOST_TOOLS {
        return Err(invalid(format!(
            "_meta.rune.tools lists {} tools; at most {MAX_HOST_TOOLS} are accepted",
            entries.len()
        )));
    }
    let mut tools: Vec<HostTool> = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let field = |name: &str| format!("_meta.rune.tools[{index}].{name}");
        let name = entry
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid(format!("{} must be a string", field("name"))))?;
        if !is_tool_name(name) {
            return Err(invalid(format!(
                "{} `{name}` must be 1 to 64 letters, digits, `_` or `-`",
                field("name")
            )));
        }
        if reserved.iter().any(|taken| taken == name) || tools.iter().any(|tool| tool.name == name)
        {
            return Err(invalid(format!(
                "{} `{name}` is already a tool in this session",
                field("name")
            )));
        }
        let description = entry
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| {
                invalid(format!(
                    "{} must be a non-empty string",
                    field("description")
                ))
            })?;
        if description.len() > MAX_DESCRIPTION_BYTES {
            return Err(invalid(format!(
                "{} is longer than {MAX_DESCRIPTION_BYTES} bytes",
                field("description")
            )));
        }
        let input_schema = match entry.get("inputSchema") {
            None => serde_json::json!({"type": "object", "properties": {}}),
            Some(schema) if schema.get("type").and_then(Value::as_str) == Some("object") => {
                schema.clone()
            }
            Some(_) => {
                return Err(invalid(format!(
                    "{} must be a JSON schema of type object",
                    field("inputSchema")
                )));
            }
        };
        if input_schema.to_string().len() > MAX_SCHEMA_BYTES {
            return Err(invalid(format!(
                "{} is larger than {MAX_SCHEMA_BYTES} bytes",
                field("inputSchema")
            )));
        }
        let flag = |name: &str| -> Result<bool, RpcError> {
            match entry.get(name) {
                None => Ok(false),
                Some(Value::Bool(value)) => Ok(*value),
                Some(_) => Err(invalid(format!("{} must be a boolean", field(name)))),
            }
        };
        tools.push(HostTool {
            name: name.to_owned(),
            description: description.to_owned(),
            input_schema,
            read_only: flag("readOnly")?,
            requires_approval: flag("requiresApproval")?,
        });
    }
    Ok(tools)
}

/// Returns true for a name every provider accepts for a function.
fn is_tool_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// The parameters a call is sent with.
pub fn call_params(session: &str, name: &str, arguments: &Value) -> Value {
    serde_json::json!({
        "sessionId": session,
        "name": name,
        "arguments": arguments,
    })
}

/// Turns a client's answer into the tool's result.
///
/// The answer is `{content: [{type: "text", text}...], isError}`; text parts
/// are joined with newlines. An answer in any other shape is reported to the
/// model as a failed call rather than guessed at.
pub fn output(answer: &Value) -> ToolOutput {
    let Some(parts) = answer.get("content").and_then(Value::as_array) else {
        return ToolOutput::failure(
            "the client answered without a `content` array, so the tool's result is unknown",
        );
    };
    let mut text = String::new();
    for part in parts {
        match (part.get("type").and_then(Value::as_str), part.get("text")) {
            (Some("text"), Some(Value::String(piece))) => {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(piece);
            }
            _ => {
                return ToolOutput::failure(
                    "the client answered with a content part that is not text",
                );
            }
        }
    }
    if answer.get("isError").and_then(Value::as_bool) == Some(true) {
        ToolOutput::failure(text)
    } else {
        ToolOutput::success(text)
    }
}

fn invalid(message: impl Into<String>) -> RpcError {
    RpcError::invalid_params(message.into())
        .with_data(serde_json::json!({"code": "invalid_field", "field": "_meta.rune.tools"}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tools(list: &Value) -> Result<Vec<HostTool>, RpcError> {
        parse(
            &json!({"_meta": {"rune": {"tools": list}}}),
            &["read_file".to_owned()],
        )
    }

    #[test]
    fn a_well_formed_list_is_read_with_its_flags() {
        let parsed = tools(&json!([
            {"name": "lookup_ticket", "description": "Find a ticket.", "readOnly": true,
             "inputSchema": {"type": "object", "properties": {"id": {"type": "string"}}}},
            {"name": "deploy", "description": "Deploy.", "requiresApproval": true},
        ]))
        .expect("parsed");
        assert_eq!(parsed.len(), 2);
        assert!(parsed[0].read_only && !parsed[0].requires_approval);
        assert!(!parsed[1].read_only && parsed[1].requires_approval);
        assert_eq!(
            parsed[1].input_schema,
            json!({"type": "object", "properties": {}})
        );
        assert!(parse(&json!({}), &[]).expect("none").is_empty());
    }

    #[test]
    fn a_malformed_or_clashing_entry_refuses_the_whole_list() {
        for (list, needle) in [
            (json!("x"), "must be an array"),
            (json!([{"description": "d"}]), "name"),
            (
                json!([{"name": "bad name", "description": "d"}]),
                "letters, digits",
            ),
            (
                json!([{"name": "read_file", "description": "d"}]),
                "already a tool",
            ),
            (
                json!([{"name": "a", "description": "d"}, {"name": "a", "description": "d"}]),
                "already a tool",
            ),
            (json!([{"name": "a", "description": "  "}]), "non-empty"),
            (
                json!([{"name": "a", "description": "d", "inputSchema": {"type": "string"}}]),
                "type object",
            ),
            (
                json!([{"name": "a", "description": "d", "readOnly": "yes"}]),
                "boolean",
            ),
        ] {
            let err = tools(&list).expect_err("refused");
            assert!(err.message.contains(needle), "{list}: {}", err.message);
        }
        let many: Vec<Value> = (0..=MAX_HOST_TOOLS)
            .map(|n| json!({"name": format!("t{n}"), "description": "d"}))
            .collect();
        assert!(tools(&Value::Array(many)).is_err());
    }

    #[test]
    fn an_answer_becomes_the_result() {
        let ok = output(
            &json!({"content": [{"type": "text", "text": "a"}, {"type": "text", "text": "b"}]}),
        );
        assert!(!ok.is_error);
        assert_eq!(ok.text, "a\nb");
        let failed = output(&json!({"content": [{"type": "text", "text": "no"}], "isError": true}));
        assert!(failed.is_error);
        assert_eq!(failed.text, "no");
        assert!(output(&json!({"text": "x"})).is_error);
        assert!(output(&json!({"content": [{"type": "image", "data": "x"}]})).is_error);
    }
}

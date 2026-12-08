//! Tools the page defines and runs itself.
//!
//! A page lists them in its configuration with the fields a client of the
//! session protocol uses, `name`, `description`, `inputSchema` and `readOnly`.
//! The model sees them beside the built-in tools, and a call goes to the page
//! through [`Bridge::call_tool`], whose answer becomes the result.

use std::sync::Arc;

use rune_core::error::{Result, RuneError};
use rune_tools::contract::{Activity, ExecutionContext, Tool, ToolOutput};
use serde::Deserialize;

use crate::bridge::Bridge;

/// Most tools one session may define.
pub const MAX_PAGE_TOOLS: usize = 64;

/// Longest description accepted, in bytes.
const MAX_DESCRIPTION_BYTES: usize = 4096;

/// Longest schema accepted, in bytes of compact JSON.
const MAX_SCHEMA_BYTES: usize = 16 * 1024;

/// A tool as the page describes it.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ToolDefinition {
    /// The name the model calls it by.
    pub name: String,
    /// What it does, as the model reads it.
    pub description: String,
    /// The JSON schema of its arguments; no arguments when absent.
    #[serde(default, rename = "inputSchema")]
    pub input_schema: Option<serde_json::Value>,
    /// Whether it only reads, so it may run beside other reads.
    #[serde(default, rename = "readOnly")]
    pub read_only: bool,
}

/// Checks the page's tools, refusing the whole list when any entry is
/// malformed or takes a name already in use.
///
/// `reserved` holds the names of the built-in tools.
pub fn validate(definitions: &[ToolDefinition], reserved: &[&str]) -> Result<()> {
    if definitions.len() > MAX_PAGE_TOOLS {
        return Err(RuneError::invalid_field(
            "tools",
            format!(
                "{} tools are defined; at most {MAX_PAGE_TOOLS} are accepted",
                definitions.len()
            ),
        ));
    }
    for (index, tool) in definitions.iter().enumerate() {
        let name = &tool.name;
        if !is_tool_name(name) {
            return Err(RuneError::invalid_field(
                "tools",
                format!("tools[{index}].name `{name}` must be 1 to 64 letters, digits, `_` or `-`"),
            ));
        }
        if reserved.contains(&name.as_str())
            || definitions[..index].iter().any(|other| &other.name == name)
        {
            return Err(RuneError::invalid_field(
                "tools",
                format!("tools[{index}].name `{name}` is already a tool in this session"),
            ));
        }
        if tool.description.trim().is_empty() {
            return Err(RuneError::invalid_field(
                "tools",
                format!("tools[{index}].description must be a non-empty string"),
            ));
        }
        if tool.description.len() > MAX_DESCRIPTION_BYTES {
            return Err(RuneError::invalid_field(
                "tools",
                format!("tools[{index}].description is longer than {MAX_DESCRIPTION_BYTES} bytes"),
            ));
        }
        if let Some(schema) = &tool.input_schema {
            if schema.get("type").and_then(serde_json::Value::as_str) != Some("object") {
                return Err(RuneError::invalid_field(
                    "tools",
                    format!("tools[{index}].inputSchema must be a JSON schema of type object"),
                ));
            }
            if schema.to_string().len() > MAX_SCHEMA_BYTES {
                return Err(RuneError::invalid_field(
                    "tools",
                    format!("tools[{index}].inputSchema is larger than {MAX_SCHEMA_BYTES} bytes"),
                ));
            }
        }
    }
    Ok(())
}

/// Returns true for a name every provider accepts for a function.
fn is_tool_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// What the page's handler answered.
#[derive(Clone, Debug, Deserialize)]
pub struct ToolReply {
    /// The result text the model reads.
    pub text: String,
    /// Whether the call failed.
    #[serde(default)]
    pub is_error: bool,
}

/// A tool the page runs, registered beside the built-in ones.
pub struct PageTool {
    definition: ToolDefinition,
    bridge: Arc<dyn Bridge>,
}

impl std::fmt::Debug for PageTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PageTool")
            .field("name", &self.definition.name)
            .finish_non_exhaustive()
    }
}

impl PageTool {
    /// Builds the tool over a bridge.
    pub fn new(definition: ToolDefinition, bridge: Arc<dyn Bridge>) -> Self {
        Self { definition, bridge }
    }
}

impl Tool for PageTool {
    fn name(&self) -> &str {
        &self.definition.name
    }

    fn description(&self) -> &str {
        self.definition.description.trim()
    }

    fn input_schema(&self) -> serde_json::Value {
        self.definition
            .input_schema
            .clone()
            .unwrap_or_else(|| serde_json::json!({"type": "object", "properties": {}}))
    }

    fn activity(&self) -> Activity {
        if self.definition.read_only {
            Activity::Read
        } else {
            Activity::Execute
        }
    }

    fn is_read_only(&self) -> bool {
        self.definition.read_only
    }

    fn call(
        &self,
        arguments: &serde_json::Value,
        _context: &ExecutionContext,
    ) -> Result<ToolOutput> {
        Ok(
            match self.bridge.call_tool(&self.definition.name, arguments) {
                Ok(reply) if reply.is_error => ToolOutput::failure(reply.text),
                Ok(reply) => ToolOutput::success(reply.text),
                Err(reason) => ToolOutput::failure(reason),
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(list: &serde_json::Value) -> Result<Vec<ToolDefinition>> {
        let definitions: Vec<ToolDefinition> = serde_json::from_value(list.clone())
            .map_err(|err| RuneError::invalid_field("tools", err.to_string()))?;
        validate(&definitions, &["read_file"])?;
        Ok(definitions)
    }

    #[test]
    fn a_well_formed_list_is_read_with_its_flag() {
        let parsed = parse(&json!([
            {"name": "lookup_ticket", "description": "Find a ticket.", "readOnly": true,
             "inputSchema": {"type": "object", "properties": {"id": {"type": "string"}}}},
            {"name": "deploy", "description": "Deploy."},
        ]))
        .expect("parsed");
        assert_eq!(parsed.len(), 2);
        assert!(parsed[0].read_only);
        assert!(!parsed[1].read_only);
        assert_eq!(parsed[1].input_schema, None);
    }

    #[test]
    fn a_malformed_or_clashing_entry_refuses_the_whole_list() {
        for (list, needle) in [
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
            (
                json!([{"name": "a", "description": "d", "handler": 1}]),
                "unknown field",
            ),
        ] {
            let err = parse(&list).expect_err("refused");
            assert!(err.message().contains(needle), "{list}: {}", err.message());
        }
        let many: Vec<serde_json::Value> = (0..=MAX_PAGE_TOOLS)
            .map(|n| json!({"name": format!("t{n}"), "description": "d"}))
            .collect();
        assert!(parse(&serde_json::Value::Array(many)).is_err());
    }
}

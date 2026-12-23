//! Converts ACP MCP server declarations (stdio, HTTP and SSE) to the shared,
//! bounded MCP client.

use std::collections::BTreeMap;
use std::sync::Arc;

use camino::Utf8Path;
use rune_context::mcp::{Client, ServerConfig};
use rune_core::budget::{BudgetSet, LimitName};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::jsonrpc::RpcError;

#[derive(Deserialize)]
struct StdioServer {
    name: String,
    command: String,
    args: Vec<String>,
    env: Vec<NameValue>,
}

/// An HTTP or SSE server: an address and the headers sent to it.
#[derive(Deserialize)]
struct RemoteServer {
    name: String,
    url: String,
    #[serde(default)]
    headers: Vec<NameValue>,
}

#[derive(Deserialize)]
struct NameValue {
    name: String,
    value: String,
}

/// Collects `name`/`value` pairs, refusing a name given twice.
fn pairs(entries: Vec<NameValue>, field: &str) -> Result<BTreeMap<String, String>, RpcError> {
    let mut map = BTreeMap::new();
    for entry in entries {
        if map.insert(entry.name, entry.value).is_some() {
            return Err(RpcError::invalid_params(format!(
                "mcpServers.{field} repeats a name"
            )));
        }
    }
    Ok(map)
}

/// Converts one ACP declaration to the client's form.
fn declaration(server: &Value, limits: &BudgetSet) -> Result<Value, RpcError> {
    let invalid = |err: serde_json::Error| RpcError::invalid_params(format!("mcpServers: {err}"));
    let kind = server
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("stdio");
    let (name, transport) = match kind {
        "stdio" => {
            let server: StdioServer = serde_json::from_value(server.clone()).map_err(invalid)?;
            if !Utf8Path::new(&server.command).is_absolute() {
                return Err(RpcError::invalid_params(
                    "mcpServers.command must be an absolute path",
                ));
            }
            let mut command = vec![server.command];
            command.extend(server.args);
            let environment = pairs(server.env, "env")?;
            (
                server.name,
                json!({"transport": "stdio", "command": command, "environment": environment}),
            )
        }
        "http" | "sse" => {
            let server: RemoteServer = serde_json::from_value(server.clone()).map_err(invalid)?;
            if !(server.url.starts_with("http://") || server.url.starts_with("https://")) {
                return Err(RpcError::invalid_params(
                    "mcpServers.url must be an http or https address",
                ));
            }
            let headers = pairs(server.headers, "headers")?;
            let transport = if kind == "http" {
                json!({"transport": "http", "url": server.url, "headers": headers})
            } else if headers.is_empty() {
                json!({"transport": "sse", "url": server.url})
            } else {
                return Err(RpcError::invalid_params(
                    "mcpServers: an sse server takes no headers; declare it as http",
                ));
            };
            (server.name, transport)
        }
        other => {
            return Err(RpcError::invalid_params(format!(
                "mcpServers: `{other}` is not a transport; use stdio, http or sse"
            )));
        }
    };
    Ok(json!({
        "name": name,
        "transport": transport,
        "required": true,
        "startup_timeout_ms": limits.get_bytes(LimitName::McpStartupTimeoutMs),
        "operation_timeout_ms": limits.get_bytes(LimitName::McpOperationTimeoutMs),
        "restart_limit": limits.get_bytes(LimitName::McpRestartLimit),
    }))
}

/// Validates the complete declaration before starting any child. Requested
/// servers are required: a startup failure must not look like a ready session.
/// They run in `workspace`, the folder of the session.
pub(crate) fn connect(
    params: &Value,
    limits: &BudgetSet,
    workspace: &Utf8Path,
) -> Result<Option<Arc<Client>>, RpcError> {
    let Some(value) = params.get("mcpServers") else {
        return Ok(None);
    };
    let servers = value
        .as_array()
        .ok_or_else(|| RpcError::invalid_params("mcpServers: expected an array"))?;
    if servers.is_empty() {
        return Ok(None);
    }
    let declarations = servers
        .iter()
        .map(|server| declaration(server, limits))
        .collect::<Result<Vec<_>, _>>()?;
    let configs: Vec<ServerConfig> = ServerConfig::parse_list(&Value::Array(declarations))
        .map_err(|err| RpcError::from_rune(&err))?
        .into_iter()
        .map(|config| config.in_directory(workspace))
        .collect();
    let client = Arc::new(Client::new(limits));
    client
        .connect_all(&configs)
        .map_err(|err| RpcError::from_rune(&err))?;
    // Sanitized server names can collide even when the declarations are
    // distinct. Refuse ambiguity before advertising any tools.
    let mut names = std::collections::BTreeSet::new();
    for tool in client.tools() {
        if !names.insert(tool.name) {
            return Err(RpcError::invalid_params(
                "mcpServers contribute duplicate tool names",
            ));
        }
    }
    Ok(Some(client))
}

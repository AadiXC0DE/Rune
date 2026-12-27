//! `/mcp`: the servers of a session, and signing in to one.

use std::sync::{Arc, Mutex};

use rune_core::config::{Hook, Settings};
use rune_core::error::Result;

use super::line::Keys;
use super::screen::{LiveSink, LockedSink};
use super::{SessionHost, Standing, lock_value, setup};

/// Runs `/mcp login <server>` beside a prompt that stays alive: the user is in the
/// browser meanwhile, or never comes back from it. The server is connected again with
/// its new token afterwards.
pub(super) fn mcp_login(
    host: &SessionHost,
    config: &Standing,
    name: &str,
    out: &LiveSink,
    keys: &mut Keys<'_>,
) -> Result<std::result::Result<String, String>> {
    // What it says on the way is where to go.
    let beside = keys.reader.is_active() && keys.lines.is_none();
    let kept: Arc<Mutex<Vec<u8>>> = Arc::default();
    let mut writes = LockedSink {
        stream: if beside {
            kept.clone()
        } else {
            Arc::clone(out)
        },
    };
    let (settings, paths) = (config.settings.clone(), config.paths.clone());
    let (workspace, server) = (config.workspace.clone(), name.to_owned());
    let mut work = move || {
        crate::mcp::login_server(
            &settings,
            &paths,
            &workspace,
            &server,
            false,
            true,
            &mut writes,
        )
    };
    let doing = || {
        let text = String::from_utf8_lossy(&lock_value(&kept)).into_owned();
        let first = format!("logging in to {name}...");
        std::iter::once(first)
            .chain(text.lines().map(rune_term::transcript::sanitize))
            .collect()
    };
    let result = if beside {
        setup::meanwhile_saying(host, keys.reader, out, &doing, work)?
    } else {
        Some(work())
    };
    Ok(match result {
        Some(Ok(server)) => {
            lock_value(&host.mcp_panel).logged_in(name, &server, &config.paths);
            Ok(format!("logged in to {name}; "))
        }
        Some(Err(error)) => Err(error.message().to_owned()),
        None => Err(format!(
            "stopped waiting; /mcp login {name} asks for the login again"
        )),
    })
}

/// The settings as the files have them now. A session goes on with those of its start.
fn settings_now(config: &Standing) -> Settings {
    let user = std::env::var("RUNE_CONFIG").ok();
    rune_core::config::load(
        Some(&config.workspace.join(".rune.toml")),
        Some(&config.paths.config_file(user.as_deref())),
        &rune_core::config::EnvironmentOverrides::from_process(),
    )
}

/// Whether the tools of a server that comes later can be offered: the model finds them
/// by search then, and what it is offered at the start stays as it is.
fn takes_more(host: &SessionHost) -> bool {
    host.mcp.is_none() && host.registry.get("mcp_call").is_some()
}

/// `/mcp` alone: the servers of the session, then those added since it began.
pub(super) fn list(host: &SessionHost, config: &Standing) -> String {
    let panel = lock_value(&host.mcp_panel);
    let added = panel.added(&settings_now(config), &config.workspace);
    let listed = (added.is_empty() || !panel.is_empty()).then(|| panel.render());
    let added = added.iter().map(|name| {
        let how = if takes_more(host) {
            format!("/mcp reconnect {name} connects it")
        } else {
            START_AGAIN.to_owned()
        };
        format!("{name}  added after this session started; {how}")
    });
    listed
        .into_iter()
        .chain(added)
        .collect::<Vec<_>>()
        .join("\n")
}

/// What of the settings `/reload` does not take up, or nothing when that is all as it was.
pub(super) fn not_taken_up(host: &SessionHost, config: &Standing) -> Option<String> {
    let settings = settings_now(config);
    let mut hooks = settings.hooks.clone();
    let project = crate::project_trust::session_hooks(&config.paths, &config.workspace);
    hooks.extend(project.into_iter().flat_map(|project| project.hooks));
    let differs = |these: &[Hook], those: &[Hook]| -> Vec<String> {
        these
            .iter()
            .filter(|hook| !those.contains(hook))
            .map(|hook| format!("hook \"{}\"", hook.name))
            .collect()
    };
    let mut left: Vec<String> = lock_value(&host.mcp_panel)
        .added(&settings, &config.workspace)
        .into_iter()
        .map(|name| format!("MCP server {name}"))
        .collect();
    left.extend(differs(&hooks, &host.hooks));
    left.extend(differs(&host.hooks, &hooks));
    left.dedup();
    (!left.is_empty()).then(|| format!("\nnot taken up: {}; {START_AGAIN}", left.join(", ")))
}

/// What to do about something a session takes up only when it starts.
const START_AGAIN: &str = "start rune again for that, rune -c goes on here";

/// Connects one server again, or one that was added since, beside a prompt that stays
/// alive: it may take as long as a server is given to start.
pub(super) fn reconnect(
    host: &SessionHost,
    config: &Standing,
    name: &str,
    out: &LiveSink,
    keys: &mut Keys<'_>,
) -> Result<String> {
    let said = |result: Result<String>| result.unwrap_or_else(|err| err.message().to_owned());
    let settings = settings_now(config);
    let is_new = lock_value(&host.mcp_panel)
        .added(&settings, &config.workspace)
        .iter()
        .any(|added| added == name);
    if is_new {
        if !takes_more(host) {
            return Ok(format!(
                "MCP server {name} was added after this session started; {START_AGAIN}"
            ));
        }
        let taken =
            lock_value(&host.mcp_panel).take_up(name, &settings, &config.paths, &config.workspace);
        if let Err(err) = taken {
            return Ok(said(Err(err)));
        }
        host.queue_update(format!(
            "The user added the MCP server {name}: capability_search finds its tools."
        ));
    }
    let client = match lock_value(&host.mcp_panel).begin_reconnect(name) {
        Ok(client) => client,
        Err(err) => return Ok(said(Err(err))),
    };
    let server = name.to_owned();
    let work = move || client.reconnect(&server);
    let result = if keys.reader.is_active() && keys.lines.is_none() {
        let doing = [format!("reconnecting {name}...")];
        setup::meanwhile(host, keys.reader, out, &doing, work)?
    } else {
        Some(work())
    };
    Ok(match result {
        Some(result) => said(lock_value(&host.mcp_panel).reconnected(name, result)),
        None => format!("still connecting {name}; /mcp says when it is there"),
    })
}

/// The name in `reconnect <server>`.
pub(super) fn to_reconnect(requested: Option<&str>) -> Option<&str> {
    let mut words = requested?.split_whitespace();
    match (words.next(), words.next(), words.next()) {
        (Some("reconnect"), Some(name), None) => Some(name),
        _ => None,
    }
}

/// Runs `/mcp` where nothing is waited for: the server list, or turning one off.
pub(super) fn mcp_command(panel: &Mutex<crate::mcp::Panel>, requested: Option<&str>) -> String {
    let mut panel = lock_value(panel);
    let Some(requested) = requested else {
        return panel.render();
    };
    let usage = "usage: /mcp [reconnect|login|disable <server>]".to_owned();
    let mut words = requested.split_whitespace();
    let (Some(action), Some(name), None) = (words.next(), words.next(), words.next()) else {
        return usage;
    };
    if action != "disable" {
        return usage;
    }
    panel
        .disable(name)
        .unwrap_or_else(|error| error.message().to_owned())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use camino::Utf8PathBuf;
    use rune_agent::steering::Cancellation;
    use rune_context::mcp::Client as McpClient;
    use rune_core::budget::BudgetSet;
    use rune_tools::contract::ExecutionContext;

    use super::*;

    #[test]
    fn mcp_panel_lists_state_and_disable_refuses_calls() {
        const SERVER: &str = r#"
import json, os, sys
log = open(os.environ["MCP_PANEL_LOG"], "a", buffering=1)
for line in sys.stdin:
    request = json.loads(line)
    log.write(request["method"] + "\n")
    if "id" not in request:
        continue
    if request["method"] == "initialize":
        result = {"protocolVersion": request["params"]["protocolVersion"], "capabilities": {"tools": {}}}
    elif request["method"] == "tools/list":
        schema = {"type": "object", "properties": {}}
        result = {"tools": [{"name": "search", "description": "Find", "inputSchema": schema},
                            {"name": "delete", "description": "Remove", "inputSchema": schema}]}
    else:
        result = {"content": [{"type": "text", "text": "done"}]}
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
"#;
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join("calls.log");
        let config = rune_context::mcp::ServerConfig::parse(&serde_json::json!({
            "name": "local",
            "transport": {
                "transport": "stdio",
                "command": [if cfg!(windows) { "python" } else { "python3" }, "-c", SERVER],
                "environment": {"MCP_PANEL_LOG": log.to_string_lossy()},
            },
        }))
        .expect("config");
        let client = Arc::new(McpClient::new(&BudgetSet::new()));
        client.connect_all(&[config]).expect("connect");
        let configured = |name: &str, source, state: Option<&str>| crate::mcp::Configured {
            name: name.to_owned(),
            source,
            state: state.map(str::to_owned),
        };
        let panel = Mutex::new(crate::mcp::Panel::new(
            Some(Arc::clone(&client)),
            vec![
                configured("local", "user", None),
                configured("off", "user", Some("disabled")),
                configured("remote", "project", Some("needs login")),
            ],
        ));
        assert_eq!(
            mcp_command(&panel, None),
            "local  connected  2 tools  (user)\n\
             off  disabled  0 tools  (user)\n\
             remote  needs login  0 tools  (project)"
        );
        let again = |name: &str| {
            let client = lock_value(&panel).begin_reconnect(name)?;
            let result = client.reconnect(name);
            lock_value(&panel).reconnected(name, result)
        };
        let empty = Mutex::new(crate::mcp::Panel::new(None, Vec::new()));
        assert_eq!(mcp_command(&empty, None), "no MCP servers are configured");
        assert_eq!(
            again("local").expect("connected"),
            "reconnected MCP server local"
        );
        let unknown = again("nothing").expect_err("unknown");
        assert!(unknown.message().contains("nothing"), "{unknown}");
        assert_eq!(
            mcp_command(&panel, Some("disable local")),
            "MCP server local is disabled for this session"
        );
        assert!(mcp_command(&panel, None).starts_with("local  disabled  2 tools  (user)"));
        let before = std::fs::read_to_string(&log).expect("log");
        let context = ExecutionContext::new(Utf8PathBuf::from("/tmp"));
        let cancellation = Cancellation::new();
        let direct = crate::mcp::call_tool(
            &client,
            "mcp_local_search",
            &serde_json::json!({}),
            &cancellation,
            &context,
        )
        .expect("output");
        let directory = crate::mcp::ClientDirectory(Arc::clone(&client), cancellation);
        let deferred = rune_tools::mcp_tools::McpDirectory::call(
            &directory,
            "local",
            "search",
            &serde_json::json!({}),
            &context,
        )
        .expect("output");
        for output in [direct, deferred] {
            assert!(output.is_error);
            assert!(
                output
                    .text
                    .contains("MCP server local is disabled for this session"),
                "{}",
                output.text
            );
        }
        // Neither call reached the server.
        assert_eq!(std::fs::read_to_string(&log).expect("log"), before);
        assert!(!before.contains("tools/call"));
        client.shutdown();
    }
}

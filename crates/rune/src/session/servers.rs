//! `/mcp`: the servers of a session, and signing in to one.

use std::sync::Mutex;

use camino::Utf8Path;
use rune_core::config::Settings;
use rune_core::error::Result;
use rune_core::paths::Paths;

use super::line::Keys;
use super::screen::LiveSink;
use super::viewer::TranscriptScreen;
use super::{SessionHost, lock_value, setup};

/// Shows the spend limit, or sets it from an amount in dollars, or turns it off.
/// Shows or sets whether sandboxed shell commands may use the network.
/// Runs `/mcp login <server>` with the terminal handed over the way the
/// external editor gets it, then reconnects the server with its new token.
pub(super) fn mcp_login(
    host: &SessionHost,
    settings: &Settings,
    paths: &Paths,
    workspace: &Utf8Path,
    name: &str,
) -> std::result::Result<String, String> {
    /// Writes straight to the terminal, ending lines for raw mode.
    struct Terminal<'a>(&'a SessionHost);
    impl std::io::Write for Terminal<'_> {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let text = String::from_utf8_lossy(bytes).replace('\n', "\r\n");
            self.0.show(text.as_bytes());
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let result = {
        let _screen = {
            let _frame = host
                .screen
                .frame
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            host.screen
                .transcript_open
                .store(true, std::sync::atomic::Ordering::Relaxed);
            let screen = TranscriptScreen(host);
            host.show(b"\x1b[?1049h\x1b[0m\x1b[2J\x1b[H");
            rune_term::modes::mark(|modes| modes.alternate_screen = true);
            screen
        };
        crate::mcp::login_server(
            settings,
            paths,
            workspace,
            name,
            false,
            true,
            &mut Terminal(host),
        )
    };
    match result {
        Ok(config) => {
            lock_value(&host.mcp_panel).logged_in(name, &config, paths);
            Ok(format!("logged in to {name}; "))
        }
        Err(error) => Err(error.message().to_owned()),
    }
}

/// Connects one server again beside a prompt that stays alive: it may take as long as a
/// server is given to start.
pub(super) fn reconnect(
    host: &SessionHost,
    name: &str,
    out: &LiveSink,
    keys: &mut Keys<'_>,
) -> Result<String> {
    let said = |result: Result<String>| result.unwrap_or_else(|err| err.message().to_owned());
    let client = match lock_value(&host.mcp_panel).to_reconnect(name) {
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
            let client = lock_value(&panel).to_reconnect(name)?;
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

//! Each server's last tool listing, kept on disk between sessions.
//!
//! A new session offers a server's cached tools while the server has not yet
//! answered, and replaces them with the server's own listing once it does. A
//! cache file is named by a digest of the server's name, transport, command and
//! URL, so a changed declaration starts afresh. Environment values and headers
//! never enter the digest or the file: they are where credentials live.
//!
//! Beside the listing stands an empty file for a server that speaks the revision
//! without a handshake, so that the next session does not offer it one first.

use camino::{Utf8Path, Utf8PathBuf};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use rune_core::error::Result;

use crate::mcp::config::{ServerConfig, Transport};
use crate::mcp::schema::{ProjectedTool, project_page};

/// Version of the file layout; a file of another version is ignored.
const VERSION: u64 = 1;

/// The cache file of one server inside `directory`.
#[must_use]
pub fn file(directory: &Utf8Path, config: &ServerConfig) -> Utf8PathBuf {
    directory.join(format!("{}.json", key(config)))
}

/// The digest a server's cache file is named by: its name, transport kind,
/// command and arguments, the folder it runs in, and URL, and nothing else.
#[must_use]
pub fn key(config: &ServerConfig) -> String {
    let identity = match &config.transport {
        Transport::Stdio { command, .. } => json!({
            "name": config.name, "transport": "stdio", "command": command,
            // `node ./server.js` is another server in another project.
            "directory": config.directory,
        }),
        Transport::Http { url, .. } => json!({
            "name": config.name, "transport": "http", "url": url,
        }),
        Transport::Sse { url } => json!({
            "name": config.name, "transport": "sse", "url": url,
        }),
    };
    let digest = Sha256::digest(identity.to_string().as_bytes());
    digest
        .iter()
        .fold(String::with_capacity(64), |mut out, byte| {
            use std::fmt::Write as _;
            let _ = write!(out, "{byte:02x}");
            out
        })
}

/// The file whose presence says that a server takes no handshake.
fn mark(directory: &Utf8Path, config: &ServerConfig) -> Utf8PathBuf {
    directory.join(format!("{}.stateless", key(config)))
}

/// Whether a server is remembered as one that takes no handshake.
#[must_use]
pub fn is_stateless(directory: &Utf8Path, config: &ServerConfig) -> bool {
    mark(directory, config).is_file()
}

/// Remembers whether a server takes no handshake.
///
/// # Errors
///
/// Fails when the directory or file cannot be written privately, or not removed.
pub fn remember_stateless(directory: &Utf8Path, config: &ServerConfig, is: bool) -> Result<()> {
    let mark = mark(directory, config);
    match (is, mark.is_file()) {
        (true, false) => {
            rune_core::paths::create_dir_private(directory)?;
            rune_core::paths::write_private_atomic(&mark, "")
        }
        (false, true) => Ok(std::fs::remove_file(&mark)?),
        _ => Ok(()),
    }
}

/// Writes a server's listing, replacing what was there.
///
/// # Errors
///
/// Fails when the directory or file cannot be written privately.
pub fn store(directory: &Utf8Path, config: &ServerConfig, tools: &[ProjectedTool]) -> Result<()> {
    let entries: Vec<Value> = tools
        .iter()
        .map(|tool| {
            json!({
                "name": tool.server_tool,
                "description": tool.description,
                "inputSchema": tool.input_schema,
            })
        })
        .collect();
    let document = json!({ "version": VERSION, "server": config.name, "tools": entries });
    rune_core::paths::create_dir_private(directory)?;
    rune_core::paths::write_private_atomic(&file(directory, config), &document.to_string())
}

/// Reads a server's cached listing, projected the way a live listing is.
///
/// Returns `None` when there is no cache, or when the file is unreadable, larger
/// than `max_bytes`, of another version, or written for another server: a cache
/// is only ever a head start, so a bad one is ignored rather than reported.
#[must_use]
pub fn load(
    directory: &Utf8Path,
    config: &ServerConfig,
    max_bytes: u64,
) -> Option<Vec<ProjectedTool>> {
    let text = rune_core::paths::read_private(&file(directory, config), max_bytes).ok()??;
    let document: Value = serde_json::from_str(&text).ok()?;
    if document.get("version").and_then(Value::as_u64) != Some(VERSION)
        || document.get("server").and_then(Value::as_str) != Some(config.name.as_str())
    {
        return None;
    }
    let page = project_page(&config.name, &json!({ "tools": document.get("tools")? })).ok()?;
    Some(page.tools)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn stdio(name: &str, command: &[&str], secret: &str) -> ServerConfig {
        ServerConfig {
            name: name.to_owned(),
            transport: Transport::Stdio {
                command: command.iter().map(|part| (*part).to_owned()).collect(),
                environment: BTreeMap::from([("TOKEN".to_owned(), secret.to_owned())]),
            },
            enabled: true,
            required: false,
            startup_timeout_ms: 1_000,
            operation_timeout_ms: 1_000,
            restart_limit: 1,
            directory: None,
        }
    }

    fn tool(server: &str, name: &str) -> ProjectedTool {
        let page = project_page(
            server,
            &json!({ "tools": [{
                "name": name,
                "description": format!("Runs {name}."),
                "inputSchema": { "type": "object", "properties": { "q": { "type": "string" } } }
            }] }),
        )
        .expect("projected");
        page.tools.into_iter().next().expect("one tool")
    }

    fn directory() -> (tempfile::TempDir, Utf8PathBuf) {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = Utf8PathBuf::from_path_buf(temp.path().join("mcp-tools")).expect("utf8");
        (temp, path)
    }

    #[test]
    fn a_stored_listing_is_read_back_as_the_same_tools() {
        let (_temp, dir) = directory();
        let config = stdio("local", &["server", "--fast"], "s3cret-value");
        let tools = vec![tool("local", "search"), tool("local", "delete")];
        store(&dir, &config, &tools).expect("stored");
        assert_eq!(load(&dir, &config, 1 << 20), Some(tools));
        let text = std::fs::read_to_string(file(&dir, &config)).expect("file");
        assert!(!text.contains("s3cret-value"), "{text}");
    }

    #[test]
    fn the_key_follows_the_command_and_url_but_never_the_environment() {
        let base = stdio("local", &["server", "--fast"], "one");
        assert_eq!(
            key(&base),
            key(&stdio("local", &["server", "--fast"], "two"))
        );
        assert_ne!(
            key(&base),
            key(&stdio("local", &["server", "--slow"], "one"))
        );
        assert_ne!(
            key(&base),
            key(&stdio("other", &["server", "--fast"], "one"))
        );
        assert_ne!(
            key(&base),
            key(&base.clone().in_directory("/work/app".into()))
        );
        let http = |url: &str, header: &str| ServerConfig {
            transport: Transport::Http {
                url: url.to_owned(),
                headers: BTreeMap::from([("authorization".to_owned(), header.to_owned())]),
                header_env: BTreeMap::new(),
                bearer_token_env: None,
            },
            ..base.clone()
        };
        assert_eq!(
            key(&http("https://a.test/mcp", "Bearer one")),
            key(&http("https://a.test/mcp", "Bearer two"))
        );
        assert_ne!(
            key(&http("https://a.test/mcp", "Bearer one")),
            key(&http("https://b.test/mcp", "Bearer one"))
        );
        assert_eq!(key(&base).len(), 64);
    }

    #[test]
    fn a_missing_foreign_or_oversized_cache_is_ignored() {
        let (_temp, dir) = directory();
        let config = stdio("local", &["server"], "x");
        assert_eq!(load(&dir, &config, 1 << 20), None);
        store(&dir, &config, &[tool("local", "search")]).expect("stored");
        assert_eq!(load(&dir, &config, 8), None);
        // A file that names another server is not trusted for this one.
        let path = file(&dir, &config);
        let text = std::fs::read_to_string(&path).expect("file");
        rune_core::paths::write_private_atomic(
            &path,
            &text.replace("\"server\":\"local\"", "\"server\":\"other\""),
        )
        .expect("rewritten");
        assert_eq!(load(&dir, &config, 1 << 20), None);
        rune_core::paths::write_private_atomic(&path, "not json").expect("rewritten");
        assert_eq!(load(&dir, &config, 1 << 20), None);
    }
}

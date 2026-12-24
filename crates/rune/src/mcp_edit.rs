//! `rune mcp add` and `rune mcp remove`: the user's own servers, written to and
//! taken out of the user configuration.
//!
//! Only the lines of the server named are touched. A project's `.mcp.json` is
//! never written: what it asks for is decided by the project and allowed by
//! `rune projects approve`.

use std::collections::BTreeMap;

use camino::Utf8Path;
use rune_core::config::{Settings, UserMcpServer};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::paths::Paths;
use toml::Value;

use crate::cli::Launch;
use crate::config_edit;
use crate::config_lines::Edit;

/// The table of the user file servers are declared in.
const TABLE: &str = "mcp_servers";

const ADD_USAGE: &str = "expected `rune mcp add <name> <url>` or \
                         `rune mcp add <name> [--env NAME=VALUE] -- <command> [args...]`";

/// What was changed, for the caller to report.
#[derive(Debug, PartialEq, Eq)]
pub struct Changed {
    /// The server's name.
    pub name: String,
    /// The file that was edited.
    pub file: String,
    /// Things the user should know about the result.
    pub notes: Vec<String>,
}

/// Reads `NAME=VALUE`, or `NAME` alone, which refers to the variable of that
/// name instead of copying its value into the file.
fn pair(given: &str, separator: char) -> Result<(String, String)> {
    let (name, value) = match given.split_once(separator) {
        Some((name, value)) => (name.trim(), value.trim().to_owned()),
        None if separator == '=' => (given.trim(), format!("${{{}}}", given.trim())),
        None => {
            return Err(RuneError::invalid_field(
                "--header",
                "expected `--header 'Name: value'`",
            ));
        }
    };
    if name.is_empty() {
        return Err(RuneError::invalid_field(
            "name",
            format!("`{given}` names nothing"),
        ));
    }
    Ok((name.to_owned(), value))
}

/// The values given for one flag, in order.
fn given<'a>(launch: &'a Launch, flag: &'a str) -> impl Iterator<Item = &'a str> {
    launch
        .flags
        .iter()
        .filter(move |(name, _)| name == flag)
        .filter_map(|(_, value)| value.as_deref())
}

/// Reads the server `rune mcp add` was asked for.
fn declaration(launch: &Launch) -> Result<(String, UserMcpServer)> {
    let usage = || RuneError::invalid_field("server", ADD_USAGE);
    let [_, name, target, args @ ..] = launch.args.as_slice() else {
        return Err(usage());
    };
    let pairs = |flag, separator| -> Result<BTreeMap<_, _>> {
        let mut pairs = BTreeMap::new();
        for text in given(launch, flag) {
            let (name, value) = pair(text, separator)?;
            pairs.insert(name, value);
        }
        Ok(pairs)
    };
    let (env, headers) = (pairs("--env", '=')?, pairs("--header", ':')?);
    let remote = target.starts_with("http://") || target.starts_with("https://");
    let misplaced = if remote {
        !args.is_empty() || !env.is_empty()
    } else {
        !headers.is_empty()
    };
    if misplaced {
        return Err(usage().with_hint(
            "a server at an address takes --header, and one that is a command takes --env",
        ));
    }
    if headers
        .iter()
        .any(|(name, value)| crate::mcp::is_literal_authorization(name, value))
    {
        return Err(
            RuneError::invalid_field("--header", crate::mcp::LITERAL_AUTHORIZATION).with_hint(
                "quote it so that your shell leaves the name of the variable alone: \
                 --header 'Authorization: Bearer ${TOKEN}'",
            ),
        );
    }
    let server = UserMcpServer {
        command: (!remote).then(|| target.clone()),
        args: args.to_vec(),
        url: remote.then(|| target.clone()),
        env,
        headers,
        enabled: true,
        ..UserMcpServer::default()
    };
    if let Some(problem) = server.validation_error(name) {
        return Err(RuneError::invalid_field("server", problem));
    }
    Ok((name.clone(), server))
}

/// The lines a declaration is written as.
fn edits(name: &str, server: &UserMcpServer) -> Vec<Edit> {
    let text = |value: &String| Value::String(value.clone());
    let table = |values: &BTreeMap<String, String>| {
        let mut table = toml::Table::new();
        for (key, value) in values {
            table.insert(key.clone(), text(value));
        }
        Value::Table(table)
    };
    let mut edits = Vec::new();
    let mut set = |key: &str, value: Value| edits.push(Edit::set(&[TABLE, name, key], value));
    if let Some(command) = &server.command {
        set("command", text(command));
    }
    if let Some(url) = &server.url {
        set("url", text(url));
    }
    if !server.args.is_empty() {
        set("args", Value::Array(server.args.iter().map(text).collect()));
    }
    if !server.env.is_empty() {
        set("env", table(&server.env));
    }
    if !server.headers.is_empty() {
        set("headers", table(&server.headers));
    }
    edits
}

/// Adds a server to the user configuration.
///
/// # Errors
///
/// Fails, changing nothing, when the arguments do not describe a server or one
/// of that name is there already.
pub fn add(
    settings: &Settings,
    paths: &Paths,
    launch: &Launch,
    workspace: &Utf8Path,
) -> Result<Changed> {
    let (name, server) = declaration(launch)?;
    let file = config_edit::user_file(paths);
    let edits = edits(&name, &server);
    // Looked for in the file and not only in the settings, which leave out a
    // declaration they cannot use.
    let taken = std::cell::Cell::new(false);
    config_edit::change(&file, |document| {
        let there = document
            .get(TABLE)
            .and_then(Value::as_table)
            .is_some_and(|servers| servers.contains_key(&name));
        taken.set(there);
        if there { Vec::new() } else { edits.clone() }
    })?;
    if taken.get() {
        return Err(RuneError::new(
            ErrorCode::AlreadyExists,
            format!("an MCP server named `{name}` is declared in {file} already"),
        )
        .with_hint(format!(
            "run `rune mcp remove {name}` first, or give the new one another name"
        )));
    }
    let mut notes = Vec::new();
    let declared = crate::mcp::project_server_digests(workspace, settings).unwrap_or_default();
    if declared.contains_key(&name) {
        notes.push(format!(
            "this project's .mcp.json declares `{name}` too; yours is used instead"
        ));
    }
    notes.push(format!(
        "sessions connect it from their start; try it with `rune mcp check {name}`"
    ));
    Ok(Changed {
        name,
        file: file.into_string(),
        notes,
    })
}

/// Removes a server from the user configuration.
///
/// # Errors
///
/// Fails when the user configuration declares no such server, saying where it
/// is declared when that is the project.
pub fn remove(
    settings: &Settings,
    paths: &Paths,
    launch: &Launch,
    workspace: &Utf8Path,
) -> Result<Changed> {
    let [_, name] = launch.args.as_slice() else {
        return Err(RuneError::invalid_field(
            "server",
            "expected `rune mcp remove <name>`",
        ));
    };
    let file = config_edit::user_file(paths);
    let missing = || {
        let error = RuneError::new(
            ErrorCode::NotFound,
            format!("no MCP server named `{name}` in {file}"),
        );
        let declared = crate::mcp::project_server_digests(workspace, settings).unwrap_or_default();
        if declared.contains_key(name) {
            error.with_hint(
                "it is declared by this project's .mcp.json; edit that file, or run \
                 `rune projects reject` to keep its servers from starting",
            )
        } else {
            error.with_hint("list the configured servers with `rune mcp list`")
        }
    };
    if !file.exists() {
        return Err(missing());
    }
    // A stored login outlives the declaration that explains it, so it goes too.
    // One that cannot be found is no reason to keep the server.
    let mut notes = Vec::new();
    if settings
        .mcp_servers
        .get(name)
        .is_some_and(|server| server.url.is_some())
    {
        let mut said = Vec::new();
        let ended =
            crate::mcp::login_server(settings, paths, workspace, name, true, false, &mut said);
        let said = String::from_utf8_lossy(&said).trim().to_owned();
        if ended.is_ok() && said.starts_with("logged out") {
            notes.push(said);
        }
    }
    let found = std::cell::Cell::new(false);
    config_edit::change(&file, |document| {
        let there = document
            .get(TABLE)
            .and_then(Value::as_table)
            .is_some_and(|servers| servers.contains_key(name));
        found.set(there);
        vec![Edit::remove(&[TABLE, name])]
    })?;
    if !found.get() {
        return Err(missing());
    }
    Ok(Changed {
        name: name.clone(),
        file: file.into_string(),
        notes,
    })
}

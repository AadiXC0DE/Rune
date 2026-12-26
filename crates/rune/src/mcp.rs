//! Inspect and connect user and project MCP declarations without granting project trust.

use std::cell::RefCell;
use std::fmt::Write as _;
use std::io::Read as _;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use camino::Utf8Path;
use rune_agent::steering::Cancellation;
use rune_context::mcp::{Client, Failure, OnFailure, ProjectedTool, ServerConfig, ServerStatus};
use rune_context::mcp_trust::{self, Decision};
use rune_core::SortedMap;
use rune_core::budget::LimitName;
use rune_core::config::{McpTools, Settings};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::paths::Paths;
use rune_core::tool::ToolSpec;
use rune_policy::trust::{self, TrustStore, WorkspaceTrust};
use rune_tools::mcp_tools::{McpCall, McpDirectory, McpEntry};
use rune_tools::skill::{CapabilitySearch, Catalog};
use rune_tools::{ExecutionContext, Registry, ToolOutput};
use serde::Serialize;
use serde_json::{Value, json};

use crate::cli::Launch;

/// Reads one external config and returns project JSON without writing or
/// connecting. The bounded read also catches a file growing after it is opened.
pub fn import(settings: &Settings, launch: &Launch) -> Result<String> {
    let [action, format, path] = launch.args.as_slice() else {
        return Err(RuneError::invalid_field(
            "import",
            "expected `rune mcp import claude-desktop <file>`",
        ));
    };
    if action != "import" || format != "claude-desktop" {
        return Err(RuneError::invalid_field(
            "import",
            "the supported import format is `claude-desktop`",
        ));
    }
    if !std::fs::metadata(path)?.is_file() {
        return Err(RuneError::invalid_field(
            "import",
            "expected a regular file",
        ));
    }
    let file = std::fs::File::open(path)?;
    let cap = mcp_trust::MAX_PROJECT_BYTES;
    let mut bytes = Vec::new();
    file.take(cap.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > cap {
        return Err(RuneError::too_large("import", bytes.len(), cap as usize));
    }
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| RuneError::invalid_field("import", "expected UTF-8 JSON"))?;
    let document = rune_context::mcp::config::import_claude_desktop(
        text,
        settings.limits.get_usize(LimitName::ListEntries),
    )?;
    let output = serde_json::to_string_pretty(&document)?;
    // Include println's newline. A compact source can become larger after
    // formatting; every emitted document must fit Rune's project file limit.
    let output_bytes = output.len().saturating_add(1);
    if output_bytes > cap as usize {
        return Err(RuneError::too_large("import", output_bytes, cap as usize));
    }
    Ok(output)
}

/// Owned by the interactive host. Dropping the last client handle stops its
/// stdio children.
pub struct Connection {
    /// Absent where no server may start.
    pub client: Option<Arc<Client>>,
    pub warnings: Vec<String>,
    /// Every server considered, for the `/mcp` panel.
    pub servers: Vec<Configured>,
}

/// One server the host considered, with the state it was left in when it was
/// never handed to the client.
#[derive(Clone, Debug)]
pub struct Configured {
    pub name: String,
    /// `user` or `project`.
    pub source: &'static str,
    /// `disabled`, `failed: {error}` or that it waits for an approval; `None` while
    /// the client holds the server.
    pub state: Option<String>,
}

/// The user servers of the settings as entries in the project file shape.
#[must_use]
pub fn user_entries(settings: &Settings) -> SortedMap<String, Value> {
    let servers = settings.mcp_servers.iter();
    servers
        .map(|(name, server)| {
            let mut entry = serde_json::Map::new();
            if let Some(command) = &server.command {
                entry.insert("command".to_owned(), json!(command));
                entry.insert("args".to_owned(), json!(server.args));
                entry.insert("env".to_owned(), json!(server.env));
                entry.insert("type".to_owned(), json!("stdio"));
            }
            if let Some(url) = &server.url {
                entry.insert("url".to_owned(), json!(url));
                entry.insert("headers".to_owned(), json!(server.headers));
                entry.insert("type".to_owned(), json!("http"));
            }
            entry.insert("enabled".to_owned(), json!(server.enabled));
            entry.insert("required".to_owned(), json!(server.required));
            if let Some(tools) = &server.tools {
                entry.insert("tools".to_owned(), json!(tools));
            }
            (name.clone(), Value::Object(entry))
        })
        .collect()
}

/// The tool allow list of an entry, when it has one.
fn entry_tools(entry: &Value) -> Option<Vec<String>> {
    entry.get("tools").and_then(Value::as_array).map(|names| {
        names
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    })
}

fn clash_warning(name: &str) -> String {
    format!("MCP server {name} in .mcp.json has the same name as a user server and was skipped")
}

/// User servers first, then the project servers that do not share a user
/// server's name, each with its source.
fn all_entries(
    workspace: &Utf8Path,
    settings: &Settings,
    warnings: &mut Vec<String>,
) -> Result<Vec<(String, Value, &'static str)>> {
    let user = user_entries(settings);
    let project = project_entries(workspace, settings)?;
    let mut entries: Vec<_> = user
        .iter()
        .map(|(name, entry)| (name.clone(), entry.clone(), "user"))
        .collect();
    for (name, entry) in project {
        if user.contains_key(&name) {
            warnings.push(clash_warning(&name));
            continue;
        }
        entries.push((name, entry, "project"));
    }
    Ok(entries)
}

/// How long a session waits, before its first request, for servers whose tools
/// have never been listed. Most answer within it and are then offered one by
/// one; the tools of a slower one are found by search once it is up. A server
/// seen before is never waited for: its cached tools are offered.
const FIRST_LISTING_WAIT: Duration = Duration::from_secs(2);

/// Takes a warning about a server that failed after the session began.
pub type LateWarning = Box<dyn Fn(String) + Send + Sync>;

/// Warnings of servers that fail while others are waited for, and where the
/// later ones go.
struct Warnings {
    /// `None` once the session has taken what was collected.
    early: Mutex<Option<Vec<String>>>,
    late: LateWarning,
}

impl Warnings {
    fn add(&self, warning: String) {
        let mut early = self.early.lock().unwrap_or_else(PoisonError::into_inner);
        match early.as_mut() {
            Some(early) => early.push(warning),
            None => (self.late)(warning),
        }
    }

    fn take(&self) -> Vec<String> {
        self.early
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .unwrap_or_default()
    }
}

/// What the user is told of a server that did not start, and what helps.
fn failure_warning(failure: &Failure, status: &ServerStatus, secrets: &mut [String]) -> String {
    let message = redact(failure.error.message(), secrets);
    let hint = if status.needs_login {
        format!("; run rune mcp login {}", failure.server)
    } else if status.unavailable {
        "; it is unavailable for the rest of this session".to_owned()
    } else if status.cached {
        "; its cached tools are offered and the first call connects it".to_owned()
    } else {
        String::new()
    };
    format!(
        "MCP server `{}`: {}: {message}{hint}",
        failure.server,
        failure.error.code(),
    )
}

/// Starts user servers and approved project servers for a session. User
/// servers need no project trust. Offline mode excludes HTTP before resolving
/// configuration or credentials.
///
/// Servers start at the same time and the session does not wait for them, with
/// two exceptions: a required server, whose failure is this function's, and one
/// whose tools have never been listed, for a moment. A server that fails after
/// this returns is told of through `late`.
pub fn connect_interactive(
    settings: &Settings,
    paths: &Paths,
    workspace: &Utf8Path,
    late: LateWarning,
) -> Result<Option<Connection>> {
    let workspace = trust::canonical_workspace(workspace);
    let mut warnings = Vec::new();
    let entries = all_entries(&workspace, settings, &mut warnings)?;
    if entries.is_empty() {
        return Ok(None);
    }
    let trust = if entries.iter().any(|(_, _, source)| *source == "project") {
        Some((
            TrustStore::load(&paths.trust_file())?,
            crate::project_trust::load(paths)?,
        ))
    } else {
        None
    };
    let secrets = RefCell::new(Vec::new());
    let mut configs = Vec::new();
    let mut servers = Vec::new();
    // What the project brings and nobody has looked at.
    let mut waiting: Vec<String> = Vec::new();
    let client = Arc::new(Client::new(&settings.limits));
    // The first listing may be the first thing ever saved, and a folder made on the
    // way to another is not private, so the session would refuse it.
    rune_core::paths::create_dir_private(&paths.state_root)?;
    client.cache_tools_in(paths.mcp_tools_dir());
    for (name, entry, source) in entries {
        let transport = transport_kind(&entry);
        // Filter before expansion or environment reads. Neither full-access
        // tool policy nor offline mode grants project startup trust.
        if source == "project"
            && trust.as_ref().is_none_or(|(trust, approvals)| {
                decision(trust, approvals, &workspace, &name, &entry) != Decision::Approved
            })
        {
            let mut state = WAITS;
            if let Some((trust, approvals)) = &trust {
                if workspace_approves(trust, &workspace, &name) {
                    warnings.push(changed_warning(approvals, &workspace, &name));
                } else if trust.decision(&workspace) == Some(WorkspaceTrust::Rejected) {
                    state = "rejected with the project";
                } else {
                    waiting.push(name.clone());
                }
            }
            servers.push(Configured {
                name,
                source,
                state: Some(state.to_owned()),
            });
            continue;
        }
        if !matches!(transport, "stdio" | "http" | "sse")
            || (settings.offline && transport != "stdio")
        {
            continue;
        }
        let mut configured = Configured {
            name: name.clone(),
            source,
            state: None,
        };
        if entry.get("enabled").and_then(Value::as_bool) == Some(false) {
            configured.state = Some("disabled".to_owned());
            servers.push(configured);
            continue;
        }
        match resolve(&name, &entry, &workspace, settings, &secrets) {
            Ok(config) => {
                if let Some(tools) = entry_tools(&entry) {
                    client.restrict_tools(&name, tools);
                }
                attach_login(&client, &name, &config, paths);
                configs.push(config);
            }
            Err(error) => {
                let message = redact(error.message(), &mut secrets.borrow_mut());
                if entry.get("required").and_then(Value::as_bool) == Some(true) {
                    return Err(RuneError::new(error.code(), message));
                }
                warnings.push(format!("MCP server `{name}`: {}: {message}", error.code()));
                configured.state = Some(format!("failed: {message}"));
            }
        }
        servers.push(configured);
    }
    if !waiting.is_empty() {
        warnings.push(format!(
            "MCP servers in .mcp.json are not approved and were not started: {}; review them \
             with rune projects status, then run rune projects approve",
            waiting.join(", ")
        ));
    }
    if configs.is_empty() && warnings.is_empty() && servers.is_empty() {
        return Ok(None);
    }
    if configs.is_empty() && servers.iter().all(|server| server.source == "project") {
        // None may start, so the model is offered no way to look for their tools.
        return Ok(Some(Connection {
            client: None,
            warnings,
            servers,
        }));
    }
    let secrets = secrets.into_inner();
    let collected = Arc::new(Warnings {
        early: Mutex::new(Some(warnings)),
        late,
    });
    let on_failure: OnFailure = {
        let (collected, secrets) = (Arc::clone(&collected), secrets.clone());
        Arc::new(move |failure: &Failure, status: &ServerStatus| {
            collected.add(failure_warning(failure, status, &mut secrets.clone()));
        })
    };
    client.start(&configs, &on_failure)?;
    let never = || false;
    for config in configs.iter().filter(|config| config.required) {
        let failed = client.wait_started(Some(&config.name), None, &never);
        if let Some(failure) = failed.into_iter().next() {
            client.shutdown();
            let message = redact(failure.error.message(), &mut secrets.clone());
            return Err(RuneError::new(failure.error.code(), message));
        }
    }
    let limit = match settings.mcp_tools {
        // Every tool is offered by name, so every name has to be known.
        McpTools::Eager => None,
        McpTools::Auto => Some(FIRST_LISTING_WAIT),
        McpTools::Deferred => Some(Duration::ZERO),
    };
    client.wait_started(None, limit, &never);
    let mut warnings = collected.take();
    for status in client.status() {
        warnings.extend(status.warnings.into_iter().filter(|warning| {
            warning.starts_with("MCP server ") && warning.contains(" has no tool ")
        }));
    }
    Ok(Some(Connection {
        client: Some(client),
        warnings,
        servers,
    }))
}

/// The state of a server of the project that nobody has approved as it is now.
const WAITS: &str = "waiting for your approval: rune projects approve";

/// Sends a stored login's token to an HTTP server.
fn attach_login(client: &Client, name: &str, config: &ServerConfig, paths: &Paths) {
    if config.transport.kind() != "http" || config.transport.has_authorization() {
        return;
    }
    let directory = crate::mcp_oauth::directory(paths);
    if let Some(login) = crate::mcp_oauth::StoredLogin::load(
        name,
        config,
        &directory,
        crate::mcp_oauth::token_store(paths),
    ) {
        client.authorize_with(name, Arc::new(login));
    }
}

/// Runs `rune mcp login <server>` or `rune mcp logout <server>` for an HTTP
/// server declared in the user file or approved in the project file.
pub fn login_command(
    settings: &Settings,
    paths: &Paths,
    launch: &Launch,
    workspace: &Utf8Path,
    out: &mut dyn std::io::Write,
) -> Result<()> {
    let [action, name] = launch.args.as_slice() else {
        return Err(RuneError::invalid_field(
            "action",
            "expected `rune mcp login <server>` or `rune mcp logout <server>`",
        ));
    };
    let open_browser = std::env::var("RUNE_MCP_LOGIN_NO_BROWSER").as_deref() != Ok("1");
    login_server(
        settings,
        paths,
        workspace,
        name,
        action == "logout",
        open_browser,
        out,
    )
    .map(|_| ())
}

/// Logs in to, or out of, one HTTP server, returning its resolved configuration.
pub fn login_server(
    settings: &Settings,
    paths: &Paths,
    workspace: &Utf8Path,
    name: &str,
    logout: bool,
    open_browser: bool,
    out: &mut dyn std::io::Write,
) -> Result<ServerConfig> {
    let workspace = trust::canonical_workspace(workspace);
    let mut warnings = Vec::new();
    let (_, entry, source) = all_entries(&workspace, settings, &mut warnings)?
        .into_iter()
        .find(|(declared, _, _)| declared == name)
        .ok_or_else(|| unknown_server(name))?;
    if source == "project" {
        let trust = TrustStore::load(&paths.trust_file())?;
        let approvals = crate::project_trust::load(paths)?;
        if decision(&trust, &approvals, &workspace, name, &entry) != Decision::Approved {
            return Err(RuneError::new(
                ErrorCode::PermissionDenied,
                refusal(&trust, &approvals, &workspace, name),
            )
            .with_hint("review it with rune projects status"));
        }
    }
    if transport_kind(&entry) != "http" {
        return Err(RuneError::invalid_field(
            "server",
            format!("MCP server {name} is not an HTTP server; only HTTP servers log in"),
        ));
    }
    let secrets = RefCell::new(Vec::new());
    let config = resolve(name, &entry, &workspace, settings, &secrets).map_err(|error| {
        RuneError::new(
            error.code(),
            redact(error.message(), &mut secrets.borrow_mut()),
        )
    })?;
    let directory = crate::mcp_oauth::directory(paths);
    let store = crate::mcp_oauth::token_store(paths);
    if logout {
        let removed = crate::mcp_oauth::logout(name, &config, &directory, &store)?;
        writeln!(
            out,
            "{}",
            if removed {
                format!("logged out of {name}")
            } else {
                format!("not logged in to {name}")
            }
        )?;
        return Ok(config);
    }
    let user = settings.mcp_servers.get(name).filter(|_| source == "user");
    let target = crate::mcp_oauth::Target {
        name,
        config: &config,
        client_id: user.and_then(|server| server.oauth_client_id.as_deref()),
        scope: user.and_then(|server| server.oauth_scope.as_deref()),
    };
    crate::mcp_oauth::login(&target, &directory, &store, out, open_browser).map_err(|error| {
        RuneError::new(
            error.code(),
            redact(error.message(), &mut secrets.borrow_mut()),
        )
    })?;
    Ok(config)
}

/// What `rune mcp call` was asked to run.
#[derive(Clone, Debug, PartialEq)]
pub struct CallRequest {
    server: String,
    tool: String,
    arguments: Value,
}

/// Reads `rune mcp call <server> <tool> [arguments-json]`. Every error it
/// returns is a usage error: nothing has been read or started yet.
pub fn parse_call(launch: &Launch) -> Result<CallRequest> {
    let (server, tool, arguments) = match launch.args.as_slice() {
        [_, server, tool] => (server, tool, None),
        [_, server, tool, arguments] => (server, tool, Some(arguments)),
        _ => {
            return Err(RuneError::invalid_field(
                "arguments",
                "expected `rune mcp call <server> <tool> [arguments-json]`",
            ));
        }
    };
    let arguments = match arguments {
        None => json!({}),
        Some(text) => serde_json::from_str::<Value>(text).map_err(|err| {
            RuneError::invalid_field(
                "arguments",
                format!("the arguments are not valid JSON: {err}"),
            )
            .with_hint(r#"pass one JSON object, such as '{"query":"rune"}'"#)
        })?,
    };
    if !arguments.is_object() {
        return Err(
            RuneError::invalid_field("arguments", "the arguments must be a JSON object")
                .with_hint(r#"pass one JSON object, such as '{"query":"rune"}'"#),
        );
    }
    Ok(CallRequest {
        server: server.clone(),
        tool: tool.clone(),
        arguments,
    })
}

/// What one `rune mcp call` returned: the tool's content and whether the
/// server reported the call as failed.
#[derive(Clone, Debug, Serialize)]
pub struct CallResult {
    content: Value,
    #[serde(rename = "isError")]
    is_error: bool,
}

impl CallResult {
    /// Whether the tool reported an error.
    #[must_use]
    pub fn is_error(&self) -> bool {
        self.is_error
    }

    /// The text blocks of the content, one after another, in full.
    #[must_use]
    pub fn text(&self) -> String {
        self.content
            .as_array()
            .map(|blocks| {
                blocks
                    .iter()
                    .filter_map(|block| block.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default()
    }
}

/// Runs one tool of one server from the shell, with the configuration, trust
/// rules and environment an interactive session uses.
pub fn call(
    settings: &Settings,
    paths: &Paths,
    workspace: &Utf8Path,
    request: &CallRequest,
) -> Result<CallResult> {
    let workspace = trust::canonical_workspace(workspace);
    let mut warnings = Vec::new();
    let name = request.server.as_str();
    let (_, entry, source) = all_entries(&workspace, settings, &mut warnings)?
        .into_iter()
        .find(|(declared, _, _)| declared == name)
        .ok_or_else(|| {
            unknown_server(name).with_hint("list the configured servers with rune mcp list")
        })?;
    if source == "project" {
        let trust = TrustStore::load(&paths.trust_file())?;
        let approvals = crate::project_trust::load(paths)?;
        if decision(&trust, &approvals, &workspace, name, &entry) != Decision::Approved {
            return Err(RuneError::new(
                ErrorCode::PermissionDenied,
                refusal(&trust, &approvals, &workspace, name),
            )
            .with_hint("review it with rune projects status, then run rune projects approve"));
        }
    }
    if entry.get("enabled").and_then(Value::as_bool) == Some(false) {
        return Err(RuneError::new(
            ErrorCode::InvalidState,
            format!("MCP server {name} is disabled"),
        )
        .with_hint("set enabled = true in its declaration to call it"));
    }
    let kind = transport_kind(&entry);
    if settings.offline && kind != "stdio" {
        return Err(RuneError::new(
            ErrorCode::InvalidState,
            format!("MCP server {name} is remote and Rune is offline"),
        )
        .with_hint("run without --offline to reach it"));
    }
    let secrets = RefCell::new(Vec::new());
    let clean = |error: &RuneError| {
        let mut cleaned = RuneError::new(
            error.code(),
            redact(error.message(), &mut secrets.borrow_mut()),
        );
        if let Some(hint) = error.hint() {
            cleaned = cleaned.with_hint(redact(hint, &mut secrets.borrow_mut()));
        }
        cleaned
    };
    let config = resolve(name, &entry, &workspace, settings, &secrets).map_err(|e| clean(&e))?;
    let client = Client::new(&settings.limits);
    // A listing this call receives gives the next session a head start.
    client.cache_tools_in(paths.mcp_tools_dir());
    if let Some(tools) = entry_tools(&entry) {
        client.restrict_tools(name, tools);
    }
    attach_login(&client, name, &config, paths);
    let own_token = config.transport.has_authorization();
    let report = client.connect_all(&[config]).map_err(|e| clean(&e))?;
    if let Some(failure) = report.failed.into_iter().next() {
        client.shutdown();
        let error = clean(&failure.error);
        let hint = if failure.error.code() == ErrorCode::AuthenticationRequired && !own_token {
            format!("run rune mcp login {name}")
        } else {
            error.hint().map_or_else(
                || format!("check it with rune mcp check {name}"),
                str::to_owned,
            )
        };
        return Err(error.with_hint(hint));
    }
    let tools = client.tools();
    let Some(projected) = tools
        .iter()
        .find(|projected| projected.server_tool == request.tool)
    else {
        client.shutdown();
        let offered: Vec<_> = tools
            .iter()
            .map(|projected| projected.server_tool.as_str())
            .collect();
        let hint = if offered.is_empty() {
            format!("{name} offers no tools")
        } else {
            format!("{name} offers: {}", offered.join(", "))
        };
        return Err(RuneError::new(
            ErrorCode::NotFound,
            format!("MCP server {name} has no tool `{}`", request.tool),
        )
        .with_hint(hint));
    };
    let outcome = client.call(&projected.name, &request.arguments);
    client.shutdown();
    let outcome = outcome.map_err(|e| clean(&e))?;
    Ok(CallResult {
        content: outcome.content,
        is_error: outcome.is_error,
    })
}

/// What `/mcp` shows and controls: every server the session considered.
pub struct Panel {
    client: Option<Arc<Client>>,
    servers: Vec<Configured>,
}

impl Panel {
    #[must_use]
    pub fn new(client: Option<Arc<Client>>, servers: Vec<Configured>) -> Self {
        Self { client, servers }
    }

    /// The client behind the servers, when any could be connected.
    #[must_use]
    pub fn client(&self) -> Option<Arc<Client>> {
        self.client.clone()
    }

    /// One line per server: name, state, tool count and source.
    #[must_use]
    pub fn render(&self) -> String {
        if self.servers.is_empty() {
            return "no MCP servers are configured".to_owned();
        }
        let mut out = String::new();
        for server in &self.servers {
            let status = self
                .client
                .as_ref()
                .and_then(|client| client.server(&server.name));
            let disabled = self
                .client
                .as_ref()
                .is_some_and(|client| client.is_disabled(&server.name));
            let state = if disabled {
                "disabled".to_owned()
            } else if let Some(state) = &server.state {
                state.clone()
            } else {
                match &status {
                    Some(status) if status.connected => "connected".to_owned(),
                    Some(status) if status.starting && status.cached => {
                        "starting; offering cached tools".to_owned()
                    }
                    Some(status) if status.starting => "starting".to_owned(),
                    Some(status) if status.needs_login => "needs login".to_owned(),
                    Some(status) if status.unavailable => format!(
                        "unavailable: {}",
                        status.last_error.as_deref().unwrap_or("gone")
                    ),
                    Some(status) if status.cached => {
                        "not connected; offering cached tools".to_owned()
                    }
                    // Its last call was stopped, and its process with it.
                    Some(status) if status.last_error.is_none() && status.tools > 0 => {
                        "not connected; the next call starts it again".to_owned()
                    }
                    Some(status) => format!(
                        "failed: {}",
                        status.last_error.as_deref().unwrap_or("not connected")
                    ),
                    None => "failed: not connected".to_owned(),
                }
            };
            let (tools, notes) =
                status.map_or((0, Vec::new()), |status| (status.tools, status.warnings));
            if !out.is_empty() {
                out.push('\n');
            }
            let _ = write!(
                out,
                "{}  {state}  {tools} tools  ({})",
                server.name, server.source
            );
            for note in notes {
                let _ = write!(out, "\n  {note}");
            }
        }
        out
    }

    fn find(&self, name: &str) -> Result<&Configured> {
        self.servers
            .iter()
            .find(|server| server.name == name)
            .ok_or_else(|| unknown_server(name))
    }

    /// Whether the session considered no server at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.servers.is_empty()
    }

    /// The servers `settings` and the project name that this session did not start with.
    #[must_use]
    pub fn added(&self, settings: &Settings, workspace: &Utf8Path) -> Vec<String> {
        let workspace = trust::canonical_workspace(workspace);
        let entries = all_entries(&workspace, settings, &mut Vec::new()).unwrap_or_default();
        entries
            .into_iter()
            .filter(|(name, entry, _)| {
                let transport = transport_kind(entry);
                matches!(transport, "stdio" | "http" | "sse")
                    && !(settings.offline && transport != "stdio")
                    && entry.get("enabled").and_then(Value::as_bool) != Some(false)
                    && !self.servers.iter().any(|server| server.name == *name)
            })
            .map(|(name, _, _)| name)
            .collect()
    }

    /// Takes in a server that was added while the session runs, for it to be connected.
    /// A server of the project has to be approved as it is at the start of one.
    pub fn take_up(
        &mut self,
        name: &str,
        settings: &Settings,
        paths: &Paths,
        workspace: &Utf8Path,
    ) -> Result<()> {
        let workspace = trust::canonical_workspace(workspace);
        let client = self.client.clone().ok_or_else(|| unknown_server(name))?;
        let (_, entry, source) = all_entries(&workspace, settings, &mut Vec::new())?
            .into_iter()
            .find(|(known, _, _)| known == name)
            .ok_or_else(|| unknown_server(name))?;
        if source == "project" {
            let trust = TrustStore::load(&paths.trust_file())?;
            let approvals = crate::project_trust::load(paths)?;
            if decision(&trust, &approvals, &workspace, name, &entry) != Decision::Approved {
                return Err(RuneError::new(
                    ErrorCode::PermissionDenied,
                    format!("MCP server {name} is {WAITS}"),
                ));
            }
        }
        let secrets = RefCell::new(Vec::new());
        let config = resolve(name, &entry, &workspace, settings, &secrets).map_err(|error| {
            RuneError::new(
                error.code(),
                redact(error.message(), &mut secrets.borrow_mut()),
            )
        })?;
        if let Some(tools) = entry_tools(&entry) {
            client.restrict_tools(name, tools);
        }
        attach_login(&client, name, &config, paths);
        client.add(config)?;
        self.servers.push(Configured {
            name: name.to_owned(),
            source,
            state: None,
        });
        Ok(())
    }

    /// The client that connects one server again, for [`Client::reconnect`] on a thread
    /// that may wait for it.
    pub fn begin_reconnect(&mut self, name: &str) -> Result<Arc<Client>> {
        let configured = self.find(name)?;
        let client = self
            .client
            .clone()
            .filter(|client| client.server(name).is_some())
            .ok_or_else(|| {
                RuneError::new(
                    ErrorCode::InvalidState,
                    format!(
                        "MCP server {name} cannot be reconnected: it is {}",
                        configured.state.as_deref().unwrap_or("not started")
                    ),
                )
            })?;
        self.set_state(name, None);
        Ok(client)
    }

    /// Notes how connecting one server again ended, and says so.
    pub fn reconnected(&mut self, name: &str, result: Result<()>) -> Result<String> {
        if let Err(error) = &result
            && error.code() == ErrorCode::AuthenticationRequired
        {
            self.set_state(name, Some("needs login"));
        }
        result.map(|()| format!("reconnected MCP server {name}"))
    }

    fn set_state(&mut self, name: &str, state: Option<&str>) {
        if let Some(server) = self.servers.iter_mut().find(|server| server.name == name) {
            server.state = state.map(str::to_owned);
        }
    }

    /// After a login, sends the stored token to the server from its next connection on.
    pub fn logged_in(&self, name: &str, config: &ServerConfig, paths: &Paths) {
        if let Some(client) = &self.client {
            attach_login(client, name, config, paths);
        }
    }

    /// Refuses every later call to one server's tools for this session.
    pub fn disable(&mut self, name: &str) -> Result<String> {
        self.find(name)?;
        if let Some(client) = &self.client {
            client.disable(name);
        }
        self.set_state(name, Some("disabled"));
        Ok(format!("MCP server {name} is disabled for this session"))
    }
}

/// Combined schema bytes up to which `auto` advertises every MCP tool.
pub const EAGER_SCHEMA_BYTES: usize = 2_048;

/// Bytes the connected tools would add to every request, counted as the
/// compact JSON of each name, description and schema.
#[must_use]
pub fn combined_schema_bytes(tools: &[ProjectedTool]) -> usize {
    tools
        .iter()
        .map(|tool| {
            json!({
                "name": tool.name,
                "description": tool.description,
                "input_schema": tool.input_schema,
            })
            .to_string()
            .len()
        })
        .sum()
}

/// Whether the connected tools are advertised one by one rather than found
/// by search and called through `mcp_call`.
#[must_use]
pub fn is_eager(setting: McpTools, tools: &[ProjectedTool]) -> bool {
    match setting {
        McpTools::Eager => true,
        McpTools::Deferred => false,
        McpTools::Auto => combined_schema_bytes(tools) <= EAGER_SCHEMA_BYTES,
    }
}

/// Whether every provider takes a tool with this schema.
///
/// Claude's API refuses a request, and with it every one after it, for one tool that has a
/// parameter with other characters or a longer name, conditions at the top, or a keyword of
/// an earlier version of JSON Schema. A tool found by search has its schema in the text of
/// a result, where anything may stand.
#[must_use]
pub fn is_portable(schema: &Value) -> bool {
    /// Nesting past which a schema is not looked at.
    const MAX_DEPTH: usize = 64;
    fn is_current(schema: &Value, depth: usize) -> bool {
        match schema {
            Value::Object(object) => {
                !object.get("items").is_some_and(Value::is_array)
                    && !["exclusiveMinimum", "exclusiveMaximum", "required"]
                        .iter()
                        .any(|key| object.get(*key).is_some_and(Value::is_boolean))
                    && depth < MAX_DEPTH
                    && object
                        .values()
                        .all(|part| is_current(part, depth.saturating_add(1)))
            }
            Value::Array(parts) => parts
                .iter()
                .all(|part| is_current(part, depth.saturating_add(1))),
            _ => true,
        }
    }
    let names_pass = schema
        .get("properties")
        .and_then(Value::as_object)
        .is_none_or(|properties| {
            properties.keys().all(|name| {
                (1..=64).contains(&name.len())
                    && name.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-')
                    })
            })
        });
    names_pass
        && ["anyOf", "oneOf", "allOf"]
            .iter()
            .all(|key| schema.get(*key).is_none())
        && is_current(schema, 0)
}

/// Offers the connected tools to the model, deciding once how.
///
/// While a server is starting whose tools are not known, `auto` finds tools by
/// search: the tools a session offers may not grow later, and a search can.
///
/// Returns the client when its tools are advertised one by one, for the host
/// to route them by name. Otherwise registers `mcp_call` and the MCP-aware
/// `capability_search` over it and returns `None`; the registry then owns the
/// client.
pub fn attach(
    client: Arc<Client>,
    settings: &Settings,
    registry: &mut Registry,
    catalog: Arc<dyn Catalog>,
    cancellation: Cancellation,
) -> Result<Option<Arc<Client>>> {
    let unlisted = settings.mcp_tools == McpTools::Auto && client.awaits_listing();
    let tools = client.tools();
    let portable = tools.iter().all(|tool| is_portable(&tool.input_schema));
    if !unlisted && portable && is_eager(settings.mcp_tools, &tools) {
        return Ok(Some(client));
    }
    let directory: Arc<dyn McpDirectory> = Arc::new(ClientDirectory(client, cancellation));
    registry.insert(Box::new(McpCall::new(Arc::clone(&directory))))?;
    registry.replace(Box::new(CapabilitySearch::with_mcp(
        catalog,
        directory,
        settings.limits.get_usize(LimitName::McpSelectedSchemaBytes),
    )));
    Ok(None)
}

/// Appends every connected tool's schema to an advertisement.
pub fn append_tools(tools: &mut Vec<ToolSpec>, client: &Client) -> Result<()> {
    for tool in client.tools() {
        // One that a server added later: without it the others go on working.
        if !is_portable(&tool.input_schema) {
            continue;
        }
        if tools.iter().any(|existing| existing.name == tool.name) {
            return Err(RuneError::new(
                ErrorCode::AlreadyExists,
                format!("two tools are advertised as `{}`", tool.name),
            ));
        }
        tools.push(ToolSpec {
            name: tool.name,
            description: tool.description,
            input_schema: tool.input_schema,
        });
    }
    Ok(())
}

/// Calls one tool by its advertised name, as a tool result.
///
/// Either flag stops the call: the run's, and the one of the context it runs in.
pub fn call_tool(
    client: &Client,
    name: &str,
    arguments: &Value,
    cancellation: &Cancellation,
    context: &ExecutionContext,
) -> Result<ToolOutput> {
    cancellation.check()?;
    context.check_cancelled()?;
    let result = client.call_followed(
        name,
        arguments,
        &|| cancellation.is_cancelled() || context.is_cancelled(),
        // The row that is shown running is not that of a child's call.
        &|line| {
            if rune_agent::acting::name().is_none() {
                context.progress(line);
            }
        },
    );
    cancellation.check()?;
    context.check_cancelled()?;
    match result {
        Ok(outcome) => Ok(rune_tools::mcp_tools::tool_output(
            &outcome,
            context.accepts_images,
        )),
        Err(error) if error.code() == ErrorCode::Cancelled => Err(error),
        Err(error) => Ok(ToolOutput::from_error(&error)),
    }
}

/// The tools of a live client, for `mcp_call` and the search, with the run's
/// cancellation flag.
pub struct ClientDirectory(pub Arc<Client>, pub Cancellation);

impl McpDirectory for ClientDirectory {
    fn entries(&self) -> Vec<McpEntry> {
        self.0
            .tools()
            .into_iter()
            .map(|tool| McpEntry {
                server: tool.server,
                tool: tool.server_tool,
                description: tool.description,
                input_schema: tool.input_schema,
            })
            .collect()
    }

    fn ready(&self, server: Option<&str>) -> Vec<String> {
        self.0
            .wait_started(server, None, &|| self.1.is_cancelled())
            .into_iter()
            .map(|failure| format!("MCP server {} did not start", failure.server))
            .collect()
    }

    fn call(
        &self,
        server: &str,
        tool: &str,
        arguments: &Value,
        context: &ExecutionContext,
    ) -> Result<ToolOutput> {
        let name = self
            .0
            .tools()
            .into_iter()
            .find(|projected| projected.server == server && projected.server_tool == tool)
            .map(|projected| projected.name)
            .ok_or_else(|| {
                RuneError::new(ErrorCode::NotFound, format!("no MCP tool {server}/{tool}"))
            })?;
        call_tool(&self.0, &name, arguments, &self.1, context)
    }
}

/// Whether a project server may start: the workspace was approved, and the
/// server's definition is the one approved. Approval is bound to what the
/// server runs, not to its name, so a changed command needs approval again.
fn decision(
    trust: &TrustStore,
    approvals: &crate::project_trust::Approvals,
    workspace: &Utf8Path,
    name: &str,
    entry: &Value,
) -> Decision {
    if workspace_approves(trust, workspace, name)
        && approvals.server_approved(
            workspace,
            name,
            &crate::project_trust::definition_digest(entry),
        )
    {
        Decision::Approved
    } else if trust.decision(workspace) == Some(WorkspaceTrust::Rejected) {
        Decision::Rejected
    } else {
        Decision::Pending
    }
}

/// Whether the workspace's recorded decision covers the server by name.
fn workspace_approves(trust: &TrustStore, workspace: &Utf8Path, name: &str) -> bool {
    trust.is_trusted(workspace)
        || trust
            .approved_entries(workspace)
            .contains(&format!("server:{name}"))
}

/// Why a project server may not run: never approved, approved before its
/// definition was recorded, or changed since.
fn refusal(
    trust: &TrustStore,
    approvals: &crate::project_trust::Approvals,
    workspace: &Utf8Path,
    name: &str,
) -> String {
    if workspace_approves(trust, workspace, name) {
        format!(
            "MCP server {name} in .mcp.json {}",
            unapproved_reason(approvals, workspace, name)
        )
    } else {
        format!("MCP server {name} in .mcp.json is not approved")
    }
}

/// Why an approved project server's definition is not the approved one.
fn unapproved_reason(
    approvals: &crate::project_trust::Approvals,
    workspace: &Utf8Path,
    name: &str,
) -> &'static str {
    if approvals.server_recorded(workspace, name) {
        "changed since it was approved"
    } else {
        "was approved before its definition was recorded"
    }
}

/// The note for an approved server that was not started because its
/// definition changed since, or was never recorded.
fn changed_warning(
    approvals: &crate::project_trust::Approvals,
    workspace: &Utf8Path,
    name: &str,
) -> String {
    format!(
        "MCP server {name} in .mcp.json {} and was not started; \
         review it with rune projects status, then run rune projects approve",
        unapproved_reason(approvals, workspace, name)
    )
}

/// The definition digest of every project server, by name, for recording an
/// approval of the file as it is now.
pub fn project_server_digests(
    workspace: &Utf8Path,
    settings: &Settings,
) -> Result<SortedMap<String, String>> {
    let entries = project_entries(workspace, settings)?.into_iter();
    Ok(entries
        .map(|(name, entry)| {
            let digest = crate::project_trust::definition_digest(&entry);
            (name, digest)
        })
        .collect())
}

fn transport_kind(entry: &Value) -> &str {
    entry
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_else(|| {
            if entry.get("url").is_some() {
                "http"
            } else {
                "stdio"
            }
        })
}

/// The server declarations of the project file, as written, by name.
pub fn project_entries(
    workspace: &Utf8Path,
    settings: &Settings,
) -> Result<SortedMap<String, Value>> {
    let Some(text) = mcp_trust::read_project_document(workspace)? else {
        return Ok(SortedMap::new());
    };
    let document: Value = serde_json::from_str(&text).map_err(|_| {
        RuneError::new(
            ErrorCode::InvalidConfiguration,
            ".mcp.json is not valid JSON",
        )
    })?;
    let Some(entries) = document.get("mcpServers") else {
        return Ok(SortedMap::new());
    };
    let entries = entries.as_object().ok_or_else(|| {
        RuneError::invalid_field("mcpServers", "expected an object of server declarations")
    })?;
    let cap = settings.limits.get_usize(LimitName::ListEntries);
    if entries.len() > cap {
        return Err(RuneError::too_many(
            "mcpServers",
            entries.len(),
            cap,
            "servers",
        ));
    }
    Ok(entries.clone().into_iter().collect())
}

/// What the tool names of every server configured here begin with, approved,
/// enabled or not.
pub fn server_prefixes(workspace: &Utf8Path, settings: &Settings) -> Vec<String> {
    let project = project_entries(workspace, settings).unwrap_or_default();
    let names = settings.mcp_servers.keys().chain(project.keys());
    names
        .map(|name| rune_context::mcp::schema::wire_name(name, ""))
        .collect()
}

/// Only diagnostic fields are serialized, never transport configuration.
#[derive(Serialize)]
pub struct Report {
    workspace: String,
    servers: Vec<Server>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
}

#[derive(Serialize)]
struct Server {
    name: String,
    source: &'static str,
    transport: &'static str,
    trust: Decision,
    enabled: bool,
    required: bool,
    status: &'static str,
    startup_error: Option<StartupError>,
    #[serde(skip_serializing_if = "Option::is_none")]
    check: Option<Connectivity>,
}

#[derive(Serialize)]
struct Connectivity {
    protocol_version: Option<String>,
    tools: Vec<Tool>,
    warnings: Vec<String>,
    startup_timeout_ms: u64,
    operation_timeout_ms: u64,
    timed_out: bool,
}

#[derive(Serialize)]
struct Tool {
    name: String,
    server_tool: String,
}

#[derive(Serialize)]
struct StartupError {
    code: ErrorCode,
    message: String,
}

impl Report {
    pub fn check_failed(&self) -> bool {
        self.servers
            .iter()
            .any(|server| server.check.is_some() && server.status != "connected")
    }

    pub fn render(&self) -> String {
        let mut out = String::new();
        if self.servers.is_empty() {
            out.push_str("no MCP servers configured\n");
        }
        for server in &self.servers {
            let trust = match server.trust {
                Decision::Approved => "approved",
                Decision::Pending => "pending",
                Decision::Rejected => "rejected",
            };
            let _ = writeln!(
                out,
                "{}  {}  {}  {}  {}",
                server.name, server.source, server.transport, trust, server.status
            );
            if let Some(error) = &server.startup_error {
                let _ = writeln!(out, "  {}: {}", error.code, error.message);
            }
            if let Some(check) = &server.check {
                let _ = writeln!(
                    out,
                    "  protocol: {}; tools: {}",
                    check.protocol_version.as_deref().unwrap_or("unavailable"),
                    check.tools.len()
                );
                for tool in &check.tools {
                    let _ = writeln!(out, "  {} ({})", tool.server_tool, tool.name);
                }
                for warning in &check.warnings {
                    let _ = writeln!(out, "  warning: {warning}");
                }
                let _ = writeln!(
                    out,
                    "  timeouts: startup={} ms; operation={} ms; timed_out={}",
                    check.startup_timeout_ms, check.operation_timeout_ms, check.timed_out
                );
            }
        }
        for warning in &self.warnings {
            let _ = writeln!(out, "warning: {warning}");
        }
        out
    }
}

/// Attempts each eligible server separately so a required failure cannot hide
/// later failures. All child processes and connections close before returning.
pub fn run(
    settings: &Settings,
    paths: &Paths,
    launch: &Launch,
    workspace: &Utf8Path,
) -> Result<Report> {
    let (checking, selected) = match launch.args.as_slice() {
        [action] if action == "list" => (false, None),
        [action] if action == "check" => (true, None),
        [action, name] if action == "check" => (true, Some(name.as_str())),
        _ => {
            return Err(RuneError::invalid_field(
                "action",
                "expected `rune mcp add <name> <url or command>`, `rune mcp remove <name>`, `rune mcp list`, `rune mcp check [server]`, `rune mcp call <server> <tool> [arguments-json]`, `rune mcp login <server>`, `rune mcp logout <server>`, or `rune mcp import claude-desktop <file>`",
            ));
        }
    };
    let workspace = trust::canonical_workspace(workspace);
    let mut report = Report {
        workspace: rune_core::paths::display_path(workspace.as_str()),
        servers: Vec::new(),
        warnings: Vec::new(),
    };
    let entries = all_entries(&workspace, settings, &mut report.warnings)?;
    if entries.is_empty() {
        return empty_report(report, selected);
    }
    let trust = TrustStore::load(&paths.trust_file())?;
    let approvals = crate::project_trust::load(paths)?;
    if let Some(name) = selected
        && !entries.iter().any(|(declared, _, _)| declared == name)
    {
        return Err(unknown_server(name));
    }
    for (name, entry, source) in entries {
        if selected.is_some_and(|selected| selected != name) {
            continue;
        }
        let scope = Scope {
            workspace: &workspace,
            trust: &trust,
            approvals: &approvals,
            settings,
            paths,
            checking,
        };
        report.servers.push(inspect(&name, &entry, source, scope));
    }
    Ok(report)
}

/// One server as `rune doctor` reports it.
pub struct DoctorServer {
    /// The server name.
    pub name: String,
    /// Tools it offered, or why it did not connect.
    pub outcome: std::result::Result<usize, (ErrorCode, String)>,
}

/// Connects every enabled user server and approved project server, as
/// `rune mcp check` does, for `rune doctor`. Servers that are disabled,
/// unapproved or skipped offline are left out.
///
/// # Errors
///
/// Fails when the configured servers cannot be read.
pub fn doctor_servers(
    settings: &Settings,
    paths: &Paths,
    workspace: &Utf8Path,
) -> Result<Vec<DoctorServer>> {
    let workspace = trust::canonical_workspace(workspace);
    let mut warnings = Vec::new();
    let entries = all_entries(&workspace, settings, &mut warnings)?;
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    let trust = TrustStore::load(&paths.trust_file())?;
    let approvals = crate::project_trust::load(paths)?;
    let mut servers = Vec::new();
    for (name, entry, source) in entries {
        let scope = Scope {
            workspace: &workspace,
            trust: &trust,
            approvals: &approvals,
            settings,
            paths,
            checking: true,
        };
        let server = inspect(&name, &entry, source, scope);
        let outcome = match server.status {
            "connected" => Ok(server.check.map_or(0, |check| check.tools.len())),
            "failed" => Err(server.startup_error.map_or(
                (ErrorCode::Internal, "the server did not start".to_owned()),
                |error| (error.code, error.message),
            )),
            _ => continue,
        };
        servers.push(DoctorServer { name, outcome });
    }
    Ok(servers)
}

fn unknown_server(name: &str) -> RuneError {
    RuneError::new(ErrorCode::NotFound, format!("no MCP server named `{name}`"))
}

fn empty_report(report: Report, selected: Option<&str>) -> Result<Report> {
    match selected {
        Some(name) => Err(unknown_server(name)),
        None => Ok(report),
    }
}

/// What every inspected server is checked against.
#[derive(Clone, Copy)]
struct Scope<'a> {
    workspace: &'a Utf8Path,
    trust: &'a TrustStore,
    approvals: &'a crate::project_trust::Approvals,
    settings: &'a Settings,
    paths: &'a Paths,
    checking: bool,
}

fn inspect(name: &str, entry: &Value, source: &'static str, scope: Scope<'_>) -> Server {
    let Scope {
        workspace,
        trust,
        approvals,
        settings,
        paths,
        checking,
    } = scope;
    // User servers need no project trust.
    let decision = if source == "user" {
        Decision::Approved
    } else {
        decision(trust, approvals, workspace, name, entry)
    };
    let kind = transport_kind(entry);
    let transport = match kind {
        "stdio" => "stdio",
        "http" => "http",
        "sse" => "sse",
        _ => "unknown",
    };
    let mut server = Server {
        name: name.to_owned(),
        source,
        transport,
        trust: decision,
        enabled: entry
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        required: entry
            .get("required")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        status: "blocked",
        startup_error: None,
        check: checking.then(|| Connectivity {
            protocol_version: None,
            tools: Vec::new(),
            warnings: Vec::new(),
            startup_timeout_ms: settings.limits.get_bytes(LimitName::McpStartupTimeoutMs),
            operation_timeout_ms: settings.limits.get_bytes(LimitName::McpOperationTimeoutMs),
            timed_out: false,
        }),
    };
    // A disabled server runs nothing, whatever its approval says.
    if !server.enabled {
        server.status = "disabled";
        return server;
    }
    if decision != Decision::Approved {
        return server;
    }
    if settings.offline && transport != "stdio" {
        server.status = "offline";
        return server;
    }

    let secrets = RefCell::new(Vec::new());
    let result = resolve(name, entry, workspace, settings, &secrets).and_then(|config| {
        let client = Client::new(&settings.limits);
        if let Some(tools) = entry_tools(entry) {
            client.restrict_tools(name, tools);
        }
        attach_login(&client, name, &config, paths);
        // A separate client preserves required semantics while observing every
        // server, including those after a required server that fails.
        let result = client.connect_all(&[config]);
        if let Some(check) = &mut server.check {
            if let Some(status) = client.server(name) {
                check.protocol_version = status.protocol_version;
                check.warnings = status.warnings;
            }
            check.tools = client
                .tools()
                .into_iter()
                .map(|tool| Tool {
                    name: tool.name,
                    server_tool: tool.server_tool,
                })
                .collect();
        }
        client.shutdown();
        let report = result?;
        match report.failed.into_iter().next() {
            Some(failure) => Err(failure.error),
            None => Ok(()),
        }
    });
    let mut secrets = secrets.into_inner();
    if let Some(check) = &mut server.check {
        for tool in &mut check.tools {
            tool.name = redact(&tool.name, &mut secrets);
            tool.server_tool = redact(&tool.server_tool, &mut secrets);
        }
        for warning in &mut check.warnings {
            *warning = redact(warning, &mut secrets);
        }
    }
    match result {
        Ok(()) => server.status = "connected",
        Err(error) => {
            server.status = "failed";
            if let Some(check) = &mut server.check {
                check.timed_out = error.code() == ErrorCode::Timeout;
            }
            server.startup_error = Some(StartupError {
                code: error.code(),
                message: redact(error.message(), &mut secrets),
            });
        }
    }
    server
}

/// Whether an `Authorization` header is written out rather than taken from the
/// environment. It would be a token in a file that is copied and shared.
#[must_use]
pub fn is_literal_authorization(name: &str, value: &str) -> bool {
    name.eq_ignore_ascii_case("authorization")
        && mcp_trust::expand_template(value, Utf8Path::new(""), &|_| None).is_ok()
}

/// What is said about such a header.
pub const LITERAL_AUTHORIZATION: &str = "an `Authorization` header takes its value from a variable \
     without a default, as in `Bearer ${TOKEN}`; one that is written out is not accepted";

fn resolve(
    name: &str,
    entry: &Value,
    workspace: &Utf8Path,
    settings: &Settings,
    secrets: &RefCell<Vec<String>>,
) -> Result<ServerConfig> {
    // The reason names keys and never quotes a value, which may be a secret.
    let invalid = |why: &str| {
        RuneError::new(
            ErrorCode::InvalidConfiguration,
            format!("invalid MCP server declaration: {why}"),
        )
    };
    if entry.get("type").is_some_and(|value| !value.is_string()) {
        return Err(invalid("`type` is not a string"));
    }
    for field in ["enabled", "required"] {
        if entry.get(field).is_some_and(|value| !value.is_boolean()) {
            return Err(invalid(&format!("`{field}` is not true or false")));
        }
    }
    // A server of the user's comes before a project's of the same name.
    let file = match &settings.user_config_path {
        Some(file) if settings.mcp_servers.contains_key(name) => file.clone(),
        _ => workspace.join(mcp_trust::PROJECT_FILE),
    };
    let file = rune_core::paths::display_path(file.as_str());
    let single = json!({"mcpServers": {name: entry}});
    let declared = mcp_trust::parse_project_file(&single.to_string(), Utf8Path::new(&*file))
        .map_err(|error| invalid(error.message()))?;
    let raw = declared
        .first()
        .ok_or_else(|| invalid("it declares nothing"))?;
    if raw
        .headers
        .iter()
        .any(|(name, value)| is_literal_authorization(name, value))
    {
        return Err(invalid(LITERAL_AUTHORIZATION));
    }
    secrets.borrow_mut().extend(raw.headers.values().cloned());
    secrets
        .borrow_mut()
        .extend(raw.environment.values().cloned());
    let env = |variable: &str| {
        let value = std::env::var(variable).ok();
        if let Some(value) = &value {
            secrets.borrow_mut().push(value.clone());
        }
        value
    };
    let mut expanded = mcp_trust::expand_approved(raw, Decision::Approved, workspace, &env)?;
    secrets
        .borrow_mut()
        .extend(expanded.headers.values().cloned());
    secrets
        .borrow_mut()
        .extend(expanded.environment.values().cloned());
    let kind = transport_kind(entry);
    if kind == "sse" {
        return Err(rune_context::mcp::client::legacy_sse(name));
    }
    // Apart from the rest, which is parsed as a document.
    let own = expanded
        .headers
        .keys()
        .find(|name| name.eq_ignore_ascii_case("authorization"))
        .cloned();
    let authorization = own.and_then(|name| expanded.headers.remove(&name));
    let transport = match kind {
        "stdio" if entry.get("url").is_none() => json!({
            "transport": "stdio", "command": expanded.command, "environment": expanded.environment
        }),
        "http" if entry.get("command").is_none() => {
            let url = entry
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("a server of type http needs a `url`"))?;
            let url = mcp_trust::expand_template(url, workspace, &env)?;
            secrets.borrow_mut().push(url.clone());
            json!({"transport": "http", "url": url, "headers": expanded.headers})
        }
        "stdio" => return Err(invalid("a server of type stdio takes no `url`")),
        "http" => return Err(invalid("a server of type http takes no `command`")),
        _ => return Err(invalid("`type` is neither stdio nor http")),
    };
    let config = ServerConfig::parse(&json!({
        "name": name,
        "transport": transport,
        "required": entry.get("required").and_then(Value::as_bool).unwrap_or(false),
        "startup_timeout_ms": settings.limits.get_bytes(LimitName::McpStartupTimeoutMs),
        "operation_timeout_ms": settings.limits.get_bytes(LimitName::McpOperationTimeoutMs),
        "restart_limit": settings.limits.get_bytes(LimitName::McpRestartLimit),
    }))
    .and_then(|config| match authorization {
        Some(value) => config.with_authorization(value),
        None => Ok(config),
    });
    config
        .map(|config| config.in_directory(workspace))
        .map_err(|error| invalid(error.message()))
}

fn redact(message: &str, secrets: &mut [String]) -> String {
    rune_core::sort::by_key(secrets, |value| std::cmp::Reverse(value.len()));
    let mut message = message.to_owned();
    for secret in secrets.iter().filter(|value| !value.is_empty()) {
        message = message.replace(secret, "<redacted>");
    }
    // Keep untrusted diagnostics on one terminal line in the text view.
    message.chars().filter(|ch| !ch.is_control()).collect()
}

/// Decides a call by the rules, holding a deferred `mcp_call` to any rule
/// written for the tool's own name as well, so deferring a server never
/// loosens what a user set. The stricter of the two answers wins.
pub fn decide_call(
    rules: &rune_policy::rules::RuleSet,
    mode: rune_core::config::PermissionMode,
    name: &str,
    target: Option<&str>,
    workspace: &Utf8Path,
) -> (rune_policy::decision::Outcome, String) {
    use rune_policy::decision::Outcome;
    let decided = rune_agent::turn::decide_call_in_workspace(rules, mode, name, target, workspace);
    let Some((server, tool)) = target
        .filter(|_| name == "mcp_call")
        .and_then(|target| target.strip_prefix("mcp:"))
        .and_then(|target| target.split_once('/'))
    else {
        return decided;
    };
    let direct_name = rune_context::mcp::schema::wire_name(server, tool);
    let fallback = rune_policy::decision::mode_default(mode);
    if !rules
        .evaluate_in_workspace(&direct_name, "", fallback, workspace)
        .from_rule
    {
        return decided;
    }
    let direct =
        rune_agent::turn::decide_call_in_workspace(rules, mode, &direct_name, None, workspace);
    let rank = |outcome: Outcome| match outcome {
        Outcome::Allow => 0,
        Outcome::Ask => 1,
        Outcome::Deny => 2,
    };
    if rank(direct.0) > rank(decided.0) {
        direct
    } else {
        decided
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each of the refused ones was tried on Claude's API.
    #[test]
    fn a_tool_a_provider_would_refuse_is_told_apart() {
        let with = |properties: Value| json!({"type": "object", "properties": properties});
        for schema in [
            with(json!({"a": {"type": "string"}, "b-c.d_1": {"type": "integer"}})),
            with(json!({"a": {"type": "object", "properties": {"$x": {"type": "string"}}}})),
            with(json!({"a": {"type": "string", "nullable": true}})),
            with(json!({"items": {"type": "string"}, "required": {"type": "boolean"}})),
            json!({"type": "object"}),
        ] {
            assert!(is_portable(&schema), "{schema}");
        }
        for schema in [
            with(json!({"$vectorSearch": {"type": "string"}})),
            with(json!({"my name": {"type": "string"}})),
            with(json!({"a".repeat(65): {"type": "string"}})),
            with(json!({"": {"type": "string"}})),
            with(json!({"a": {"type": "array", "items": [{"type": "string"}]}})),
            with(json!({"a": {"type": "integer", "minimum": 0, "exclusiveMinimum": true}})),
            json!({"type": "object", "anyOf": [{"required": ["a"]}]}),
        ] {
            assert!(!is_portable(&schema), "{schema}");
        }
    }

    #[test]
    fn an_approval_without_a_recorded_definition_is_not_called_a_change() {
        let workspace = Utf8Path::new("/tmp/rune-mcp-approval");
        let entry = serde_json::json!({"command": "server"});
        let mut trust = TrustStore::new();
        trust.approve(workspace);
        let mut approvals = crate::project_trust::Approvals::default();
        // Approved before definitions were kept: refused, and told so.
        assert_eq!(
            decision(&trust, &approvals, workspace, "db", &entry),
            Decision::Pending
        );
        let refused = refusal(&trust, &approvals, workspace, "db");
        assert!(
            refused.contains("approved before its definition was recorded"),
            "{refused}"
        );
        assert!(changed_warning(&approvals, workspace, "db").contains("before its definition"));
        // A recorded definition that differs is a change.
        approvals.approve_servers(
            workspace,
            SortedMap::from([("db".to_owned(), "other".to_owned())]),
        );
        let refused = refusal(&trust, &approvals, workspace, "db");
        assert!(
            refused.contains("changed since it was approved"),
            "{refused}"
        );
        // The recorded definition itself runs.
        approvals.approve_servers(
            workspace,
            SortedMap::from([(
                "db".to_owned(),
                crate::project_trust::definition_digest(&entry),
            )]),
        );
        assert_eq!(
            decision(&trust, &approvals, workspace, "db", &entry),
            Decision::Approved
        );
    }

    #[test]
    fn a_rule_for_the_direct_name_holds_a_deferred_call() {
        use rune_core::config::PermissionMode;
        use rune_policy::decision::{Layer, Outcome};
        use rune_policy::rules::{Rule, RuleSet};
        let workspace = Utf8Path::new("/tmp/rune-mcp-rules");
        let mut rules = RuleSet::new();
        rules.push(Rule::allow("mcp_call", "*", Layer::User));
        rules.push(Rule::deny("mcp_github_delete_repo", "*", Layer::User));
        let decide = |target: &str| {
            decide_call(
                &rules,
                PermissionMode::Auto,
                "mcp_call",
                Some(target),
                workspace,
            )
            .0
        };
        assert_eq!(decide("mcp:github/delete_repo"), Outcome::Deny);
        // With no rule for the direct name, the rule for mcp_call stands.
        assert_eq!(decide("mcp:github/list_issues"), Outcome::Allow);
        // Other tools are decided as before.
        assert_eq!(
            decide_call(
                &rules,
                PermissionMode::Auto,
                "mcp_github_delete_repo",
                None,
                workspace
            )
            .0,
            Outcome::Deny
        );
    }

    fn tool(server: &str, name: &str, schema_bytes: usize) -> ProjectedTool {
        ProjectedTool {
            name: format!("mcp_{server}_{name}"),
            server: server.to_owned(),
            server_tool: name.to_owned(),
            description: String::new(),
            input_schema: json!({ "type": "object", "description": "d".repeat(schema_bytes) }),
        }
    }

    #[test]
    fn the_mode_follows_the_setting_and_the_combined_schema_size() {
        let small = [tool("one", "a", 850), tool("one", "b", 850)];
        let combined = combined_schema_bytes(&small);
        assert!((1_800..=2_048).contains(&combined), "{combined}");
        assert!(is_eager(McpTools::Auto, &small));
        assert!(!is_eager(McpTools::Deferred, &small));

        let many: Vec<_> = (0..40)
            .map(|index| tool("big", &format!("tool_{index}"), 40))
            .collect();
        assert!(combined_schema_bytes(&many) > EAGER_SCHEMA_BYTES);
        assert!(!is_eager(McpTools::Auto, &many));

        let huge = [tool("huge", "a", 200_000)];
        assert!(is_eager(McpTools::Eager, &huge));
        assert!(!is_eager(McpTools::Auto, &huge));
        assert!(is_eager(McpTools::Auto, &[]));
    }
}

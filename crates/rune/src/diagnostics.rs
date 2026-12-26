//! Diagnostic commands.
//!
//! These answer "why is this not working" without starting a model turn.
//! Every check emits a stable name and a marker saying whether it passed,
//! warned, failed or could not run, with one line on how to fix it.

use std::fmt::Write as _;

use camino::Utf8Path;
use rune_core::budget::LimitName;
use rune_core::config::{self, Layer, Settings};
use rune_core::error::ErrorCode;
use rune_core::paths::Paths;
use serde::Serialize;

mod round_trip;

pub use round_trip::{estimate_line, provider_check};

/// Outcome of one diagnostic check.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The check passed.
    Ok,
    /// The check found something worth reporting that is not fatal.
    Warn,
    /// The check found a problem that prevents the command from working.
    Fail,
    /// The check could not run, and says why.
    Unknown,
}

/// One diagnostic check result.
#[derive(Clone, Debug, Serialize)]
pub struct Check {
    /// Stable name of the check.
    pub name: String,
    /// Outcome.
    pub outcome: Outcome,
    /// What was observed.
    pub detail: String,
    /// What to do about it, when something is wrong.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// Stable error code, when the check maps to one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<ErrorCode>,
}

impl Check {
    /// Builds a passing check.
    fn ok(name: &str, detail: impl Into<String>) -> Self {
        Self {
            name: name.to_owned(),
            outcome: Outcome::Ok,
            detail: detail.into(),
            hint: None,
            code: None,
        }
    }

    /// Builds a warning.
    fn warn(name: &str, detail: impl Into<String>) -> Self {
        Self {
            name: name.to_owned(),
            outcome: Outcome::Warn,
            detail: detail.into(),
            hint: None,
            code: None,
        }
    }

    /// Builds a failure.
    fn fail(name: &str, code: ErrorCode, detail: impl Into<String>) -> Self {
        Self {
            name: name.to_owned(),
            outcome: Outcome::Fail,
            detail: detail.into(),
            hint: None,
            code: Some(code),
        }
    }

    /// Attaches a repair hint.
    #[must_use]
    fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }
}

/// Full diagnostic report.
#[derive(Clone, Debug, Serialize)]
pub struct Report {
    /// Version of the running binary.
    pub version: String,
    /// Workspace the checks ran against.
    pub workspace: String,
    /// Resolved configuration roots.
    pub config_root: String,
    /// Resolved state root.
    pub state_root: String,
    /// Every check, in a stable order.
    pub checks: Vec<Check>,
}

impl Report {
    /// Returns the exit code implied by the report.
    #[must_use]
    pub fn exit_code(&self) -> i32 {
        i32::from(
            self.checks
                .iter()
                .any(|check| check.outcome == Outcome::Fail),
        )
    }

    /// Renders the report as text.
    #[must_use]
    pub fn render(&self) -> String {
        let mut out = format!(
            "{}\nworkspace {}\nconfig    {}\nstate     {}\n\n",
            self.version, self.workspace, self.config_root, self.state_root
        );
        for check in &self.checks {
            let _ = writeln!(
                out,
                "{} {:<14} {}",
                marker(check.outcome),
                check.name,
                check.detail
            );
            if let Some(hint) = &check.hint {
                let _ = writeln!(out, "        fix: {hint}");
            }
        }
        out
    }
}

/// The text marker of an outcome.
const fn marker(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Ok => "ok     ",
        Outcome::Warn => "warning",
        Outcome::Fail => "problem",
        Outcome::Unknown => "skipped",
    }
}

impl Check {
    /// Builds a check that could not run, saying why.
    fn skipped(name: &str, detail: impl Into<String>) -> Self {
        Self {
            name: name.to_owned(),
            outcome: Outcome::Unknown,
            detail: detail.into(),
            hint: None,
            code: None,
        }
    }
}

/// How long the provider's model list may take.
const PROVIDER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Runs every check, in a stable order.
///
/// Only `update`, `provider`, `reviewer` and `mcp` contact anything,
/// each with its own timeout; with `--offline` they are skipped and no
/// connection is opened.
#[must_use]
pub fn run(settings: &Settings, paths: &Paths, workspace: &Utf8Path) -> Report {
    run_with(settings, paths, workspace, &|| {
        crate::upgrade::latest_release(UPDATE_TIMEOUT).map(|release| release.version)
    })
}

/// [`run`] with the release lookup supplied, so a test never reaches the network.
fn run_with(
    settings: &Settings,
    paths: &Paths,
    workspace: &Utf8Path,
    latest: &dyn Fn() -> rune_core::error::Result<String>,
) -> Report {
    let mut checks = vec![
        Check::ok("version", crate::version::version_line()),
        check_workspace(workspace),
        check_state_root(paths),
        check_legacy_layout(),
        update_check(settings, latest),
        check_terminal(),
        check_status(settings),
        windows_configuration(
            check_config_layers(settings),
            cfg!(windows),
            rune_core::paths::home_directory().as_deref(),
            &paths.config_root,
        ),
    ];
    let listed = if !settings.provider.is_configured() || settings.offline {
        None
    } else {
        Some(crate::provider_setup::fetch_catalog(
            settings,
            paths,
            PROVIDER_TIMEOUT,
        ))
    };
    let ids: Option<Vec<String>> = listed.as_ref().and_then(|listed| {
        listed.as_ref().ok().map(|catalog| {
            catalog
                .models
                .iter()
                .map(|model| model.id.clone())
                .collect()
        })
    });
    checks.push(listing_check(settings, paths, listed.as_ref()));
    checks.push(check_limits(settings));
    checks.extend(reviewer_check(settings, ids.as_deref()));
    let sandbox = check_sandbox(settings);
    let sandboxed = sandbox.outcome == Outcome::Ok;
    checks.push(sandbox);
    checks.push(if crate::sandbox::holds_to_hosts(settings) {
        network_hosts_check(settings, rune_exec::detect().holds_to_gate())
    } else {
        network_check(settings, sandboxed)
    });
    checks.push(web_search_check(settings, paths));
    checks.push(git_check());
    checks.push(checkpoints_check(crate::checkpoint::store_size(
        paths, workspace,
    )));
    checks.extend(copies_check(
        &rune_session::work_copy::Copies::new(paths).kept(),
    ));
    checks.extend(mcp_checks(settings, paths, workspace));
    let command_tools = crate::command_tools::load(settings, paths, workspace);
    checks.extend(command_tool_checks(&command_tools));
    let idle = crate::permissions::idle_rules(settings, workspace, &command_tools.all_names());
    if !idle.is_empty() {
        checks.push(Check::warn("permissions", idle.join("; ")));
    }
    if let Ok((_, left_out)) = crate::parts::skills(settings, paths, workspace)
        && !left_out.is_empty()
    {
        checks.push(Check::warn("instructions", left_out.join("; ")));
    }
    checks.push(shell_check(rune_exec::command::shell()));
    checks.push(disk_check(
        rune_exec::disk::free_bytes(&paths.state_root).or_else(|| {
            paths
                .state_root
                .parent()
                .and_then(rune_exec::disk::free_bytes)
        }),
        directory_size(&paths.sessions_dir()),
        paths,
    ));
    checks.push(proxy_check(&|name| std::env::var(name).ok()));
    checks.push(check_certificates(
        &rune_net::roots::Roots::from_environment(),
    ));

    Report {
        version: crate::version::version_line(),
        workspace: workspace.to_string(),
        config_root: paths.config_root.to_string(),
        state_root: paths.state_root.to_string(),
        checks,
    }
}

/// What every check looks at and how to fix its common failure: the source
/// of the troubleshooting page.
#[must_use]
pub fn catalogue() -> Vec<(&'static str, &'static str, &'static str)> {
    vec![
        ("version", "the running binary", "nothing to fix"),
        (
            "workspace",
            "the directory rune runs in",
            "run rune from a directory",
        ),
        (
            "state root",
            "where sessions and settings are kept",
            "make the directory writable",
        ),
        (
            "legacy state",
            "an older state layout",
            "move what you need into the state root",
        ),
        (
            "update",
            "whether a newer release exists",
            "run rune upgrade",
        ),
        (
            "terminal",
            "colours, keys and clipboard of this terminal",
            "use a terminal with the missing feature",
        ),
        (
            "session state",
            "who is told whether a session works, waits or is done",
            "set terminal_status, or use a terminal that knows OSC 7501",
        ),
        (
            "configuration",
            "every configuration layer",
            "fix or remove the named key",
        ),
        (
            "provider",
            "the endpoint, the key and the model",
            "run rune connect",
        ),
        (
            "limits",
            "limits changed from their defaults",
            "run rune limits to see each source",
        ),
        (
            "reviewer",
            "the model auto mode reviews actions with",
            "set review_model to a served model",
        ),
        (
            "sandbox",
            "what can restrict commands on this host",
            "install the named sandbox helper",
        ),
        (
            "network",
            "whether commands may use the network",
            "set shell_network or use /network",
        ),
        (
            "web search",
            "the service web_search asks, and whether it refuses Rune here",
            "run rune connect brave or rune connect tavily to use a key",
        ),
        (
            "git",
            "git, which undo of command changes needs",
            "install git",
        ),
        (
            "checkpoints",
            "the checkpoint store for this workspace",
            "run rune sessions prune",
        ),
        (
            "mcp",
            "every enabled MCP server",
            "fix the server or run rune mcp login",
        ),
        (
            "tools",
            "command tools and the file each is defined in",
            "fix the named definition or run rune projects approve",
        ),
        (
            "shell",
            "the shell commands run through",
            "set the shell setting",
        ),
        ("disk", "free space where sessions are kept", "free space"),
        (
            "proxy",
            "proxy variables in the environment",
            "unset a proxy that is wrong",
        ),
        (
            "certificates",
            "the certificate roots requests trust",
            "set SSL_CERT_FILE",
        ),
    ]
}

/// The terminal as its environment describes it; probing it would write to
/// a screen the report is being printed on.
fn check_terminal() -> Check {
    if !std::io::IsTerminal::is_terminal(&std::io::stdout()) {
        return Check::skipped("terminal", "standard output is not a terminal");
    }
    let env = rune_term::probe::TerminalEnv::from_lookup(|name| std::env::var(name).ok());
    Check::ok(
        "terminal",
        rune_term::probe::TerminalCaps::from_env(env).summary(),
    )
}

/// Who a session tells what it is doing, and why.
fn check_status(settings: &Settings) -> Check {
    const NAME: &str = "session state";
    if !settings.terminal_status {
        return Check::ok(NAME, "told to nobody; terminal_status is false");
    }
    if !std::io::IsTerminal::is_terminal(&std::io::stdout()) {
        return Check::skipped(NAME, "standard output is not a terminal");
    }
    let env = |name: &str| std::env::var(name).ok();
    // Asked as a session asks. The question shows nothing, and it is what
    // decides.
    let probe = rune_term::probe::run_once(
        rune_term::probe::TerminalEnv::from_lookup(env),
        env("RUNE_NO_PROBE").as_deref() != Some("1"),
    );
    let mut told = vec![
        if probe.caps.program_status {
            "the terminal, which answered that it knows OSC 7501"
        } else if probe.ran {
            "not the terminal by OSC 7501, it did not answer that it knows it"
        } else {
            "not the terminal by OSC 7501, it was not asked"
        }
        .to_owned(),
    ];
    if crate::session::supports_progress(env) {
        told.push("its progress sign, OSC 9;4".to_owned());
    }
    if let Some((program, _)) = crate::herdr::announced() {
        told.push(format!(
            "Herdr, which named {} in HERDR_BIN_PATH",
            program.display()
        ));
    }
    Check::ok(NAME, told.join("; "))
}

/// The provider: configured, reachable, accepting the key and listing the
/// model. `listed` is the model list request, when one was made.
fn listing_check(
    settings: &Settings,
    paths: &Paths,
    listed: Option<&rune_core::error::Result<rune_net::catalog::Catalog>>,
) -> Check {
    if !settings.provider.is_configured() {
        return Check::fail(
            "provider",
            ErrorCode::AuthenticationRequired,
            "no provider connected",
        )
        .with_hint("run rune connect");
    }
    if settings.model.trim().is_empty() {
        return Check::warn(
            "provider",
            format!("{} connected but no model is selected", settings.provider),
        )
        .with_hint("choose one from rune models");
    }
    let base_url = crate::provider_setup::configured_base_url(settings).unwrap_or_default();
    let Some(listed) = listed else {
        return Check::skipped("provider", "not checked: offline mode");
    };
    match listed {
        // Nothing was sent: there is no key to send.
        Err(err) if err.code() == ErrorCode::AuthenticationRequired && !answered(err) => {
            Check::fail("provider", err.code(), err.message())
                .with_hint(err.hint().unwrap_or("run rune connect"))
        }
        Err(err) if err.detail().observed.as_deref() == Some("http 401") => {
            let (source, hint) = key_source(settings, paths);
            Check::fail(
                "provider",
                err.code(),
                format!("the endpoint refused {source}"),
            )
            .with_hint(hint)
        }
        // It answered, so the address is right and the reason is its own.
        Err(err) if answered(err) => Check::fail("provider", err.code(), err.message())
            .with_hint(err.hint().unwrap_or("run rune connect")),
        Err(err) => Check::fail(
            "provider",
            err.code(),
            format!("{base_url} is not reachable: {}", err.message()),
        )
        // An unknown certificate and a proxy that wants a password say what helps.
        .with_hint(
            err.hint()
                .unwrap_or("check base_url, the network and proxy variables"),
        ),
        Ok(catalog)
            if !catalog
                .models
                .iter()
                .any(|model| model.id == settings.model) =>
        {
            Check::warn(
                "provider",
                format!("model {} is not listed by the endpoint", settings.model),
            )
            .with_hint("choose one from rune models")
        }
        Ok(_) => Check::ok(
            "provider",
            format!(
                "{} at {base_url}, {} accepted, model {} listed",
                settings.provider,
                if crate::chatgpt::signs_in(settings.provider.as_str()) {
                    "sign-in"
                } else {
                    "key"
                },
                settings.model
            ),
        ),
    }
}

/// Whether an error is what an endpoint answered, rather than a failure to
/// reach it or to find a key.
fn answered(err: &rune_core::error::RuneError) -> bool {
    err.detail()
        .observed
        .as_deref()
        .is_some_and(|observed| observed.starts_with("http "))
}

/// Where the key in use comes from, and what to do when it is refused.
///
/// An exported key wins over a stored one until another is given in its place.
fn key_source(settings: &Settings, paths: &Paths) -> (String, String) {
    if crate::chatgpt::signs_in(settings.provider.as_str()) {
        return (
            "your ChatGPT sign-in".to_owned(),
            format!("run rune connect {} to sign in again", settings.provider),
        );
    }
    let exported = rune_net::auth::exported(
        paths,
        settings.provider.as_str(),
        settings.api_key_env.as_deref(),
    );
    match exported {
        Some((name, _)) => (
            format!("the key from ${name}"),
            format!("correct ${name}, or run rune connect and give another key"),
        ),
        None => (
            "the key from the stored credential".to_owned(),
            "run rune connect".to_owned(),
        ),
    }
}

/// The reviewing model, in auto mode only, checked against the listed models.
fn reviewer_check(settings: &Settings, listed: Option<&[String]>) -> Option<Check> {
    if settings.permission_mode != config::PermissionMode::Auto {
        return None;
    }
    let Some(model) = crate::auto_review::reviewer_model(settings) else {
        return Some(Check::skipped("reviewer", "no model to review with"));
    };
    if listed.is_some_and(|ids| !ids.contains(&model)) {
        return Some(
            Check::warn(
                "reviewer",
                format!("auto mode reviews actions with {model}, which the endpoint does not list"),
            )
            .with_hint("set review_model to a model this endpoint serves"),
        );
    }
    Some(Check::ok(
        "reviewer",
        format!("auto mode reviews actions with {model}"),
    ))
}

/// How long the release lookup may take.
const UPDATE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Whether a newer release exists, from the same lookup `rune upgrade` uses.
///
/// A lookup that fails says why and is not a problem with this install.
fn update_check(
    settings: &Settings,
    latest: &dyn Fn() -> rune_core::error::Result<String>,
) -> Check {
    if settings.offline {
        return Check::skipped("update", "not checked: offline mode");
    }
    if settings.auto_upgrade == config::AutoUpgrade::Off {
        return Check::skipped(
            "update",
            "not checked: auto_upgrade is off; rune upgrade --check looks once",
        );
    }
    let current = crate::version::VERSION;
    match latest() {
        Ok(version) if crate::upgrade::is_newer(&version, current) => Check::warn(
            "update",
            format!("rune {version} is available; this is {current}"),
        )
        .with_hint("run rune upgrade"),
        Ok(version) => Check::ok("update", format!("up to date (latest release {version})")),
        Err(err) => Check::skipped("update", format!("not checked: {}", err.message())),
    }
}

/// Whether commands may use the network.
///
/// Only a sandbox restricts a command's network, so without one the answer is
/// that nothing does, whatever the setting says.
fn network_check(settings: &Settings, sandboxed: bool) -> Check {
    if !sandboxed {
        let detail = match (settings.allow_unsandboxed, settings.offline) {
            (true, false) => "commands run without a sandbox, so their network is not restricted",
            (true, true) => {
                "commands run without a sandbox, so their network is not restricted, even in \
                 offline mode"
            }
            (false, _) => "commands are refused here, since no sandbox can restrict them",
        };
        return Check::ok("network", detail);
    }
    let mut detail = if settings.shell_network {
        format!(
            "commands have network access ({})",
            settings.source_of("shell_network")
        )
    } else {
        "commands have no network access (default)".to_owned()
    };
    if settings.offline {
        detail.push_str("; offline mode");
    }
    Check::ok("network", detail)
}

/// The hosts commands are held to, or why they are refused instead.
fn network_hosts_check(settings: &Settings, held: Result<(), String>) -> Check {
    let hosts = crate::sandbox::listed_hosts(settings.network_hosts.as_deref().unwrap_or_default());
    match held {
        Ok(()) => Check::ok(
            "network",
            format!(
                "commands reach only {hosts} ({} network_hosts)",
                settings.source_of("network_hosts")
            ),
        ),
        Err(reason) => {
            let error = rune_exec::sandbox::not_held(&reason);
            let check = Check::warn(
                "network",
                format!("commands are refused: nothing here can hold them to {hosts}: {reason}"),
            );
            check.with_hint(error.hint().unwrap_or_default())
        }
    }
}

/// What `web_search` asks, from what is known without searching.
fn web_search_check(settings: &Settings, paths: &Paths) -> Check {
    if settings.offline || !settings.web_tools {
        let because = if settings.offline {
            "offline mode"
        } else {
            "web_tools is off"
        };
        return Check::skipped("web search", because);
    }
    if let Some((service, key)) = crate::search_service::configured(paths) {
        return Check::ok(
            "web search",
            format!(
                "{}, with the key from {}",
                service.label(),
                crate::provider_setup::source_name(key.source())
            ),
        );
    }
    let Some(ago) = crate::web_client::refused_ago(paths) else {
        return Check::ok("web search", "the search page that needs no key");
    };
    let hours = ago.as_secs() / 3600;
    let when = match hours {
        0 => "within the last hour".to_owned(),
        1 => "an hour ago".to_owned(),
        hours => format!("{hours} hours ago"),
    };
    Check::warn(
        "web search",
        format!(
            "the search page refused Rune {when}, so web_search is not offered for a day after"
        ),
    )
    .with_hint("run rune connect brave or rune connect tavily to search with a key")
}

/// The shell commands run through, named by its kind where the path alone
/// does not say which syntax it reads.
fn shell_check((path, kind): (String, rune_exec::ShellKind)) -> Check {
    let message = if kind == rune_exec::ShellKind::Posix {
        format!("commands run through {path}")
    } else {
        format!("commands run through {path} ({})", kind.label())
    };
    Check::ok("shell", message)
}

/// Git, which undoing command changes relies on.
fn git_check() -> Check {
    match std::process::Command::new("git")
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
    {
        Ok(output) if output.status.success() => {
            let text = String::from_utf8_lossy(&output.stdout);
            Check::ok(
                "git",
                text.trim().trim_start_matches("git version ").to_owned(),
            )
        }
        _ => Check::warn(
            "git",
            "git is not installed; changes made by commands cannot be undone",
        )
        .with_hint("install git"),
    }
}

/// The checkpoint store for this workspace.
fn checkpoints_check(size: Option<u64>) -> Check {
    match size {
        None => Check::ok("checkpoints", "checkpoint store for this workspace: none yet"),
        Some(bytes) if bytes > 1024 * 1024 * 1024 => Check::warn(
            "checkpoints",
            format!("checkpoint store for this workspace: {}", readable_size(bytes)),
        )
        .with_hint(
            "old sessions' checkpoints are removed automatically above 1 GiB; run rune sessions prune to remove sessions",
        ),
        Some(bytes) => Check::ok(
            "checkpoints",
            format!("checkpoint store for this workspace: {}", readable_size(bytes)),
        ),
    }
}

/// The copies subagents worked in whose changes are in no project; nothing when
/// there are none.
fn copies_check(kept: &[camino::Utf8PathBuf]) -> Option<Check> {
    let paths = kept
        .iter()
        .map(|path| path.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    (!kept.is_empty()).then(|| {
        Check::warn(
            "copies",
            format!("subagents left changes that were not brought back: {paths}"),
        )
        .with_hint("take over what you need, then delete the folder each lies in")
    })
}

/// Every enabled MCP server, connected once: one line for the servers that
/// connected and one problem per server that did not.
fn mcp_checks(settings: &Settings, paths: &Paths, workspace: &Utf8Path) -> Vec<Check> {
    let servers = match crate::mcp::doctor_servers(settings, paths, workspace) {
        Ok(servers) => servers,
        Err(err) => {
            return vec![
                Check::fail("mcp", err.code(), err.message().to_owned())
                    .with_hint("fix the [mcp_servers] configuration"),
            ];
        }
    };
    if servers.is_empty() {
        return vec![Check::ok("mcp", "no MCP servers")];
    }
    let connected: Vec<usize> = servers
        .iter()
        .filter_map(|server| server.outcome.as_ref().ok().copied())
        .collect();
    let mut checks = vec![Check::ok(
        "mcp",
        format!(
            "{} servers connected, {} tools",
            connected.len(),
            connected.iter().sum::<usize>()
        ),
    )];
    for server in &servers {
        if let Err((code, message)) = &server.outcome {
            let hint = if *code == ErrorCode::AuthenticationRequired {
                format!("run rune mcp login {}", server.name)
            } else {
                format!("run rune mcp check {} for details", server.name)
            };
            checks.push(
                Check::fail(&format!("mcp {}", server.name), *code, message.clone())
                    .with_hint(hint),
            );
        }
    }
    checks
}

/// Every command tool with the file it is defined in, then one warning per
/// definition that was refused and one for project tools left out until the
/// project is trusted.
fn command_tool_checks(loaded: &crate::command_tools::Loaded) -> Vec<Check> {
    let mut checks = Vec::new();
    if loaded.tools.is_empty() {
        checks.push(Check::ok("tools", "no command tools"));
    } else {
        let noun = if loaded.tools.len() == 1 {
            "command tool"
        } else {
            "command tools"
        };
        checks.push(Check::ok("tools", format!("{} {noun}", loaded.tools.len())));
        for (definition, origin) in &loaded.tools {
            let access = if definition.read_only {
                "read-only"
            } else {
                "asks in ask mode"
            };
            checks.push(Check::ok(
                "tools",
                format!(
                    "{} ({}, {access}) {}",
                    definition.name,
                    origin.as_str(),
                    definition.source
                ),
            ));
        }
    }
    for problem in &loaded.problems {
        checks.push(
            Check::warn("tools", problem.clone())
                .with_hint("fix the definition or remove the file"),
        );
    }
    for notice in loaded
        .skipped_notice()
        .into_iter()
        .chain(loaded.held.clone())
    {
        checks.push(Check::warn("tools", notice).with_hint("run rune projects approve"));
    }
    checks
}

/// Free space where sessions are kept, and what the sessions take.
fn disk_check(free: Option<u64>, sessions: u64, paths: &Paths) -> Check {
    const GIB: u64 = 1024 * 1024 * 1024;
    const MIB: u64 = 1024 * 1024;
    let Some(free) = free else {
        return Check::skipped("disk", "the free space could not be read");
    };
    let detail = format!(
        "{} free; sessions use {}",
        readable_size(free),
        readable_size(sessions)
    );
    let fix = format!("free space; sessions are under {}", paths.state_root);
    if free < 100 * MIB {
        Check::fail("disk", ErrorCode::IoFailure, detail).with_hint(fix)
    } else if free < GIB {
        Check::warn("disk", detail).with_hint(fix)
    } else {
        Check::ok("disk", detail)
    }
}

/// The proxy variables set, with any credentials in them hidden.
fn proxy_check(env: &dyn Fn(&str) -> Option<String>) -> Check {
    let mut shown = Vec::new();
    for name in ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY", "NO_PROXY"] {
        for spelling in [name.to_owned(), name.to_ascii_lowercase()] {
            if let Some(value) = env(&spelling).filter(|value| !value.is_empty()) {
                shown.push(format!("{spelling}={}", hide_credentials(&value)));
            }
        }
    }
    if shown.is_empty() {
        Check::ok("proxy", "no proxy variables")
    } else {
        Check::ok("proxy", shown.join(", "))
    }
}

/// `http://user:secret@proxy:8080` becomes `http://***@proxy:8080`.
fn hide_credentials(url: &str) -> String {
    let (scheme, rest) = url
        .split_once("://")
        .map_or(("", url), |(scheme, rest)| (scheme, rest));
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let (authority, path) = rest.split_at(authority_end);
    let Some((_, host)) = authority.rsplit_once('@') else {
        return url.to_owned();
    };
    let prefix = if scheme.is_empty() {
        String::new()
    } else {
        format!("{scheme}://")
    };
    format!("{prefix}***@{host}{path}")
}

/// The bytes the files under `dir` take.
fn directory_size(dir: &Utf8Path) -> u64 {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| match entry.metadata() {
            Ok(meta) if meta.is_dir() => camino::Utf8PathBuf::from_path_buf(entry.path())
                .map_or(0, |path| directory_size(&path)),
            Ok(meta) => meta.len(),
            Err(_) => 0,
        })
        .sum()
}

/// A byte count in the largest whole unit: `512 B`, `3 KiB`, `12 MiB`.
fn readable_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut value = bytes;
    let mut unit = 0_usize;
    while value >= 1024 && unit < 3 {
        value /= 1024;
        unit = unit.saturating_add(1);
    }
    format!("{value} {}", UNITS.get(unit).copied().unwrap_or("GiB"))
}

/// Reports which certificate roots provider and MCP requests trust.
fn check_certificates(roots: &rune_net::roots::Roots) -> Check {
    if roots.warning().is_some() {
        Check::warn("certificates", roots.describe())
    } else {
        Check::ok("certificates", roots.describe())
    }
}

/// Reports what this host can enforce for a command.
///
/// A host with no backend is reported rather than passed over: a command that
/// cannot be restricted is a fact the user needs before trusting one.
fn check_sandbox(settings: &Settings) -> Check {
    let backend = rune_exec::sandbox::detect();
    let support = backend.support();
    if backend.holds_commands() && !support.is_full() {
        let mut detail = format!(
            "{} holds commands, in part; {}",
            backend.name(),
            support.reason().unwrap_or_default()
        );
        if let Some(note) = rune_exec::sandbox::windows_container_shell_note() {
            detail = format!("{detail}. {note}");
        }
        return Check::ok("sandbox", detail);
    }
    let guidance = rune_exec::sandbox::guidance(&support);
    sandbox_check(backend.name(), support, settings, guidance)
}

/// Describes enforcement from the backend probe: a full backend passes, a
/// missing one is a warning while commands run without it and a problem while
/// they are refused, with how to get a working backend as the hint.
fn sandbox_check(
    name: &str,
    support: rune_exec::sandbox::Support,
    settings: &Settings,
    guidance: Option<String>,
) -> Check {
    let detail = match support {
        rune_exec::sandbox::Support::Full => {
            return Check::ok(
                "sandbox",
                format!("{name} restricts every process the command starts"),
            );
        }
        rune_exec::sandbox::Support::Partial { reason } => {
            format!("{name} cannot restrict every thread: {reason}")
        }
        rune_exec::sandbox::Support::Unsupported { reason } => {
            format!("{name} cannot restrict commands here: {reason}")
        }
    };
    let check = if settings.allow_unsandboxed {
        Check::warn(
            "sandbox",
            format!(
                "commands run without a sandbox (source: {})",
                settings.source_of("allow_unsandboxed")
            ),
        )
    } else {
        Check::fail("sandbox", ErrorCode::Unsupported, detail)
    };
    check.with_hint(guidance.unwrap_or_else(|| {
        "shell commands are refused on this host; pass `--allow-unsandboxed` to run without sandbox enforcement".to_owned()
    }))
}

/// Verifies the workspace is reachable and is a directory.
fn check_workspace(workspace: &Utf8Path) -> Check {
    match std::fs::metadata(workspace) {
        Ok(meta) if meta.is_dir() => Check::ok("workspace", workspace.as_str()),
        Ok(_) => Check::fail(
            "workspace",
            ErrorCode::UnsafePath,
            format!("{workspace} is not a directory"),
        )
        .with_hint("run rune from a directory"),
        Err(err) => Check::fail(
            "workspace",
            ErrorCode::NotFound,
            format!("{workspace} could not be read: {err}"),
        ),
    }
}

/// Verifies the state root can be created with the expected permissions.
fn check_state_root(paths: &Paths) -> Check {
    // A check changes nothing, so a root that does not exist yet is reported
    // rather than created.
    let root = paths.state_root.as_str();
    match std::fs::metadata(root) {
        Ok(meta) if meta.is_dir() && meta.permissions().readonly() => Check::fail(
            "state root",
            ErrorCode::PermissionDenied,
            format!("{root} is read-only"),
        )
        .with_hint("make the state root writable, or set RUNE_HOME"),
        Ok(meta) if meta.is_dir() => Check::ok("state root", root),
        Ok(_) => Check::fail(
            "state root",
            ErrorCode::InvalidConfiguration,
            format!("{root} is not a directory"),
        )
        .with_hint("move it aside, or set RUNE_HOME"),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            Check::ok("state root", format!("{root} (created on first use)"))
        }
        Err(err) => Check::fail(
            "state root",
            ErrorCode::PermissionDenied,
            format!("{root} cannot be read: {err}"),
        ),
    }
}

/// Reports any configuration layer that produced a diagnostic.
fn check_config_layers(settings: &Settings) -> Check {
    if settings.diagnostics.is_empty() {
        return Check::ok("configuration", "every layer parsed");
    }

    let summary = settings
        .diagnostics
        .iter()
        .map(|diagnostic| {
            let key = diagnostic
                .key
                .as_deref()
                .map(|key| format!(" `{key}`"))
                .unwrap_or_default();
            format!("{}{}: {}", diagnostic.layer, key, diagnostic.message)
        })
        .collect::<Vec<_>>()
        .join("; ");

    let first = settings.diagnostics.first().map(|d| d.code);
    let hint = settings
        .diagnostics
        .iter()
        .find_map(|d| d.hint.clone())
        .unwrap_or_else(|| "run `rune config --explain` for the resolved values".to_owned());

    Check {
        name: "configuration".to_owned(),
        outcome: Outcome::Warn,
        detail: summary,
        hint: Some(hint),
        code: first,
    }
}

/// Reports limits that were overridden away from their defaults.
fn check_limits(settings: &Settings) -> Check {
    let overridden: Vec<String> = LimitName::all()
        .iter()
        .filter_map(|name| {
            settings
                .limits
                .source(*name)
                .map(|layer| format!("{}={} ({layer})", name.as_str(), settings.limits.get(*name)))
        })
        .collect();

    if overridden.is_empty() {
        Check::ok("limits", "every limit is at its default")
    } else {
        Check::ok("limits", format!("{} overridden", overridden.len()))
    }
}

/// Reports whether a legacy state directory exists.
/// On Windows, a configuration that passed but still lives in the layout
/// used before the Windows folders becomes a warning that says where new
/// installs keep it.
fn windows_configuration(
    configuration: Check,
    windows: bool,
    home: Option<&Utf8Path>,
    config_root: &Utf8Path,
) -> Check {
    let Some(home) = home.filter(|_| windows && configuration.outcome == Outcome::Ok) else {
        return configuration;
    };
    let legacy = home.join(".config").join("rune");
    if config_root != legacy {
        return configuration;
    }
    Check::warn(
        "configuration",
        format!("configuration is in {legacy}; new installs use %APPDATA%\\rune"),
    )
    .with_hint("move the folder to %APPDATA%\\rune to use the Windows location")
}

fn check_legacy_layout() -> Check {
    let home = std::env::var("HOME").ok();
    let legacy = Paths::legacy_dir(home.as_deref());
    if legacy.as_std_path().exists() {
        Check::warn("legacy state", format!("{legacy} exists and is not read"))
            .with_hint("move any state you need into the current state root")
    } else {
        Check::ok("legacy state", "no earlier layout found")
    }
}

/// Renders `status --json`.
#[must_use]
pub fn status_json(settings: &Settings, paths: &Paths, workspace: &Utf8Path) -> serde_json::Value {
    let mut value = config::to_status_json(settings, workspace);
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "version".to_owned(),
            serde_json::Value::String(crate::version::VERSION.to_owned()),
        );
        object.insert(
            "channel".to_owned(),
            serde_json::Value::String(crate::version::CHANNEL.to_owned()),
        );
        object.insert(
            "config_root".to_owned(),
            serde_json::Value::String(paths.config_root.to_string()),
        );
        object.insert(
            "state_root".to_owned(),
            serde_json::Value::String(paths.state_root.to_string()),
        );
        object.insert(
            "data_root".to_owned(),
            serde_json::Value::String(paths.data_root.to_string()),
        );
        object.insert(
            "provider_connected".to_owned(),
            serde_json::Value::Bool(settings.provider.is_configured()),
        );
        let sandbox = crate::sandbox::status(settings);
        object.insert(
            "sandbox".to_owned(),
            if sandbox.state == "partial" {
                serde_json::json!({
                    "backend": sandbox.backend, "state": sandbox.state,
                    "not_protected": rune_exec::sandbox::NOT_PROTECTED,
                })
            } else {
                serde_json::json!({"backend": sandbox.backend, "state": sandbox.state})
            },
        );
    }
    value
}

/// Renders the limits table as JSON.
#[must_use]
pub fn limits_json(settings: &Settings) -> serde_json::Value {
    serde_json::json!({ "limits": settings.limits.describe() })
}

/// Renders the limits table as text.
#[must_use]
pub fn limits_text(settings: &Settings) -> String {
    let mut out = String::from("limit                             value        unit     source\n");
    for row in settings.limits.describe() {
        // Padding applies to strings; a value's own Display ignores the width.
        let _ = writeln!(
            out,
            "{:<33} {:<12} {:<8} {}",
            row.name.as_str(),
            row.value.to_string(),
            row.unit.suffix(),
            row.source.map_or("default", |layer| layer.as_str()),
        );
    }
    out
}

/// Renders the resolved configuration as text.
#[must_use]
pub fn config_text(settings: &Settings) -> String {
    let mut out =
        String::from("key                               value                source       help\n");
    for row in settings.explain() {
        let _ = writeln!(
            out,
            "{:<33} {:<20} {:<12} {}",
            row.key,
            row.value,
            row.source.as_str(),
            row.help
        );
    }
    out
}

/// Renders the configuration as JSON.
#[must_use]
pub fn config_json(settings: &Settings) -> serde_json::Value {
    serde_json::json!({
        "values": settings.explain(),
        "diagnostics": settings.diagnostics,
        "layers": {
            "default": Layer::Default.as_str(),
            "user": Layer::User.as_str(),
            "project": Layer::Project.as_str(),
            "environment": Layer::Environment.as_str(),
            "command_line": Layer::CommandLine.as_str(),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune_core::config::EnvironmentOverrides;
    use tempfile::TempDir;

    /// A release lookup that answers without the network.
    fn no_lookup() -> rune_core::error::Result<String> {
        Ok(crate::version::VERSION.to_owned())
    }

    fn paths_for(dir: &TempDir) -> Paths {
        Paths::resolve(
            Some(dir.path().to_str().unwrap_or("/tmp")),
            None,
            None,
            None,
            None,
        )
    }

    #[test]
    fn the_update_row_reads_the_release_lookup() {
        let current = crate::version::VERSION;
        let on = Settings::default();
        for (settings, why) in [
            (
                Settings {
                    offline: true,
                    ..Settings::default()
                },
                "offline mode",
            ),
            (
                Settings {
                    auto_upgrade: config::AutoUpgrade::Off,
                    ..Settings::default()
                },
                "auto_upgrade is off",
            ),
        ] {
            let quiet = update_check(&settings, &|| panic!("{why} contacts nothing"));
            assert_eq!(quiet.outcome, Outcome::Unknown);
            assert!(quiet.detail.contains(why), "{}", quiet.detail);
        }
        let newer = update_check(&on, &|| Ok("999.0.0".to_owned()));
        assert_eq!(newer.outcome, Outcome::Warn);
        assert_eq!(
            newer.detail,
            format!("rune 999.0.0 is available; this is {current}")
        );
        assert_eq!(newer.hint.as_deref(), Some("run rune upgrade"));

        let same = update_check(&on, &|| Ok(current.to_owned()));
        assert_eq!(same.outcome, Outcome::Ok);
        assert_eq!(
            same.detail,
            format!("up to date (latest release {current})")
        );

        let failed = update_check(&on, &|| {
            Err(rune_core::error::RuneError::new(
                ErrorCode::RateLimited,
                "GitHub rate limit",
            ))
        });
        assert_eq!(failed.outcome, Outcome::Unknown);
        assert_eq!(failed.detail, "not checked: GitHub rate limit");
    }

    #[test]
    fn the_network_row_says_nothing_restricts_an_unsandboxed_command() {
        let mut settings = Settings {
            allow_unsandboxed: true,
            ..Settings::default()
        };
        assert_eq!(
            network_check(&settings, false).detail,
            "commands run without a sandbox, so their network is not restricted"
        );
        settings.offline = true;
        assert_eq!(
            network_check(&settings, false).detail,
            "commands run without a sandbox, so their network is not restricted, even in \
             offline mode"
        );
        settings.offline = false;
        settings.allow_unsandboxed = false;
        assert_eq!(
            network_check(&settings, false).detail,
            "commands are refused here, since no sandbox can restrict them"
        );
        assert_eq!(
            network_check(&settings, true).detail,
            "commands have no network access (default)"
        );
    }

    #[test]
    fn the_state_root_row_creates_nothing() {
        let dir = TempDir::new().expect("tempdir");
        let paths = paths_for(&dir);
        let missing = paths.state_root.clone();
        assert!(!missing.exists());
        let check = check_state_root(&paths);
        assert_eq!(check.outcome, Outcome::Ok);
        assert!(
            check.detail.ends_with("(created on first use)"),
            "{}",
            check.detail
        );
        assert!(!missing.exists(), "the check created the state root");
    }

    #[test]
    fn the_shell_row_names_a_windows_shell_by_its_kind() {
        let posix = shell_check((String::from("/bin/sh"), rune_exec::ShellKind::Posix));
        assert_eq!(posix.outcome, Outcome::Ok);
        assert_eq!(posix.detail, "commands run through /bin/sh");
        let pwsh = r"C:\Program Files\PowerShell\7\pwsh.exe";
        let named = shell_check((pwsh.to_owned(), rune_exec::ShellKind::PowerShell7));
        assert_eq!(
            named.detail,
            format!("commands run through {pwsh} (PowerShell 7)")
        );
    }

    #[test]
    fn the_old_layout_on_windows_is_a_warning() {
        let home = Utf8Path::new("/home/ada");
        let legacy = home.join(".config").join("rune");
        let ok = || Check::ok("configuration", "every layer parsed");
        let warned = windows_configuration(ok(), true, Some(home), &legacy);
        assert_eq!(warned.outcome, Outcome::Warn);
        assert!(
            warned
                .detail
                .ends_with("; new installs use %APPDATA%\\rune"),
            "{}",
            warned.detail
        );
        assert_eq!(
            warned.hint.as_deref(),
            Some("move the folder to %APPDATA%\\rune to use the Windows location")
        );
        assert_eq!(
            windows_configuration(ok(), false, Some(home), &legacy).outcome,
            Outcome::Ok
        );
        let appdata = Utf8Path::new("/appdata/rune");
        assert_eq!(
            windows_configuration(ok(), true, Some(home), appdata).outcome,
            Outcome::Ok
        );
    }

    #[test]
    fn a_clean_setup_has_no_unexpected_problems() {
        let dir = TempDir::new().expect("tempdir");
        let workspace = Utf8Path::from_path(dir.path()).expect("utf8");
        let paths = paths_for(&dir);
        let settings = config::load(None, None, &EnvironmentOverrides::default());
        let report = run_with(&settings, &paths, workspace, &no_lookup);
        // Only the missing provider, and a missing sandbox helper on a host
        // without one, are problems on a clean setup.
        for check in &report.checks {
            if check.outcome == Outcome::Fail {
                assert!(
                    matches!(check.name.as_str(), "provider" | "sandbox"),
                    "{}",
                    report.render()
                );
            }
        }
    }

    #[test]
    fn the_header_names_the_program_once() {
        let report = Report {
            version: crate::version::version_line(),
            workspace: "/work".to_owned(),
            config_root: "/config".to_owned(),
            state_root: "/state".to_owned(),
            checks: Vec::new(),
        };
        let expected = format!(
            "{}\nworkspace /work\nconfig    /config\nstate     /state\n\n",
            crate::version::version_line()
        );
        assert_eq!(report.render(), expected);
        assert!(!report.render().starts_with("rune rune"));
    }

    #[test]
    fn report_names_a_missing_workspace() {
        let dir = TempDir::new().expect("tempdir");
        let missing = Utf8Path::from_path(dir.path())
            .expect("utf8")
            .join("does-not-exist");
        let paths = paths_for(&dir);
        let settings = config::load(None, None, &EnvironmentOverrides::default());
        let report = run_with(&settings, &paths, &missing, &no_lookup);
        assert_eq!(report.exit_code(), 1);
        let check = report
            .checks
            .iter()
            .find(|c| c.name == "workspace")
            .expect("workspace check");
        assert_eq!(check.outcome, Outcome::Fail);
        assert!(check.code.is_some());
    }

    #[test]
    fn partial_and_unsupported_sandboxes_name_the_refusal_and_override() {
        let refusing = Settings {
            allow_unsandboxed: false,
            ..Settings::default()
        };
        for support in [
            rune_exec::sandbox::Support::Partial {
                reason: "cannot restrict every thread".to_owned(),
            },
            rune_exec::sandbox::Support::Unsupported {
                reason: "bwrap is not on PATH".to_owned(),
            },
        ] {
            let check = sandbox_check("namespaces", support, &refusing, None);
            assert_eq!(check.outcome, Outcome::Fail);
            let hint = check.hint.expect("refusal and override");
            assert!(
                hint.contains("shell commands are refused on this host"),
                "{hint}"
            );
            assert!(hint.contains("--allow-unsandboxed"), "{hint}");
            assert!(!hint.contains("commands run unrestricted"), "{hint}");
        }
    }

    #[test]
    fn the_sandbox_check_names_the_override_source_and_the_guidance() {
        let missing = || rune_exec::sandbox::Support::Unsupported {
            reason: "the bubblewrap helper (bwrap) is not installed".to_owned(),
        };
        let guidance = || Some("install bubblewrap: sudo apt-get install bubblewrap".to_owned());
        let full = sandbox_check(
            "namespaces",
            rune_exec::sandbox::Support::Full,
            &Settings::default(),
            None,
        );
        assert_eq!(full.outcome, Outcome::Ok);
        assert!(full.detail.contains("namespaces"), "{}", full.detail);
        let mut allowed = Settings {
            allow_unsandboxed: true,
            ..Settings::default()
        };
        allowed.sources.record("allow_unsandboxed", Layer::User);
        let warned = sandbox_check("namespaces", missing(), &allowed, guidance());
        assert_eq!(warned.outcome, Outcome::Warn);
        assert_eq!(
            warned.detail,
            "commands run without a sandbox (source: user)"
        );
        assert_eq!(warned.hint, guidance());
        let refused = Settings {
            allow_unsandboxed: false,
            ..Settings::default()
        };
        let failed = sandbox_check("namespaces", missing(), &refused, guidance());
        assert_eq!(failed.outcome, Outcome::Fail);
        assert!(
            failed.detail.contains("bwrap) is not installed"),
            "{}",
            failed.detail
        );
        assert_eq!(failed.hint, guidance());
    }

    #[test]
    fn the_certificate_line_names_the_roots_in_use() {
        use rune_net::roots::Roots;

        let built_in = check_certificates(&Roots::from_bundles(None, None));
        assert_eq!(built_in.outcome, Outcome::Ok);
        assert_eq!(built_in.detail, "built-in roots");
        let unusable = check_certificates(&Roots::from_bundles(Some(Ok(b"x".to_vec())), None));
        assert_eq!(unusable.outcome, Outcome::Warn);
        assert_eq!(
            unusable.detail,
            "SSL_CERT_FILE holds no certificates; using the built-in certificate roots"
        );
    }

    #[test]
    fn an_unconfigured_provider_is_a_problem() {
        let settings = config::load(None, None, &EnvironmentOverrides::default());
        let check = listing_check(&settings, &Paths::from_process(), None);
        assert_eq!(check.outcome, Outcome::Fail);
        assert_eq!(check.code, Some(ErrorCode::AuthenticationRequired));
        assert!(
            check
                .hint
                .as_deref()
                .expect("hint")
                .contains("rune connect")
        );
    }

    #[test]
    fn configured_provider_without_model_warns() {
        let settings = Settings {
            provider: config::Provider::Anthropic,
            ..Settings::default()
        };
        let check = listing_check(&settings, &Paths::from_process(), None);
        assert_eq!(check.outcome, Outcome::Warn);
        assert!(check.hint.is_some());
    }

    #[test]
    fn markers_read_ok_warning_problem_skipped() {
        let report = Report {
            version: "v".to_owned(),
            workspace: "/w".to_owned(),
            config_root: "/c".to_owned(),
            state_root: "/s".to_owned(),
            checks: vec![
                Check::ok("git", "2.47"),
                Check::warn("disk", "low").with_hint("free space"),
                Check::fail("provider", ErrorCode::AuthenticationRequired, "refused"),
                Check::skipped("update", "not checked"),
            ],
        };
        let text = report.render();
        assert!(text.contains("ok      git            2.47\n"), "{text}");
        assert!(
            text.contains("warning disk           low\n        fix: free space\n"),
            "{text}"
        );
        assert!(text.contains("problem provider       refused\n"), "{text}");
        assert!(
            text.contains("skipped update         not checked\n"),
            "{text}"
        );
        assert_eq!(report.exit_code(), 1);
        let json = serde_json::to_value(&report).expect("json");
        let outcomes: Vec<&str> = json["checks"]
            .as_array()
            .expect("checks")
            .iter()
            .map(|check| check["outcome"].as_str().expect("outcome"))
            .collect();
        assert_eq!(outcomes, ["ok", "warn", "fail", "unknown"]);
    }

    #[test]
    fn listed_hosts_are_named_and_a_missing_sandbox_is_a_warning() {
        let mut settings = Settings {
            network_hosts: Some(vec!["npm".to_owned(), "a.test".to_owned()]),
            ..Settings::default()
        };
        settings.sources.record("network_hosts", Layer::User);
        let held = network_hosts_check(&settings, Ok(()));
        assert_eq!(
            held.detail,
            "commands reach only npm, a.test (user network_hosts)"
        );
        let refused = network_hosts_check(&settings, Err("no bwrap".to_owned()));
        assert_eq!(refused.outcome, Outcome::Warn);
        assert!(refused.detail.contains("commands are refused"));
        assert!(refused.hint.is_some_and(|hint| hint.contains("--network")));
    }

    #[test]
    fn proxy_credentials_are_hidden() {
        let env = |name: &str| match name {
            "HTTPS_PROXY" => Some("http://user:secret@proxy:8080".to_owned()),
            "no_proxy" => Some("localhost".to_owned()),
            _ => None,
        };
        let check = proxy_check(&env);
        assert_eq!(
            check.detail,
            "HTTPS_PROXY=http://***@proxy:8080, no_proxy=localhost"
        );
        assert!(!check.detail.contains("secret"));
        assert_eq!(proxy_check(&|_| None).detail, "no proxy variables");
        assert_eq!(hide_credentials("proxy:3128"), "proxy:3128");
    }

    #[test]
    fn disk_thresholds() {
        const MIB: u64 = 1024 * 1024;
        let paths = Paths::resolve(None, None, None, None, Some("/state"));
        assert_eq!(disk_check(Some(2048 * MIB), 0, &paths).outcome, Outcome::Ok);
        assert_eq!(
            disk_check(Some(500 * MIB), 0, &paths).outcome,
            Outcome::Warn
        );
        let full = disk_check(Some(50 * MIB), 3 * MIB, &paths);
        assert_eq!(full.outcome, Outcome::Fail);
        assert_eq!(full.detail, "50 MiB free; sessions use 3 MiB");
        assert!(
            full.hint
                .as_deref()
                .is_some_and(|hint| hint.contains("sessions are under"))
        );
        assert_eq!(disk_check(None, 0, &paths).outcome, Outcome::Unknown);
        assert_eq!(
            checkpoints_check(None).detail,
            "checkpoint store for this workspace: none yet"
        );
        assert_eq!(
            checkpoints_check(Some(2 * 1024 * MIB)).outcome,
            Outcome::Warn
        );
    }

    #[test]
    fn command_tools_are_listed_with_their_files_and_problems() {
        let dir = TempDir::new().expect("tempdir");
        let workspace = Utf8Path::from_path(dir.path()).expect("utf8").join("work");
        let paths = paths_for(&dir);
        let user_dir = paths.config_root.join("tools");
        std::fs::create_dir_all(&user_dir).expect("user tools");
        std::fs::create_dir_all(workspace.join(".rune/tools")).expect("project tools");
        std::fs::write(
            user_dir.join("count.toml"),
            "description = 'Count.'\ncommand = ['count']\nread_only = true\n",
        )
        .expect("count");
        std::fs::write(
            user_dir.join("shell.toml"),
            "description = 'x'\ncommand = ['x']\n",
        )
        .expect("shell");
        std::fs::write(
            workspace.join(".rune/tools/lint.toml"),
            "description = 'Lint.'\ncommand = ['lint']\n",
        )
        .expect("lint");
        let settings = config::load(None, None, &EnvironmentOverrides::default());
        let checks =
            command_tool_checks(&crate::command_tools::load(&settings, &paths, &workspace));
        let lines: Vec<(Outcome, &str)> = checks
            .iter()
            .map(|check| (check.outcome, check.detail.as_str()))
            .collect();
        let count = format!("count (user, read-only) {}", user_dir.join("count.toml"));
        let shell = format!(
            "command tool `shell` in {}: `shell` is the name of a built-in tool; it was not loaded",
            user_dir.join("shell.toml")
        );
        assert_eq!(
            lines,
            [
                (Outcome::Ok, "1 command tool"),
                (Outcome::Ok, count.as_str()),
                (Outcome::Warn, shell.as_str()),
                (
                    Outcome::Warn,
                    "project command tools in .rune/tools were skipped because the project is \
                     not trusted (lint); review them and run rune projects approve"
                ),
            ]
        );
        assert!(checks.iter().all(|check| check.name == "tools"));
        assert_eq!(checks[3].hint.as_deref(), Some("run rune projects approve"));
    }

    #[test]
    fn catalogue_covers_every_check_name() {
        let dir = TempDir::new().expect("tempdir");
        let workspace = Utf8Path::from_path(dir.path()).expect("utf8");
        let paths = paths_for(&dir);
        let settings = config::load(None, None, &EnvironmentOverrides::default());
        let report = run_with(&settings, &paths, workspace, &no_lookup);
        let names: Vec<&str> = catalogue().iter().map(|(name, _, _)| *name).collect();
        for check in &report.checks {
            assert!(
                names.contains(&check.name.as_str()),
                "{} is not catalogued",
                check.name
            );
        }
    }

    #[test]
    fn configuration_diagnostics_become_a_warning_with_a_hint() {
        let dir = TempDir::new().expect("tempdir");
        let bad = Utf8Path::from_path(dir.path())
            .expect("utf8")
            .join("config.toml");
        std::fs::write(&bad, "not valid =").expect("write");
        let settings = config::load(None, Some(&bad), &EnvironmentOverrides::default());
        let check = check_config_layers(&settings);
        assert_eq!(check.outcome, Outcome::Warn);
        assert!(check.hint.is_some());
        assert!(check.code.is_some());
    }

    #[test]
    fn limits_json_includes_every_limit() {
        let settings = Settings::default();
        let json = limits_json(&settings);
        let list = json["limits"].as_array().expect("array");
        assert_eq!(list.len(), LimitName::all().len());
        for row in list {
            assert!(row["name"].is_string());
            assert!(row["description"].is_string());
            assert!(row["min"].is_number());
        }
    }

    #[test]
    fn limits_text_lists_every_limit_with_its_source() {
        let settings = Settings::default();
        let text = limits_text(&settings);
        for name in LimitName::all() {
            assert!(text.contains(name.as_str()), "missing {name:?}");
        }
        assert!(text.contains("default"));
    }

    /// Every row whose value fits starts its source column where the header
    /// names it; a wider value is followed by one space and the source.
    fn assert_source_column(text: &str, source: &str) {
        let mut lines = text.lines();
        let header = lines.next().expect("header");
        let column = header.find("source").expect("source heading");
        for line in lines {
            let (before, after) = line.split_at(column);
            if before.ends_with(' ') {
                assert!(after.starts_with(source), "source misplaced: {line:?}");
            } else {
                assert!(
                    after.contains(&format!(" {source}")),
                    "no gap before the source: {line:?}"
                );
            }
        }
    }

    #[test]
    fn limits_text_puts_each_value_in_its_column() {
        assert_source_column(&limits_text(&Settings::default()), "default");
    }

    #[test]
    fn config_text_puts_each_source_in_its_column() {
        let text = config_text(&Settings::default());
        assert_source_column(&text, "default");
        // The source is padded too, so the help column lines up after it.
        assert!(
            text.contains(" default      Provider requests are sent to"),
            "{text}"
        );
    }

    #[test]
    fn config_json_reports_the_layer_order() {
        let settings = Settings::default();
        let json = config_json(&settings);
        assert_eq!(json["layers"]["command_line"], "command_line");
        assert!(json["values"].is_array());
    }

    #[test]
    fn config_text_lists_every_limit_key() {
        let settings = Settings::default();
        let text = config_text(&settings);
        for name in LimitName::all() {
            assert!(text.contains(name.as_str()), "missing {name:?}");
        }
    }

    #[test]
    fn status_json_marks_the_provider_as_not_connected() {
        let dir = TempDir::new().expect("tempdir");
        let workspace = Utf8Path::from_path(dir.path()).expect("utf8");
        let paths = paths_for(&dir);
        let settings = Settings::default();
        let json = status_json(&settings, &paths, workspace);
        assert_eq!(json["provider_connected"], false);
        assert_eq!(json["provider"], "unconfigured");
        assert!(json["version"].is_string());
        assert!(json["state_root"].is_string());
    }
}

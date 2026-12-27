//! Argument parsing.
//!
//! Leading global flags are parsed first, then the subcommand, then whatever
//! follows it. A global flag means the same thing on either side of the command,
//! and a flag after the command must be one the command declares. Parsing is
//! done with a small hand-rolled parser rather than a derive-based framework so
//! that the argument path adds no measurable startup cost; the specification
//! table in [`crate::spec`] is the single source of truth for what exists.

use std::ffi::OsString;

use rune_core::config::Layer;
use rune_core::error::{ErrorCode, Result, RuneError};

use crate::spec;

/// A subcommand.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Command {
    /// Run one bounded turn without an interactive session.
    Ask,
    /// Run a custom command as `Ask` runs a prompt.
    Run,
    /// Serve the Agent Client Protocol.
    Acp,
    /// Review the pending changes in the workspace.
    Review,
    /// Measure the configured model and harness on coding tasks.
    Bench,
    /// Connect a model provider.
    Connect,
    /// List sessions.
    Sessions,
    /// Inspect, search, export, fork, migrate, or recover one session.
    Session,
    /// Show the session branch structure.
    Tree,
    /// Report token usage.
    Usage,
    /// Show or manage credentials.
    Auth,
    /// List models.
    Models,
    /// Check provider capabilities before running a turn.
    Capabilities,
    /// List, check, or import project MCP servers without an agent turn.
    Mcp,
    /// List, add from git, and remove skills.
    Skills,
    /// Show permission state.
    Permissions,
    /// Explain a command's sandbox policy without running it.
    Sandbox,
    /// Inspect and change workspace trust.
    Projects,
    /// Show resolved configuration.
    Config,
    /// List the key actions and their keys.
    Keys,
    /// List agent profiles and subagent roles.
    Agents,
    /// List limits.
    Limits,
    /// Manage additional workspace directories.
    Workspace,
    /// Show the assembled system prompt.
    Prompt,
    /// Show runtime status.
    Status,
    /// Check the local setup.
    Doctor,
    /// Upgrade the installed binary.
    Upgrade,
    /// Remove the installed binary.
    Uninstall,
    /// Print the generated command reference.
    Reference,
    /// Generate shell completion from the command specification.
    Completion,
    /// Print help.
    Help,
    /// Print the version.
    Version,
    /// Start an interactive session.
    Interactive,
    /// Resume a saved session.
    Resume,
}

impl Command {
    /// Returns the canonical name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Run => "run",
            Self::Acp => "acp",
            Self::Review => "review",
            Self::Bench => "bench",
            Self::Connect => "connect",
            Self::Sessions => "sessions",
            Self::Session => "session",
            Self::Tree => "tree",
            Self::Usage => "usage",
            Self::Auth => "auth",
            Self::Models => "models",
            Self::Capabilities => "capabilities",
            Self::Mcp => "mcp",
            Self::Skills => "skills",
            Self::Permissions => "permissions",
            Self::Sandbox => "sandbox",
            Self::Projects => "projects",
            Self::Config => "config",
            Self::Keys => "keys",
            Self::Agents => "agents",
            Self::Limits => "limits",
            Self::Workspace => "workspace",
            Self::Prompt => "prompt",
            Self::Status => "status",
            Self::Doctor => "doctor",
            Self::Upgrade => "upgrade",
            Self::Uninstall => "uninstall",
            Self::Reference => "reference",
            Self::Completion => "completion",
            Self::Help => "help",
            Self::Version => "version",
            Self::Interactive => "interactive",
            Self::Resume => "resume",
        }
    }

    /// Whether the command prints one answer to a prompt and ends.
    pub const fn answers_once(self) -> bool {
        matches!(self, Self::Ask | Self::Run)
    }
}

/// How a session is resumed.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ResumeTarget {
    /// The latest session in the current workspace.
    Latest,
    /// An exact session identifier.
    Exact(String),
    /// Open the interactive picker.
    Picker,
}

/// Everything parsed from the command line.
#[derive(Clone, Debug)]
pub struct Launch {
    /// Command to run.
    pub command: Command,
    /// One limit override per entry, as `name=value`.
    pub limit_overrides: Vec<(String, String)>,
    /// Additional directories for this process.
    pub add_dirs: Vec<String>,
    /// Whether saved additional directories are ignored.
    pub no_additional_dirs: bool,
    /// Model override for this process.
    pub model: Option<String>,
    /// Provider override for this process.
    pub provider: Option<String>,
    /// Reasoning effort override.
    pub effort: Option<String>,
    /// Model of subagents for this process.
    pub child_model: Option<String>,
    /// Reasoning effort of subagents for this process.
    pub child_effort: Option<String>,
    /// Fast mode override.
    pub fast_mode: Option<bool>,
    /// Permission mode override.
    pub permission_mode: Option<String>,
    /// Agent profile applied to the session.
    pub agent: Option<String>,
    /// Theme override.
    pub theme: Option<String>,
    /// Use ASCII terminal decorations for this process.
    pub ascii: bool,
    /// Whether a saved session of another folder goes on in this one.
    pub here: bool,
    /// Provider order override.
    pub provider_order: Option<String>,
    /// Whether requests are restricted to the listed providers.
    pub provider_strict: Option<bool>,
    /// Whether every outbound request is refused.
    pub offline: bool,
    /// Directory provider requests and responses are traced to.
    pub trace: Option<String>,
    /// Whether a command may run where the host has no sandbox backend.
    pub allow_unsandboxed: bool,
    /// Whether sandboxed shell commands may use the network.
    pub network: bool,
    /// Whether sessions use append-only, labelled output and line input.
    pub accessible: bool,
    /// Whether output is machine readable.
    pub json: bool,
    /// Positional arguments after the command.
    pub args: Vec<String>,
    /// Index of the first positional argument supplied after `--`, when present.
    pub separator: Option<usize>,
    /// Flags the command declares, given after it, with their values.
    pub flags: Vec<(String, Option<String>)>,
    /// The global options as they were given, for a session that is resumed
    /// with the same ones.
    pub globals: Vec<String>,
    /// Session resume target, when the launch resumes.
    pub resume: Option<ResumeTarget>,
    /// Whether a benchmark run should exit after dispatch.
    pub benchmark: bool,
    /// The session this process runs in the background, when it was started
    /// for one.
    pub background: Option<rune_core::id::SessionId>,
}

impl Launch {
    /// Returns a flag value given after the command.
    #[must_use]
    #[allow(dead_code)]
    pub fn flag(&self, name: &str) -> Option<&str> {
        self.flags
            .iter()
            .find(|(key, _)| key == name)
            .and_then(|(_, value)| value.as_deref())
    }

    /// Returns true when a boolean flag was given after the command.
    #[must_use]
    pub fn has_flag(&self, name: &str) -> bool {
        self.flags.iter().any(|(key, _)| key == name)
    }

    /// Returns limit overrides as typed pairs.
    #[allow(dead_code)]
    pub fn parsed_limits(&self) -> Result<Vec<(rune_core::LimitName, rune_core::Budget)>> {
        let mut out = Vec::new();
        for (name, value) in &self.limit_overrides {
            let key: rune_core::LimitName = name.parse()?;
            let budget: rune_core::Budget = value.parse()?;
            if let Some(raw) = budget.value().filter(|raw| !key.range().contains(*raw)) {
                return Err(RuneError::invalid_field(
                    name.clone(),
                    format!("{raw} is outside the accepted range"),
                ));
            }
            out.push((key, budget));
        }
        Ok(out)
    }
}

/// Parses the command line from the process environment.
///
/// The benchmark variable short-circuits everything after dispatch so startup
/// can be measured without constructing a runtime or touching the terminal.
pub fn parse_process() -> Result<Launch> {
    let mut args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let mut background = None;
    if args
        .first()
        .is_some_and(|first| first == crate::background::STEP)
        && args.len() > 1
    {
        background = Some(args[1].to_string_lossy().parse()?);
        args.drain(..2);
    }
    let benchmark = std::env::var_os("RUNE_BENCH").is_some();
    let mut launch = parse(args, benchmark)?;
    launch.benchmark = benchmark;
    launch.background = background;
    Ok(launch)
}

/// Parses a command line.
///
/// Splits the input at the first non-flag token: everything before it is a
/// leading global flag, and everything after belongs to the command, apart from
/// global flags, which apply wherever they are written.
#[allow(clippy::too_many_lines)]
pub fn parse(args: Vec<OsString>, benchmark: bool) -> Result<Launch> {
    let mut tokens = to_strings(args)?;

    let mut launch = Launch {
        command: Command::Interactive,
        limit_overrides: Vec::new(),
        add_dirs: Vec::new(),
        no_additional_dirs: false,
        model: None,
        provider: None,
        effort: None,
        child_model: None,
        child_effort: None,
        fast_mode: None,
        permission_mode: None,
        agent: None,
        theme: None,
        ascii: false,
        here: false,
        provider_order: None,
        provider_strict: None,
        offline: false,
        trace: None,
        allow_unsandboxed: false,
        network: false,
        accessible: false,
        json: false,
        args: Vec::new(),
        separator: None,
        flags: Vec::new(),
        globals: Vec::new(),
        resume: None,
        benchmark,
        background: None,
    };

    #[allow(unused_mut)]
    let mut index = 0;
    let mut resume_requested = false;

    // Leading global flags.
    while index < tokens.len() {
        let token = tokens.get(index).cloned().unwrap_or_default();
        // What follows a bare `--` is text, so it is a prompt.
        if !token.starts_with('-') || token == "-" || token == "--" {
            break;
        }
        if take_global(&mut launch, &tokens, &mut index)? {
            continue;
        }

        match token.as_str() {
            "-r" | "--resume-picker" => {
                launch.resume = Some(ResumeTarget::Picker);
                resume_requested = true;
                index = index.saturating_add(1);
            }
            "-c" | "--continue" | "--resume-last" => {
                launch.resume = Some(ResumeTarget::Latest);
                resume_requested = true;
                index = index.saturating_add(1);
            }
            "--resume" => {
                // Without a value it asks which, as `-r` does.
                let next = tokens
                    .get(index.saturating_add(1))
                    .cloned()
                    .unwrap_or_default();
                if next.is_empty() || (next.starts_with('-') && !flag_shaped_session_id(&next)) {
                    launch.resume = Some(ResumeTarget::Picker);
                    index = index.saturating_add(1);
                } else {
                    launch.resume = Some(classify_resume(&next));
                    index = index.saturating_add(2);
                }
                resume_requested = true;
            }
            // One answer, printed: `ask` under the name people try first.
            "-p" | "--print" => {
                launch.command = Command::Ask;
                index = index.saturating_add(1);
                return resumed_ask(finish(launch, &tokens, index)?);
            }
            "-h" | "--help" => {
                launch.command = Command::Help;
                index = index.saturating_add(1);
                return finish(launch, &tokens, index);
            }
            "-v" | "--version" => {
                launch.command = Command::Version;
                index = index.saturating_add(1);
                return finish(launch, &tokens, index);
            }
            other if other.starts_with("--resume-") => {
                let id = other.trim_start_matches("--resume-");
                launch.resume = Some(classify_resume(id));
                resume_requested = true;
                index = index.saturating_add(1);
            }
            other => {
                return Err(unknown_flag(other));
            }
        }
    }

    // Subcommand.
    if let Some(token) = tokens.get(index).filter(|token| !token.starts_with('-')) {
        {
            launch.command = match spec::find(token).map_or(token.as_str(), |spec| spec.name) {
                "ask" => Command::Ask,
                "run" => Command::Run,
                "acp" => Command::Acp,
                "review" => Command::Review,
                "bench" => Command::Bench,
                "connect" => Command::Connect,
                "sessions" => Command::Sessions,
                "session" => Command::Session,
                "tree" => Command::Tree,
                "usage" => Command::Usage,
                "auth" => Command::Auth,
                "models" => Command::Models,
                "capabilities" => Command::Capabilities,
                "mcp" => Command::Mcp,
                "skills" => Command::Skills,
                "permissions" => Command::Permissions,
                "sandbox" => Command::Sandbox,
                "projects" => Command::Projects,
                "config" => Command::Config,
                "keys" => Command::Keys,
                "agents" => Command::Agents,
                "limits" => Command::Limits,
                "workspace" => Command::Workspace,
                "prompt" => Command::Prompt,
                "status" => Command::Status,
                "doctor" => Command::Doctor,
                "upgrade" => Command::Upgrade,
                "uninstall" => Command::Uninstall,
                "reference" => Command::Reference,
                "completion" => Command::Completion,
                "help" => Command::Help,
                "version" => Command::Version,
                "resume" => {
                    launch.resume = Some(ResumeTarget::Latest);
                    resume_requested = true;
                    Command::Resume
                }
                // Quoted text is a prompt. One bare word never is: it is more
                // likely a mistyped command, and a prompt costs money.
                text if text.contains(char::is_whitespace) => {
                    launch.args.push(text.to_owned());
                    Command::Interactive
                }
                other => {
                    return Err(RuneError::new(
                        ErrorCode::InvalidField,
                        format!("`{other}` is not a command"),
                    )
                    .with_hint(crate::help::unknown_command_hint(other)));
                }
            };
            index = index.saturating_add(1);
        }
    }

    // `rune "a prompt" -p` asks for the same as `rune -p "a prompt"`.
    if launch.command == Command::Interactive
        && !launch.args.is_empty()
        && let Some(at) = tokens
            .iter()
            .skip(index)
            .take_while(|token| *token != "--")
            .position(|token| matches!(token.as_str(), "-p" | "--print"))
    {
        tokens.remove(index.saturating_add(at));
        launch.command = Command::Ask;
    }

    // `resume_requested` distinguishes an explicit resume from the default
    // interactive launch, which is used by resume handling in a later phase.
    let _ = resume_requested;
    let mut launch = finish(launch, &tokens, index)?;
    // Classify after flags have been consumed, including identifiers beginning
    // with a dash and targets following global options.
    if launch.command == Command::Resume
        && let Some(token) = launch.args.first()
    {
        launch.resume = Some(classify_resume(token));
    }
    // `doctor --provider` checks that provider, so it is also the one selected.
    if launch.command == Command::Doctor
        && let Some(name) = launch.flag("--provider")
    {
        launch.provider = Some(name.to_owned());
    }
    resumed_ask(launch)
}

/// Settles which session one printed answer continues, wherever it was named.
fn resumed_ask(mut launch: Launch) -> Result<Launch> {
    if !launch.command.answers_once() {
        return Ok(launch);
    }
    if let Some(named) = launch.flag("--resume").map(classify_resume) {
        launch.resume = Some(named);
    } else if launch.has_flag("--continue") {
        launch.resume = Some(ResumeTarget::Latest);
    }
    if launch.resume == Some(ResumeTarget::Picker) {
        return Err(RuneError::new(
            ErrorCode::InvalidField,
            "one printed answer cannot open the session picker",
        )
        .with_hint("name the session with `--resume <id>`, or use `-c` for the latest one"));
    }
    Ok(launch)
}

/// Session identifiers use base64url, so their first character may be a dash.
/// Recognized global flags retain precedence even if they have the same length.
fn flag_shaped_session_id(raw: &str) -> bool {
    raw.parse::<rune_core::id::SessionId>().is_ok()
        && !spec::GLOBAL_FLAGS.iter().any(|flag| flag.name == raw)
}

/// Applies one flag that changes a setting for the whole process.
///
/// Shared by the flags before the command and the flags after it, so a flag
/// means the same thing wherever it is written. Returns false, consuming
/// nothing, when the token is not one of these flags. A value may follow as
/// the next token or after an equals sign.
fn take_global(launch: &mut Launch, tokens: &[String], index: &mut usize) -> Result<bool> {
    let from = *index;
    let taken = apply_global(launch, tokens, index)?;
    if taken {
        let given = tokens.get(from..*index).unwrap_or_default();
        launch.globals.extend_from_slice(given);
    }
    Ok(taken)
}

/// Applies the global flag at `index`, if there is one, and moves past it.
fn apply_global(launch: &mut Launch, tokens: &[String], index: &mut usize) -> Result<bool> {
    let token = tokens.get(*index).cloned().unwrap_or_default();
    let (name, inline) = match token.split_once('=') {
        Some((name, value)) if name.starts_with("--") => (name.to_owned(), Some(value.to_owned())),
        _ => (token.clone(), None),
    };
    let canonical = match name.as_str() {
        "--permissions" => "--permission-mode",
        "--context-limit" => "--limit",
        other => other,
    };

    if matches!(
        canonical,
        "--fast"
            | "--no-fast"
            | "--no-additional-dirs"
            | "--provider-strict"
            | "--no-provider-strict"
            | "--offline"
            | "--allow-unsandboxed"
            | "--network"
            | "--json"
            | "--accessible"
            | "--ascii"
            | "--here"
    ) {
        if inline.is_some() {
            return Err(RuneError::invalid_field(
                canonical,
                format!("`{canonical}` takes no value"),
            ));
        }
        match canonical {
            "--fast" => launch.fast_mode = Some(true),
            "--no-fast" => launch.fast_mode = Some(false),
            "--no-additional-dirs" => launch.no_additional_dirs = true,
            "--provider-strict" => launch.provider_strict = Some(true),
            "--no-provider-strict" => launch.provider_strict = Some(false),
            "--offline" => launch.offline = true,
            "--allow-unsandboxed" => launch.allow_unsandboxed = true,
            "--network" => launch.network = true,
            "--accessible" => launch.accessible = true,
            "--ascii" => launch.ascii = true,
            "--here" => launch.here = true,
            _ => launch.json = true,
        }
        *index = (*index).saturating_add(1);
        return Ok(true);
    }

    if !matches!(
        canonical,
        "--model"
            | "--provider"
            | "--effort"
            | "--child-model"
            | "--child-effort"
            | "--permission-mode"
            | "--agent"
            | "--limit"
            | "--add-dir"
            | "--theme"
            | "--provider-order"
            | "--trace"
    ) {
        return Ok(false);
    }
    let value = match inline {
        Some(value) => {
            *index = (*index).saturating_add(1);
            value
        }
        None => take_value(tokens, index, canonical)?,
    };
    // It would be sent as the name of a model.
    if matches!(canonical, "--model" | "--child-model") && rune_core::secrets::holds_key(&value) {
        return Err(
            RuneError::invalid_field(canonical, crate::connect_flow::KEY_AS_MODEL)
                .with_hint(crate::connect_flow::KEY_IN_HISTORY),
        );
    }
    match canonical {
        "--model" => launch.model = Some(value),
        "--provider" => launch.provider = Some(value),
        "--child-model" => launch.child_model = Some(value),
        "--effort" | "--child-effort" => {
            if parse_effort(&value).is_none() {
                return Err(RuneError::invalid_field(
                    canonical,
                    format!(
                        "`{value}` is not a reasoning effort; accepted efforts: auto, none, minimal, low, medium, high, xhigh, max"
                    ),
                ));
            }
            if canonical == "--effort" {
                launch.effort = Some(value);
            } else {
                launch.child_effort = Some(value);
            }
        }
        "--permission-mode" => {
            if rune_core::config::PermissionMode::from_name(&value).is_none() {
                return Err(RuneError::invalid_field(
                    canonical,
                    format!(
                        "`{value}` is not a permission mode; accepted modes: ask, auto, full-access (aliases: full_access, fullaccess, yolo)"
                    ),
                ));
            }
            launch.permission_mode = Some(value);
        }
        "--agent" => {
            rune_core::agent_profile::check_name(&value)?;
            launch.agent = Some(value);
        }
        "--add-dir" => launch.add_dirs.push(value),
        "--theme" => launch.theme = Some(value),
        "--provider-order" => launch.provider_order = Some(value),
        "--trace" => launch.trace = Some(value),
        _ => match value.split_once('=') {
            Some((key, limit)) if !key.is_empty() => {
                launch
                    .limit_overrides
                    .push((key.to_owned(), limit.to_owned()));
            }
            _ => {
                return Err(RuneError::invalid_field(
                    "--limit",
                    format!("`{value}` is not in name=value form"),
                )
                .with_hint("for example `--limit list_entries=50`"));
            }
        },
    }
    Ok(true)
}

/// Finishes parsing, collecting the flags and arguments after the command.
///
/// A flag the command declares is kept for it, and a flag that changes a
/// setting is applied as if it had been written before the command. Anything
/// else is refused, because a flag that is silently ignored reads as one that
/// worked. A bare `--` ends the flags.
///
/// The prompt of `ask` and the context of `review` are free text. Once that
/// text has begun, a word that is not a flag either of them takes is part of
/// it, so `rune ask why does ls -la fail` keeps `-la`.
fn finish(mut launch: Launch, tokens: &[String], mut index: usize) -> Result<Launch> {
    // Help and version print and exit, and whatever follows them is only read
    // as the name of a command to describe.
    let lenient = matches!(launch.command, Command::Help | Command::Version);
    let free_text = launch.command.answers_once() || launch.command == Command::Review;
    let declared: &[spec::FlagSpec] = spec::spec_for(launch.command).map_or(&[], |spec| spec.flags);
    let mut text_started = false;

    while index < tokens.len() {
        let token = tokens.get(index).cloned().unwrap_or_default();
        if token == "--" {
            launch.separator = Some(launch.args.len());
            // Everything after a bare double dash is a positional argument,
            // even when it looks like a flag.
            launch
                .args
                .extend(tokens.iter().skip(index.saturating_add(1)).cloned());
            break;
        }
        if !token.starts_with('-') || token.len() == 1 {
            launch.args.push(token);
            text_started = free_text;
            index = index.saturating_add(1);
            continue;
        }

        let (name, inline) = match token.split_once('=') {
            Some((name, value)) => (name.to_owned(), Some(value.to_owned())),
            None => (token.clone(), None),
        };
        // Short, so inside a prompt it is a word of it; next to one quoted
        // prompt it is the flag.
        let quoted = matches!(launch.args.as_slice(), [text] if text.contains(char::is_whitespace));
        if launch.command.answers_once() && token == "-c" && (!text_started || quoted) {
            launch.resume = Some(ResumeTarget::Latest);
            index = index.saturating_add(1);
            continue;
        }
        if let Some(flag) = declared.iter().find(|flag| flag.name == name) {
            if flag.value.is_none() && inline.is_some() {
                return Err(RuneError::invalid_field(
                    &name,
                    format!("`{name}` takes no value"),
                ));
            }
            let mut value = inline;
            if flag.value.is_some() && value.is_none() {
                // The next token is the value whatever it looks like, because
                // an identifier may itself begin with a dash.
                index = index.saturating_add(1);
                value = Some(tokens.get(index).cloned().ok_or_else(|| {
                    RuneError::new(
                        ErrorCode::MissingField,
                        format!("`{name}` requires a value"),
                    )
                })?);
            }
            launch.flags.push((name, value));
            index = index.saturating_add(1);
            continue;
        }
        if take_global(&mut launch, tokens, &mut index)? {
            continue;
        }
        let names_a_session = match launch.command {
            Command::Session | Command::Tree | Command::Resume => true,
            Command::Sessions => launch.args.first().is_some_and(|word| word == "stop"),
            _ => false,
        };
        if names_a_session && flag_shaped_session_id(&token) {
            launch.args.push(token);
            index = index.saturating_add(1);
            continue;
        }
        if text_started || lenient {
            launch.args.push(token);
            index = index.saturating_add(1);
            continue;
        }
        if matches!(name.as_str(), "-h" | "--help") {
            launch.args = vec![launch.command.as_str().to_owned()];
            launch.command = Command::Help;
            return Ok(launch);
        }
        return Err(undeclared_flag(&token, launch.command));
    }
    Ok(launch)
}

/// Builds the error for a flag the command does not take.
fn undeclared_flag(raw: &str, command: Command) -> RuneError {
    let Some(spec) = spec::spec_for(command) else {
        return unknown_flag(raw);
    };
    let name = spec.name;
    let err = RuneError::new(
        ErrorCode::InvalidField,
        format!("`{raw}` is not a flag of `rune {name}`"),
    );
    if command == Command::Sandbox {
        err.with_hint("put `--` before the command, as in `rune sandbox -- rm -rf /`; run `rune help sandbox` for flags")
    } else if command == Command::Mcp {
        err.with_hint("put `--` before a server's command, as in `rune mcp add files -- npx -y some-server`; run `rune help mcp` for flags")
    } else if command.answers_once() || command == Command::Review {
        err.with_hint(format!(
            "run `rune help {name}` for its flags, or put `--` before text that starts with a dash"
        ))
    } else {
        err.with_hint(format!("run `rune help {name}` for its flags"))
    }
}

/// Classifies a resume argument as the latest session or an exact identifier.
pub(crate) fn classify_resume(raw: &str) -> ResumeTarget {
    if raw == "last" || raw.is_empty() {
        ResumeTarget::Latest
    } else {
        ResumeTarget::Exact(raw.to_owned())
    }
}

/// Builds an unknown-flag error naming the closest known flag, or all of them
/// when none is close.
fn unknown_flag(raw: &str) -> RuneError {
    let name = raw.split_once('=').map_or(raw, |(name, _)| name);
    let closest = spec::GLOBAL_FLAGS
        .iter()
        .flat_map(|flag| flag.name.split(", "))
        .filter(|known| known.starts_with("--"))
        .filter_map(|known| Some((rune_core::config::typo_distance(name, known)?, known)))
        .min();
    let hint = if let Some((_, known)) = closest {
        format!("did you mean `{known}`? run `rune help` for every flag")
    } else {
        let known: Vec<&str> = spec::GLOBAL_FLAGS.iter().map(|f| f.name).collect();
        format!("global flags are {}", known.join(", "))
    };
    RuneError::new(ErrorCode::InvalidField, format!("`{raw}` is not a flag")).with_hint(hint)
}

/// Consumes the value following a flag.
fn take_value(tokens: &[String], index: &mut usize, flag: &str) -> Result<String> {
    let value = tokens.get(index.saturating_add(1)).cloned();
    match value {
        Some(value) if !value.starts_with('-') || value == "-" => {
            *index = (*index).saturating_add(2);
            Ok(value)
        }
        _ => Err(RuneError::new(
            ErrorCode::MissingField,
            format!("`{flag}` requires a value"),
        )),
    }
}

/// Converts operating system strings to UTF-8, rejecting invalid input.
fn to_strings(args: Vec<OsString>) -> Result<Vec<String>> {
    args.into_iter()
        .map(|arg| {
            arg.into_string().map_err(|_| {
                RuneError::new(ErrorCode::InvalidField, "an argument is not valid UTF-8")
            })
        })
        .collect()
}

/// Applies parsed flags to settings, recording the command line as the source.
/// Whether a word before `::` is a provider: one of the table, an account there, or a
/// server that has a model in the settings.
fn names_provider(settings: &rune_core::config::Settings, name: &str) -> bool {
    rune_net::providers::lookup(name).is_some() || settings.configured_models.contains_key(name)
}

pub fn apply_to_settings(launch: &Launch, settings: &mut rune_core::config::Settings) {
    let layer = Layer::CommandLine;

    // A model written with its provider names both.
    let (of_model, model) = match launch.model.as_deref().map(rune_core::config::split_model) {
        Some((Some(provider), model)) if names_provider(settings, provider) => {
            (Some(provider), Some(model.to_owned()))
        }
        _ => (None, launch.model.clone()),
    };
    if let Some(provider) = launch.provider.as_deref().or(of_model) {
        let provider = rune_core::config::parse_provider(provider);
        // The model declarations stay, so the new provider finds its own.
        settings.go_to(provider, layer, true);
    }
    // With another one named beside it, it stays as it was written, and is refused.
    let model = match (&launch.provider, of_model) {
        (Some(named), Some(other)) if !named.eq_ignore_ascii_case(other) => &launch.model,
        _ => &model,
    };
    if let Some(model) = model {
        if settings.model != *model {
            settings.context_window = None;
            settings.sources.sources.remove("context_window");
        }
        settings.model.clone_from(model);
        settings.sources.record("model", layer);
    }
    if let Some(effort) = launch.effort.as_deref().and_then(parse_effort) {
        settings.effort = effort;
        settings.sources.record("effort", layer);
    }
    if let Some(model) = &launch.child_model {
        settings.child_model = Some(model.clone());
        settings.sources.record("child_model", layer);
    }
    if let Some(effort) = launch.child_effort.as_deref().and_then(parse_effort) {
        settings.child_effort = Some(effort);
        settings.sources.record("child_effort", layer);
    }
    if let Some(fast) = launch.fast_mode {
        settings.fast_mode = fast;
        settings.sources.record("fast_mode", layer);
    }
    if let Some(parsed) = launch
        .permission_mode
        .as_deref()
        .and_then(rune_core::config::PermissionMode::from_name)
    {
        settings.permission_mode = parsed;
        settings.sources.record("permission_mode", layer);
    }
    if launch.ascii {
        settings.ascii = true;
        settings.sources.record("ascii", layer);
    }
    if let Some(theme) = &launch.theme {
        settings.theme = Some(theme.clone());
        settings.sources.record("theme", layer);
    }
    if let Some(order) = &launch.provider_order {
        settings.provider_order = order
            .split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .collect();
        settings.sources.record("provider_order", layer);
    }
    if let Some(strict) = launch.provider_strict {
        settings.provider_strict = strict;
        settings.sources.record("provider_strict", layer);
    }
    if let Some(dir) = &launch.trace {
        settings.trace_dir = Some(camino::Utf8PathBuf::from(dir));
        settings.sources.record("trace_dir", layer);
    }

    if launch.no_additional_dirs {
        settings.additional_directories.clear();
        settings.sources.sources.remove("additional_directories");
    }
    for directory in &launch.add_dirs {
        settings
            .additional_directories
            .push(camino::Utf8PathBuf::from(directory));
    }
    if !launch.add_dirs.is_empty() {
        settings.sources.record("additional_directories", layer);
    }
}

/// Parses an effort name given on the command line.
fn parse_effort(raw: &str) -> Option<rune_core::config::Effort> {
    rune_core::config::Effort::from_name(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    fn parse_list(list: &[&str]) -> Result<Launch> {
        parse(args(list), false)
    }

    #[test]
    fn no_arguments_starts_an_interactive_session() {
        let launch = parse_list(&[]).expect("parse");
        assert_eq!(launch.command, Command::Interactive);
        assert!(launch.args.is_empty());
        assert!(!launch.accessible);
    }

    #[test]
    fn ascii_flag_selects_decorations_before_or_after_the_command() {
        let mut settings = rune_core::config::Settings::default();
        let default = parse_list(&[]).expect("parse");
        assert!(!default.ascii);
        settings.ascii = true;
        apply_to_settings(&default, &mut settings);
        assert!(settings.ascii, "an absent flag must preserve configuration");
        for arguments in [&["--ascii"][..], &["resume", "last", "--ascii"][..]] {
            let launch = parse_list(arguments).expect("parse");
            assert!(launch.ascii);
            settings.ascii = false;
            apply_to_settings(&launch, &mut settings);
            assert!(settings.ascii);
            assert_eq!(settings.source_of("ascii"), Layer::CommandLine);
        }
        assert!(parse_list(&["--ascii=false"]).is_err());
        assert!(parse_list(&["--ascii=true"]).is_err());
        assert!(crate::reference::render().contains("--ascii"));
    }

    #[test]
    fn accessible_mode_is_explicit_and_accepts_no_value() {
        let launch = parse_list(&["--accessible"]).expect("parse");
        assert!(launch.accessible);
        assert_eq!(launch.command, Command::Interactive);
        let launch = parse_list(&["resume", "last", "--accessible"]).expect("parse");
        assert!(launch.accessible);
        assert_eq!(launch.resume, Some(ResumeTarget::Latest));
        assert!(parse_list(&["--accessible=false"]).is_err());
    }

    #[test]
    fn subcommand_is_recognized() {
        assert_eq!(parse_list(&["ask"]).expect("parse").command, Command::Ask);
        assert_eq!(
            parse_list(&["doctor"]).expect("parse").command,
            Command::Doctor
        );
        assert_eq!(
            parse_list(&["sessions"]).expect("parse").command,
            Command::Sessions
        );
    }

    #[test]
    fn dash_prefixed_session_ids_are_positional_and_known_flags_keep_precedence() {
        for id in ["-fixedchild0", "--fixedchild"] {
            for command in ["session", "tree", "resume"] {
                let launch =
                    parse_list(&[command, "--accessible", id, "--json"]).expect("identifier");
                assert_eq!(launch.args, [id]);
                assert!(launch.accessible);
                assert!(launch.json || launch.has_flag("--json"));
                if command == "resume" {
                    assert_eq!(launch.resume, Some(ResumeTarget::Exact(id.to_owned())));
                }
            }
            let fork = parse_list(&["session", "fork", id, "--at", "10", "--json"]).expect("fork");
            assert_eq!(fork.args, ["fork", id]);
            assert_eq!(fork.flag("--at"), Some("10"));
            let stop = parse_list(&["sessions", "stop", id, "--json"]).expect("stop");
            assert_eq!(stop.args, ["stop", id]);
            assert_eq!(
                parse_list(&["--resume", id]).expect("resume flag").resume,
                Some(ResumeTarget::Exact(id.to_owned()))
            );
        }
        let launch = parse_list(&["--resume", "--accessible"]).expect("global flag");
        assert_eq!(launch.resume, Some(ResumeTarget::Picker));
        assert!(launch.accessible);
    }

    #[test]
    fn aliases_map_to_their_canonical_command() {
        assert_eq!(
            parse_list(&["cost"]).expect("parse").command,
            Command::Usage
        );
        assert_eq!(
            parse_list(&["settings"]).expect("parse").command,
            Command::Config
        );
        assert_eq!(parse_list(&["pr"]).expect("parse").command, Command::Review);
    }

    #[test]
    fn declared_aliases_preserve_arguments_and_flags() {
        for (alias, canonical, args) in [
            ("login", "connect", &["anthropic", "--json"][..]),
            ("setup", "connect", &["anthropic", "--json"][..]),
            ("provider", "connect", &["anthropic", "--json"][..]),
            ("pr", "review", &["context", "-la"][..]),
            ("issue", "review", &["context", "-la"][..]),
            ("cost", "usage", &["--period", "7d", "--json"][..]),
            ("logout", "auth", &["--json"][..]),
            ("logout", "auth", &["logout", "--json"][..]),
            ("settings", "config", &["--explain", "--json"][..]),
        ] {
            assert_eq!(spec::find(alias).expect("declared alias").name, canonical);
            let tokens = |name| {
                let mut tokens = vec![name];
                tokens.extend_from_slice(args);
                tokens
            };
            let alias_launch = parse_list(&tokens(alias)).expect("alias parse");
            let canonical_launch = parse_list(&tokens(canonical)).expect("canonical parse");
            assert_eq!(alias_launch.command, canonical_launch.command, "{alias}");
            assert_eq!(alias_launch.args, canonical_launch.args, "{alias}");
            assert_eq!(alias_launch.flags, canonical_launch.flags, "{alias}");
            assert_eq!(alias_launch.json, canonical_launch.json, "{alias}");
        }
    }

    #[test]
    fn unknown_command_names_the_help_command() {
        let err = parse_list(&["frobnicate"]).expect_err("unknown");
        assert_eq!(err.code(), ErrorCode::InvalidField);
        assert!(
            err.detail()
                .hint
                .as_deref()
                .expect("hint")
                .contains("rune help")
        );
    }

    #[test]
    fn what_people_type_starts_the_right_thing() {
        // (typed, command, arguments joined, resumes)
        let cases: &[(&[&str], Command, &str, bool)] = &[
            (&["fix the bug"], Command::Interactive, "fix the bug", false),
            (
                &["fix the bug", "--model", "m"],
                Command::Interactive,
                "fix the bug",
                false,
            ),
            (&["--", "aks"], Command::Interactive, "aks", false),
            (
                &["-c", "go on then"],
                Command::Interactive,
                "go on then",
                true,
            ),
            (&["-p", "hi"], Command::Ask, "hi", false),
            (&["--print", "hi"], Command::Ask, "hi", false),
            (
                &["-p", "why", "is", "this"],
                Command::Ask,
                "why is this",
                false,
            ),
            (&["--model", "m", "-p", "hi"], Command::Ask, "hi", false),
            (&["-p", "--no-save", "hi"], Command::Ask, "hi", false),
            (&["fix the bug", "-p"], Command::Ask, "fix the bug", false),
            (&["-p"], Command::Ask, "", false),
            (&["update"], Command::Upgrade, "", false),
        ];
        for (typed, command, text, resumes) in cases {
            let launch = parse_list(typed).unwrap_or_else(|err| panic!("{typed:?}: {err}"));
            assert_eq!(launch.command, *command, "{typed:?}");
            assert_eq!(launch.args.join(" "), *text, "{typed:?}");
            assert_eq!(launch.resume.is_some(), *resumes, "{typed:?}");
        }
        assert!(parse_list(&["-r", "-p", "hi"]).is_err());
        assert!(parse_list(&["-r", "ask", "hi"]).is_err());
        // `-p` inside a prompt is part of it.
        let launch = parse_list(&["ask", "what", "does", "mkdir", "-p", "do"]).expect("prompt");
        assert_eq!(launch.args.join(" "), "what does mkdir -p do");
    }

    #[test]
    fn a_near_command_is_suggested_and_never_becomes_a_prompt() {
        for (typed, expected) in [
            (&["aks", "hi"][..], "`rune ask`"),
            (&["askk"], "`rune ask`"),
            (&["sesion", "last"], "`rune session`"),
            (&["docter"], "`rune doctor`"),
            (&["model"], "`rune models`"),
            (&["conect", "anthropic"], "`rune connect`"),
            (&["upgarde"], "`rune upgrade`"),
            (&["updaet"], "`rune update`"),
            (&["-c", "aks"], "`rune ask`"),
            (&["undo"], "/undo"),
            (&["continue"], "`rune -c`"),
            (&["exec", "hi"], "`rune ask"),
            (&["fix", "the", "bug"], "rune \"fix the bug\""),
            (&["frobnicate"], "`rune help`"),
        ] {
            let err = parse_list(typed).expect_err("not a command");
            let hint = err.hint().unwrap_or_default();
            assert!(hint.contains(expected), "{typed:?}: {hint}");
        }
        for (typed, expected) in [("--modle", "`--model`"), ("--offlin", "`--offline`")] {
            let err = parse_list(&[typed]).expect_err("not a flag");
            let hint = err.hint().unwrap_or_default();
            assert!(hint.contains(expected), "{typed}: {hint}");
        }
    }

    #[test]
    fn global_flags_before_the_command_are_parsed() {
        let launch =
            parse_list(&["--model", "m", "--effort", "high", "ask", "hello"]).expect("parse");
        assert_eq!(launch.command, Command::Ask);
        assert_eq!(launch.model.as_deref(), Some("m"));
        assert_eq!(launch.effort.as_deref(), Some("high"));
        assert_eq!(launch.args, vec!["hello".to_owned()]);
    }

    #[test]
    fn flags_after_the_command_belong_to_the_command() {
        let launch = parse_list(&["ask", "--json", "--no-save", "hi"]).expect("parse");
        assert!(launch.has_flag("--json"));
        assert!(launch.has_flag("--no-save"));
        assert_eq!(launch.args, vec!["hi".to_owned()]);
    }

    #[test]
    fn command_flag_with_separate_value_is_captured() {
        let launch = parse_list(&["sessions", "--limit", "20", "--json"]).expect("parse");
        assert_eq!(launch.flag("--limit"), Some("20"));
        assert!(launch.has_flag("--json"));
    }

    #[test]
    fn command_flag_with_equals_value_is_captured() {
        let launch = parse_list(&["session", "last", "--id=abc123"]).expect("parse");
        assert_eq!(launch.flag("--id"), Some("abc123"));
    }

    #[test]
    fn declared_boolean_flags_reject_attached_values() {
        for command in spec::all_commands() {
            for flag in command.flags.iter().filter(|flag| flag.value.is_none()) {
                for value in ["", "no", "yes", "false", "true", "0", "1"] {
                    let token = format!("{}={value}", flag.name);
                    let err = parse_list(&[command.name, &token]).expect_err("attached value");
                    assert_eq!(err.code(), ErrorCode::InvalidField, "{token}");
                    assert_eq!(err.message(), format!("`{}` takes no value", flag.name));
                    assert_eq!(err.detail().field.as_deref(), Some(flag.name));
                }
            }
        }
    }

    #[test]
    fn declared_boolean_flags_preserve_bare_flags_and_positional_text() {
        for command in spec::all_commands() {
            for flag in command.flags.iter().filter(|flag| flag.value.is_none()) {
                let launch = parse_list(&[command.name, flag.name, "no"]).expect("bare flag");
                assert!(launch.has_flag(flag.name));
                assert_eq!(launch.flag(flag.name), None);
                assert_eq!(launch.args, vec!["no"]);

                let token = format!("{}=no", flag.name);
                let launch = parse_list(&[command.name, "--", &token]).expect("positional text");
                assert!(!launch.has_flag(flag.name));
                assert_eq!(launch.args, vec![token]);
            }
        }
    }

    #[test]
    fn limit_overrides_are_collected_and_validated() {
        let launch = parse_list(&[
            "--limit",
            "list_entries=50",
            "--limit",
            "read_file_lines=off",
            "ask",
        ])
        .expect("parse");
        assert_eq!(launch.limit_overrides.len(), 2);
        let parsed = launch.parsed_limits().expect("valid");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].0, rune_core::LimitName::ListEntries);
        assert_eq!(parsed[1].1, rune_core::Budget::Unbounded);
    }

    #[test]
    fn limit_without_equals_is_rejected() {
        let err = parse_list(&["--limit", "list_entries", "ask"]).expect_err("rejected");
        assert_eq!(err.code(), ErrorCode::InvalidField);
        assert!(err.detail().hint.is_some());
    }

    #[test]
    fn limit_out_of_range_is_rejected_when_resolved() {
        let launch =
            parse_list(&["--limit", "compaction_trigger_percent=5", "ask"]).expect("parse");
        let err = launch.parsed_limits().expect_err("out of range");
        assert_eq!(err.code(), ErrorCode::InvalidField);
    }

    #[test]
    fn unknown_limit_name_is_rejected_when_resolved() {
        let launch = parse_list(&["--limit", "nonsense=5", "ask"]).expect("parse");
        assert!(launch.parsed_limits().is_err());
    }

    #[test]
    fn flag_without_its_value_is_rejected() {
        let err = parse_list(&["--model"]).expect_err("missing value");
        assert_eq!(err.code(), ErrorCode::MissingField);
    }

    #[test]
    fn unknown_global_flag_lists_the_supported_set() {
        let err = parse_list(&["--nonsense"]).expect_err("unknown");
        assert_eq!(err.code(), ErrorCode::InvalidField);
        assert!(
            err.detail()
                .hint
                .as_deref()
                .expect("hint")
                .contains("--model")
        );
    }

    #[test]
    fn help_and_version_short_circuit_before_a_command() {
        assert_eq!(
            parse_list(&["--help"]).expect("parse").command,
            Command::Help
        );
        assert_eq!(
            parse_list(&["-v"]).expect("parse").command,
            Command::Version
        );
        assert_eq!(
            parse_list(&["--version"]).expect("parse").command,
            Command::Version
        );
    }

    #[test]
    fn resume_flags_are_classified() {
        assert_eq!(
            parse_list(&["-c"]).expect("parse").resume,
            Some(ResumeTarget::Latest)
        );
        assert_eq!(
            parse_list(&["--resume"]).expect("parse").resume,
            Some(ResumeTarget::Picker)
        );
        assert_eq!(
            parse_list(&["--resume", "last"]).expect("parse").resume,
            Some(ResumeTarget::Latest)
        );
        assert_eq!(
            parse_list(&["--resume", "AbCdEf123456"])
                .expect("parse")
                .resume,
            Some(ResumeTarget::Exact("AbCdEf123456".to_owned()))
        );
        assert_eq!(
            parse_list(&["-r"]).expect("parse").resume,
            Some(ResumeTarget::Picker)
        );
        assert_eq!(
            parse_list(&["--resume-AbCdEf123456"])
                .expect("parse")
                .resume,
            Some(ResumeTarget::Exact("AbCdEf123456".to_owned()))
        );
        assert_eq!(
            parse_list(&["resume", "abc"]).expect("parse").resume,
            Some(ResumeTarget::Exact("abc".to_owned()))
        );
    }

    #[test]
    fn a_printed_answer_continues_the_session_named_on_either_side() {
        let exact = ResumeTarget::Exact("AbCdEf123456".to_owned());
        for (line, resume, prompt) in [
            (&["-c", "-p", "hi"][..], ResumeTarget::Latest, "hi"),
            (&["-p", "-c", "hi"], ResumeTarget::Latest, "hi"),
            (&["-p", "say hi", "-c"], ResumeTarget::Latest, "say hi"),
            (&["say hi", "-p", "-c"], ResumeTarget::Latest, "say hi"),
            (&["ask", "--continue", "hi"], ResumeTarget::Latest, "hi"),
            (
                &["ask", "--resume", "last", "hi"],
                ResumeTarget::Latest,
                "hi",
            ),
            (
                &["ask", "--resume", "AbCdEf123456", "hi"],
                exact.clone(),
                "hi",
            ),
            (&["--resume", "AbCdEf123456", "-p", "hi"], exact, "hi"),
        ] {
            let launch = parse_list(line).expect("parse");
            assert_eq!(launch.command, Command::Ask, "{line:?}");
            assert_eq!(launch.resume, Some(resume), "{line:?}");
            assert_eq!(launch.args.join(" "), prompt, "{line:?}");
        }
        let words = parse_list(&["ask", "what", "does", "grep", "-c", "do"]).expect("parse");
        assert_eq!(words.resume, None);
        assert_eq!(words.args.join(" "), "what does grep -c do");
    }

    #[test]
    fn fast_and_no_fast_set_the_override_both_ways() {
        assert_eq!(
            parse_list(&["--fast"]).expect("parse").fast_mode,
            Some(true)
        );
        assert_eq!(
            parse_list(&["--no-fast"]).expect("parse").fast_mode,
            Some(false)
        );
    }

    #[test]
    fn repeatable_add_dir_collects_every_value() {
        let launch = parse_list(&["--add-dir", "/a", "--add-dir", "/b"]).expect("parse");
        assert_eq!(launch.add_dirs, vec!["/a".to_owned(), "/b".to_owned()]);
    }

    #[test]
    fn double_dash_stops_flag_parsing() {
        let launch = parse_list(&["ask", "--", "--not-a-flag"]).expect("parse");
        assert_eq!(launch.args, vec!["--not-a-flag".to_owned()]);
    }

    #[test]
    fn global_flags_after_the_command_are_applied() {
        // A global flag means the same after the command as before it, so
        // `rune ask --offline hi` stays off the network and `--model` after the
        // command selects the model.
        let launch = parse_list(&["ask", "--offline", "--model", "m", "--effort=high", "hi"])
            .expect("parse");
        assert_eq!(launch.command, Command::Ask);
        assert!(launch.offline);
        assert_eq!(launch.model.as_deref(), Some("m"));
        assert_eq!(launch.effort.as_deref(), Some("high"));
        assert_eq!(launch.args, vec!["hi".to_owned()]);

        let launch = parse_list(&["limits", "--limit", "max_agent_steps=5"]).expect("parse");
        assert_eq!(
            launch.limit_overrides,
            vec![("max_agent_steps".to_owned(), "5".to_owned())]
        );
        assert!(parse_list(&["models", "--offline"]).expect("parse").offline);
    }

    #[test]
    fn every_global_setting_flag_is_accepted_after_a_command() {
        for flag in spec::GLOBAL_FLAGS {
            // `-p`, `-h` and `-v` choose what runs rather than a setting.
            if flag.name.contains(", ") {
                continue;
            }
            let mut list = vec!["status", flag.name];
            if flag.value.is_some() {
                list.push(match flag.name {
                    "--limit" => "list_entries=5",
                    "--effort" | "--child-effort" => "high",
                    "--permission-mode" => "ask",
                    _ => "value",
                });
            }
            let parsed = parse_list(&list);
            assert!(parsed.is_ok(), "{} was refused: {parsed:?}", flag.name);
        }
    }

    #[test]
    fn a_flag_the_command_does_not_take_is_refused() {
        let err = parse_list(&["models", "--nonsense"]).expect_err("refused");
        assert_eq!(err.code(), ErrorCode::InvalidField);
        assert!(err.message().contains("--nonsense"), "{}", err.message());
        assert!(err.message().contains("rune models"), "{}", err.message());
        assert!(
            err.hint()
                .is_some_and(|hint| hint.contains("rune help models")),
            "{:?}",
            err.hint()
        );
    }

    #[test]
    fn doctor_provider_also_selects_the_provider() {
        let launch = parse_list(&["doctor", "--provider", "deepseek"]).expect("parse");
        assert_eq!(launch.flag("--provider"), Some("deepseek"));
        assert_eq!(launch.provider.as_deref(), Some("deepseek"));
        let launch = parse_list(&["doctor"]).expect("parse");
        assert_eq!(launch.provider, None);
    }

    #[test]
    fn a_command_flag_is_not_taken_for_a_global_one() {
        // `sessions` has its own `--limit`, a page size, which is not the
        // global limit override.
        let launch = parse_list(&["sessions", "--limit", "20"]).expect("parse");
        assert_eq!(launch.flag("--limit"), Some("20"));
        assert!(launch.limit_overrides.is_empty());
    }

    #[test]
    fn a_prompt_keeps_words_that_start_with_a_dash() {
        let launch = parse_list(&["ask", "why", "does", "ls", "-la", "fail"]).expect("parse");
        assert_eq!(launch.args.join(" "), "why does ls -la fail");
        // A flag written after the prompt is still a flag.
        let launch = parse_list(&["ask", "hi", "--offline"]).expect("parse");
        assert!(launch.offline);
        assert_eq!(launch.args, vec!["hi".to_owned()]);
    }

    #[test]
    fn a_dash_before_the_prompt_is_refused_unless_flags_are_ended() {
        let err = parse_list(&["ask", "-la", "is", "a", "flag"]).expect_err("refused");
        assert!(
            err.hint().is_some_and(|hint| hint.contains("--")),
            "{:?}",
            err.hint()
        );
        let launch = parse_list(&["ask", "--", "-la", "is", "a", "flag"]).expect("parse");
        assert_eq!(launch.args.join(" "), "-la is a flag");
    }

    #[test]
    fn help_after_a_command_describes_that_command() {
        let launch = parse_list(&["ask", "--help"]).expect("parse");
        assert_eq!(launch.command, Command::Help);
        assert_eq!(launch.args, vec!["ask".to_owned()]);
    }

    #[test]
    fn command_line_recorded_as_the_source_layer() {
        use rune_core::config::Settings;
        let launch = parse_list(&["--model", "m"]).expect("parse");
        let mut settings = Settings::default();
        apply_to_settings(&launch, &mut settings);
        assert_eq!(settings.model, "m");
        assert_eq!(settings.source_of("model"), Layer::CommandLine);
    }

    #[test]
    fn provider_override_does_not_inherit_an_anonymous_connection() {
        let mut settings = rune_core::config::Settings {
            provider: rune_core::config::Provider::ChatCompletions,
            anonymous: true,
            base_url: Some("http://localhost:8000/v1".to_owned()),
            ..rune_core::config::Settings::default()
        };
        let launch = parse_list(&["--provider", "chat_completions"]).expect("parse");
        apply_to_settings(&launch, &mut settings);
        assert!(settings.anonymous);
        let launch = parse_list(&["--provider", "anthropic"]).expect("parse");
        apply_to_settings(&launch, &mut settings);
        assert!(!settings.anonymous);
        assert!(settings.base_url.is_none());
    }

    #[test]
    fn provider_override_resolves_the_default_model_and_the_new_endpoint() {
        use rune_core::config::{EnvironmentOverrides, load};

        let dir = tempfile::TempDir::new().expect("tempdir");
        let path =
            camino::Utf8PathBuf::from_path_buf(dir.path().join("config.toml")).expect("UTF-8 path");
        std::fs::write(
            &path,
            r#"
provider = "responses"
base_url = "https://old-endpoint.invalid"
api_key_env = "OLD_KEY"
[models.responses]
id = "old-model"
context_window = 2000000
[models.default]
id = "fallback-model"
context_window = 64000
"#,
        )
        .expect("write config");

        for (provider, endpoint) in [
            ("anthropic", Some("https://api.anthropic.com")),
            ("openai", Some("https://api.openai.com/v1")),
            ("chat_completions", None),
            ("custom-provider", None),
        ] {
            let mut settings = load(None, Some(&path), &EnvironmentOverrides::default());
            let launch = parse_list(&["--provider", provider]).expect("parse");
            apply_to_settings(&launch, &mut settings);
            assert_eq!(settings.model, "fallback-model");
            assert_eq!(settings.context_window, Some(64000));
            assert_eq!(settings.source_of("model"), Layer::User);
            assert_eq!(settings.source_of("context_window"), Layer::User);
            assert!(settings.base_url.is_none());
            assert!(settings.api_key_env.is_none());
            assert_eq!(
                crate::provider_setup::configured_base_url(&settings).as_deref(),
                endpoint
            );
            assert_eq!(
                crate::provider_setup::require_base_url(&settings).is_ok(),
                endpoint.is_some()
            );
        }
    }

    #[test]
    fn invalid_effort_on_the_command_line_is_rejected() {
        for args in [
            vec!["--effort", "banana", "config"],
            vec!["--effort=banana", "config"],
            vec!["config", "--effort", "banana"],
            vec!["config", "--effort=banana"],
            vec!["--effort", "banana", "--effort", "high", "config"],
            vec!["--effort", "sideways"],
            vec!["--effort="],
            vec!["--effort", "   "],
        ] {
            let error = parse_list(&args).expect_err("invalid effort");
            assert_eq!(error.code(), ErrorCode::InvalidField, "{args:?}");
            assert!(error.to_string().contains("--effort"), "{error}");
            assert!(
                error
                    .to_string()
                    .contains("auto, none, minimal, low, medium, high, xhigh, max"),
                "{error}"
            );
        }
    }

    #[test]
    fn accepted_efforts_on_the_command_line_are_applied() {
        use rune_core::config::{Effort, Settings};
        for (raw, expected) in [
            ("auto", Effort::Auto),
            ("none", Effort::None),
            ("minimal", Effort::Minimal),
            ("low", Effort::Low),
            ("medium", Effort::Medium),
            ("high", Effort::High),
            ("xhigh", Effort::Xhigh),
            ("max", Effort::Max),
            (" HIGH ", Effort::High),
        ] {
            let launch = parse_list(&["--effort", raw, "config"]).expect("parse");
            let mut settings = Settings::default();
            apply_to_settings(&launch, &mut settings);
            assert_eq!(settings.effort, expected, "{raw}");
            assert_eq!(settings.source_of("effort"), Layer::CommandLine, "{raw}");
        }
    }

    #[test]
    fn benchmark_flag_is_recorded() {
        let launch = parse(args(&["--help"]), true).expect("parse");
        assert!(launch.benchmark);
    }
}

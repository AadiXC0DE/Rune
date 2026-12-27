//! Command entry point.
//!
//! The order here is deliberate. Argument parsing, help, version, and completion
//! generation run before anything else touches configuration, the filesystem,
//! or a runtime, which is what keeps the startup path free of that cost. A
//! command only loads what its specification declares it needs.

#![forbid(unsafe_code)]
// Tests assert by panicking. The guards that forbid panicking apply to the
// shipped build, where a panic on user input is a defect.
#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used, clippy::panic))]

mod accounts;
mod acp_models;
mod agent_board;
mod agent_profiles;
mod ask;
mod attachments;
mod auto_review;
mod background;
mod bench;
mod beside;
mod cache_warming;
mod capabilities;
mod chatgpt;
mod checkpoint;
mod cli;
mod clipboard;
mod command_tools;
mod compaction_archive;
mod completion;
mod config_edit;
mod config_lines;
mod connect_flow;
mod connections;
mod context_watch;
mod continue_turn;
mod diagnostics;
mod draft;
mod editor;
mod file_index;
mod goes_on;
mod gone;
mod headless_command;
mod help;
mod helper_usage;
mod herdr;
mod hints;
mod hooks;
mod hosts;
mod html_export;
mod install;
mod keys_file;
mod left_running;
mod limit_reached;
mod live_prompt;
mod mcp;
mod mcp_edit;
mod mcp_oauth;
mod model_limits;
mod other_provider;
mod output_schema;
mod overview;
mod parts;
mod path_completion;
mod permissions;
mod program_resume;
mod project_trust;
mod prompt_history;
mod proof;
mod provider_setup;
mod reference;
mod resume_picker;
mod review_order;
mod review_target;
mod sandbox;
mod search_service;
mod served_window;
mod session;
mod session_folder;
mod session_log;
mod session_prefix;
mod shutdown;
mod skills_cmd;
mod spec;
mod spend;
mod subagent;
mod subfolder;
mod terminal_setup;
mod undoable;
mod upgrade;
mod version;
mod vision_client;
mod web_client;
mod when;
mod workspace_snapshot;

use std::io::Write;
use std::process::ExitCode;

use camino::{Utf8Path, Utf8PathBuf};
use rune_core::config::{self, EnvironmentOverrides, Layer, Provider, Settings};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::paths::Paths;
use rune_session::report::{self, Period, render_text, summarize, to_json};
use rune_session::usage::{Ledger, now_ms};

use rune_policy::trust;

use crate::cli::{Command, Launch, ResumeTarget};

/// Exit code for a successful run.
const EXIT_OK: u8 = 0;

/// Exit code for a failed run.
const EXIT_FAILURE: u8 = 1;

/// Exit code for a command whose arguments are wrong.
const EXIT_USAGE: u8 = 2;

/// Exit code for an interrupt.
const EXIT_INTERRUPTED: u8 = 130;

fn main() -> ExitCode {
    // One comparison, unless this process holds a command in the container.
    rune_exec::run_container_step();
    let launch = match cli::parse_process() {
        Ok(launch) => launch,
        Err(err) => {
            report_error(&err);
            return ExitCode::from(EXIT_FAILURE);
        }
    };

    // Commands that need nothing from the runtime return before any load.
    if let Some(code) = handle_runtime_free(&launch) {
        return code;
    }

    // The startup benchmark measures everything up to and including dispatch,
    // then exits without loading configuration or touching the terminal.
    if launch.benchmark {
        return ExitCode::from(EXIT_OK);
    }

    install_crash_hook(launch.command.as_str());
    if cfg!(windows)
        && let Ok(program) = install::current_binary()
    {
        install::delete_replaced(&program);
    }
    match run(&launch) {
        Ok(code) => code,
        Err(err) => {
            report_error(&err);
            ExitCode::from(exit_code_for(&err))
        }
    }
}

/// Handles commands that must not load configuration or a runtime.
///
/// Returns `None` when the command needs more than this.
fn handle_runtime_free(launch: &Launch) -> Option<ExitCode> {
    match launch.command {
        Command::Help => {
            let (text, code) = match launch.args.first() {
                Some(name) => match help::render_command(name) {
                    Some(text) => (text, EXIT_OK),
                    None => (
                        format!(
                            "rune: `{name}` is not a command\n{}\n",
                            help::unknown_command_hint(name)
                        ),
                        EXIT_FAILURE,
                    ),
                },
                None => (help::render_top_level(), EXIT_OK),
            };
            print!("{text}");
            Some(ExitCode::from(code))
        }
        Command::Version => {
            println!("{}", version::version_line());
            Some(ExitCode::from(EXIT_OK))
        }
        Command::Completion => {
            let code = match completion::render(&launch.args) {
                Ok(text) => {
                    print!("{text}");
                    EXIT_OK
                }
                Err(err) => {
                    report_error(&err);
                    EXIT_FAILURE
                }
            };
            Some(ExitCode::from(code))
        }
        _ => None,
    }
}

/// Records whether the user approved the project file's `allow` rules.
fn apply_project_rule_approval(
    paths: &Paths,
    workspace: &Utf8Path,
    settings: &mut Settings,
) -> Result<()> {
    if let Some(digest) = permissions::project_allow_digest(settings) {
        settings.project_allow_approved =
            project_trust::load(paths)?.rules_approved(workspace, &digest);
    }
    Ok(())
}

/// Whether `--agent` applies to the command: the ones that run a session.
const fn takes_agent(command: Command) -> bool {
    matches!(
        command,
        Command::Interactive | Command::Resume | Command::Ask | Command::Run | Command::Acp
    )
}

/// Refuses flag values that name something that is not there, before anything
/// acts on them. These need the settings and the folders; a value that can be
/// judged by itself is refused while it is parsed.
fn check_flag_values(launch: &Launch, settings: &Settings, paths: &Paths) -> Result<()> {
    if let Some(name) = &launch.provider {
        let provider = config::parse_provider(name);
        let key = config::provider_key(&provider);
        let known = provider == settings.provider
            || if config::is_account(name) {
                rune_net::providers::account(name).is_some()
            } else {
                rune_net::providers::lookup(name).is_some()
            }
            || settings.providers.contains_key(&key)
            || settings.configured_models.contains_key(&key)
            || connections::Connections::load(paths).has(&key);
        if !known {
            return Err(connect_flow::unknown_provider(name));
        }
    }
    if let Some(name) = &launch.theme {
        session::check_theme(name, paths)?;
    }
    for directory in &launch.add_dirs {
        if !Utf8Path::new(directory).is_dir() {
            return Err(RuneError::invalid_field(
                "--add-dir",
                format!("`{directory}` is not a directory"),
            )
            .with_hint("name a directory that exists"));
        }
    }
    Ok(())
}

/// Refuses words after a command that reads none, rather than dropping them.
fn no_words(launch: &Launch, hint: &str) -> Result<()> {
    launch.args.first().map_or(Ok(()), |word| {
        Err(RuneError::invalid_field(
            "arguments",
            format!(
                "`{word}` is not something `rune {}` takes",
                launch.command.as_str()
            ),
        )
        .with_hint(hint))
    })
}

/// Whether text came with the command, as in `rune "fix the bug"`.
fn has_prompt(launch: &Launch) -> bool {
    launch.args.iter().any(|text| !text.trim().is_empty())
}

/// Merges the configuration files with `env`, and reads the switches and the
/// approvals that apply on top of them.
fn load_settings(
    paths: &Paths,
    workspace: &Utf8Path,
    env: &EnvironmentOverrides,
) -> Result<Settings> {
    let config_override = std::env::var("RUNE_CONFIG").ok();
    let mut settings = config::load(
        Some(&workspace.join(".rune.toml")),
        Some(&paths.config_file(config_override.as_deref())),
        env,
    );
    rune_core::private_files::configure(&settings.private_files, &settings.sandbox_expose);
    rune_core::secrets::set_enabled(settings.mask_secrets);
    // A typo in a switch ends the run before any request.
    settings.experiments =
        rune_core::experiment::Experiments::from_lookup(|key| std::env::var(key).ok())?;
    settings.apply_experiment_limits();
    apply_project_rule_approval(paths, workspace, &mut settings)?;
    permissions::keep_denied(&settings);
    // Without a model of its own a provider starts on its default, as it does when
    // `--provider` names it.
    let unnamed = settings.provider.is_configured() && !settings.has_model();
    if settings.base_url.is_none() && (settings.other_provider || unnamed) {
        connections::reach(&mut settings, paths);
    }
    Ok(settings)
}

/// Applies the command line, which sits above every file and environment layer.
fn apply_flags(
    launch: &Launch,
    paths: &Paths,
    workspace: &Utf8Path,
    settings: &mut Settings,
) -> Result<()> {
    let before = settings.provider.clone();
    cli::apply_to_settings(launch, settings);
    if settings.provider != before {
        connections::reach(settings, paths);
    }
    apply_limit_overrides(launch, settings)?;
    if takes_agent(launch.command) {
        agent_profiles::apply_launch(launch, paths, workspace, settings)?;
    }
    if launch.allow_unsandboxed {
        settings.allow_unsandboxed = true;
        settings
            .sources
            .record("allow_unsandboxed", Layer::CommandLine);
    }
    if launch.network {
        settings.shell_network = true;
        settings.sources.record("shell_network", Layer::CommandLine);
    }
    if launch.offline {
        // Set on the settings rather than only recorded, so every endpoint a
        // command builds carries the refusal rather than just the label.
        settings.offline = true;
        settings.sources.record("offline", Layer::CommandLine);
    }
    sandbox::apply_choice(settings);
    Ok(())
}

/// Puts the settings on the connection a saved session or the project calls for,
/// when that is another one, and on what else the session was left on.
fn on_its_account(
    launch: &Launch,
    paths: &Paths,
    workspace: &Utf8Path,
    settings: &mut Settings,
    session: Option<&rune_core::id::SessionId>,
    ask: bool,
) -> Result<goes_on::GoesOn> {
    if let Some(chosen) = accounts::settle(settings, paths, workspace, session, ask)? {
        let notices = std::mem::take(&mut settings.notices);
        *settings = settings_for(launch, paths, workspace, &chosen)?;
        settings.notices = notices;
        settings.sources.record("provider", Layer::Project);
        // It is the session's, and no variable of this run named it.
        if launch.model.is_none() {
            settings.sources.record("model", Layer::Project);
        }
    }
    Ok(session.map_or_else(goes_on::GoesOn::default, |id| {
        goes_on::settle(settings, paths, id)
    }))
}

/// The saved session a run without a terminal goes on with. A name that leads
/// to none is refused where the session is opened.
fn session_named(
    launch: &Launch,
    paths: &Paths,
    workspace: &Utf8Path,
) -> Option<rune_core::id::SessionId> {
    let target = match launch.flag("--continue-turn") {
        Some(raw) => cli::classify_resume(raw),
        None => launch.resume.clone()?,
    };
    session_log::resolve_target(&target, paths, workspace).ok()
}

/// Loads the settings a session continues with on another connection.
///
/// Everything comes from where it came from at the start, flags included,
/// except what decides the connection: that is what the user just chose, over
/// a provider named by a flag or a variable when the process started.
fn settings_for(
    launch: &Launch,
    paths: &Paths,
    workspace: &Utf8Path,
    chosen: &provider_setup::Selection,
) -> Result<Settings> {
    let mut env = EnvironmentOverrides::from_process();
    env.provider = Some(chosen.provider.clone());
    env.base_url.clone_from(&chosen.base_url);
    env.model.clone_from(&chosen.model);
    env.api_key_env.clone_from(&chosen.api_key_env);
    let mut settings = load_settings(paths, workspace, &env)?;
    let launch = Launch {
        provider: None,
        // Named, so that the one of an agent profile, which was written for
        // another provider, is not looked at.
        model: chosen.model.clone(),
        ..launch.clone()
    };
    apply_flags(&launch, paths, workspace, &mut settings)?;
    settings.base_url.clone_from(&chosen.base_url);
    settings.api_key_env.clone_from(&chosen.api_key_env);
    settings.anonymous = chosen.anonymous;
    Ok(settings)
}

/// Runs a command that needs the resolved environment.
fn run(launch: &Launch) -> Result<ExitCode> {
    let paths = Paths::from_process().require_absolute()?;
    let mut workspace = current_workspace()?;
    let mut launch = launch.clone();
    match session_folder::settle(&mut launch, &paths, &workspace)? {
        session_folder::Settled::Here => {}
        session_folder::Settled::There(folder) => workspace = folder,
        session_folder::Settled::Leave => return Ok(ExitCode::from(EXIT_OK)),
    }
    let launch = &launch;

    // A command declares whether it needs configuration. Consulting the
    // specification here is what keeps commands that only need paths from
    // paying for a full five-layer merge.
    let requirements =
        spec::spec_for(launch.command).map_or(spec::Requirements::FULL, |spec| spec.requirements);

    let mut settings = if requirements.config {
        load_settings(&paths, &workspace, &EnvironmentOverrides::from_process())?
    } else {
        Settings::default()
    };
    if requirements.config {
        warn_about_network_environment();
    }

    let saved_directory_source = settings.source_of("additional_directories");

    check_flag_values(launch, &settings, &paths)?;

    apply_flags(launch, &paths, &workspace, &mut settings)?;

    let mut going_on = goes_on::GoesOn::default();
    // A session in a terminal asks first, and one in an editor has the settings
    // of its own folder; both come to it later. Connecting is not using.
    let in_session = match launch.command {
        Command::Interactive => interactive_stdin() || launch.accessible || !has_prompt(launch),
        command => matches!(command, Command::Resume),
    };
    if requirements.config
        && !in_session
        && !matches!(
            launch.command,
            Command::Acp | Command::Connect | Command::Config | Command::Auth
        )
    {
        let session = session_named(launch, &paths, &workspace);
        going_on = on_its_account(
            launch,
            &paths,
            &workspace,
            &mut settings,
            session.as_ref(),
            false,
        )?;
        let unlisted = session
            .and_then(|id| goes_on::left_on(&paths, &id))
            .filter(|left| left.model == settings.model)
            .and_then(|left| goes_on::unlisted(&settings, &paths, &left.model));
        for line in going_on.line.iter().chain(&unlisted) {
            let _ = writeln!(std::io::stderr(), "rune: {line}");
        }
    }

    // Output flags are accepted on either side of the command name, because
    // both `rune --json status` and `rune status --json` read naturally.
    let output_flags = OutputFlags {
        json: launch.json || launch.has_flag("--json"),
    };

    if takes_agent(launch.command) || launch.command == Command::Review {
        warn_about_configuration(&settings);
    }

    if let Some(place) = match launch.command {
        Command::Interactive | Command::Resume => Some("terminal"),
        Command::Ask | Command::Run => Some("ask"),
        Command::Review => Some("review"),
        Command::Acp => Some("editor"),
        _ => None,
    } {
        rune_session::live::set_place(place);
    }

    // Before anything asks which shell commands run in, so the prompt, the
    // checks and every command agree on it.
    sandbox::choose(&settings, &paths)?;
    match rune_exec::command::ShellPreference::parse(&settings.shell) {
        Ok(preference) => {
            rune_exec::command::prefer_shell(preference);
        }
        Err(reason) => {
            let _ = writeln!(
                std::io::stderr(),
                "warning: setting `shell`: {reason}; using auto"
            );
        }
    }

    match launch.command {
        Command::Doctor => run_doctor(&settings, &paths, &workspace, launch, &output_flags),
        Command::Status => run_status(&settings, &paths, &workspace, &output_flags),
        Command::Limits => run_limits(&settings, launch, &output_flags),
        Command::Keys => run_keys(&paths, &output_flags),
        Command::Agents => {
            print!(
                "{}",
                agent_profiles::run_list(&paths, &workspace, output_flags.json)?
            );
            Ok(ExitCode::from(EXIT_OK))
        }
        Command::Config => run_config(&settings, &paths, &workspace, launch, &output_flags),
        Command::Prompt => run_prompt(&settings, launch, &output_flags),
        Command::Sessions if launch.args.first().map(String::as_str) == Some("prune") => {
            run_prune(&paths, launch, &output_flags)
        }
        Command::Sessions if launch.args.first().map(String::as_str) == Some("stop") => {
            let id = launch.args.get(1).ok_or_else(|| {
                RuneError::missing_field("session")
                    .with_hint("name the session to stop; `rune sessions` lists them")
            })?;
            background::stop(&paths, id, output_flags.json)
        }
        Command::Sessions => run_sessions(&paths, launch, &workspace, &output_flags),
        Command::Tree => run_tree(&paths, launch, &workspace, &output_flags),
        Command::Session => run_session(&paths, launch, &workspace, &output_flags),
        Command::Usage => run_usage(&settings, &paths, launch, &output_flags),
        Command::Auth => run_auth(&settings, &paths, launch, &output_flags),
        Command::Connect => run_connect(&settings, &paths, launch, &output_flags),
        Command::Models => run_models(&settings, &paths, launch, &output_flags),
        Command::Capabilities => {
            let check = capabilities::check(&settings, &paths, launch)?;
            if output_flags.json {
                println!("{}", serde_json::to_string_pretty(&check.report)?);
            } else {
                print!("{}", capabilities::render(&check.report));
            }
            if let Some(error) = check.error {
                return Err(error);
            }
            Ok(ExitCode::from(EXIT_OK))
        }
        Command::Mcp => {
            if launch.args.first().is_some_and(|action| action == "import") {
                println!("{}", mcp::import(&settings, launch)?);
                return Ok(ExitCode::from(EXIT_OK));
            }
            if let Some(action @ ("add" | "remove")) = launch.args.first().map(String::as_str) {
                let changed = if action == "add" {
                    mcp_edit::add(&settings, &paths, launch, &workspace)?
                } else {
                    mcp_edit::remove(&settings, &paths, launch, &workspace)?
                };
                if output_flags.json {
                    let value = serde_json::json!({
                        "action": action, "server": changed.name, "path": changed.file,
                    });
                    println!("{}", serde_json::to_string_pretty(&value)?);
                } else {
                    let done = if action == "add" { "added" } else { "removed" };
                    println!("{done} {} in {}", changed.name, changed.file);
                    for note in &changed.notes {
                        println!("{note}");
                    }
                }
                return Ok(ExitCode::from(EXIT_OK));
            }
            if launch
                .args
                .first()
                .is_some_and(|action| action == "login" || action == "logout")
            {
                mcp::login_command(
                    &settings,
                    &paths,
                    launch,
                    &workspace,
                    &mut std::io::stdout(),
                )?;
                return Ok(ExitCode::from(EXIT_OK));
            }
            if launch.args.first().is_some_and(|action| action == "call") {
                let request = match mcp::parse_call(launch) {
                    Ok(request) => request,
                    Err(err) => {
                        report_error(&err);
                        return Ok(ExitCode::from(EXIT_USAGE));
                    }
                };
                let result = mcp::call(&settings, &paths, &workspace, &request)?;
                if output_flags.json {
                    println!("{}", serde_json::to_string_pretty(&result)?);
                } else {
                    let text = result.text();
                    if text.is_empty() || text.ends_with('\n') {
                        print!("{text}");
                    } else {
                        println!("{text}");
                    }
                }
                return Ok(ExitCode::from(if result.is_error() {
                    EXIT_FAILURE
                } else {
                    EXIT_OK
                }));
            }
            let report = mcp::run(&settings, &paths, launch, &workspace)?;
            if output_flags.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", report.render());
            }
            Ok(ExitCode::from(if report.check_failed() {
                EXIT_FAILURE
            } else {
                EXIT_OK
            }))
        }
        Command::Permissions => run_permissions(&settings, launch, &output_flags, &workspace),
        Command::Sandbox => {
            let report = sandbox::explain(&settings, saved_directory_source, launch, &workspace)?;
            if output_flags.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", sandbox::render(&report));
            }
            Ok(ExitCode::from(EXIT_OK))
        }
        Command::Projects => run_projects(&paths, launch, &workspace, &output_flags),
        Command::Skills => run_skills(&paths, launch, &workspace, &output_flags),
        Command::Workspace => run_workspace(&settings, &paths, launch, &output_flags),
        Command::Ask | Command::Run => {
            run_ask(&settings, &paths, launch, going_on.planning, &output_flags)
        }
        Command::Acp => run_acp(&settings, &paths, &workspace, launch),
        Command::Interactive
            if has_prompt(launch) && !interactive_stdin() && !launch.accessible =>
        {
            // Nobody can answer a session here, and its input would be read as
            // more prompts. What is piped in goes with the prompt instead.
            if launch.resume == Some(ResumeTarget::Picker) {
                return Err(RuneError::new(
                    ErrorCode::InvalidField,
                    "choosing a session needs a terminal",
                )
                .with_hint("name it with `--resume <id>`, or use `-c` for the latest one"));
            }
            run_ask(&settings, &paths, launch, going_on.planning, &output_flags)
        }
        Command::Interactive | Command::Resume => {
            run_interactive(&settings, &paths, &workspace, launch)
        }
        Command::Review => run_review(&settings, &paths, launch, &workspace, &output_flags),
        Command::Bench => run_bench(launch, &output_flags),
        Command::Upgrade => run_upgrade(&settings, launch, &output_flags),
        Command::Uninstall => run_uninstall(&paths, launch, &output_flags),
        Command::Reference => run_reference(launch),
        Command::Help | Command::Version | Command::Completion => Ok(ExitCode::from(EXIT_OK)),
    }
}

/// Says on standard error what in the configuration files was not understood.
///
/// Printed by every command that starts a session, because a rule or setting
/// that silently does nothing is worst exactly where nobody runs `doctor`.
fn warn_about_configuration(settings: &Settings) {
    let mut out = std::io::stderr();
    for diagnostic in &settings.diagnostics {
        let place = diagnostic.path.as_ref().map_or_else(
            || format!("{} settings", diagnostic.layer),
            ToString::to_string,
        );
        let _ = writeln!(out, "warning: {place}: {}", diagnostic.message);
        if let Some(hint) = &diagnostic.hint {
            let _ = writeln!(out, "hint: {hint}");
        }
    }
}

/// Applies command-line limit overrides.
fn apply_limit_overrides(launch: &Launch, settings: &mut Settings) -> Result<()> {
    let mut diagnostics = Vec::new();
    for (name, value) in &launch.limit_overrides {
        config::apply_limit_string(
            &mut settings.limits,
            name,
            value,
            Layer::CommandLine,
            &mut diagnostics,
        );
    }
    if let Some(diagnostic) = diagnostics.into_iter().next() {
        return Err(RuneError::new(diagnostic.code, diagnostic.message));
    }
    Ok(())
}

/// Returns the workspace root for this process.
fn current_workspace() -> Result<Utf8PathBuf> {
    let cwd = std::env::current_dir()?;
    Utf8PathBuf::from_path_buf(cwd).map_err(|path| {
        RuneError::new(
            ErrorCode::InvalidField,
            format!(
                "the working directory is not valid UTF-8: {}",
                path.display()
            ),
        )
    })
}

/// Starts a named thread. One function for all kinds of work: a generic one is compiled
/// anew for each.
fn on_thread(
    name: &str,
    work: Box<dyn FnOnce() + Send>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(work)
}

/// Says once why a proxy variable or `SSL_CERT_FILE` is being ignored.
///
/// The agents fall back silently, so this is the only place the user hears of it.
fn warn_about_network_environment() {
    if let Some(warning) = rune_net::transport::proxy_warning(&|name| std::env::var(name).ok()) {
        eprintln!("rune: {warning}");
    }
    if let Some(warning) = rune_net::roots::Roots::from_environment().warning() {
        eprintln!("rune: {warning}");
    }
}

/// Runs `doctor`.
fn run_doctor(
    settings: &Settings,
    paths: &Paths,
    workspace: &Utf8Path,
    launch: &Launch,
    output: &OutputFlags,
) -> Result<ExitCode> {
    if launch.provider.is_some() {
        return run_doctor_provider(settings, paths, workspace, output);
    }
    let report = diagnostics::run(settings, paths, workspace);
    if output.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".to_owned())
        );
    } else {
        print!("{}", report.render());
    }
    let code = report.exit_code();
    Ok(ExitCode::from(u8::try_from(code).unwrap_or(EXIT_FAILURE)))
}

/// Runs `doctor --provider`: says what it will send, sends it and reports.
fn run_doctor_provider(
    settings: &Settings,
    paths: &Paths,
    workspace: &Utf8Path,
    output: &OutputFlags,
) -> Result<ExitCode> {
    let estimate = diagnostics::estimate_line(settings, paths);
    // The JSON on standard output stays one document.
    if output.json {
        eprintln!("{estimate}");
    } else {
        println!("{estimate}");
    }
    let report = diagnostics::provider_check(settings, paths, workspace)?;
    if output.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".to_owned())
        );
    } else {
        print!("{}", report.render());
    }
    let code = report.exit_code();
    Ok(ExitCode::from(u8::try_from(code).unwrap_or(EXIT_FAILURE)))
}

/// Runs `ask`, and `run`, which is `ask` with a custom command as its prompt.
///
/// With `--json` the result object is always printed, including on failure, so a
/// caller parsing standard output never receives an empty stream.
fn run_ask(
    settings: &Settings,
    paths: &Paths,
    launch: &Launch,
    planning: bool,
    output: &OutputFlags,
) -> Result<ExitCode> {
    let jsonl = launch.has_flag("--jsonl");
    let context_report = launch.has_flag("--context-report");
    if context_report && !jsonl && !output.json {
        return Err(RuneError::invalid_field(
            "--context-report",
            "--context-report needs --json or --jsonl",
        )
        .with_hint("add --json or --jsonl"));
    }
    let checkpoints = launch.has_flag("--checkpoints");
    if checkpoints && launch.has_flag("--no-save") {
        return Err(RuneError::invalid_field(
            "--checkpoints",
            "--checkpoints needs a saved session; drop --no-save",
        ));
    }
    if launch.resume.is_some() && launch.has_flag("--continue-turn") {
        return Err(RuneError::invalid_field(
            "--resume",
            "--continue-turn already names the session",
        )
        .with_hint("use --resume with a prompt, or --continue-turn without one"));
    }
    let expanded = headless_command::expand(launch, paths, &current_workspace()?)?;
    let mut on_model = None;
    let (submitted, typed) = match expanded {
        Some(expanded) => {
            if let Some(model) = expanded.model {
                let settings = on_model.insert(settings.clone());
                settings.model = model;
                // The window belongs to the model it was set for.
                settings.context_window = None;
                settings.sources.sources.remove("context_window");
            }
            (expanded.prompt, expanded.typed)
        }
        None => (launch.args.join(" "), None),
    };
    let settings = on_model.as_ref().unwrap_or(settings);
    let continue_turn = match launch.flag("--continue-turn") {
        Some(raw) => Some(continue_target(launch, paths, raw, &submitted)?),
        None => None,
    };
    let resume = match &launch.resume {
        Some(_) if launch.has_flag("--no-save") => {
            return Err(RuneError::invalid_field(
                "--resume",
                "--resume adds to the saved session; drop --no-save",
            )
            .with_hint("to leave the session as it is, continue a copy of it: rune session fork"));
        }
        Some(target) => Some(session_log::resolve_target(
            target,
            paths,
            &current_workspace()?,
        )?),
        None => None,
    };
    // Chosen now so the stream's first record can name the saved session.
    let session_id = match continue_turn.or(resume) {
        Some(id) => Some(id),
        None => (!launch.has_flag("--no-save")).then(|| {
            launch
                .background
                .unwrap_or_else(rune_core::id::SessionId::generate)
        }),
    };
    if launch.has_flag("--background") && launch.background.is_none() {
        let refused = if jsonl { "--jsonl" } else { "--no-save" };
        let Some(id) = session_id.filter(|_| !jsonl) else {
            return Err(RuneError::invalid_field(
                "--background",
                format!("a run in the background is followed by its session; drop {refused}"),
            )
            .with_hint("`rune session output <id>` prints what it said"));
        };
        rune_core::secrets::refuse_as_prompt(&submitted)?;
        return background::start(paths, &id, output.json);
    }
    if jsonl {
        ask::start_jsonl(settings, session_id.as_ref())?;
    }
    let prompt = if continue_turn.is_some() {
        String::new()
    } else if submitted.trim().is_empty() {
        match ask::read_stdin_prompt() {
            Ok(prompt) => prompt,
            Err(err) => {
                if jsonl {
                    ask::final_jsonl(&ask::JsonResult::failure(
                        &settings.model,
                        settings.effort.as_str(),
                        &err,
                        i32::from(EXIT_FAILURE),
                    ))?;
                }
                return Err(err);
            }
        }
    } else {
        submitted
    };

    let unfit = if prompt.trim().is_empty() && continue_turn.is_none() {
        Some(
            RuneError::missing_field("prompt")
                .with_hint("pass the prompt as an argument, or pipe it on standard input"),
        )
    } else {
        rune_core::secrets::refuse_as_prompt(&prompt).err()
    };
    if let Some(err) = unfit {
        if jsonl || output.json {
            let result = ask::JsonResult::failure(
                &settings.model,
                settings.effort.as_str(),
                &err,
                i32::from(EXIT_FAILURE),
            );
            if jsonl {
                ask::final_jsonl(&result)?;
            } else {
                println!("{}", result.render()?);
            }
        }
        return Err(err);
    }

    // A prompt given as an argument leaves standard input for what it is about.
    let piped = if continue_turn.is_none() && !launch.args.is_empty() {
        match ask::read_piped_input() {
            Ok(piped) => piped,
            Err(err) => {
                let result = ask::JsonResult::failure(
                    &settings.model,
                    settings.effort.as_str(),
                    &err,
                    i32::from(EXIT_FAILURE),
                );
                if jsonl {
                    ask::final_jsonl(&result)?;
                } else if output.json {
                    println!("{}", result.render()?);
                }
                return Err(err);
            }
        }
    } else {
        None
    };

    let goal = launch.flag("--goal").map(ToOwned::to_owned);
    let judge = launch.has_flag("--judge");
    if judge && goal.is_none() {
        return Err(RuneError::invalid_field("--judge", "needs --goal")
            .with_hint("pass --goal <objective> as well"));
    }
    let options = ask::Options {
        prompt,
        typed,
        piped,
        json: output.json,
        jsonl,
        session_id,
        no_save: launch.has_flag("--no-save"),
        continue_turn,
        resume,
        here: launch.here,
        goal,
        judge,
        context_report,
        checkpoints,
        planning,
        images: launch
            .flags
            .iter()
            .filter(|(name, _)| name == "--image")
            .filter_map(|(_, value)| value.as_ref().map(std::path::PathBuf::from))
            .collect(),
        ..bounded(launch)?
    };

    match ask::run(settings, paths, &options) {
        Ok(result) => {
            let code = ask::report(&result, &options)?;
            Ok(ExitCode::from(code))
        }
        Err(err) => {
            if options.jsonl || options.json {
                let result = ask::JsonResult::failure(
                    &settings.model,
                    settings.effort.as_str(),
                    &err,
                    i32::from(EXIT_FAILURE),
                );
                // The returned error is reported by main, including its hint.
                if options.jsonl {
                    ask::final_jsonl(&result)?;
                } else {
                    let _ = writeln!(std::io::stdout().lock(), "{}", result.render()?);
                }
            }
            Err(err)
        }
    }
}

/// Reads the flags every headless run takes: its limits, and what its answer
/// has to be and where it goes.
fn bounded(launch: &Launch) -> Result<ask::Options> {
    let max_steps = match launch.flag("--max-steps") {
        Some(raw) => Some(raw.parse::<u64>().map_err(|_| {
            RuneError::invalid_field("--max-steps", format!("`{raw}` is not a whole number"))
                .with_hint("pass a number of steps, or 0 for no limit")
        })?),
        None => None,
    };
    let timeout = match launch.flag("--timeout") {
        Some(raw) => Some(std::time::Duration::from_secs(
            raw.parse::<u64>()
                .ok()
                .filter(|seconds| *seconds > 0)
                .ok_or_else(|| {
                    RuneError::invalid_field(
                        "--timeout",
                        format!("`{raw}` is not a positive number of seconds"),
                    )
                    .with_hint("pass a whole number of seconds, such as --timeout 600")
                })?,
        )),
        None => None,
    };
    let wait_for_limit = match launch.flag("--wait-for-limit") {
        Some(raw) => Some(when::length(raw).ok_or_else(|| {
            RuneError::invalid_field(
                "--wait-for-limit",
                format!("`{raw}` is not a length of time"),
            )
            .with_hint("pass one such as 90m, 8h or 1d12h")
        })?),
        None => None,
    };
    let max_cost_cents = match launch.flag("--max-cost") {
        Some(raw) => Some(ask::parse_cents(raw).ok_or_else(|| {
            RuneError::invalid_field(
                "--max-cost",
                format!("`{raw}` is not a dollar amount with at most two decimals"),
            )
            .with_hint("pass dollars, such as --max-cost 2.50")
        })?),
        None => None,
    };
    Ok(ask::Options {
        max_steps,
        timeout,
        wait_for_limit,
        max_cost_cents,
        output_schema: launch
            .flag("--output-schema")
            .map(|path| output_schema::OutputSchema::read(Utf8Path::new(path)))
            .transpose()?,
        output_file: launch.flag("--output-file").map(Utf8PathBuf::from),
        ..ask::Options::default()
    })
}

/// Resolves the session `--continue-turn` names, refusing what it cannot be
/// combined with: it continues a saved turn, so it takes no prompt, no images
/// and needs the session to be saved to.
fn continue_target(
    launch: &Launch,
    paths: &Paths,
    raw: &str,
    submitted: &str,
) -> Result<rune_core::id::SessionId> {
    let refuse = |message: &str, hint: &str| {
        Err(RuneError::invalid_field("--continue-turn", message).with_hint(hint))
    };
    if !submitted.trim().is_empty() {
        return refuse(
            "--continue-turn continues the saved turn and takes no prompt",
            "drop the prompt, or start a new run without --continue-turn",
        );
    }
    if launch.has_flag("--no-save") {
        return refuse(
            "--continue-turn writes to the saved session; drop --no-save",
            "run it again without --no-save",
        );
    }
    if launch.has_flag("--image") {
        return refuse(
            "--continue-turn takes no images; the turn already has its message",
            "drop --image",
        );
    }
    session_log::resolve_target(&cli::classify_resume(raw), paths, &current_workspace()?)
}

/// Reviews the pending changes in the workspace, or the ones a flag names.
///
/// Builds the prompt from the changes rather than asking the model to go
/// looking, so what is reviewed is what the repository reports and nothing
/// else.
fn run_review(
    settings: &Settings,
    paths: &Paths,
    launch: &Launch,
    workspace: &Utf8Path,
    output: &OutputFlags,
) -> Result<ExitCode> {
    settings.require_valid_user_config()?;
    let bounds = bounded(launch)?;
    let target = review_target::Target::find(launch, workspace, settings.offline)?;
    if target.left_out > 0 {
        let note = rune_tools::git_diff::LeftOut::note(target.left_out);
        eprintln!("rune: {note} of the review");
    }
    if target.changes.trim().is_empty() {
        // Reviewing nothing would produce an invented report, so the condition
        // is reported instead.
        let note = target.nothing();
        if output.json {
            let value = serde_json::json!({
                "output": "",
                "exit_code": 0,
                "usage": serde_json::Value::Null,
                "note": note,
            });
            println!("{}", serde_json::to_string_pretty(&value)?);
        } else {
            println!("{note}");
        }
        return Ok(ExitCode::from(EXIT_OK));
    }

    let options = ask::Options {
        prompt: target.prompt(&launch.args.join(" ")),
        json: output.json,
        read_only: true,
        ..bounds
    };

    match ask::run(settings, paths, &options) {
        Ok(result) => Ok(ExitCode::from(ask::report(&result, &options)?)),
        Err(err) => {
            if options.json {
                let result = ask::JsonResult::failure(
                    &settings.model,
                    settings.effort.as_str(),
                    &err,
                    i32::from(EXIT_FAILURE),
                );
                let _ = ask::report(&result, &options);
            }
            Err(err)
        }
    }
}

/// Reads the pending changes from the working tree.
///
/// Uses `git diff` for tracked files and adds untracked paths by name, so a new
/// file is not silently absent from a review.
///
/// The user's private files are left out, and counted in `left_out`.
fn pending_changes(workspace: &Utf8Path, left_out: &mut usize) -> Result<String> {
    let run = |arguments: &[&str]| run_git(workspace, arguments);
    // Without a commit yet all of it is new, which is a diff from nothing.
    let base = match run(&["rev-parse", "--verify", "--quiet", "HEAD"]) {
        // Not a repository.
        Ok(head) if head.trim().is_empty() => return Ok(String::new()),
        Ok(_) => "HEAD".to_owned(),
        Err(_) => run(&["hash-object", "-t", "tree", "--stdin"])?,
    };
    let compare = ["diff", base.trim()];
    let tracked = review_target::without_private(workspace, &compare, left_out, run)?;
    let listing = ["ls-files", "--others", "--exclude-standard"];
    let untracked = review_target::without_private(workspace, &listing, left_out, run)?;

    let mut out = tracked;
    let untracked = untracked.trim();
    if !untracked.is_empty() {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("Untracked files:\n");
        out.push_str(untracked);
        out.push('\n');
    }
    Ok(out)
}

/// Runs a git subcommand in the workspace.
///
/// A repository that is absent yields no changes rather than a failure, because
/// there is nothing to review.
fn run_git(workspace: &Utf8Path, arguments: &[&str]) -> Result<String> {
    let output = std::process::Command::new("git")
        .args(rune_tools::git_programs::switched_off(workspace)?)
        .args(arguments)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .current_dir(workspace)
        .output()
        .map_err(|err| {
            RuneError::new(
                ErrorCode::TransportFailure,
                format!("git could not be run: {err}"),
            )
            .with_hint("install git, or review the changes another way")
        })?;

    if !output.status.success() {
        // A directory that is not a repository, or one with no commits, has
        // nothing to compare against. Both are an absence of changes rather
        // than a failure, and neither should print git's usage text.
        let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
        let nothing_to_compare = stderr.contains("not a git repository")
            || stderr.contains("unknown revision")
            || stderr.contains("bad revision 'head'")
            || stderr.contains("does not have any commits");
        if nothing_to_compare {
            return Ok(String::new());
        }
        return Err(RuneError::new(
            ErrorCode::TransportFailure,
            format!("git reported: {}", first_line(&stderr)),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Returns the first non-empty line of a diagnostic.
///
/// A failing subcommand often prints its usage, and the first line is the part
/// that says what actually went wrong.
fn first_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("no diagnostic")
        .to_owned()
}

/// Runs the interactive session.
///
/// A fresh install has no provider, and refusing to start would leave a user
/// with a hint and no way forward from the command they just ran. With a
/// terminal to answer, the session opens without a connection and sets one up
/// from inside, so `rune` is the only command there is to know. A piped or
/// machine invocation is not asked anything: the error it gets names what to do.
fn run_interactive(
    settings: &Settings,
    paths: &Paths,
    workspace: &Utf8Path,
    launch: &Launch,
) -> Result<ExitCode> {
    settings.require_valid_user_config()?;
    let mut settings = settings.clone();
    let drawn = std::io::IsTerminal::is_terminal(&std::io::stdout());
    if settings.provider == Provider::Unconfigured
        && interactive_stdin()
        && !drawn
        && !launch.accessible
    {
        // Keys can be read and nothing can be drawn, so the numbered questions
        // come before the session.
        let answers = &mut connect_flow::StandardInput;
        let entry = connect_flow::choose_first_provider(paths, answers)?;
        let connected = connect_flow::run(paths, &settings, entry, None, answers)?;
        // Read back rather than patched in by hand: the session then runs on
        // exactly what a later run would load.
        settings = settings_for(
            launch,
            paths,
            workspace,
            &provider_setup::Selection {
                provider: connected.provider,
                model: connected.model,
                base_url: Some(connected.base_url),
                api_key_env: settings.api_key_env.clone(),
                anonymous: connected.anonymous,
            },
        )?;
        println!("starting a session");
    }

    let mut note = None;
    let resume = match &launch.resume {
        // Going on where nothing was begun yet is to begin.
        Some(ResumeTarget::Latest) if session_log::latest_in(paths, workspace).is_none() => {
            // One that may be it is asked about before, where somebody can answer.
            let other = subfolder::sessions_line(paths, workspace).or_else(|| {
                session_folder::before_hint(paths, workspace).filter(|_| !picker_terminal())
            });
            note = Some(match other {
                Some(other) => format!("{}; {other}", session_log::NONE_HERE),
                None => format!("{}; this is a new one", session_log::NONE_HERE),
            });
            None
        }
        Some(ResumeTarget::Picker) if picker_terminal() && !launch.accessible => {
            match pick_session(paths, workspace, settings.ascii)? {
                Some(id) => Some(id.parse()?),
                None => return Ok(ExitCode::from(EXIT_OK)),
            }
        }
        Some(target) => Some(session_log::resolve_target(target, paths, workspace)?),
        None => None,
    };
    let answerable = interactive_stdin() && (drawn || launch.accessible);
    let going_on = on_its_account(
        launch,
        paths,
        workspace,
        &mut settings,
        resume.as_ref(),
        interactive_stdin(),
    )?;
    let mut config = match session::prepare(&settings, paths, workspace, resume) {
        Ok(config) => config,
        // Without a provider, or without its key, the session itself is where
        // one is connected.
        Err(err) if answerable && session::can_open_unconnected(&settings, &err) => {
            session::prepare_unconnected(&settings, paths, workspace, resume, &err)?
        }
        Err(err) => return Err(err),
    };
    config.accessible = launch.accessible;
    config.note = note.or(going_on.line);
    config.planning = going_on.planning;
    config.spend_limit = going_on.spend_limit;
    program_resume::prepare(&launch.globals);
    config.reload = Some({
        let (launch, paths, workspace) = (launch.clone(), paths.clone(), workspace.to_owned());
        Box::new(move |chosen| settings_for(&launch, &paths, &workspace, chosen))
    });
    // `rune "fix the bug"` sends that first, and the session goes on from it.
    if launch.command == Command::Interactive && has_prompt(launch) {
        config.first_prompt = Some(launch.args.join(" "));
    }
    // Unlocked, so an accessible session can read it on a thread of its own.
    let input = std::io::BufReader::new(std::io::stdin());
    let code = session::run(config, input, rune_term::inline::TerminalOutput)?;
    // With `auto_upgrade = "install"`, a newer release found by the session's
    // check is installed once the terminal is back to normal. A failure is
    // reported and leaves the session's exit status alone.
    if settings.auto_upgrade == config::AutoUpgrade::Install
        && !settings.offline
        && interactive_stdin()
        && let Some(line) = upgrade::install_after_session(paths)
    {
        println!("{line}");
    }
    Ok(ExitCode::from(code))
}

/// Returns whether both ends of the session are a terminal, so a picker can
/// read keys and draw.
fn picker_terminal() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// Writes `<state root>/last-crash.txt` and says where it is when the process
/// panics. The previous hook runs first, so the terminal is already restored.
fn install_crash_hook(command: &'static str) {
    let previous = std::panic::take_hook();
    let written = std::sync::atomic::AtomicBool::new(false);
    std::panic::set_hook(Box::new(move |info| {
        previous(info);
        herdr::release();
        // A panic on another thread while this one runs writes nothing more.
        if written.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let message = info
            .payload()
            .downcast_ref::<&str>()
            .map(|text| (*text).to_owned())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "a panic without a message".to_owned());
        let location = info
            .location()
            .map(|at| format!("{}:{}", at.file(), at.line()))
            .unwrap_or_default();
        let paths = Paths::from_process();
        match write_crash(&paths, command, &message, &location) {
            Ok(path) => eprintln!(
                "rune crashed: {}\ndetails are in {path}; include that file in a bug report",
                rune_net::redact::redact(&message)
            ),
            Err(_) => eprintln!("rune crashed: {}", rune_net::redact::redact(&message)),
        }
    }));
}

/// Writes the crash record, private to the user, with secrets redacted.
fn write_crash(
    paths: &Paths,
    command: &str,
    message: &str,
    location: &str,
) -> std::io::Result<Utf8PathBuf> {
    let path = paths.state_root.join("last-crash.txt");
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        });
    let time = session_log::timestamp(millis).unwrap_or_default();
    let text = format!(
        "{}\ntime {time}\ncommand {command}\n\n{}\nat {location}\n\nbacktrace:\n{}\n",
        version::version_line(),
        rune_net::redact::redact(message),
        std::backtrace::Backtrace::force_capture()
    );
    rune_core::paths::create_missing_dir(&paths.state_root)
        .and_then(|()| rune_core::paths::write_private(&path, &text))
        .map_err(|err| std::io::Error::other(err.message().to_owned()))?;
    Ok(path)
}

/// Lets the user choose a saved session before the session starts.
///
/// The key reader and the renderer are dropped before returning, so the
/// session that follows starts on a restored terminal.
fn pick_session(paths: &Paths, workspace: &Utf8Path, ascii: bool) -> Result<Option<String>> {
    use std::io::Write as _;

    let mut reader = rune_term::input::KeyReader::new();
    let (cols, rows) = rune_term::shell::terminal_size().unwrap_or((80, 24));
    let mut inline = rune_term::inline::Inline::new(cols);
    inline.set_max_rows(rows);
    let mut out = rune_term::inline::TerminalOutput;
    let chosen = {
        let mut draw = |lines: &[String], caret: (u16, u16)| -> Result<()> {
            if let Some((cols, rows)) = rune_term::shell::terminal_size() {
                inline.set_width(cols);
                inline.set_max_rows(rows);
            }
            let bytes = inline.frame(&rune_term::inline::Frame {
                prompt: lines,
                caret,
                ..rune_term::inline::Frame::default()
            });
            out.write_all(&bytes)?;
            out.flush()?;
            Ok(())
        };
        resume_picker::pick(&mut reader, &mut draw, paths, workspace, ascii)
    };
    let cleared = inline.clear();
    let _ = out.write_all(&cleared);
    let _ = out.flush();
    drop(reader);
    chosen
}

/// Returns whether a person is waiting at the terminal.
fn interactive_stdin() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal()
}

/// Reports the provider connection, or removes a stored credential.
fn run_auth(
    settings: &Settings,
    paths: &Paths,
    launch: &Launch,
    output: &OutputFlags,
) -> Result<ExitCode> {
    settings.require_valid_user_config()?;
    let action = launch.args.first().map(String::as_str);
    match action {
        Some("remove" | "logout") => {
            let named = launch.args.get(1).map(String::as_str);
            let provider = search_service::credential_named(settings, paths, named)?;
            if chatgpt::signs_in(&provider) {
                return sign_out(settings, paths, &provider, output);
            }
            let removed = provider_setup::disconnect(paths, &provider)?;
            if output.json {
                let value = serde_json::json!({ "provider": provider, "removed": removed });
                println!("{}", serde_json::to_string_pretty(&value)?);
            } else if removed {
                println!("removed the stored credential for {provider}");
            } else {
                println!("no credential was stored for {provider}");
            }
        }
        None | Some("status") => {
            if output.json {
                let value = serde_json::json!({
                    "provider": settings.provider.to_string(),
                    "model": settings.model,
                    "base_url": settings.base_url,
                    "also_connected": provider_setup::other_connections(settings, paths)
                        .into_iter()
                        .map(|(name, credential)| {
                            serde_json::json!({ "name": name, "credential": credential })
                        })
                        .collect::<Vec<_>>(),
                    "exported": provider_setup::unused_keys(settings, paths)
                        .into_iter()
                        .map(|(variable, name)| {
                            serde_json::json!({ "name": name, "variable": variable })
                        })
                        .collect::<Vec<_>>(),
                });
                println!("{}", serde_json::to_string_pretty(&value)?);
            } else {
                println!("{}", provider_setup::render_connection(settings, paths));
            }
        }
        Some(other) => {
            return Err(RuneError::new(
                ErrorCode::InvalidField,
                format!("`{other}` is not an action for auth"),
            )
            .with_hint("run `rune auth` to inspect, or `rune auth logout` to clear"));
        }
    }
    Ok(ExitCode::from(EXIT_OK))
}

/// Ends the sign-in to a ChatGPT plan.
fn sign_out(
    settings: &Settings,
    paths: &Paths,
    name: &str,
    output: &OutputFlags,
) -> Result<ExitCode> {
    use chatgpt::account::SignedOut;

    let done = chatgpt::account::sign_out(paths, name, settings.offline)?;
    let unconfirmed = chatgpt::UNCONFIRMED;
    if output.json {
        let mut value = serde_json::json!({
            "provider": name,
            "removed": done != SignedOut::Already,
        });
        if done == SignedOut::HereOnly {
            value["warning"] = unconfirmed.into();
        }
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(ExitCode::from(EXIT_OK));
    }
    let which = if config::is_account(name) {
        format!("ChatGPT ({name})")
    } else {
        "ChatGPT".to_owned()
    };
    match done {
        SignedOut::Already => println!("you were not signed in to {which}"),
        SignedOut::Everywhere => println!("signed out of {which}"),
        SignedOut::HereOnly => {
            println!("signed out of {which} on this machine");
            println!("{unconfirmed}");
        }
    }
    Ok(ExitCode::from(EXIT_OK))
}

/// Connects a provider, guiding the choice when none is named.
///
/// The provider is the positional argument. Without one, the providers this
/// build knows are listed and one is chosen from them, because a user who has
/// just installed the harness cannot be expected to already know the name. The
/// credential comes from the environment when it is already exported, and from
/// standard input otherwise, so it never has to appear in a shell history or a
/// process listing. At a terminal it is read without being echoed.
///
/// A machine caller is never asked, so it is not blocked waiting for input that
/// will not come: it supplies the variable, or relies on a credential already
/// stored, and is refused when it has neither.
fn run_connect(
    settings: &Settings,
    paths: &Paths,
    launch: &Launch,
    output: &OutputFlags,
) -> Result<ExitCode> {
    settings.require_valid_user_config()?;
    if let Some(service) = launch
        .args
        .first()
        .filter(|_| launch.flag("--as").is_none() && launch.flag("--url").is_none())
        .and_then(|name| search_service::Service::named(name))
    {
        search_service::connect(settings, paths, service, output.json)?;
        return Ok(ExitCode::from(EXIT_OK));
    }
    let answers = &mut connect_flow::StandardInput;
    let mut named = match launch.args.first() {
        // A server the user gave this name keeps it.
        Some(value)
            if connections::Connections::load(paths)
                .address(value)
                .is_some() =>
        {
            Some(value.clone())
        }
        Some(value) if launch.flag("--url").is_some() => {
            Some(connect_flow::name_at_address(value)?)
        }
        Some(value) => Some(connect_flow::connection_name(value)),
        None => None,
    };
    if let Some(account) = launch.flag("--as") {
        let provider = named.ok_or_else(|| {
            RuneError::missing_field("provider")
                .with_hint("name whose account it is, as in `rune connect anthropic --as work`")
        })?;
        named = Some(
            connect_flow::named_account(&provider, account)?
                .name
                .to_owned(),
        );
    }
    if named.is_none() && !output.json {
        let entry = if settings.provider.is_configured() {
            connect_flow::choose_provider(answers)?
        } else {
            connect_flow::choose_first_provider(paths, answers)?
        };
        connect_flow::run(paths, settings, entry, None, answers)?;
        return Ok(ExitCode::from(EXIT_OK));
    }

    let name = named.unwrap_or_else(|| settings.provider.to_string());
    // A machine caller that names nothing gets the list it would choose from.
    if (name.is_empty() || name == "unconfigured") && output.json {
        let providers: Vec<serde_json::Value> = rune_net::providers::KNOWN_PROVIDERS
            .iter()
            .map(|entry| {
                serde_json::json!({
                    "name": entry.name,
                    "summary": entry.summary,
                    "group": entry.group.heading(),
                    "base_url": entry.base_url,
                    "key_variable": entry.key_variable,
                    "credential": entry.credential_label(),
                    "default_model": entry.default_model,
                    "implemented": entry.implemented,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({ "providers": providers }))?
        );
        return Ok(ExitCode::from(EXIT_OK));
    }
    if name.is_empty() || name == "unconfigured" {
        return Err(
            RuneError::new(ErrorCode::InvalidConfiguration, "no provider was named")
                .with_hint("name a provider, as in `rune connect anthropic`"),
        );
    }

    if let Some((provider, account)) = name.split_once(config::ACCOUNT_SEPARATOR)
        && rune_net::providers::lookup(provider).is_some()
    {
        connect_flow::named_account(provider, account)?;
    }
    let signs_in = chatgpt::signs_in(&name);
    if signs_in && launch.flag("--url").is_some() {
        return Err(RuneError::invalid_field(
            "--url",
            "a ChatGPT plan works at OpenAI's own address only",
        ));
    }
    if signs_in && launch.flag("--key-env").is_some() {
        return Err(RuneError::invalid_field(
            "--key-env",
            "a ChatGPT plan is used without a key",
        ));
    }
    if launch.has_flag("--new-account") {
        if !signs_in || output.json {
            return Err(RuneError::invalid_field(
                "--new-account",
                "signs in to another ChatGPT account in the browser",
            )
            .with_hint("run `rune connect chatgpt --new-account` at a terminal; `--as <name>` keeps a second account beside the first"));
        }
        let mut target = settings.clone();
        target.provider = config::parse_provider(&name);
        chatgpt::at_the_terminal(paths, &target, true)?;
    }
    let parsed = config::parse_provider(&name);
    // The configured endpoint belongs to the provider that was configured, so
    // it is only reused when this connection is for that same provider.
    // Reusing it otherwise would point a second provider at the first one's
    // endpoint, which succeeds and then sends every request to the wrong host.
    if let Some(url) = launch.flag("--url") {
        connect_flow::refuse_key_in_address(url)?;
    }
    let given = launch.flag("--url").map(provider_setup::typed_address);
    let configured = given.clone().or_else(|| {
        provider_setup::inherited_endpoint(&settings.provider, settings.base_url.as_deref(), &name)
    });
    let configured = if signs_in {
        Some(chatgpt::api_url())
    } else {
        configured
    };
    let mut address = given.map_or(connect_flow::Address::Known, |url| {
        connect_flow::Address::given(paths, settings, &name, &url)
    });
    let base_url = match provider_setup::resolve_endpoint(&parsed, configured.as_deref()) {
        Ok(url) => url,
        // A name nobody knows is a mistake rather than a service to be asked
        // the address of: the preset for those has a name of its own.
        Err(err) if launch.flag("--url").is_some() => return Err(err),
        Err(_) if rune_net::providers::lookup(&name).is_none() => {
            return Err(connect_flow::unknown_provider(&name));
        }
        // A provider with no default needs an endpoint. Interactively there is
        // someone to ask, which is the difference between connecting a
        // self-hosted endpoint and being told to go and edit a file.
        Err(err) if output.json => return Err(err),
        Err(_) => {
            let url = connect_flow::ask_endpoint(&name, answers)?;
            address = connect_flow::Address::given(paths, settings, &name, &url);
            url
        }
    };

    // A machine caller is asked nothing.
    let settings = &connect_flow::agree_to_plain_http(
        settings,
        &name,
        &base_url,
        launch.has_flag("--plain-http"),
        if output.json {
            None
        } else {
            Some(&mut *answers)
        },
    )?;
    let asked: Option<&mut dyn connect_flow::Answers> =
        if output.json { None } else { Some(answers) };
    let connected = connect_flow::establish(
        paths,
        settings,
        &name,
        connect_flow::Place {
            base_url,
            address,
            key_env: launch.flag("--key-env"),
            adds: false,
        },
        launch.model.as_deref(),
        asked,
    )?;
    if output.json {
        let mut value = serde_json::json!({
            "provider": connected.provider,
            "model": connected.model,
            "base_url": connected.base_url,
            "checked": connected.checked,
        });
        if let Some(note) = &connected.note {
            value["note"] = note.as_str().into();
        }
        if connected.model.is_none() {
            value["next_step"] = connect_flow::model_next_step(&name).into();
        }
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        connect_flow::report(&connected);
        // Said, because an account added beside another reads like one more and not
        // like the one that pays from now on.
        if settings.source_of("provider") == Layer::User
            && !config::is_same(
                &settings.provider,
                &config::parse_provider(&connected.provider),
            )
        {
            println!(
                "New sessions start on {} now; `rune config set provider {}` goes back.",
                connected.provider, settings.provider
            );
        }
    }
    Ok(ExitCode::from(EXIT_OK))
}

/// Lists the models the configured endpoint offers.
///
/// The list is fetched from the endpoint, because a model identifier is only
/// meaningful to the host that serves it. Offline, whether from the flag, the
/// environment, or the configuration, reports the configured model without
/// contacting anything, which is the answer a machine with no network needs
/// rather than a failure.
fn run_models(
    settings: &Settings,
    paths: &Paths,
    launch: &Launch,
    output: &OutputFlags,
) -> Result<ExitCode> {
    if launch.has_flag("--refresh") {
        let refreshed = provider_setup::refresh_catalog(settings, paths)?;
        // What the refresh means for this setup: the configured provider's
        // models, listed as `rune models` lists them, with the fresh capacity.
        let listed = settings.provider.is_configured().then(|| {
            if settings.offline {
                Ok(provider_setup::catalog_for(settings))
            } else {
                provider_setup::fetch_catalog(settings, paths, MODELS_TIMEOUT)
            }
        });
        let catalog = match listed {
            Some(Ok(catalog)) => Some(catalog),
            Some(Err(err)) => {
                eprintln!("rune: the models were not listed: {}", err.message());
                None
            }
            None => None,
        };
        if output.json {
            let value = serde_json::json!({
                "refreshed": true,
                "providers": refreshed.providers,
                "bytes": refreshed.bytes,
                "path": refreshed.path.as_str(),
                "catalog": catalog.as_ref().map(rune_net::Catalog::to_json),
            });
            println!("{}", serde_json::to_string_pretty(&value)?);
        } else {
            println!(
                "catalog refreshed: {} providers, {} bytes written to {}",
                refreshed.providers, refreshed.bytes, refreshed.path
            );
            if let Some(catalog) = &catalog {
                println!("{}", provider_setup::render_catalog(catalog));
            }
        }
        return Ok(ExitCode::from(EXIT_OK));
    }
    if launch.has_flag("--explain") {
        return run_models_explain(settings, launch, output);
    }
    if settings.offline {
        let catalog = provider_setup::catalog_for(settings);
        if output.json {
            println!("{}", serde_json::to_string_pretty(&catalog.to_json())?);
        } else {
            println!("{}", provider_setup::render_catalog(&catalog));
        }
        return Ok(ExitCode::from(EXIT_OK));
    }

    let catalog = provider_setup::fetch_catalog(settings, paths, MODELS_TIMEOUT)?;
    if output.json {
        println!("{}", serde_json::to_string_pretty(&catalog.to_json())?);
    } else {
        println!("{}", provider_setup::render_catalog(&catalog));
    }
    Ok(ExitCode::from(EXIT_OK))
}

/// Prints how requests to a model are shaped and the rule behind each value.
///
/// Read from the configuration and the built-in table alone, so it never
/// reaches the network.
fn run_models_explain(
    settings: &Settings,
    launch: &Launch,
    output: &OutputFlags,
) -> Result<ExitCode> {
    let model = launch
        .args
        .first()
        .map_or(settings.model.trim(), |model| model.trim())
        .to_owned();
    if model.is_empty() {
        return Err(config::unconfigured_model_error());
    }
    let resolution = provider_setup::compat_for(settings, &model)?;
    let endpoint = provider_setup::configured_base_url(settings);
    if output.json {
        let rows = |rows: &[rune_net::compat::Applied]| {
            rows.iter()
                .map(|row| {
                    serde_json::json!({"field": row.field, "value": row.value, "rule": row.rule})
                })
                .collect::<Vec<_>>()
        };
        let value = serde_json::json!({
            "provider": settings.provider.as_str(),
            "endpoint": endpoint,
            "model": model,
            "compat": rows(resolution.compat_rows()),
            "traits": rows(resolution.trait_rows()),
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(ExitCode::from(EXIT_OK));
    }
    println!("provider  {}", settings.provider);
    println!("endpoint  {}", endpoint.as_deref().unwrap_or("not set"));
    println!("model     {model}");
    println!();
    for (heading, rows) in [
        ("endpoint compatibility", resolution.compat_rows()),
        ("model traits", resolution.trait_rows()),
    ] {
        println!("{heading}");
        for row in rows {
            println!("  {:<34}  {:<22}  {}", row.field, row.value, row.rule);
        }
    }
    Ok(ExitCode::from(EXIT_OK))
}

/// Time allowed for fetching a model list.
const MODELS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Reads a reporting period from its written name.
fn period_from(raw: Option<&str>) -> Result<Period> {
    match raw {
        None | Some("24h") => Ok(Period::Last24Hours),
        Some("7d") => Ok(Period::Last7Days),
        Some("30d") => Ok(Period::Last30Days),
        Some(other) => Err(RuneError::new(
            ErrorCode::InvalidField,
            format!("`{other}` is not a period"),
        )
        .with_hint("use 24h, 7d, or 30d")),
    }
}

/// Copies a damaged session into a new one.
///
/// Recovery never writes over the source, so a failed attempt leaves the
/// damaged log exactly as it was, and the report says what was carried and what
/// was lost rather than presenting a repaired file as intact.
fn run_session_recover(paths: &Paths, launch: &Launch, output: &OutputFlags) -> Result<ExitCode> {
    let raw = launch.args.get(1).ok_or_else(|| {
        RuneError::missing_field("session").with_hint("name the session to recover")
    })?;
    let id: rune_core::id::SessionId = raw.parse()?;
    let source = paths.session_dir(&id);
    if !source.exists() {
        return Err(
            RuneError::new(ErrorCode::NotFound, format!("no session `{id}` was found"))
                .with_hint("run `rune sessions` to see what is stored"),
        );
    }

    let destination_id = rune_core::id::SessionId::generate();
    let destination = paths.session_dir(&destination_id);
    let report = rune_session::recovery::recover(
        std::path::Path::new(source.as_str()),
        std::path::Path::new(destination.as_str()),
    )?;
    // The line that named its folder can be the one that is lost.
    let folder = if rune_session::read_metadata(&destination)?
        .workspace
        .is_none()
    {
        let here = current_workspace()?;
        session_log::Recorder::open(paths, &destination_id)?.set_workspace(&here)?;
        Some(here)
    } else {
        None
    };

    if output.json {
        let value = serde_json::json!({
            "source": report.source,
            "id": report.id.to_string(),
            "salvaged": report.salvaged,
            "dropped_frames": report.dropped_frames,
            "dropped_bytes": report.dropped_bytes,
            "truncated": report.truncated,
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        println!("recovered into {}", report.id);
        println!("carried {} event(s)", report.salvaged);
        if report.dropped_frames > 0 {
            println!(
                "dropped {} frame(s), {} byte(s)",
                report.dropped_frames, report.dropped_bytes
            );
        }
        if let Some(folder) = folder {
            println!("its folder was lost; it is now one of {folder}");
        }
        if report.defect.is_some() {
            println!(
                "it goes on in the mode `ask`, and /undo takes back only what it changes from now on"
            );
        }
        println!("session {id} is as it was; `rune session delete {id}` removes it");
    }
    Ok(ExitCode::from(EXIT_OK))
}

/// Reports whether a stored session needs migration.
///
/// Only one log schema exists, so nothing is migrated today. The command reports
/// what it found rather than succeeding silently, so a session written by a
/// future build is named instead of being read as if it were current.
fn run_session_migrate(paths: &Paths, launch: &Launch, output: &OutputFlags) -> Result<ExitCode> {
    let raw = launch.args.get(1).ok_or_else(|| {
        RuneError::missing_field("session").with_hint("name the session to check")
    })?;
    let id: rune_core::id::SessionId = raw.parse()?;
    let state = session_log::inspect(paths, &id)?;

    let current = rune_session::event::SCHEMA_VERSION;
    let seen = state.events.iter().map(|frame| frame.schema);
    let seen: rune_core::SortedSet<u32> = seen.collect();

    let behind: Vec<u32> = seen.iter().copied().filter(|v| *v < current).collect();
    let ahead: Vec<u32> = seen.iter().copied().filter(|v| *v > current).collect();

    if output.json {
        let value = serde_json::json!({
            "session": state.id.to_string(),
            "current": current,
            "versions": seen,
            "needs_migration": !behind.is_empty(),
            "written_by_a_newer_build": !ahead.is_empty(),
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(ExitCode::from(EXIT_OK));
    }

    if !ahead.is_empty() {
        // Reading it as current would misread fields a later schema changed.
        return Err(RuneError::new(
            ErrorCode::UnsupportedVersion,
            format!(
                "`{id}` was written by a newer build: schema {ahead:?}, this build reads {current}"
            ),
        )
        .with_hint("upgrade the binary to read this session"));
    }
    if behind.is_empty() {
        println!("`{id}` is at schema {current}; nothing to migrate");
    } else {
        println!(
            "`{id}` uses schema {behind:?} and this build reads {current};              recovery into a new session is the supported path"
        );
    }
    Ok(ExitCode::from(EXIT_OK))
}

/// Reports the branch structure of a stored session.
///
/// `--id` selects an exact session, taking precedence over a positional selector.
/// Without an identifier, or with `last`, the most recent session in the current
/// workspace is used.
fn run_tree(
    paths: &Paths,
    launch: &Launch,
    workspace: &Utf8Path,
    output: &OutputFlags,
) -> Result<ExitCode> {
    let id = if let Some(raw) = launch.flag("--id") {
        raw.parse()?
    } else {
        match launch.args.first().map(String::as_str) {
            None | Some("last") => {
                session_log::resolve_target(&ResumeTarget::Latest, paths, workspace)?
            }
            Some(raw) => raw.parse()?,
        }
    };
    let state = session_log::inspect(paths, &id)?;
    let tree = session_log::tree_of(&state);

    if output.json {
        let value = serde_json::json!({
            "session": state.id.to_string(),
            "active_branch": tree.active_branch(),
            "branches": tree.branches().iter().map(|branch| serde_json::json!({
                "name": branch.name,
                "turns": branch.turn_count,
                "head": branch.head_seq,
                "diverges_at": branch.divergence_seq,
            })).collect::<Vec<_>>(),
            "turns": tree.len(),
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        println!("{}", session_log::render_tree(&tree, &state));
    }
    Ok(ExitCode::from(EXIT_OK))
}

/// Reports, searches, or exports one stored session.
fn run_session(
    paths: &Paths,
    launch: &Launch,
    workspace: &Utf8Path,
    output: &OutputFlags,
) -> Result<ExitCode> {
    if launch.flag("--at").is_some() && launch.args.first().map(String::as_str) != Some("fork") {
        return Err(RuneError::invalid_field("at", "--at requires session fork"));
    }
    match launch.args.first().map(String::as_str) {
        Some("recover") => return run_session_recover(paths, launch, output),
        Some("migrate") => return run_session_migrate(paths, launch, output),
        Some("fork") => return run_session_fork(paths, launch, workspace, output),
        Some("restore") => return run_session_restore(paths, launch, workspace, output),
        Some("delete") => return run_session_delete(paths, launch, output),
        Some("output") => {
            let raw = launch.args.get(1).map_or("last", String::as_str);
            let id = session_log::resolve_target(&cli::classify_resume(raw), paths, workspace)?;
            return background::output(paths, &id, output.json);
        }
        _ => {}
    }

    let exporting = launch.args.first().map(String::as_str) == Some("export");
    if launch.flag("--record").is_some() && (exporting || launch.flag("--search").is_some()) {
        return Err(RuneError::invalid_field(
            "record",
            "record retrieval cannot be combined with search or export",
        ));
    }
    if exporting && launch.flag("--search").is_some() {
        return Err(RuneError::invalid_field(
            "search",
            "search cannot be combined with session export",
        )
        .with_hint("run `rune session <last|id> --search <text>`"));
    }
    let html = launch.has_flag("--html");
    if html && !exporting {
        return Err(
            RuneError::invalid_field("html", "--html requires session export")
                .with_hint("run `rune session export <last|id> --html [path]`"),
        );
    }
    if html && output.json {
        return Err(RuneError::invalid_field(
            "html",
            "--html cannot be combined with --json",
        ));
    }
    // After `export` come a selector, which --id makes optional, and then,
    // with --html, a path.
    if exporting && launch.args.len() > 2_usize.saturating_add(usize::from(html)) {
        let hint = if html {
            "run `rune session export <last|id> --html [path]`"
        } else {
            "add --html to write an HTML file, or redirect the JSONL output"
        };
        return Err(
            RuneError::invalid_field("session", "too many arguments for session export")
                .with_hint(hint),
        );
    }
    let id = if let Some(raw) = launch.flag("--id") {
        raw.parse()?
    } else {
        let raw = launch.args.get(usize::from(exporting)).ok_or_else(|| {
            RuneError::missing_field("session").with_hint("name a session, or run `rune sessions`")
        })?;
        if raw == "last" {
            session_log::resolve_target(&ResumeTarget::Latest, paths, workspace)?
        } else {
            raw.parse()?
        }
    };
    let state = session_log::inspect(paths, &id)?;

    if let Some(selector) = launch.flag("--record") {
        let mut records = compaction_archive::read(&paths.session_dir(&id))?;
        if selector != "all" {
            let record_id = selector
                .parse::<u64>()
                .ok()
                .filter(|id| *id > 0)
                .ok_or_else(|| {
                    RuneError::invalid_field("record", "expected a positive record ID or `all`")
                })?;
            records.retain(|record| record.id == record_id);
            if records.is_empty() {
                return Err(RuneError::new(
                    ErrorCode::NotFound,
                    format!("no archived record `{record_id}` in session `{id}`"),
                ));
            }
        }
        if output.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "session_id": state.id,
                    "records": records,
                }))?
            );
        } else {
            for record in records {
                println!(
                    "record {}: {}",
                    record.id,
                    serde_json::to_string(&record.message)?
                );
            }
        }
    } else if let Some(query) = launch.flag("--search") {
        let matches = state.search_records(query)?;
        if let Some(offset) = state.truncated_at {
            eprintln!("warning: omitted incomplete session tail at byte {offset}");
        }
        if output.json {
            // Read back from its line, which spares a second way to write each event.
            let matches = matches.iter().map(|frame| {
                let line = frame.encode()?;
                Ok(serde_json::from_str::<serde_json::Value>(&line)?)
            });
            let matches = matches.collect::<Result<Vec<_>>>()?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "session_id": state.id,
                    "query": query,
                    "matches": matches,
                    "truncated_at": state.truncated_at,
                }))?
            );
        } else {
            println!("session {}: {} matching record(s)", state.id, matches.len());
            for frame in matches {
                println!("record {}: {}", frame.seq.0, frame.encode()?);
            }
        }
    } else if exporting {
        if let Some(offset) = state.truncated_at {
            eprintln!("warning: omitted incomplete session tail at byte {offset}");
        }
        if html {
            let page = html_export::render(&state);
            let target = launch
                .args
                .get(2)
                .or_else(|| launch.args.get(1).filter(|_| launch.flag("--id").is_some()))
                .map(Utf8PathBuf::from);
            if let Some(path) = target {
                write_new_file(&path, page.as_bytes())?;
                println!("wrote {path} ({} bytes)", page.len());
            } else {
                let mut stdout = std::io::stdout().lock();
                stdout.write_all(page.as_bytes())?;
                stdout.flush()?;
            }
        } else {
            state.export_jsonl(std::io::stdout().lock())?;
        }
    } else if output.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&session_log::detail_json(&state))?
        );
    } else {
        println!(
            "{}",
            session_log::render_detail(&state, &paths.session_dir(&id))
        );
    }
    Ok(ExitCode::from(EXIT_OK))
}

/// Writes `bytes` to a file that must not exist yet.
fn write_new_file(path: &Utf8Path, bytes: &[u8]) -> Result<()> {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path);
    let mut file = match file {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(
                RuneError::new(ErrorCode::InvalidField, format!("{path} already exists"))
                    .with_hint("name another file, or remove this one first"),
            );
        }
        Err(err) => return Err(err.into()),
    };
    file.write_all(bytes)?;
    file.flush()?;
    Ok(())
}

/// Restores the workspace to its state before one turn of a session.
fn run_session_restore(
    paths: &Paths,
    launch: &Launch,
    workspace: &Utf8Path,
    output: &OutputFlags,
) -> Result<ExitCode> {
    use checkpoint::{ChangeKind, Record, RestoreReport, RestoreRequest, Shadow, Timeline};
    use rune_session::event::{RestoreDirection, SessionEvent};
    let raw = launch.args.get(1).ok_or_else(|| {
        RuneError::missing_field("session").with_hint("name a session, or run `rune sessions`")
    })?;
    let id = if raw == "last" {
        session_log::resolve_target(&ResumeTarget::Latest, paths, workspace)?
    } else {
        raw.parse()?
    };
    let turn = launch
        .flag("--turn")
        .map(|raw| {
            raw.parse::<u64>()
                .ok()
                .filter(|turn| *turn > 0)
                .ok_or_else(|| RuneError::invalid_field("turn", "expected a positive turn number"))
        })
        .transpose()?;
    let asked = match (turn, launch.flag("--checkpoint")) {
        (Some(turn), None) => Ok(turn),
        (None, Some(checkpoint)) => Err(checkpoint),
        (Some(_), Some(_)) => {
            return Err(RuneError::invalid_field(
                "checkpoint",
                "--turn and --checkpoint each name what to go back to; give one",
            ));
        }
        (None, None) => {
            return Err(RuneError::missing_field("turn")
                .with_hint("pass --turn <n>, or --checkpoint <id> as a run printed it"));
        }
    };
    let dry_run = launch.has_flag("--dry-run");
    let force = launch.has_flag("--force");
    let log = rune_session::store::load_read_only(&paths.session_dir(&id))?;
    let events: Vec<SessionEvent> = log.events.into_iter().map(|frame| frame.event).collect();
    let here = trust::canonical_workspace(workspace);
    let recorded = events.iter().rev().find_map(|event| match event {
        SessionEvent::WorkspaceSet { workspace } => Some(workspace.clone()),
        _ => None,
    });
    if let Some(recorded) = &recorded
        && !trust::is_folder(recorded, &here)
    {
        return Err(RuneError::new(
            ErrorCode::InvalidState,
            format!(
                "session {id} ran in {}; run this command there",
                rune_core::paths::display_path(recorded)
            ),
        ));
    }
    let shadow = Shadow::open(paths, &here)?.ok_or_else(|| {
        RuneError::new(
            ErrorCode::Unsupported,
            "this workspace has no checkpoints (it is not a git work tree)",
        )
    })?;
    let mut timeline = Timeline::from_events(&events);
    let (request, place) = match asked {
        Ok(turn) => {
            let start = timeline.before_turn(turn).ok_or_else(|| {
                RuneError::new(
                    ErrorCode::NotFound,
                    format!("no checkpoint for turn {turn} in session {id}"),
                )
            })?;
            let request = RestoreRequest {
                turn,
                target: start.tree,
                direction: RestoreDirection::Turn,
                by_id: false,
                rest: false,
            };
            (request, format!("before turn {turn}"))
        }
        Err(checkpoint) => {
            let (turn, tree) = checkpoint::by_id(&events, checkpoint)?;
            let request = RestoreRequest {
                turn,
                target: tree,
                direction: RestoreDirection::Turn,
                by_id: true,
                rest: false,
            };
            (request, format!("checkpoint {checkpoint}"))
        }
    };
    let turn = request.turn;
    // The writer lock is taken before anything is written, so a session that is
    // still open elsewhere refuses the restore.
    let recorder = if dry_run {
        None
    } else {
        Some(std::sync::Arc::new(std::sync::Mutex::new(
            session_log::Recorder::open(paths, &id)?,
        )))
    };
    let record: Record = {
        let recorder = recorder.clone();
        std::sync::Arc::new(move |event| match &recorder {
            Some(recorder) => recorder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .workspace_checkpoint(event),
            None => Ok(()),
        })
    };
    // Should one have been cut off, what it left is done with this.
    let mut beside = checkpoint::beside_of(&paths.session_dir(&id), &here);
    let store = shadow.git_dir();
    checkpoint::take_up_cut_off(store, id.as_str(), &mut timeline, &mut beside, &record)?;
    let stores = checkpoint::Stores {
        shadow: &shadow,
        session: id.as_str(),
        beside: &mut beside,
        record: &record,
    };
    let report = checkpoint::restore_to(stores, &mut timeline, &request, force, dry_run)?;
    let (restored, refused) = match report {
        RestoreReport::Done(restored) => (restored, false),
        RestoreReport::OutsideChanges(changes) => (
            checkpoint::Restored {
                changes,
                ..checkpoint::Restored::default()
            },
            true,
        ),
    };
    let changes = &restored.changes;
    if output.json {
        let listed: Vec<serde_json::Value> = changes
            .iter()
            .map(|change| {
                // What the restore does to the file, beside what the turn did.
                let action = match change.kind {
                    ChangeKind::Added => "delete",
                    ChangeKind::Modified | ChangeKind::Deleted => "restore",
                    ChangeKind::Kept | ChangeKind::Repository | ChangeKind::Link => "keep",
                };
                let mut listed = serde_json::json!({
                    "path": change.path,
                    "kind": match change.kind {
                        ChangeKind::Added => "added",
                        ChangeKind::Modified => "modified",
                        ChangeKind::Deleted => "deleted",
                        ChangeKind::Kept => "ignored",
                        ChangeKind::Repository => "repository",
                        ChangeKind::Link => "link",
                    },
                    "added": change.added,
                    "removed": change.removed,
                });
                if !refused {
                    listed["action"] = action.into();
                }
                listed
            })
            .collect();
        let mut value = serde_json::json!({
            "turn": turn,
            "dry_run": dry_run,
            "changes": listed,
        });
        if refused {
            value["outside_changes"] = serde_json::Value::Bool(true);
        }
        if restored.unclear {
            value["ignored_files"] = "not known".into();
        }
        if !restored.missed.is_empty() {
            let missed = restored.missed.iter();
            value["not_restored"] = missed
                .map(|missed| serde_json::json!({ "path": missed.path, "why": missed.why }))
                .collect();
        }
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        let heading = if refused {
            checkpoint::OUTSIDE_CHANGES.to_owned()
        } else if dry_run {
            format!("undo preview: going back to {place} would")
        } else {
            restored.heading(&place)
        };
        println!("{heading}");
        for line in restored.lines(refused, !dry_run) {
            println!("{line}");
        }
        if refused {
            println!("run this command again with --force to restore anyway");
        } else if request.by_id
            && !dry_run
            && let Some(now) = timeline.current()
        {
            let apart = shadow.diff(&request.target, now)?;
            if !apart.is_empty() {
                println!("not as in it, as you changed them or an earlier step took them back:");
            }
            for change in &apart {
                println!("{}", change.line());
            }
        }
    }
    Ok(ExitCode::from(if refused { EXIT_FAILURE } else { EXIT_OK }))
}

/// Creates a separately resumable branch at an inclusive journal position.
fn run_session_fork(
    paths: &Paths,
    launch: &Launch,
    workspace: &Utf8Path,
    output: &OutputFlags,
) -> Result<ExitCode> {
    if launch.flag("--search").is_some()
        || launch.flag("--record").is_some()
        || launch.has_flag("--allow-large")
        || launch.args.len() > 2
    {
        return Err(RuneError::invalid_field(
            "fork",
            "unexpected fork arguments",
        ));
    }
    let raw = launch
        .flag("--id")
        .or_else(|| launch.args.get(1).map(String::as_str))
        .ok_or_else(|| RuneError::missing_field("session"))?;
    let source = if raw == "last" {
        session_log::resolve_target(&ResumeTarget::Latest, paths, workspace)?
    } else {
        raw.parse()?
    };
    let at = launch
        .flag("--at")
        .ok_or_else(|| RuneError::missing_field("at"))?
        .parse::<u64>()
        .ok()
        .filter(|seq| *seq > 0)
        .ok_or_else(|| RuneError::invalid_field("at", "expected a positive event sequence"))?;
    let destination = rune_core::id::SessionId::generate();
    rune_session::fork::fork(paths, &source, &destination, rune_core::id::EventSeq(at))?;
    if output.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "id": destination,
                "source": source,
                "through": at,
            }))?
        );
    } else {
        println!("forked {source} through event {at} into {destination}");
        println!("resume with `rune resume {destination}`");
    }
    Ok(ExitCode::from(EXIT_OK))
}

/// Reports token usage over a period or exports the retained ledger as JSONL.
fn run_usage(
    settings: &Settings,
    paths: &Paths,
    launch: &Launch,
    output: &OutputFlags,
) -> Result<ExitCode> {
    if launch.args.first().map(String::as_str) == Some("export") {
        // Its lines are the requests themselves, which nothing splits.
        if launch.args.len() != 1 || launch.flag("--by").is_some() {
            return Err(RuneError::invalid_field(
                "usage export",
                "use `rune usage export [--period <24h|7d|30d>]`",
            ));
        }
        let period = launch
            .flag("--period")
            .map(str::parse::<Period>)
            .transpose()?;
        let mut read = Ledger::from_paths(paths).read()?;
        if let Some(period) = period {
            let now = now_ms();
            let since = now.saturating_sub(period.duration_ms());
            read.records
                .retain(|record| record.created_at_ms >= since && record.created_at_ms <= now);
        }
        if read.tail_incomplete {
            eprintln!("omitted incomplete usage ledger tail");
        }
        read.export_jsonl(std::io::stdout().lock())?;
        return Ok(ExitCode::from(EXIT_OK));
    }
    let by = launch
        .flag("--by")
        .map(str::parse::<report::GroupBy>)
        .transpose()?;
    let period = period_from(
        launch
            .flag("--period")
            .or_else(|| launch.args.first().map(String::as_str))
            .or_else(|| by.map(|_| "30d")),
    )?;

    let ledger = Ledger::from_paths(paths);
    let mut read = ledger.read_readable()?;
    if read.unreadable > 0 {
        eprintln!(
            "rune: {} line(s) of {} cannot be read and are left out",
            read.unreadable,
            ledger.path()
        );
    }
    spend::price_records(&mut read.records, settings, paths);
    let summary = summarize(&read.records, period, now_ms());

    if let Some(by) = by {
        let named = |record: &rune_session::UsageRecord| match by {
            report::GroupBy::Day => {
                when::day(u64::try_from(record.created_at_ms).unwrap_or_default())
            }
            report::GroupBy::Folder => record.folder.clone(),
            report::GroupBy::Session => record.session.clone(),
        };
        let days = by == report::GroupBy::Day;
        let groups = report::split(&read.records, &summary, days, &named);
        // A session says little by its identifier. One removed since has no title.
        let titled = |name: &str| {
            let title = (by == report::GroupBy::Session)
                .then(|| name.parse().ok())
                .flatten()
                .and_then(|id| rune_session::read_metadata(&paths.session_dir(&id)).ok())
                .and_then(|log| log.title.or(log.first_prompt));
            let shown = title.map_or_else(
                || name.to_owned(),
                |title| format!("{name} ({})", session_log::derive_title(&title)),
            );
            rune_term::transcript::sanitize(&shown).replace('\n', " ")
        };
        if output.json {
            let report = report::split_json(&summary, by, &groups);
            println!("{}", serde_json::to_string_pretty(&report)?);
        } else {
            print!("{}", report::split_text(&summary, by, &groups, &titled));
        }
    } else if output.json {
        println!("{}", serde_json::to_string_pretty(&to_json(&summary))?);
    } else {
        println!("{}", render_text(&summary));
    }
    Ok(ExitCode::from(EXIT_OK))
}

/// Inspects and changes workspace trust.
///
/// A repository can declare servers and directories, and none of them apply
/// until the user approves them. What is approved is recorded against the
/// canonical workspace path in user state, so a clone of the repository carries
/// no approval and a second copy is a separate decision.
/// `rune skills list | add <source> | remove <name>`.
fn run_skills(
    paths: &Paths,
    launch: &Launch,
    workspace: &Utf8Path,
    output: &OutputFlags,
) -> Result<ExitCode> {
    let scope = if launch.has_flag("--project") {
        skills_cmd::Scope::Project
    } else {
        skills_cmd::Scope::User
    };
    let action = launch.args.first().map_or("list", String::as_str);
    let operand = || {
        launch.args.get(1).cloned().ok_or_else(|| {
            RuneError::missing_field(if action == "add" { "source" } else { "name" }).with_hint(
                format!(
                    "usage: rune skills {action} <{}>",
                    if action == "add" {
                        "git-url-or-path"
                    } else {
                        "name"
                    }
                ),
            )
        })
    };
    match action {
        "list" => {
            let listed = skills_cmd::list(paths, workspace)?;
            if output.json {
                println!("{}", serde_json::to_string_pretty(&listed)?);
            } else {
                print!("{}", skills_cmd::render_list(&listed));
            }
        }
        "add" => {
            let request = skills_cmd::AddRequest {
                source: operand()?,
                reference: launch.flag("--ref").map(ToOwned::to_owned),
                scope,
                force: launch.has_flag("--force"),
            };
            let added = skills_cmd::add(paths, workspace, &request)?;
            if output.json {
                println!("{}", serde_json::to_string_pretty(&added)?);
            } else {
                for skill in &added {
                    println!("added {} to {}", skill.name, skill.path);
                }
            }
        }
        "remove" => {
            let removed = skills_cmd::remove(paths, workspace, &operand()?, scope)?;
            if output.json {
                println!("{}", serde_json::json!({ "removed": removed }));
            } else {
                println!("removed {removed}");
            }
        }
        other => {
            return Err(RuneError::new(
                ErrorCode::InvalidField,
                format!("`{other}` is not a skills action"),
            )
            .with_hint("use list, add, or remove"));
        }
    }
    Ok(ExitCode::from(EXIT_OK))
}

fn run_projects(
    paths: &Paths,
    launch: &Launch,
    workspace: &Utf8Path,
    output: &OutputFlags,
) -> Result<ExitCode> {
    let canonical = trust::canonical_workspace(workspace);
    let shown = rune_core::paths::display_path(canonical.as_str());
    let mut store = trust::TrustStore::load(&paths.trust_file())?;
    let action = launch.args.first().map_or("status", String::as_str);
    let project_hooks = project_trust::ProjectHooks::read(workspace);
    let project = config::load(
        Some(&workspace.join(".rune.toml")),
        None,
        &EnvironmentOverrides::default(),
    );
    if !matches!(action, "status" | "list") {
        // Created private before any record is written, or a first write
        // would leave a state root that every later run refuses.
        rune_core::paths::create_dir_private(&paths.state_root)?;
    }

    match action {
        "status" | "list" => {}
        "approve" => {
            store.approve(&canonical);
            store.save(&paths.trust_file())?;
            if !output.json {
                println!("approved {shown}");
            }
            approve_project_hooks(paths, &canonical, &project_hooks, launch, output)?;
            approve_project_rules(paths, &canonical, &project, launch, output)?;
            if let Some(Ok(name)) = accounts::asked_for(&project) {
                if launch.has_flag("--yes") {
                    accounts::keep(paths, &canonical, &name, true)?;
                    if !output.json {
                        println!("the project is worked on with {name}");
                    }
                } else if !output.json && interactive_stdin() {
                    accounts::agree(paths, &canonical, &name)?;
                }
            }
            // The servers are approved as defined now; a changed definition
            // needs this command again before it starts.
            let servers = mcp::project_entries(&canonical, &project)?;
            if !output.json {
                for line in project_trust::held_servers(paths, &canonical, &servers)? {
                    println!("{line}");
                }
            }
            let mut approvals = project_trust::load(paths)?;
            approvals.approve_servers(
                &canonical,
                mcp::project_server_digests(&canonical, &project)?,
            );
            // So are the tools and the agent profiles, which are shown first.
            let brought = project_trust::brought(&canonical);
            if !output.json {
                for line in project_trust::Files::load(paths, &canonical)?.held_lines(&brought) {
                    println!("{line}");
                }
            }
            approvals.approve_files(&canonical, &brought);
            approvals.save(paths)?;
        }
        "reject" => {
            store.reject(&canonical);
            store.save(&paths.trust_file())?;
            let mut approvals = project_trust::load(paths)?;
            approvals.reset(&canonical);
            approvals.save(paths)?;
            if !output.json {
                println!("refused {shown}");
            }
        }
        "reset" => {
            // Resetting one workspace must not disturb another, so only this
            // path's record is cleared.
            store.reset(&canonical);
            store.save(&paths.trust_file())?;
            let mut approvals = project_trust::load(paths)?;
            approvals.reset(&canonical);
            approvals.save(paths)?;
            if !output.json {
                println!("cleared the recorded decision for {shown}");
            }
        }
        other => {
            return Err(RuneError::new(
                ErrorCode::InvalidField,
                format!("`{other}` is not a projects action"),
            )
            .with_hint("use status, approve, reject, or reset"));
        }
    }

    let decision = store.decision(&canonical);
    if output.json {
        let value = serde_json::json!({
            "workspace": shown,
            "decision": decision.map(trust::WorkspaceTrust::as_str),
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else if action == "status" || action == "list" {
        match decision {
            Some(t) => println!("{shown}: {}", t.as_str()),
            None => println!("{shown}: no decision recorded"),
        }
        print_project_hooks(paths, &canonical, &project_hooks)?;
        print_project_rules(paths, &canonical, &project)?;
        print_project_servers(paths, &canonical, &project)?;
        print_project_files(paths, &canonical)?;
        if let Some(Ok(name)) = accounts::asked_for(&project) {
            let said = match accounts::answer(paths, &canonical, &name)? {
                Some(true) => "you agreed",
                Some(false) => "you refused",
                None => "not answered yet",
            };
            println!("project connection: {name}, {said}");
        }
        let known = store.entries();
        if known.is_empty() {
            println!("no workspaces have a recorded decision");
        } else {
            println!("\nrecorded decisions:");
            for (path, decision) in known {
                println!("  {decision:?}  {}", rune_core::paths::display_path(path));
            }
        }
    }
    Ok(ExitCode::from(EXIT_OK))
}

/// Prints whether the project hooks are approved, listing them when not.
fn print_project_hooks(
    paths: &Paths,
    workspace: &Utf8Path,
    hooks: &project_trust::ProjectHooks,
) -> Result<()> {
    match hooks {
        project_trust::ProjectHooks::None => println!("project hooks: none"),
        project_trust::ProjectHooks::Malformed(diagnostic) => {
            println!("project hooks: none");
            println!("  {}", project_trust::ignored(diagnostic));
        }
        project_trust::ProjectHooks::Present { digest, hooks } => {
            if project_trust::load(paths)?.hooks_approved(workspace, digest) {
                println!("project hooks: approved");
            } else {
                let noun = if hooks.len() == 1 { "hook" } else { "hooks" };
                println!("project hooks: not approved ({} {noun})", hooks.len());
                for hook in hooks {
                    println!("{}", project_trust::hook_line(hook));
                }
            }
        }
    }
    Ok(())
}

/// One project `allow` rule as the user reviews it: `  allow {tool} "{match}"`.
fn project_rule_line(rule: &config::ConfiguredRule) -> String {
    format!("  allow {} {:?}", rule.tool.escape_debug(), rule.pattern)
}

/// Prints whether the project `allow` rules are approved, listing them when
/// not. Prints nothing when the project file has none.
fn print_project_rules(paths: &Paths, workspace: &Utf8Path, project: &Settings) -> Result<()> {
    let Some(digest) = permissions::project_allow_digest(project) else {
        return Ok(());
    };
    if project_trust::load(paths)?.rules_approved(workspace, &digest) {
        println!("project allow rules: approved");
    } else {
        println!("project allow rules: not approved");
        for rule in permissions::project_allow_rules(project) {
            println!("{}", project_rule_line(rule));
        }
    }
    Ok(())
}

/// Prints whether the project's MCP servers are approved, listing those that
/// are not.
fn print_project_servers(paths: &Paths, workspace: &Utf8Path, project: &Settings) -> Result<()> {
    let servers = match mcp::project_entries(workspace, project) {
        Ok(servers) => servers,
        Err(error) => {
            println!("project MCP servers: none can be used, {}", error.message());
            return Ok(());
        }
    };
    if servers.is_empty() {
        return Ok(());
    }
    let held = project_trust::held_servers(paths, workspace, &servers)?;
    if held.is_empty() {
        println!("project MCP servers: approved");
    } else {
        println!("project MCP servers: not approved");
        for line in held {
            println!("{line}");
        }
    }
    Ok(())
}

/// Prints whether the project's tools and agent profiles are approved, listing
/// the ones that are not. Prints nothing when it brings none.
fn print_project_files(paths: &Paths, workspace: &Utf8Path) -> Result<()> {
    let brought = project_trust::brought(workspace);
    if brought.is_empty() {
        return Ok(());
    }
    let held = project_trust::Files::load(paths, workspace)?.held_lines(&brought);
    if held.is_empty() {
        println!("project tools and agent profiles: nothing waits for approval");
    } else {
        println!("project tools and agent profiles: not approved");
        for line in held {
            println!("{line}");
        }
    }
    Ok(())
}

/// Approves the project `allow` rules after the user saw them, as the hooks
/// are approved.
fn approve_project_rules(
    paths: &Paths,
    workspace: &Utf8Path,
    project: &Settings,
    launch: &Launch,
    output: &OutputFlags,
) -> Result<()> {
    use std::io::IsTerminal as _;

    let Some(digest) = permissions::project_allow_digest(project) else {
        return Ok(());
    };
    let mut approvals = project_trust::load(paths)?;
    if approvals.rules_approved(workspace, &digest) {
        return Ok(());
    }
    let yes = launch.has_flag("--yes");
    let ask = !yes && !output.json && std::io::stdin().is_terminal();
    if !output.json {
        for rule in permissions::project_allow_rules(project) {
            println!("{}", project_rule_line(rule));
        }
    }
    let approved = if yes {
        true
    } else if ask {
        print!("allow these actions without asking? [y/N] ");
        std::io::stdout().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
    } else {
        let line = "project allow rules not approved: pass --yes to approve them without a prompt";
        if output.json {
            eprintln!("{line}");
        } else {
            println!("{line}");
        }
        false
    };
    if approved {
        approvals.approve_rules(workspace, &digest);
        approvals.save(paths)?;
        if !output.json {
            println!("approved the allow rules in .rune.toml");
        }
    }
    Ok(())
}

/// Approves the project hooks after the user saw the exact commands: asked on
/// a terminal, or with `--yes` without one.
fn approve_project_hooks(
    paths: &Paths,
    workspace: &Utf8Path,
    hooks: &project_trust::ProjectHooks,
    launch: &Launch,
    output: &OutputFlags,
) -> Result<()> {
    use std::io::{IsTerminal as _, Write as _};

    let project_trust::ProjectHooks::Present { digest, hooks } = hooks else {
        return Ok(());
    };
    let mut approvals = project_trust::load(paths)?;
    if approvals.hooks_approved(workspace, digest) {
        return Ok(());
    }
    let yes = launch.has_flag("--yes");
    let ask = !yes && !output.json && std::io::stdin().is_terminal();
    if !output.json {
        for hook in hooks {
            println!("{}", project_trust::hook_line(hook));
        }
    }
    let approved = if yes {
        true
    } else if ask {
        print!("run these commands as you, outside the sandbox? [y/N] ");
        std::io::stdout().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
    } else {
        let line = "project hooks not approved: pass --yes to approve them without a prompt";
        if output.json {
            eprintln!("{line}");
        } else {
            println!("{line}");
        }
        false
    };
    if approved {
        approvals.approve_hooks(workspace, digest);
        approvals.save(paths)?;
        if !output.json {
            println!(
                "approved the project hooks in {}",
                project_trust::HOOKS_FILE
            );
        }
    }
    Ok(())
}

/// Replaces the running binary with a verified artifact.
///
/// The artifact is named by the caller. Nothing here discovers a release on its
/// own, so an upgrade never contacts a location the user did not name.
fn run_upgrade(settings: &Settings, launch: &Launch, output: &OutputFlags) -> Result<ExitCode> {
    if launch.flag("--from").is_none() && launch.flag("--checksum").is_none() {
        return run_upgrade_latest(settings, launch, output);
    }
    let Some(source) = launch.flag("--from") else {
        return Err(RuneError::missing_field("from")
            .with_hint("name the artifact to install, as `--from <path>`; `rune upgrade` alone downloads the latest release"));
    };
    let Some(checksum) = launch.flag("--checksum") else {
        return Err(RuneError::missing_field("checksum")
            .with_hint("pass the published checksum; an install without one is refused"));
    };

    let parsed = install::Source::parse(source);
    let artifact = if parsed.is_remote() {
        return Err(RuneError::new(
            ErrorCode::Unsupported,
            "fetching a release over the network is not available in this build",
        )
        .with_hint("download the artifact and pass its path with `--from`"));
    } else {
        install::Artifact::from_file(Utf8Path::new(install::local_path(&parsed)))?
    };
    // Verified before anything is written, so a tampered artifact cannot even
    // reach the staging area.
    artifact.verify(checksum)?;

    let target = match launch.flag("--target") {
        Some(raw) => Utf8PathBuf::from(raw),
        None => install::current_binary()?,
    };
    install::install(&target, &artifact, checksum)?;

    if output.json {
        let value = serde_json::json!({
            "target": target,
            "checksum": artifact.digest,
            "bytes": artifact.bytes.len(),
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        println!("installed {} ({} bytes)", target, artifact.bytes.len());
    }
    Ok(ExitCode::from(EXIT_OK))
}

/// Installs, or with `--check` only reports, the latest published release.
fn run_upgrade_latest(
    settings: &Settings,
    launch: &Launch,
    output: &OutputFlags,
) -> Result<ExitCode> {
    if settings.offline {
        return Err(RuneError::new(
            ErrorCode::Unsupported,
            "upgrade needs the network; --offline is set",
        ));
    }
    let target = match launch.flag("--target") {
        Some(raw) => Utf8PathBuf::from(raw),
        None => install::current_binary()?,
    };
    let check = launch.has_flag("--check");
    if !check && let Some(refusal) = upgrade::managed_by(&target) {
        return Err(RuneError::new(ErrorCode::Unsupported, refusal));
    }
    let current = version::VERSION;
    let release = upgrade::latest_release(std::time::Duration::from_secs(15))?;
    let newer = upgrade::is_newer(&release.version, current);
    if check || !newer {
        if output.json {
            let value = serde_json::json!({
                "current": current,
                "latest": release.version,
                "newer": newer,
            });
            println!("{}", serde_json::to_string_pretty(&value)?);
        } else if newer {
            println!("rune {} is available (this is {current})", release.version);
        } else {
            println!("rune {current} is the latest release");
        }
        return Ok(ExitCode::from(EXIT_OK));
    }
    let installed = upgrade::install_release(&release, &target)?;
    if output.json {
        let value = serde_json::json!({
            "previous": current,
            "installed": installed.version,
            "target": installed.target,
            "path": target,
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        println!(
            "upgraded rune {current} to {} ({})",
            installed.version, installed.target
        );
    }
    Ok(ExitCode::from(EXIT_OK))
}

/// Removes the binary and, with confirmation, the local state.
fn run_uninstall(paths: &Paths, launch: &Launch, output: &OutputFlags) -> Result<ExitCode> {
    let named = launch.flag("--target");
    let target = match named {
        Some(raw) => Utf8PathBuf::from(raw),
        None => install::current_binary()?,
    };
    install::check_removable_binary(&target, named.is_some(), version::CHANNEL)?;

    // State is only removed when asked for. A user removing the binary has not
    // necessarily asked to lose their sessions and credentials.
    let keep_state = launch.has_flag("--keep-state");
    let remove_state = !keep_state && launch.has_flag("--yes");
    // Checked before anything is removed, so a refusal leaves both in place.
    if remove_state {
        install::check_removable_state(paths, rune_core::paths::home_directory().as_deref())?;
    }
    let removal = install::remove_binary(&target)?;
    let removed_binary = removal != install::Removal::Absent;
    let removed_state = remove_state && install::remove_state(&paths.state_root)?;

    if output.json {
        let value = serde_json::json!({
            "binary": target,
            "removed_binary": removed_binary,
            "left": match &removal {
                install::Removal::Left(path) => Some(path),
                _ => None,
            },
            "removed_state": removed_state,
            "kept_state": !removed_state,
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        if removed_binary {
            println!("removed {target}");
        } else {
            println!("no binary was installed at {target}");
        }
        if let install::Removal::Left(path) = &removal {
            println!("Windows keeps the file of a program while it runs, so it is now {path}");
            println!("delete that file yourself once this command has ended");
        }
        if removed_state {
            println!("removed state at {}", paths.state_root);
        } else {
            println!(
                "kept state at {} (pass --yes and drop --keep-state to remove it)",
                paths.state_root
            );
        }
    }
    Ok(ExitCode::from(EXIT_OK))
}

/// Lists the key actions with the keys they answer to.
fn run_keys(paths: &Paths, output_flags: &OutputFlags) -> Result<ExitCode> {
    let path = paths.keys_file();
    let loaded = keys_file::load(&path)?;
    let present = loaded.is_some();
    let keymap = loaded.unwrap_or_default();
    if output_flags.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&keys_file::json(&keymap))?
        );
    } else {
        print!("{}", keys_file::render(&path, present, &keymap));
    }
    Ok(ExitCode::from(EXIT_OK))
}

/// Prints or writes the generated command reference.
fn run_reference(launch: &Launch) -> Result<ExitCode> {
    let json = (launch.json || launch.has_flag("--json")).then(reference::render_json);
    match (launch.flag("--write"), json) {
        (Some(raw), Some(json)) => {
            let path = Utf8PathBuf::from(raw);
            rune_core::paths::write_private(&path, &json)?;
            println!("wrote {path}");
        }
        (Some(raw), None) => {
            let path = Utf8PathBuf::from(raw);
            reference::write_to(&path)?;
            println!("wrote {path}");
        }
        (None, Some(json)) => print!("{json}"),
        (None, None) => print!("{}", reference::render()),
    }
    Ok(ExitCode::from(EXIT_OK))
}

/// Reports the permission rules in force.
fn run_permissions(
    settings: &Settings,
    launch: &Launch,
    output: &OutputFlags,
    workspace: &Utf8Path,
) -> Result<ExitCode> {
    let rules = permissions::validated(settings)?;
    let unread = permissions::unread_settings(settings);
    if !output.json {
        for line in &unread {
            println!("note: this leaves out settings that could not be read: {line}");
        }
    }

    if let Some(file) = launch.flag("--simulate") {
        if launch.has_flag("--explain") || !launch.args.is_empty() {
            return Err(RuneError::invalid_field(
                "simulate",
                "--simulate cannot be combined with --explain or positional actions",
            ));
        }
        let report = permissions::simulate_file(
            &rules,
            settings.permission_mode,
            Utf8Path::new(file),
            workspace,
        )?;
        if output.json {
            println!("{}", serde_json::to_string_pretty(&report)?);
        } else {
            print!("{}", report.render());
        }
        return Ok(ExitCode::from(EXIT_OK));
    }

    let action = if let Some(raw) = launch.flag("--explain") {
        let (tool, target) = raw
            .split_once(':')
            .filter(|(tool, target)| !tool.is_empty() && !target.is_empty())
            .ok_or_else(|| {
                RuneError::invalid_field("explain", "expected a tool:target action")
                    .with_hint("use `rune permissions --explain shell:pwd`")
            })?;
        Some((tool, target))
    } else {
        // Preserve the existing positional tool and target syntax.
        launch
            .args
            .first()
            .map(|tool| (tool.as_str(), launch.args.get(1).map_or("", String::as_str)))
    };
    if let Some((tool, target)) = action {
        let mode = settings.permission_mode;
        let mut value = permissions::explain_json(&rules, settings, mode, tool, target);
        // What no rule decides is settled by what the command does, which the
        // rules do not say.
        let open = mode == config::PermissionMode::Auto && value["outcome"] == "ask";
        let foreseen = match tool {
            _ if !open => None,
            "shell" => {
                let paths = Paths::from_process();
                Some(auto_review::foresee(
                    settings, &paths, &rules, workspace, target,
                ))
            }
            _ if value["from_rule"] == false => auto_review::foresee_tool(tool),
            _ => None,
        };
        if output.json {
            if let Some(foreseen) = foreseen {
                value["auto"] = serde_json::json!({
                    "settled": foreseen.settled,
                    "reason": foreseen.reason,
                });
            }
            if !unread.is_empty() {
                value["unread_settings"] = serde_json::json!(unread);
            }
            println!("{}", serde_json::to_string_pretty(&value)?);
        } else if let Some(foreseen) = &foreseen
            && value["from_rule"] == false
        {
            println!(
                "{tool} `{target}`: no rule decides it; in auto mode it {}",
                foreseen.reason
            );
        } else {
            println!(
                "{}",
                permissions::explain(&rules, settings, mode, tool, target)
            );
            if let Some(foreseen) = foreseen {
                println!("in auto mode it {}", foreseen.reason);
            }
        }
        return Ok(ExitCode::from(EXIT_OK));
    }

    if output.json {
        let value = permissions::to_json(&rules, settings.permission_mode);
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        let all = launch.has_flag("--all");
        println!(
            "{}",
            permissions::render(&rules, settings.permission_mode, all)
        );
    }
    Ok(ExitCode::from(EXIT_OK))
}

/// Removes a saved session with its checkpoints, unless this is a dry run, and
/// returns how many bytes it held.
fn remove_session(paths: &Paths, summary: &session_log::Summary, dry_run: bool) -> Result<u64> {
    let size = directory_size(&summary.dir);
    if !dry_run {
        std::fs::remove_dir_all(&summary.dir)?;
        if let Some(workspace) = &summary.workspace {
            let _ = checkpoint::remove_session(paths, Utf8Path::new(workspace), &summary.id);
        }
    }
    Ok(size)
}

/// Says which session was removed, or would be.
fn removal_line(summary: &session_log::Summary, dry_run: bool) -> String {
    format!(
        "{} {}  {}  {}",
        if dry_run { "would remove" } else { "removed" },
        summary.id,
        summary.title.as_deref().unwrap_or("untitled"),
        summary.updated_at.as_deref().unwrap_or("-"),
    )
}

/// Runs `session delete`: removes the one session named by its identifier.
///
/// `last` is not taken, because a session that ended a moment ago changes what
/// it means.
fn run_session_delete(paths: &Paths, launch: &Launch, output: &OutputFlags) -> Result<ExitCode> {
    let raw = launch
        .flag("--id")
        .or_else(|| launch.args.get(1).map(String::as_str))
        .ok_or_else(|| {
            RuneError::missing_field("session")
                .with_hint("name the session to delete; `rune sessions` lists them")
        })?;
    if raw == "last" {
        return Err(
            RuneError::invalid_field("session", "a session is deleted by its identifier")
                .with_hint("`rune sessions` lists them"),
        );
    }
    let id: rune_core::id::SessionId = raw.parse()?;
    let summary = session_log::list_all(paths)
        .into_iter()
        .find(|summary| summary.id == id.as_str())
        .ok_or_else(|| {
            RuneError::new(ErrorCode::NotFound, format!("there is no session {id}"))
                .with_hint("`rune sessions --all` lists every saved session")
        })?;
    // A session that is still open somewhere is refused. A damaged one opens no more,
    // and is not in use then either.
    match rune_session::store::SessionStore::open_with_deadline(&summary.dir, 0) {
        Err(err) if err.code() != ErrorCode::CorruptRecord => return Err(err),
        opened => drop(opened),
    }
    let dry_run = launch.has_flag("--dry-run");
    let bytes = remove_session(paths, &summary, dry_run)?;
    if output.json {
        println!(
            "{}",
            serde_json::json!({ "removed": [summary.id], "bytes": bytes, "dry_run": dry_run })
        );
    } else {
        println!("{}", removal_line(&summary, dry_run));
    }
    Ok(ExitCode::from(EXIT_OK))
}

/// Removes old sessions on request: those last updated more than
/// `--older-than` days ago, never the `--keep` most recent, never a child of a
/// kept session, and never one another process holds open. Nothing prunes
/// automatically.
fn run_prune(paths: &Paths, launch: &Launch, output: &OutputFlags) -> Result<ExitCode> {
    let number = |name: &str| -> Result<Option<u64>> {
        launch
            .flag(name)
            .map(|raw| {
                raw.parse::<u64>().map_err(|_| {
                    RuneError::invalid_field(
                        name.trim_start_matches('-'),
                        format!("`{raw}` is not a whole number"),
                    )
                })
            })
            .transpose()
    };
    let Some(days) = number("--older-than")? else {
        return Err(RuneError::new(
            ErrorCode::MissingField,
            "--older-than is required; nothing is pruned automatically",
        )
        .with_hint("rune sessions prune --older-than 30 --dry-run lists what would go"));
    };
    let keep = usize::try_from(number("--keep")?.unwrap_or(0)).unwrap_or(usize::MAX);
    let dry_run = launch.has_flag("--dry-run");
    let mut sessions = session_log::list_all(paths);
    rune_core::sort::by_key(&mut sessions, |summary| {
        std::cmp::Reverse(summary.updated_at_ms())
    });
    let kept: rune_core::SortedSet<_> = sessions
        .iter()
        .take(keep)
        .map(|summary| summary.id.clone())
        .collect();
    let now = u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis()),
    )
    .unwrap_or(u64::MAX);
    // Every session is older than nothing, also one from before the clock was set back.
    let cutoff = match days {
        0 => u64::MAX,
        days => now.saturating_sub(days.saturating_mul(86_400_000)),
    };
    let mut removed = Vec::new();
    let mut bytes = 0_u64;
    let mut lines = Vec::new();
    let mut failed = Vec::new();
    for summary in &sessions {
        if summary.updated_at_ms() >= cutoff
            || kept.contains(&summary.id)
            || summary
                .parent
                .as_ref()
                .is_some_and(|parent| kept.contains(parent))
        {
            continue;
        }
        // A session another process has open is left alone.
        match rune_session::store::SessionStore::open_with_deadline(&summary.dir, 0) {
            Ok(store) => drop(store),
            Err(_) => continue,
        }
        match remove_session(paths, summary, dry_run) {
            Ok(size) => {
                bytes = bytes.saturating_add(size);
                lines.push(removal_line(summary, dry_run));
                removed.push(summary.id.clone());
            }
            // One that will not go does not keep the others.
            Err(err) => {
                lines.push(format!(
                    "could not remove {}: {}",
                    summary.id,
                    err.message()
                ));
                failed.push(serde_json::json!({ "id": summary.id, "error": err.message() }));
            }
        }
    }
    let status = if failed.is_empty() {
        EXIT_OK
    } else {
        EXIT_FAILURE
    };
    if output.json {
        println!(
            "{}",
            serde_json::json!({
                "removed": removed,
                "failed": failed,
                "bytes": bytes,
                "dry_run": dry_run,
            })
        );
    } else {
        for line in &lines {
            println!("{line}");
        }
        println!("{} sessions, {}", removed.len(), readable_size(bytes));
    }
    Ok(ExitCode::from(status))
}

/// The bytes the files under `dir` take.
fn directory_size(dir: &Utf8Path) -> u64 {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(std::result::Result::ok)
        .map(|entry| match entry.metadata() {
            Ok(meta) if meta.is_dir() => {
                Utf8PathBuf::from_path_buf(entry.path()).map_or(0, |path| directory_size(&path))
            }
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

/// Lists the sessions stored for this workspace.
fn run_sessions(
    paths: &Paths,
    launch: &Launch,
    workspace: &Utf8Path,
    output: &OutputFlags,
) -> Result<ExitCode> {
    no_words(
        launch,
        "`rune sessions` lists them, `stop <id>` ends one that runs, and `prune` deletes old ones",
    )?;
    let limit = match launch.flag("--limit") {
        Some(raw) => raw
            .parse::<usize>()
            .ok()
            .filter(|limit| (1..=session_log::MAX_PAGE).contains(limit))
            .ok_or_else(|| {
                RuneError::invalid_field(
                    "limit",
                    format!("`{raw}` is not a count from 1 to {}", session_log::MAX_PAGE),
                )
                .with_hint("`next` in the output continues a longer list with --cursor")
            })?,
        None => session_log::DEFAULT_PAGE,
    };
    let cursor = launch.flag("--cursor");
    // Without `--all` the listing is scoped to this workspace, so `last` means
    // the latest session here rather than the latest anywhere.
    let scope = (!launch.has_flag("--all")).then_some(workspace);
    let query = launch.flag("--search");
    let page = match query {
        Some(query) => session_log::search_page(paths, scope, query, limit, cursor)?,
        None => session_log::page(paths, scope, limit, cursor)?,
    };
    let hits = query.map(|query| session_log::search_hits(&page.rows, query));
    let rows = &page.rows;
    let entries: Vec<serde_json::Value> = rows.iter().map(overview::json).collect();
    if output.json {
        let mut value = serde_json::json!({ "sessions": entries, "next": page.next });
        if let Some((hits, _)) = &hits {
            value["hits"] = hits
                .iter()
                .map(|hit| {
                    serde_json::json!({
                        "id": hit.id,
                        "date": hit.date,
                        "role": hit.role,
                        "line": hit.line,
                    })
                })
                .collect();
        }
        let rendered = serde_json::to_string_pretty(&value)?;
        println!("{rendered}");
    } else if let Some((hits, more)) = &hits {
        println!("{}", session_log::render_hits(hits, *more));
        if let Some(next) = &page.next {
            println!("\nmore sessions: run again with --cursor {next}");
        }
    } else {
        let width = rune_term::shell::terminal_size()
            .filter(|_| std::io::IsTerminal::is_terminal(&std::io::stdout()))
            .map(|(cols, _)| usize::from(cols));
        println!(
            "{}",
            overview::render(rows, scope.is_none(), width, overview::now_ms())
        );
        if let Some(next) = &page.next {
            println!("\nmore sessions: run again with --cursor {next}");
        }
        let nothing = rows.is_empty() && query.is_none();
        if let Some(line) = scope
            .filter(|_| nothing)
            .and_then(|here| subfolder::sessions_line(paths, here))
        {
            println!("{line}");
        }
        if let Some(line) = scope
            .and_then(|here| overview::elsewhere_line(overview::waiting_elsewhere(paths, here)))
        {
            println!("\n{line}: rune sessions --all");
        }
    }
    Ok(ExitCode::from(EXIT_OK))
}

/// Runs `acp`.
///
/// Fails before touching the transport when the endpoint or credential is
/// missing, so a client gets a usable error rather than a connection that
/// accepts a session and then cannot run a turn.
fn run_acp(
    settings: &Settings,
    paths: &Paths,
    workspace: &Utf8Path,
    launch: &Launch,
) -> Result<ExitCode> {
    // The login an editor runs in a terminal: connect a provider, then exit so
    // the editor reconnects.
    if launch.has_flag("--login") {
        settings.require_valid_user_config()?;
        let answers = &mut connect_flow::StandardInput;
        let entry = connect_flow::choose_provider(answers)?;
        connect_flow::run(paths, settings, entry, None, answers)?;
        return Ok(ExitCode::from(EXIT_OK));
    }
    // A broken configuration or a setting the dialect cannot honour fails
    // here, before the transport, as it always has.
    settings.require_valid_user_config()?;
    provider_setup::validate_controls(settings)?;
    // Each session has the settings of its own folder, flags included, which
    // need not be the folder the editor started this process in.
    let load: editor::Load = {
        let (launch, paths) = (launch.clone(), paths.clone());
        std::sync::Arc::new(move |workspace, chosen| {
            let settings = if let Some(chosen) = chosen {
                settings_for(&launch, &paths, workspace, chosen)?
            } else {
                let mut settings =
                    load_settings(&paths, workspace, &EnvironmentOverrides::from_process())?;
                apply_flags(&launch, &paths, workspace, &mut settings)?;
                on_its_account(&launch, &paths, workspace, &mut settings, None, false)?;
                settings
            };
            settings.require_valid_user_config()?;
            Ok(settings)
        })
    };
    let usable = |settings: &Settings| {
        provider_setup::require_model(settings)?;
        provider_setup::validate_controls(settings)?;
        provider_setup::configured_endpoint(settings, paths).map(drop)
    };
    let mut input = std::io::BufReader::new(std::io::stdin());
    // With no model, endpoint or key the connection is still answered, so an
    // editor that started Rune can offer the login instead of seeing it exit. The
    // login is another process; what it saved is there for the next request.
    let mut waited = None;
    if let Err(error) = usable(settings) {
        eprintln!(
            "rune: {}; answering until a provider is connected",
            error.message()
        );
        let connected = || {
            let settings = load(workspace, None).ok()?;
            usable(&settings).ok()?;
            Some(settings)
        };
        waited = rune_acp::unconfigured::serve(
            &mut input,
            std::io::stdout(),
            error.message(),
            connected,
        )?;
        if waited.is_none() {
            return Ok(ExitCode::from(EXIT_OK));
        }
    }
    let settings = waited.as_ref().map_or(settings, |waited| &waited.with);

    let mut config = editor::configure(settings, paths, workspace, &editor::Start::Connection)?;
    config.log_file = launch.flag("--log-file").map(Utf8PathBuf::from);
    config.session_preview = Some({
        let (paths, load) = (paths.clone(), std::sync::Arc::clone(&load));
        std::sync::Arc::new(move |workspace, provider, _| {
            editor::preview(&load, &paths, workspace, provider)
        })
    });
    config.session_setup = Some({
        let paths = paths.clone();
        std::sync::Arc::new(move |workspace, provider, client| {
            editor::open(&load, &paths, workspace, provider, client)
        })
    });

    let server = std::sync::Arc::new(rune_acp::Server::new(config, std::io::stdout())?);
    // An editor that is ended ends this process with a signal.
    let _signals = shutdown::Shutdown::install(|| {
        rune_exec::session::end_all();
        std::process::exit(143);
    })?;
    if let Some(waited) = waited {
        server.take_over(&waited.handshake, waited.request);
    }
    server.run(input)?;
    Ok(ExitCode::from(EXIT_OK))
}

/// Runs `status`.
fn run_status(
    settings: &Settings,
    paths: &Paths,
    workspace: &Utf8Path,
    output: &OutputFlags,
) -> Result<ExitCode> {
    if output.json {
        let value = diagnostics::status_json(settings, paths, workspace);
        println!(
            "{}",
            serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".to_owned())
        );
    } else {
        println!("{}", version::version_line());
        println!("workspace      {workspace}");
        println!("provider       {}", settings.provider);
        println!(
            "model          {}",
            if settings.model.is_empty() {
                "none selected"
            } else {
                settings.model.as_str()
            }
        );
        println!("permissions    {}", settings.permission_mode.label());
        println!(
            "sandbox        {}",
            sandbox::status_line(settings, &sandbox::status(settings))
        );
        println!("config root    {}", paths.config_root);
        println!("state root     {}", paths.state_root);
        println!("data root      {}", paths.data_root);
    }
    Ok(ExitCode::from(EXIT_OK))
}

/// Runs `limits`.
fn run_limits(settings: &Settings, launch: &Launch, output: &OutputFlags) -> Result<ExitCode> {
    no_words(
        launch,
        "limits are set in the `[limits]` table of the user configuration",
    )?;
    if output.json {
        let value = diagnostics::limits_json(settings);
        println!(
            "{}",
            serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".to_owned())
        );
    } else {
        print!("{}", diagnostics::limits_text(settings));
    }
    Ok(ExitCode::from(EXIT_OK))
}

/// Runs `config`.
fn run_config(
    settings: &Settings,
    paths: &Paths,
    workspace: &Utf8Path,
    launch: &Launch,
    output: &OutputFlags,
) -> Result<ExitCode> {
    if let Some(action) = launch.args.first() {
        return run_config_action(action, settings, paths, workspace, launch, output);
    }
    if output.json {
        let value = diagnostics::config_json(settings);
        println!(
            "{}",
            serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".to_owned())
        );
    } else {
        print!("{}", diagnostics::config_text(settings));
    }
    Ok(ExitCode::from(EXIT_OK))
}

/// Runs `config get`, `set`, `unset`, `path` or `edit`.
fn run_config_action(
    action: &str,
    settings: &Settings,
    paths: &Paths,
    workspace: &Utf8Path,
    launch: &Launch,
    output: &OutputFlags,
) -> Result<ExitCode> {
    let argument = |index: usize, name: &str| {
        launch
            .args
            .get(index)
            .map(String::as_str)
            .ok_or_else(|| RuneError::missing_field(name))
    };
    let user = config_edit::user_file(paths);
    let unknown = |err: &RuneError| {
        report_error(err);
        Ok(ExitCode::from(config_edit::EXIT_UNKNOWN_KEY))
    };
    match action {
        "get" => match config_edit::get(settings, argument(1, "key")?, output.json) {
            Ok(()) => Ok(ExitCode::from(EXIT_OK)),
            Err(err) => unknown(&err),
        },
        "set" | "unset" => {
            let key = argument(1, "key")?;
            if let Some(provider) = config_edit::window_of(key) {
                let value = (action == "set")
                    .then(|| argument(2, "value"))
                    .transpose()?;
                let line = config_edit::set_window(&user, &provider, value)?;
                println!("{action} {line} in {user}");
                return Ok(ExitCode::from(EXIT_OK));
            }
            if !config::USER_KEYS.contains(&key) {
                return unknown(&config_edit::unknown_setting(
                    key,
                    config::USER_KEYS.iter().copied(),
                ));
            }
            let place = |provider: &_| connections::place(paths, provider);
            let beside = if action == "set" {
                let value = argument(2, "value")?;
                if key == "theme" {
                    session::check_theme(value, paths)?;
                }
                let (line, beside) = config_edit::set(&user, key, value, place)?;
                println!("set {line} in {user}");
                beside
            } else {
                let beside = config_edit::unset(&user, key, place)?;
                println!("unset {key} in {user}");
                beside
            };
            for line in beside {
                println!("{line}");
            }
            Ok(ExitCode::from(EXIT_OK))
        }
        "path" => {
            config_edit::print_path(&user, workspace, output.json);
            Ok(ExitCode::from(EXIT_OK))
        }
        "edit" => config_edit::edit(&user),
        other => Err(
            RuneError::invalid_field("config", format!("`{other}` is not a subcommand"))
                .with_hint("`rune config` alone lists everything; use get, set, unset, path, or edit for the rest"),
        ),
    }
}

/// Runs `bench`: every task under the given directory, each in a fresh copy.
fn run_bench(launch: &Launch, output: &OutputFlags) -> Result<ExitCode> {
    let root = launch.args.first().ok_or_else(|| {
        RuneError::missing_field("tasks directory")
            .with_hint("give a directory of tasks, each holding task.json and repo/")
    })?;
    let trials = match launch.flag("--trials") {
        None => 1,
        Some(raw) => raw
            .parse::<u32>()
            .ok()
            .filter(|count| (1..=bench::MAX_TRIALS).contains(count))
            .ok_or_else(|| {
                RuneError::invalid_field("--trials", format!("expected 1 to {}", bench::MAX_TRIALS))
            })?,
    };
    let only: Vec<&str> = launch
        .flag("--only")
        .map(|ids| {
            ids.split(',')
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let split = match launch.flag("--split") {
        None => bench::SplitFilter::All,
        Some(raw) => bench::SplitFilter::parse(raw)
            .ok_or_else(|| RuneError::invalid_field("--split", "expected dev, heldout or all"))?,
    };
    let mut tasks = bench::discover(Utf8Path::new(root))?;
    if !only.is_empty() {
        tasks.retain(|task| only.contains(&task.id.as_str()));
    }
    tasks.retain(|task| split.admits(&task.task));
    if tasks.is_empty() {
        return Err(RuneError::new(
            ErrorCode::NotFound,
            format!("no task under `{root}` matched"),
        )
        .with_hint("a task is a directory holding task.json and repo/"));
    }
    let binary = std::env::current_exe()
        .ok()
        .and_then(|path| Utf8PathBuf::from_path_buf(path).ok())
        .ok_or_else(|| RuneError::new(ErrorCode::Internal, "cannot locate this binary"))?;
    let jobs = match launch.flag("--jobs") {
        None => 1,
        Some(raw) => raw
            .parse::<usize>()
            .ok()
            .filter(|count| (1..=16).contains(count))
            .ok_or_else(|| RuneError::invalid_field("--jobs", "expected 1 to 16"))?,
    };
    let logs = launch.flag("--logs").map(Utf8PathBuf::from);
    let cwd = std::env::current_dir()
        .ok()
        .and_then(|path| Utf8PathBuf::from_path_buf(path).ok())
        .ok_or_else(|| RuneError::new(ErrorCode::Internal, "cannot read the working directory"))?;
    // The global flags chosen for this process apply to every run.
    let overrides = bench::overrides(&launch.globals, &cwd);

    let json = output.json;
    let runs = bench::run_all(
        &binary,
        &overrides,
        &tasks,
        trials,
        jobs,
        logs.as_deref(),
        &|run| {
            if !json {
                println!("{}", bench::row(run));
            }
        },
    )?;
    let summary = bench::summarize(&runs);
    if output.json {
        let value = serde_json::json!({ "runs": runs, "summary": summary });
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        println!("{}", bench::render_summary(&summary));
    }
    Ok(ExitCode::from(if summary.passed == summary.runs {
        EXIT_OK
    } else {
        1
    }))
}

/// Runs `prompt`, which reports the prompt source without contacting a model.
fn run_prompt(settings: &Settings, launch: &Launch, output: &OutputFlags) -> Result<ExitCode> {
    let paths = Paths::from_process();
    let override_path = paths.system_prompt_file();
    let override_text = rune_context::prompt::read_override(&paths.config_root);

    let workspace = current_workspace()?;
    let (settings, tools) = session::advertised(settings, &paths, &workspace)?;
    let settings = &settings;

    // `--show` prints the assembled instructions, which is what the model is
    // actually given: the system text plus the skill catalog and the project
    // files, with a marker wherever something was cut. Printing only the system
    // text would hide every omission, which is the thing a reader needs to see.
    if launch.has_flag("--show") {
        let compat = provider_setup::CompatSource::from_settings(settings);
        let text = live_prompt::LivePrompt::new(
            settings,
            &paths,
            &workspace,
            tools.iter().map(|tool| tool.name.clone()).collect(),
            compat.resolve(&settings.model).1.prompt_overlay,
        )
        .instructions();
        print!("{text}");
        if !text.ends_with('\n') {
            println!();
        }
        return Ok(ExitCode::from(EXIT_OK));
    }

    let tool_bytes = advertised_tool_bytes(&tools);
    let builtin_prompt = rune_context::prompt::system_prompt(settings.experiments.prompt);

    // `--tools` prints each advertised tool as one JSON line, so the schemas
    // sent with every request can be read and measured like the instructions.
    if launch.has_flag("--tools") {
        for tool in &tools {
            println!("{}", tool_line(tool));
        }
        return Ok(ExitCode::from(EXIT_OK));
    }

    if output.json {
        let value = serde_json::json!({
            "tools": tools.len(),
            "tool_bytes": tool_bytes,
            "source": if override_text.is_some() { "override" } else { "builtin" },
            "path": override_path,
            "bytes": override_text
                .as_ref()
                .map_or(builtin_prompt.len(), String::len),
            "context": settings.context,
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(ExitCode::from(EXIT_OK));
    }

    match override_text {
        Some(text) => println!(
            "system prompt  {override_path} ({} bytes, override)",
            text.len()
        ),
        None => println!(
            "system prompt  built in, {} bytes (no override at {override_path})",
            builtin_prompt.len()
        ),
    }
    println!(
        "tools          {} advertised, {tool_bytes} bytes of schema",
        tools.len()
    );
    println!(
        "context        {}",
        if settings.context {
            "enabled"
        } else {
            "disabled"
        }
    );
    Ok(ExitCode::from(EXIT_OK))
}

/// One advertised tool as a compact JSON object.
fn tool_line(tool: &rune_core::tool::ToolSpec) -> String {
    serde_json::json!({
        "name": tool.name,
        "description": tool.description,
        "input_schema": tool.input_schema,
    })
    .to_string()
}

/// Bytes the advertised tools add to a request, counted as compact JSON.
///
/// Each dialect wraps a tool slightly differently, so this counts the part they
/// share: the name, the description, and the schema.
fn advertised_tool_bytes(tools: &[rune_core::tool::ToolSpec]) -> usize {
    tools.iter().map(|tool| tool_line(tool).len()).sum()
}

/// Runs `workspace`.
fn run_workspace(
    settings: &Settings,
    paths: &Paths,
    launch: &Launch,
    output: &OutputFlags,
) -> Result<ExitCode> {
    let action = launch.args.first().map_or("list", String::as_str);
    match action {
        "list" => {
            if output.json {
                let value = serde_json::json!({
                    "directories": settings.additional_directories,
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".to_owned())
                );
            } else if settings.additional_directories.is_empty() {
                println!("no additional directories");
            } else {
                for directory in &settings.additional_directories {
                    println!("{directory}");
                }
            }
            Ok(ExitCode::from(EXIT_OK))
        }
        "add" | "remove" | "clear" => run_workspace_edit(action, launch, paths, output),
        other => Err(RuneError::invalid_field(
            "workspace",
            format!("`{other}` is not a subcommand"),
        )
        .with_hint("use list, add, remove, or clear")),
    }
}

/// Adds, removes, or clears the additional directories in the user config.
///
/// The list is written whole rather than edited in place, because a partial
/// update of a list would have to express which entry moved, and an entry is
/// identified by its path.
fn run_workspace_edit(
    action: &str,
    launch: &Launch,
    paths: &Paths,
    output: &OutputFlags,
) -> Result<ExitCode> {
    let stored = config::load(
        None,
        Some(&paths.config_file(std::env::var("RUNE_CONFIG").ok().as_deref())),
        &EnvironmentOverrides::default(),
    );
    let mut directories: Vec<String> = stored
        .additional_directories
        .iter()
        .map(ToString::to_string)
        .collect();

    match action {
        "add" => {
            let Some(raw) = launch.args.get(1) else {
                return Err(
                    RuneError::missing_field("directory").with_hint("name the directory to add")
                );
            };
            let resolved = resolve_directory(raw)?;
            if directories
                .iter()
                .any(|entry| same_directory(entry, &resolved))
            {
                // Adding what is already there is not an error; reporting it as
                // one would make a repeated command look broken.
                if !output.json {
                    println!("{resolved} is already listed");
                }
            } else {
                // Put where it sorts, and nothing else is moved: a list the
                // user ordered or commented by hand stays that way.
                let position = directories
                    .iter()
                    .position(|entry| *entry > resolved)
                    .unwrap_or(directories.len());
                directories.insert(position, resolved.clone());
                write_directories(paths, &directories)?;
                if !output.json {
                    println!("added {resolved}");
                }
            }
        }
        "remove" => {
            let Some(raw) = launch.args.get(1) else {
                return Err(
                    RuneError::missing_field("directory").with_hint("name the directory to remove")
                );
            };
            let before = directories.len();
            directories.retain(|entry| !same_directory(entry, raw));
            if directories.len() == before {
                return Err(
                    RuneError::new(ErrorCode::NotFound, format!("`{raw}` is not listed"))
                        .with_hint("run `rune workspace list` to see what is"),
                );
            }
            write_directories(paths, &directories)?;
            if !output.json {
                println!("removed {raw}");
            }
        }
        _ => {
            directories.clear();
            write_directories(paths, &directories)?;
            if !output.json {
                println!("cleared the additional directories");
            }
        }
    }

    if output.json {
        let value = serde_json::json!({ "directories": directories });
        println!("{}", serde_json::to_string_pretty(&value)?);
    }
    Ok(ExitCode::from(EXIT_OK))
}

/// Resolves a directory argument to the path that will be stored.
///
/// The result is canonical, which resolves `..` and any symbolic link. Without
/// it the same directory can be listed twice under two spellings, and a check
/// for whether a directory is already present would miss.
fn resolve_directory(raw: &str) -> Result<String> {
    let expanded = Utf8PathBuf::from(expand_tilde(raw));
    let absolute = if expanded.is_absolute() {
        expanded
    } else {
        current_workspace()?.join(expanded)
    };

    if !absolute.is_dir() {
        return Err(RuneError::new(
            ErrorCode::NotFound,
            format!("`{absolute}` is not a directory"),
        )
        .with_hint("name a directory that exists"));
    }

    let canonical = absolute.canonicalize_utf8().map_err(|err| {
        RuneError::new(
            ErrorCode::NotFound,
            format!("`{absolute}` could not be resolved: {err}"),
        )
    })?;
    Ok(rune_core::paths::display_path(canonical.as_str()))
}

/// Whether two entries name one directory. One an earlier version wrote may have
/// the long form Windows gives a resolved path.
fn same_directory(one: &str, other: &str) -> bool {
    use rune_core::paths::display_path;
    display_path(one) == display_path(other)
}

/// Expands a leading tilde to the home directory.
fn expand_tilde(raw: &str) -> String {
    let Some(rest) = raw.strip_prefix('~') else {
        return raw.to_owned();
    };
    let Some(home) = rune_core::paths::home_directory() else {
        return raw.to_owned();
    };
    format!("{home}{rest}")
}

/// Writes the additional-directory list into the user config.
fn write_directories(paths: &Paths, directories: &[String]) -> Result<()> {
    let value = if directories.is_empty() {
        None
    } else {
        Some(toml::Value::Array(
            directories
                .iter()
                .map(|entry| toml::Value::String(entry.clone()))
                .collect(),
        ))
    };
    provider_setup::save_key(paths, "additional_directories", value)
}

/// Output-related flags, resolved from either side of the command name.
#[derive(Clone, Copy, Debug)]
struct OutputFlags {
    /// Emit machine-readable output.
    json: bool,
}

/// Maps an error to a process exit code.
fn exit_code_for(err: &RuneError) -> u8 {
    match err.code() {
        ErrorCode::Cancelled => EXIT_INTERRUPTED,
        _ => EXIT_FAILURE,
    }
}

/// Prints an error to standard error.
fn report_error(err: &RuneError) {
    eprintln!("rune: {err}");
    if let Some(hint) = &err.detail().hint {
        eprintln!("hint: {hint}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_crash_hook_writes_a_private_redacted_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_owned()).expect("utf8");
        let paths = Paths::resolve(None, None, None, None, Some(root.join("state").as_str()));
        let secret = "sk-abc123def456ghi789jkl012mno345pqr";
        let path = write_crash(
            &paths,
            "interactive",
            &format!("boom with {secret} inside"),
            "src/x.rs:7",
        )
        .expect("written");
        assert_eq!(path, paths.state_root.join("last-crash.txt"));
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(text.starts_with(&version::version_line()), "{text}");
        assert!(text.contains("\ncommand interactive\n"), "{text}");
        assert!(text.contains("\nat src/x.rs:7\n"), "{text}");
        assert!(text.contains("\nbacktrace:\n"), "{text}");
        assert!(text.contains("\ntime 20"), "{text}");
        assert!(!text.contains(secret), "{text}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).expect("meta").permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn the_session_subcommands_are_dispatched_before_an_identifier_is_parsed() {
        // Without dispatch, `recover` is read as a session id and the command
        // fails with a message about identifier length.
        let launch = cli::parse(
            ["session", "recover", "sessionaaaaa"]
                .map(std::ffi::OsString::from)
                .to_vec(),
            false,
        )
        .expect("parse");
        assert_eq!(launch.args.first().map(String::as_str), Some("recover"));
    }

    #[test]
    fn recover_and_migrate_require_a_session_argument() {
        // Both must report a missing argument rather than acting on nothing.
        for sub in ["recover", "migrate"] {
            let launch = cli::parse(
                ["session", sub].map(std::ffi::OsString::from).to_vec(),
                false,
            )
            .expect("parse");
            assert_eq!(launch.args.len(), 1, "{sub} gained an argument");
        }
    }

    #[test]
    fn a_project_request_is_described_before_it_is_approved() {
        // The print must name every server command and directory, because the
        // approval is only meaningful if the user saw what it covers.
        let request = trust::ProjectRequest::new(
            vec!["postgres".to_owned()],
            vec![Utf8PathBuf::from("/opt/data")],
            0,
        );
        let lines = request.describe();
        assert!(
            lines.iter().any(|line| line.contains("postgres")),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|line| line.contains("/opt/data")),
            "{lines:?}"
        );
    }

    #[test]
    fn a_project_that_asks_for_nothing_is_trusted() {
        // Widening nothing needs no approval, so a repository with no requests
        // must not prompt.
        let request = trust::ProjectRequest::new(Vec::new(), Vec::new(), 0);
        let store = trust::TrustStore::new();
        let decision = trust::decide(&request, &store, Utf8Path::new("/w"));
        assert_eq!(decision, trust::TrustDecision::Trusted);
    }

    #[test]
    fn an_unapproved_project_is_refused_rather_than_allowed_by_default() {
        let request = trust::ProjectRequest::new(vec!["postgres".to_owned()], Vec::new(), 0);
        let store = trust::TrustStore::new();
        let decision = trust::decide(&request, &store, Utf8Path::new("/w"));
        assert!(matches!(decision, trust::TrustDecision::Untrusted { .. }));
    }

    #[test]
    fn pending_changes_are_empty_outside_a_repository() {
        // Nothing to compare against is not an error; it is nothing to review.
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let changes = pending_changes(root, &mut 0).expect("read");
        assert!(changes.trim().is_empty(), "{changes}");
    }

    #[test]
    fn pending_changes_include_a_modified_and_an_untracked_file() {
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        setup_review_git(root, &["init", "-q", "."]);
        std::fs::write(root.join("tracked.txt"), "first\n").expect("write");
        setup_review_git(root, &["add", "tracked.txt"]);
        setup_review_git(
            root,
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "-qm",
                "init",
            ],
        );

        std::fs::write(root.join("tracked.txt"), "first\nsecond\n").expect("write");
        std::fs::write(root.join("untracked.txt"), "new\n").expect("write");

        let changes = pending_changes(root, &mut 0).expect("read");
        assert!(changes.contains("+second"), "{changes}");
        assert!(changes.contains("untracked.txt"), "{changes}");
    }

    #[test]
    fn a_repository_with_no_commits_yields_no_changes() {
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        setup_review_git(root, &["init", "-q", "."]);
        // `diff HEAD` fails without a commit, and reporting failure would make
        // a fresh repository look broken.
        let changes = pending_changes(root, &mut 0).expect("read");
        assert!(changes.trim().is_empty(), "{changes}");
    }

    /// Stops a review fixture before reading changes if its Git setup failed.
    fn setup_review_git(root: &Utf8Path, arguments: &[&str]) {
        let output = std::process::Command::new("git")
            .args(arguments)
            .current_dir(root)
            .output()
            .unwrap_or_else(|err| {
                panic!("review fixture setup failed: git {arguments:?} could not run: {err}")
            });
        assert!(
            output.status.success(),
            "review fixture setup failed: git {arguments:?}\nstatus: {}\nstdout: {}\nstderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    #[cfg(unix)]
    #[test]
    fn review_fixtures_report_failed_git_setup() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().expect("stub directory");
        let git = dir.path().join("git");
        std::fs::write(
            &git,
            r#"#!/bin/sh
for argument do
    if [ "$argument" = "$RUNE_TEST_GIT_FAILURE" ]; then
        echo 'stub setup stdout'
        echo 'stub setup stderr' >&2
        exit 42
    fi
done
case "$1" in
    init|add|-c) exit 0 ;;
esac
echo 'fatal: not a git repository (stub)' >&2
exit 1
"#,
        )
        .expect("write git stub");
        std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755))
            .expect("executable git stub");

        let executable = std::env::current_exe().expect("test executable");
        for (fixture, command) in [
            ("a_repository_with_no_commits_yields_no_changes", "init"),
            (
                "pending_changes_include_a_modified_and_an_untracked_file",
                "init",
            ),
            (
                "pending_changes_include_a_modified_and_an_untracked_file",
                "add",
            ),
            (
                "pending_changes_include_a_modified_and_an_untracked_file",
                "commit",
            ),
        ] {
            // Only the child sees the stub, so concurrent tests keep their PATH.
            let output = std::process::Command::new(&executable)
                .args(["--exact", &format!("tests::{fixture}"), "--nocapture"])
                .env("PATH", dir.path())
                .env("RUNE_TEST_GIT_FAILURE", command)
                .output()
                .expect("run review fixture with failing git");
            let report = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            assert!(!output.status.success(), "{fixture} / {command}: {report}");
            for diagnostic in [
                "review fixture setup failed: git",
                &format!("\"{command}\""),
                "status: exit status: 42",
                "stdout: stub setup stdout",
                "stderr: stub setup stderr",
            ] {
                assert!(
                    report.contains(diagnostic),
                    "{fixture} / {command} missing {diagnostic:?}: {report}",
                );
            }
        }
    }

    #[test]
    fn a_tilde_is_expanded_against_the_home_directory() {
        let expanded = expand_tilde("~/work");
        assert!(expanded.ends_with("/work"), "{expanded}");
        assert!(!expanded.starts_with('~'), "{expanded}");
    }

    #[test]
    fn a_path_without_a_tilde_is_left_alone() {
        assert_eq!(expand_tilde("/tmp/x"), "/tmp/x");
        assert_eq!(expand_tilde("../x"), "../x");
    }

    #[test]
    fn resolving_a_directory_that_does_not_exist_names_the_problem() {
        let err = resolve_directory("/rune-does-not-exist-1234").expect_err("refused");
        assert_eq!(err.code(), ErrorCode::NotFound);
        assert!(err.hint().is_some());
    }

    #[test]
    fn resolving_returns_a_canonical_path() {
        // Canonical is what makes two spellings of one directory compare equal,
        // which is what keeps a list from holding it twice.
        let dir = tempfile::tempdir().expect("temp");
        let child = dir.path().join("child");
        std::fs::create_dir(&child).expect("child directory");
        let raw = child.join("..");
        let resolved = resolve_directory(raw.to_str().expect("utf8")).expect("resolved");
        assert!(Utf8PathBuf::from(&resolved).is_absolute(), "{resolved}");
        let canonical = dir.path().canonicalize().expect("canonical directory");
        assert_eq!(
            resolved,
            rune_core::paths::display_path(canonical.to_str().expect("utf8")),
            "without the prefix Windows puts before it"
        );
    }

    #[test]
    fn a_usage_period_is_recognized_by_name() {
        assert_eq!(period_from(Some("24h")).expect("24h"), Period::Last24Hours);
        assert_eq!(period_from(Some("7d")).expect("7d"), Period::Last7Days);
        assert_eq!(period_from(Some("30d")).expect("30d"), Period::Last30Days);
        assert_eq!(period_from(None).expect("default"), Period::Last24Hours);
    }

    #[test]
    fn an_unknown_usage_period_names_the_accepted_ones() {
        let err = period_from(Some("99y")).expect_err("refused");
        assert_eq!(err.code(), ErrorCode::InvalidField);
        assert_eq!(err.hint(), Some("use 24h, 7d, or 30d"));
    }

    #[test]
    fn runtime_free_commands_are_handled_without_loading() {
        for name in ["help", "version"] {
            let launch = cli::parse(vec![std::ffi::OsString::from(name)], false).expect("parse");
            assert!(
                handle_runtime_free(&launch).is_some(),
                "{name} should not load configuration"
            );
        }
    }

    #[test]
    fn other_commands_need_the_environment() {
        let launch = cli::parse(vec![std::ffi::OsString::from("doctor")], false).expect("parse");
        assert!(handle_runtime_free(&launch).is_none());
    }

    #[test]
    fn interrupt_maps_to_the_documented_exit_code() {
        let err = RuneError::new(ErrorCode::Cancelled, "stopped");
        assert_eq!(exit_code_for(&err), EXIT_INTERRUPTED);
        let other = RuneError::new(ErrorCode::Internal, "bad");
        assert_eq!(exit_code_for(&other), EXIT_FAILURE);
    }

    #[test]
    fn unimplemented_surfaces_say_so_rather_than_failing_generically() {
        let err = RuneError::new(
            ErrorCode::Unsupported,
            "the agent runtime is not available in this build",
        );
        assert_eq!(err.code(), ErrorCode::Unsupported);
        assert!(err.message().contains("agent runtime"));
    }
}

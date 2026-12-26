//! Read-only explanation of a shell command's sandbox policy.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};

use camino::Utf8Path;
use rune_core::config::{Layer, Settings};
use rune_core::error::{Result, RuneError};
use rune_exec::sandbox::{Sandbox, Support};
use rune_tools::ExecutionContext;
use serde::Serialize;

use crate::cli::Launch;

#[derive(Debug, Serialize)]
pub struct Sourced<T> {
    value: T,
    source: String,
}

#[derive(Debug, Serialize)]
pub struct PathRule {
    path: String,
    access: &'static str,
    source: String,
}

/// One writable cache directory and what added it.
#[derive(Debug, Serialize)]
pub struct CacheRule {
    path: String,
    source: String,
}

/// A cache directory entry that was not made writable, and why.
#[derive(Debug, Serialize)]
pub struct RefusedCache {
    entry: String,
    reason: &'static str,
}

/// The tool cache directories for these settings, resolved once: the
/// writable roots and the entries refused.
#[must_use]
pub fn cache_roots(
    settings: &Settings,
) -> (Vec<rune_exec::CacheRoot>, Vec<(String, &'static str)>) {
    let home = rune_core::paths::home_directory();
    // In the Windows container tools keep their packages in Rune's own folder,
    // so a mistaken command deletes nothing the user downloaded. Their own
    // caches are given only when the user lists them.
    let listed = settings.sandbox_cache_roots.as_deref();
    rune_exec::cache_roots(
        if windows_container(settings) {
            Some(listed.unwrap_or_default())
        } else {
            listed
        },
        home.as_deref(),
        &|name| std::env::var(name).ok(),
    )
}

/// The writable cache directories for these settings.
#[must_use]
pub fn cache_paths(settings: &Settings) -> Vec<camino::Utf8PathBuf> {
    cache_roots(settings)
        .0
        .into_iter()
        .map(|root| root.path)
        .collect()
}

/// Where the commands of one new session run and what they may reach.
pub fn context(settings: &Settings, workspace: &Utf8Path) -> Result<ExecutionContext> {
    let mut context = ExecutionContext::new(workspace.to_owned())
        .with_offline(settings.offline)
        .with_allow_unsandboxed(settings.allow_unsandboxed)
        .with_environment(crate::provider_setup::command_environment(settings))
        .with_network(settings.shell_network)
        .with_hosts(hosts(settings)?)
        .with_edit_checks()
        .with_cache_roots(cache_paths(settings));
    context
        .additional_roots
        .clone_from(&settings.additional_directories);
    Ok(context)
}

/// What the commands of one new session may reach without the whole network,
/// when the user named hosts. Each session gets its own.
pub fn hosts(settings: &Settings) -> Result<Option<std::sync::Arc<rune_exec::network::Hosts>>> {
    let Some(entries) = &settings.network_hosts else {
        return Ok(None);
    };
    let mut list = rune_core::hosts::HostList::default();
    for entry in entries {
        // Read once already, with a warning for one that means nothing.
        let _ = list.add(entry);
    }
    let hosts = rune_exec::network::Hosts::new(list, own_program("network_hosts")?, &|name| {
        std::env::var(name).ok()
    });
    Ok(Some(std::sync::Arc::new(hosts)))
}

/// Whether commands are held to the hosts the user named: offline mode allows
/// none, and the whole network makes a list pointless.
pub fn holds_to_hosts(settings: &Settings) -> bool {
    settings.network_hosts.is_some() && !settings.offline && !settings.shell_network
}

/// The hosts of a list, for a line of text.
pub fn listed_hosts(hosts: &[String]) -> String {
    if hosts.is_empty() {
        "hosts you allow when asked".to_owned()
    } else {
        hosts.join(", ")
    }
}

/// Says that the project's own file names a host, for the question about it.
pub fn project_asks_for(settings: &Settings, place: &str) -> &'static str {
    let mut asked = rune_core::hosts::HostList::default();
    for entry in &settings.project_network_hosts {
        let _ = asked.add(entry);
    }
    let named = rune_core::hosts::split_port(place)
        .and_then(|(host, port)| Some((rune_core::hosts::Host::parse(host)?, port?)))
        .is_some_and(|(host, port)| asked.allows(&host, port));
    if named {
        ", which this project's .rune.toml names"
    } else {
        ""
    }
}

/// This program, which a sandbox starts once more for `setting`.
fn own_program(setting: &'static str) -> Result<camino::Utf8PathBuf> {
    camino::Utf8PathBuf::from_path_buf(std::env::current_exe()?)
        .map_err(|_| RuneError::invalid_field(setting, "Rune's own path is not Unicode"))
}

/// Whether these settings put commands in the Windows container.
///
/// A value that is no sandbox counts as the container: a slip in the setting
/// must not take commands out of it.
#[must_use]
pub fn windows_container(settings: &Settings) -> bool {
    cfg!(windows) && !settings.sandbox.eq_ignore_ascii_case("auto")
}

/// Lets the choice of the Windows container overrule `allow_unsandboxed`,
/// which is for a machine without a sandbox.
pub fn apply_choice(settings: &mut Settings) {
    if windows_container(settings) {
        settings.allow_unsandboxed = false;
        let source = settings.source_of("sandbox");
        settings.sources.record("allow_unsandboxed", source);
    }
}

/// Puts the commands of this process in the Windows container, when the user
/// chose it.
pub fn choose(settings: &Settings, paths: &rune_core::paths::Paths) -> Result<()> {
    let value = settings.sandbox.as_str();
    if !["auto", "windows"]
        .iter()
        .any(|known| value.eq_ignore_ascii_case(known))
    {
        eprintln!("warning: setting `sandbox`: `{value}` is not auto or windows");
    }
    if windows_container(settings) {
        let helper = own_program("sandbox")?;
        rune_exec::sandbox::choose_windows_container(helper, paths.state_root.join("sandbox"));
    }
    Ok(())
}

/// Shown once to each user of a Windows machine whose commands run without a
/// sandbox because nobody chose one.
pub const WINDOWS_NOTICE: &str = "commands run without a sandbox on this PC; `rune config set sandbox windows` turns one on from the next start (Windows 11)";

/// The file under the state root that records the Windows notice was shown.
const WINDOWS_NOTICE_MARKER: &str = "windows-sandbox-notice";

/// Set once this process has looked for the Windows notice marker.
static WINDOWS_NOTICE_CHECKED: AtomicBool = AtomicBool::new(false);

/// The Windows notice, when this is the first command on this machine that
/// runs unsandboxed by default rather than by the user's choice. Showing it
/// creates the marker, so it is returned at most once per machine. In the
/// Windows container it is, once per process, that another shell is used.
#[must_use]
pub fn windows_notice(settings: &Settings, state_root: &Utf8Path) -> Option<&'static str> {
    if !cfg!(windows) || WINDOWS_NOTICE_CHECKED.swap(true, Ordering::Relaxed) {
        return None;
    }
    if windows_container(settings) {
        return rune_exec::sandbox::windows_container_shell_note();
    }
    windows_notice_with(settings, state_root)
}

/// The Windows notice for a session that begins: said there, it does not come in
/// between the work. Where it was said already, or a sandbox is on, nothing is.
#[must_use]
pub fn windows_notice_at_start(settings: &Settings, state_root: &Utf8Path) -> Option<&'static str> {
    if !cfg!(windows) || windows_container(settings) {
        return None;
    }
    windows_notice_with(settings, state_root)
}

/// [`windows_notice`] without the platform and once-per-process checks.
fn windows_notice_with(settings: &Settings, state_root: &Utf8Path) -> Option<&'static str> {
    if !settings.allow_unsandboxed || settings.source_of("allow_unsandboxed") != Layer::Default {
        return None;
    }
    let marker = state_root.join(WINDOWS_NOTICE_MARKER);
    if marker.exists() {
        return None;
    }
    let _ = rune_core::paths::write_private(&marker, "");
    Some(WINDOWS_NOTICE)
}

/// How commands run on this machine with these settings.
#[derive(Debug, PartialEq, Eq)]
pub struct Status {
    /// The detected backend, such as `seatbelt` or `namespaces`.
    pub backend: String,
    /// `enforced`, `partial` (commands are held, with what it leaves open
    /// stated), `off` (none works and the user allowed that) or `refused`.
    pub state: &'static str,
    /// Why commands are refused, when they are.
    pub reason: Option<String>,
}

/// Decides the sandbox status from the detected backend and the settings.
#[must_use]
pub fn status(settings: &Settings) -> Status {
    let backend = rune_exec::detect();
    let support = backend.support();
    let (state, reason) = if support.is_full() {
        ("enforced", None)
    } else if backend.holds_commands() {
        ("partial", None)
    } else if settings.allow_unsandboxed {
        ("off", None)
    } else {
        (
            "refused",
            Some(
                support
                    .reason()
                    .unwrap_or("the backend cannot enforce a sandbox")
                    .to_owned(),
            ),
        )
    };
    Status {
        backend: backend.name().to_owned(),
        state,
        reason,
    }
}

/// The `rune status` line for the sandbox.
#[must_use]
pub fn status_line(settings: &Settings, status: &Status) -> String {
    match status.state {
        "enforced" => format!("{}, enforced", status.backend),
        "partial" => format!(
            "{}, protects in part: files outside the project, not the project itself (`rune sandbox explain` lists what is left open)",
            status.backend
        ),
        "off" => format!(
            "off, commands run without a sandbox (source: {})",
            settings.source_of("allow_unsandboxed")
        ),
        _ => format!(
            "{}, refusing commands: {}",
            status.backend,
            status.reason.as_deref().unwrap_or("no reason given")
        ),
    }
}

#[derive(Debug, Serialize)]
pub struct Report {
    /// The command explained, or none when only the backend was asked about.
    command: Option<String>,
    backend: Sourced<String>,
    support: &'static str,
    enforcement: &'static str,
    reason: Option<String>,
    /// What a partial sandbox leaves open.
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    not_protected: &'static [&'static str],
    /// Why commands run in another shell than usual.
    #[serde(skip_serializing_if = "Option::is_none")]
    shell_note: Option<&'static str>,
    /// How to get a working backend on this machine, when there is a way.
    guidance: Option<String>,
    allow_unsandboxed: Sourced<bool>,
    writable_roots: Vec<PathRule>,
    temporary_roots: Vec<PathRule>,
    writable_device_paths: Vec<PathRule>,
    network: Sourced<bool>,
    effective_network: &'static str,
    /// The only hosts commands may reach, when the user named some.
    #[serde(skip_serializing_if = "Option::is_none")]
    network_hosts: Option<Sourced<Vec<String>>>,
    /// Hosts the project file asks for, which allows none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    project_network_hosts: Vec<String>,
    protected_paths: Vec<PathRule>,
    /// The only other places a command can read, when reading is limited.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    readable_roots: Vec<PathRule>,
    protections_applied: bool,
    cache_roots: Vec<CacheRule>,
    cache_roots_refused: Vec<RefusedCache>,
}

/// Builds a diagnostic report without starting the supplied command.
pub fn explain(
    settings: &Settings,
    saved_directory_source: Layer,
    launch: &Launch,
    workspace: &Utf8Path,
) -> Result<Report> {
    let skip = if launch.separator == Some(0) {
        0
    } else if launch.args.first().map(String::as_str) == Some("explain") {
        1
    } else {
        return Err(RuneError::invalid_field(
            "action",
            "expected `sandbox explain`, `sandbox explain -- <command>` or `sandbox -- <command>`",
        ));
    };
    let command = launch
        .args
        .iter()
        .skip(skip)
        .cloned()
        .collect::<Vec<_>>()
        .join(" ");
    // Without a command the backend is still asked to wrap one, so the
    // enforcement shown is what any command would get. A `--` promises a
    // command, so a blank one after it is still refused.
    let explained = launch.separator.is_some() || !command.trim().is_empty();
    let context = ExecutionContext::new(workspace.to_owned())
        .with_offline(settings.offline)
        .with_allow_unsandboxed(settings.allow_unsandboxed)
        .with_external_access(launch.has_flag("--external-access"))
        .with_network(settings.shell_network);
    let (caches, refused_caches) = cache_roots(settings);
    let mut context =
        context.with_cache_roots(caches.iter().map(|root| root.path.clone()).collect());
    context
        .additional_roots
        .clone_from(&settings.additional_directories);
    let policy = rune_tools::shell::sandbox_policy(&context);
    let prepared = rune_exec::command::prepare_shell(
        if explained { &command } else { "exit 0" },
        workspace,
        None,
        rune_exec::minimal_environment(),
    )?;
    let backend = rune_exec::detect();
    let mut report = report(
        &*backend,
        &prepared,
        &policy,
        settings,
        saved_directory_source,
        launch,
        (&caches, &refused_caches),
    )?;
    if !explained {
        report.command = None;
    }
    Ok(report)
}

/// A path the sandbox resolved, as a person writes it.
fn shown(path: &Utf8Path) -> String {
    rune_core::paths::display_path(path.as_str())
}

#[allow(clippy::too_many_arguments)]
fn report(
    backend: &dyn Sandbox,
    prepared: &rune_exec::PreparedCommand,
    policy: &rune_exec::SandboxPolicy,
    settings: &Settings,
    saved_directory_source: Layer,
    launch: &Launch,
    (caches, refused_caches): (&[rune_exec::CacheRoot], &[(String, &'static str)]),
) -> Result<Report> {
    let mut paths = backend.paths(prepared, policy)?;
    // Cache roots are reported on their own lines, with their own sources.
    paths
        .writable_roots
        .retain(|path| !caches.iter().any(|cache| shown(&cache.path) == shown(path)));
    let support = backend.support();
    let partial = backend.holds_commands() && !support.is_full();
    let held_to_hosts = holds_to_hosts(settings) && !policy.network;
    let held = if held_to_hosts {
        backend
            .holds_to_gate()
            .map_err(|reason| rune_exec::sandbox::not_held(&reason))
    } else {
        Ok(())
    };
    let wrapped = held.and_then(|()| backend.wrap(prepared, policy, settings.allow_unsandboxed));
    let (enforcement, reason) = match wrapped {
        Ok(_) if support.is_full() => ("enforced", None),
        Ok(_) if partial => ("partial", None),
        Ok(_) => ("unsandboxed", support.reason().map(str::to_owned)),
        Err(error) => ("refused", Some(error.to_string())),
    };
    let protected_paths = paths.protected_paths.iter().map(|path| PathRule {
        path: shown(path),
        access: "read_only",
        source: "sandbox PROTECTED_REPOSITORY_PATHS (paths under writable roots; Linux protects .git when hooks are absent; macOS protects absent hooks destinations)".into(),
    }).chain(paths.credential_paths.iter().map(|path| PathRule {
        path: shown(path),
        access: "hidden",
        source: "private files, private_files and Rune's own directories (existing paths)".into(),
    })).chain(paths.service_sockets.iter().map(|path| PathRule {
        path: shown(path),
        access: "hidden",
        source: "sockets of host services (sandbox_expose opens one)".into(),
    })).collect();
    let named = settings.additional_directories.len().saturating_add(1);
    let cli_start = named
        .min(paths.writable_roots.len())
        .saturating_sub(launch.add_dirs.len());
    let writable_roots = paths
        .writable_roots
        .iter()
        .enumerate()
        .map(|(index, path)| PathRule {
            path: shown(path),
            access: "writable_except_protected_paths",
            source: if index == 0 {
                "process working directory (workspace)".into()
            } else if partial && index >= named {
                "the .git folder this worktree shares with its repository".into()
            } else if index >= cli_start {
                "command_line --add-dir".into()
            } else {
                format!("{saved_directory_source} additional_directories")
            },
        })
        .collect();
    let network_source = if settings.offline {
        format!(
            "{} offline=true overrides external access",
            settings.source_of("offline")
        )
    } else if launch.has_flag("--external-access") {
        "command_line --external-access (explicit shell context grant)".into()
    } else if settings.shell_network {
        format!(
            "{} shell_network=true (--network, RUNE_NETWORK or shell_network)",
            settings.source_of("shell_network")
        )
    } else {
        "shell context default external_access=false; permission mode does not grant network access"
            .into()
    };
    let temporary_source = match backend.name() {
        "namespaces" => {
            "a private folder of the conversation (host /tmp is replaced before writable binds)"
        }
        "windows-container" => "Rune's own folder for temporary files and downloaded packages",
        _ => "seatbelt temporary_roots from TMPDIR, system temp directory and /tmp",
    };
    let guidance = rune_exec::sandbox::guidance(&support);
    Ok(Report {
        command: Some(prepared.reviewed.clone()),
        backend: Sourced {
            value: backend.name().into(),
            source: format!(
                "host detection and enforcement probe ({})",
                std::env::consts::OS
            ),
        },
        support: match support {
            Support::Full => "full",
            Support::Partial { .. } => "partial",
            Support::Unsupported { .. } => "unsupported",
        },
        enforcement,
        reason,
        not_protected: if partial {
            &rune_exec::sandbox::NOT_PROTECTED
        } else {
            &[]
        },
        shell_note: rune_exec::sandbox::windows_container_shell_note(),
        guidance,
        allow_unsandboxed: Sourced {
            value: settings.allow_unsandboxed,
            source: if windows_container(settings) {
                format!(
                    "{} sandbox, which overrules it",
                    settings.source_of("sandbox")
                )
            } else {
                format!(
                    "{} allow_unsandboxed",
                    settings.source_of("allow_unsandboxed")
                )
            },
        },
        writable_roots,
        temporary_roots: backend
            .temporary_writable_roots()
            .iter()
            .map(|path| PathRule {
                path: shown(path),
                access: "writable",
                source: temporary_source.into(),
            })
            .collect(),
        writable_device_paths: backend
            .writable_device_paths()
            .iter()
            .map(|path| PathRule {
                path: shown(path),
                access: "writable",
                source: format!("{} backend device write grants", backend.name()),
            })
            .collect(),
        network: Sourced {
            value: policy.network,
            source: network_source,
        },
        effective_network: match enforcement {
            "unsandboxed" => "unrestricted",
            "refused" => "not_run",
            _ if policy.network => "allowed",
            _ if held_to_hosts => "network_hosts",
            _ => "denied",
        },
        network_hosts: settings.network_hosts.as_ref().map(|hosts| Sourced {
            value: hosts.clone(),
            source: format!(
                "{} network_hosts{}",
                settings.source_of("network_hosts"),
                if held_to_hosts { "" } else { ", overruled" }
            ),
        }),
        project_network_hosts: settings.project_network_hosts.clone(),
        protected_paths,
        readable_roots: paths
            .readable_roots
            .iter()
            .map(|path| PathRule {
                path: shown(path),
                access: "read_only",
                source: "PATH, a toolchain variable or git's own settings".into(),
            })
            .collect(),
        protections_applied: matches!(enforcement, "enforced" | "partial"),
        cache_roots: caches
            .iter()
            .map(|cache| CacheRule {
                path: shown(&cache.path),
                source: cache.rule.clone(),
            })
            .collect(),
        cache_roots_refused: refused_caches
            .iter()
            .map(|(entry, reason)| RefusedCache {
                entry: entry.clone(),
                reason,
            })
            .collect(),
    })
}

pub fn render(report: &Report) -> String {
    let mut out = String::new();
    if let Some(command) = &report.command {
        let _ = writeln!(out, "command: {command}");
    }
    let _ = writeln!(
        out,
        "backend: {} (source: {})",
        report.backend.value, report.backend.source
    );
    let _ = writeln!(
        out,
        "support: {}; enforcement: {}",
        report.support, report.enforcement
    );
    if let Some(reason) = &report.reason {
        let _ = writeln!(out, "reason: {reason}");
    }
    if !report.not_protected.is_empty() {
        let _ = writeln!(out, "not protected:");
    }
    for open in report.not_protected {
        let _ = writeln!(out, "  {open}");
    }
    if let Some(note) = report.shell_note {
        let _ = writeln!(out, "shell: {note}");
    }
    if let Some(guidance) = &report.guidance {
        let _ = writeln!(out, "guidance: {guidance}");
    }
    if cfg!(windows) {
        let _ = writeln!(
            out,
            "job object: commands and their children are stopped together"
        );
    }
    let _ = writeln!(
        out,
        "allow_unsandboxed: {} (source: {})",
        report.allow_unsandboxed.value, report.allow_unsandboxed.source
    );
    let _ = writeln!(
        out,
        "network policy: {}; effective: {} (source: {})",
        if report.network.value {
            "allowed"
        } else {
            "denied"
        },
        report.effective_network,
        report.network.source
    );
    if let Some(hosts) = &report.network_hosts {
        let _ = writeln!(
            out,
            "network hosts: {} (source: {})",
            listed_hosts(&hosts.value),
            hosts.source
        );
    }
    if report.effective_network == "network_hosts" {
        for open in rune_exec::network::NOT_CHECKED {
            let _ = writeln!(out, "  {open}");
        }
    }
    if !report.project_network_hosts.is_empty() {
        let _ = writeln!(
            out,
            "network hosts this project asks for: {} (.rune.toml; allows nothing)",
            report.project_network_hosts.join(", ")
        );
    }
    for cache in &report.cache_roots {
        let _ = writeln!(out, "cache root: {} (source: {})", cache.path, cache.source);
    }
    for refused in &report.cache_roots_refused {
        let _ = writeln!(
            out,
            "cache root refused: {}: {}",
            refused.entry, refused.reason
        );
    }
    for (label, paths) in [
        ("writable roots", &report.writable_roots),
        ("temporary roots", &report.temporary_roots),
        ("writable device paths", &report.writable_device_paths),
        ("protected paths", &report.protected_paths),
    ] {
        let _ = writeln!(out, "{label}:");
        if paths.is_empty() {
            let _ = writeln!(out, "  none");
        }
        for path in paths {
            let _ = writeln!(
                out,
                "  {}: {} (source: {})",
                path.path, path.access, path.source
            );
        }
    }
    if !report.readable_roots.is_empty() {
        let _ = writeln!(out, "readable besides Windows itself:");
    }
    for path in &report.readable_roots {
        let _ = writeln!(
            out,
            "  {}: {} (source: {})",
            path.path, path.access, path.source
        );
    }
    let _ = writeln!(out, "protections applied: {}", report.protections_applied);
    out
}

#[cfg(test)]
mod tests {
    use rune_exec::sandbox::{LinuxSandbox, MacSandbox, NullSandbox};

    use super::*;

    #[test]
    fn the_windows_notice_is_shown_once_and_only_for_the_default() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = Utf8Path::from_path(dir.path()).expect("utf8").join("state");
        let by_default = Settings {
            allow_unsandboxed: true,
            ..Settings::default()
        };
        let mut chosen = Settings {
            allow_unsandboxed: true,
            ..Settings::default()
        };
        chosen.sources.record("allow_unsandboxed", Layer::User);
        assert_eq!(windows_notice_with(&chosen, &state), None);
        let refused = Settings {
            allow_unsandboxed: false,
            ..Settings::default()
        };
        assert_eq!(windows_notice_with(&refused, &state), None);
        assert!(!state.join(WINDOWS_NOTICE_MARKER).exists());
        assert_eq!(
            windows_notice_with(&by_default, &state),
            Some(WINDOWS_NOTICE)
        );
        let marker = state.join(WINDOWS_NOTICE_MARKER);
        assert_eq!(std::fs::read(&marker).expect("marker"), b"");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&marker)
                .expect("mode")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert_eq!(windows_notice_with(&by_default, &state), None);
    }

    #[test]
    fn the_reference_says_everything_the_windows_sandbox_leaves_open() {
        let words = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
        let reference = words(include_str!("../../../REFERENCE.md"));
        for open in rune_exec::sandbox::NOT_PROTECTED {
            assert!(
                reference.contains(&words(open)),
                "REFERENCE.md leaves out: {open}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn the_windows_sandbox_overrules_allow_unsandboxed_and_the_users_caches() {
        let mut settings = Settings {
            sandbox: "windows".to_owned(),
            allow_unsandboxed: true,
            ..Settings::default()
        };
        settings.sources.record("sandbox", Layer::User);
        apply_choice(&mut settings);
        assert!(!settings.allow_unsandboxed);
        assert_eq!(settings.source_of("allow_unsandboxed"), Layer::User);
        // No cache of the user's own unless they name it.
        assert!(cache_paths(&settings).is_empty());
        let dir = tempfile::tempdir().expect("tempdir");
        settings.sandbox_cache_roots = Some(vec![dir.path().display().to_string()]);
        assert_eq!(cache_paths(&settings).len(), 1);
        let mut other = Settings::default();
        apply_choice(&mut other);
        assert!(
            other.allow_unsandboxed,
            "nothing changes without the choice"
        );
    }

    #[test]
    fn the_status_line_names_each_state() {
        let settings = Settings::default();
        let status = |state, reason: Option<&str>| Status {
            backend: "namespaces".to_owned(),
            state,
            reason: reason.map(str::to_owned),
        };
        assert_eq!(
            status_line(&settings, &status("enforced", None)),
            "namespaces, enforced"
        );
        assert!(
            status_line(&settings, &status("partial", None)).contains("not the project itself")
        );
        assert_eq!(
            status_line(&settings, &status("off", None)),
            "off, commands run without a sandbox (source: default)"
        );
        assert_eq!(
            status_line(&settings, &status("refused", Some("bwrap is missing"))),
            "namespaces, refusing commands: bwrap is missing"
        );
    }

    #[test]
    fn a_report_distinguishes_enforcement_refusal_and_explicit_fallback() {
        let dir = tempfile::tempdir().expect("tempdir");
        let workspace = Utf8Path::from_path(dir.path()).expect("utf8");
        let prepared = rune_exec::command::prepare_shell(
            "echo fixture",
            workspace,
            None,
            rune_core::SortedMap::default(),
        )
        .expect("prepare");
        let policy = rune_exec::SandboxPolicy::new(workspace.to_owned(), vec![], false);
        let launch = crate::cli::parse(
            vec!["sandbox".into(), "explain".into(), "echo fixture".into()],
            false,
        )
        .expect("parse");
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            // Full support must use the host's backend and native path rules.
            #[cfg(target_os = "linux")]
            let backend = LinuxSandbox::with_helper("/fixture/bwrap".into());
            #[cfg(target_os = "macos")]
            let backend = MacSandbox::with_support(Support::Full);
            let report = report(
                &backend,
                &prepared,
                &policy,
                &Settings::default(),
                Layer::Default,
                &launch,
                (&[], &[]),
            )
            .expect("report");
            assert_eq!(report.enforcement, "enforced");
            assert!(report.protections_applied);
            assert_eq!(report.effective_network, "denied");
            assert!(!report.temporary_roots.is_empty());
            assert!(!report.writable_device_paths.is_empty());
        }
        let unavailable: Vec<Box<dyn Sandbox>> = vec![
            Box::new(NullSandbox),
            Box::new(LinuxSandbox::with_support(Support::Partial {
                reason: "fixture partial support".into(),
            })),
            Box::new(MacSandbox::with_support(Support::Unsupported {
                reason: "fixture missing helper".into(),
            })),
        ];
        for backend in unavailable {
            for allow_unsandboxed in [false, true] {
                let settings = Settings {
                    allow_unsandboxed,
                    ..Settings::default()
                };
                let report = report(
                    &*backend,
                    &prepared,
                    &policy,
                    &settings,
                    Layer::Default,
                    &launch,
                    (&[], &[]),
                )
                .expect("report");
                assert_eq!(
                    report.enforcement,
                    if allow_unsandboxed {
                        "unsandboxed"
                    } else {
                        "refused"
                    }
                );
                assert_eq!(
                    report.effective_network,
                    if allow_unsandboxed {
                        "unrestricted"
                    } else {
                        "not_run"
                    }
                );
                assert!(!report.protections_applied);
                assert!(report.reason.is_some());
                assert!(render(&report).contains("source:"));
            }
        }
    }
}

//! Capability restriction for command execution.
//!
//! An approved command still gets to write, so the sandbox is what keeps it
//! inside the workspace, away from the credential locations under the home
//! directory, and out of the repository files git later runs unsandboxed. Each backend turns a prepared command into the argv that actually
//! runs, and reports whether it can enforce the restriction on this host.
//!
//! The module never degrades quietly. A backend that is absent, or that cannot
//! restrict the process tree it starts, returns an error, and the only way past
//! it is an explicit `allow_unsandboxed` that a caller has to pass deliberately.
//! Running the command as written would be indistinguishable from having no
//! sandbox while looking like one.
//!
//! Backend notes:
//!
//! - macOS uses `sandbox-exec` with a generated Seatbelt profile. Apple
//!   deprecated the tool but has not removed it, and it is the only option for
//!   a non-bundled CLI, so the backend probes it by running it rather than
//!   assuming it works. The profile denies whole categories of operation and
//!   then grants the paths a command legitimately needs, so a rule for a
//!   credential path has to be narrowed by a later grant rather than by a
//!   narrower deny, because the last rule that matches decides.
//! - Linux builds a mount and network namespace through the `bwrap` helper. The
//!   helper restricts the process tree as a whole, which is the every-thread
//!   guarantee an in-process restriction would have to ask for explicitly.
//! - Windows has a process container, which the user has to choose
//!   ([`choose_windows_container`]) because it needs a recent Windows and some
//!   tools do not work in it yet. Once chosen it is the only way a command
//!   runs. Until then [`detect`] returns [`NullSandbox`], which refuses a
//!   command unless `allow_unsandboxed` is passed.

use std::fmt::Write as _;
use std::process::{Command, Output, Stdio};

use camino::{Utf8Path, Utf8PathBuf};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::paths::Paths;
use rune_core::private_files::PrivateFiles;

use crate::command::PreparedCommand;
use crate::network::Way;

/// The flag a caller passes to run a command with no sandbox.
pub const UNSANDBOXED_OVERRIDE: &str = "--allow-unsandboxed";

/// Path of the macOS sandboxing tool, as shipped with the system.
pub const SEATBELT_TOOL: &str = "/usr/bin/sandbox-exec";

/// The Linux helper that builds the namespaces.
pub const NAMESPACE_HELPER: &str = "bwrap";

/// Device a masked credential file is replaced with.
///
/// A file is masked by covering it with a node of the same kind, and the null
/// device is always present, always readable to the end of nothing, and never
/// carries anything.
const NULL_DEVICE: &str = "/dev/null";

/// Device paths the Seatbelt profile permits a command to write.
const WRITABLE_DEVICES: [&str; 4] = ["/dev/null", "/dev/stdout", "/dev/stderr", "/dev/tty"];

/// Rune's own directories at their default places under the home directory.
///
/// Hidden whole from a sandboxed command, beside the private files every other
/// part of Rune knows too. The places this process actually resolves are added,
/// so a variable that moves them widens what is hidden without narrowing it.
const RUNE_DIRECTORIES: [&str; 2] = [".config/rune", ".local/state/rune"];

/// Paths inside every repository under a writable root that stay read-only.
///
/// Git runs a repository's hooks and configured helpers outside any sandbox: a
/// hook on the next commit, a diff driver or file system monitor on the next
/// `git status`. A command able to write either would reach past the sandbox
/// the next time anyone used git in that repository.
pub const PROTECTED_REPOSITORY_PATHS: [&str; 2] = [".git/config", ".git/hooks"];

/// What the Windows container leaves open, one statement each. Everything that
/// reports that sandbox says these.
pub const NOT_PROTECTED: [&str; 8] = [
    "everything in the project, uncommitted work included, can be changed and deleted",
    "so can every folder you add, package caches included",
    "most of your registry settings can be read, with every variable saved in Windows (an API key saved with setx too)",
    "the clipboard can be read and changed",
    "installed programs, the tool folders on PATH and your git configuration can be read",
    "with the network on, every host can be reached, with the databases and servers on this machine",
    "what a command leaves in the project, such as a build script, has your full rights once you run it",
    "Rune's own file tools, hooks and MCP servers run outside it",
];

/// Profile the macOS probe runs: it denies every write and nothing else.
const PROBE_PROFILE: &str = "(version 1)(allow default)(deny file-write*)";

/// Program the macOS probe runs. It only has to start and exit.
const PROBE_PROGRAM: &str = "/usr/bin/true";

/// Program the Linux probe runs inside the namespace.
const PROBE_NAMESPACE_PROGRAM: &str = "/bin/true";

/// What a backend can enforce on this host.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Support {
    /// The backend restricts every process the command starts.
    Full,
    /// The backend runs, but part of the process tree would stay unrestricted,
    /// or it leaves more open than the others do. Nothing may rely on it as a
    /// sandbox, and a backend that cannot hold a command fails closed; one that
    /// can says so with [`Sandbox::holds_commands`].
    Partial {
        /// What cannot be restricted.
        reason: String,
    },
    /// The platform does not provide the capability.
    Unsupported {
        /// Why the capability is missing.
        reason: String,
    },
}

impl Support {
    /// Returns true when the backend can enforce the whole restriction.
    #[must_use]
    pub const fn is_full(&self) -> bool {
        matches!(self, Self::Full)
    }

    /// Returns the reason attached to a status that is not full.
    #[must_use]
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Full => None,
            Self::Partial { reason } | Self::Unsupported { reason } => Some(reason),
        }
    }
}

/// What a command is allowed to reach.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SandboxPolicy {
    /// The workspace, which is writable.
    pub workspace: Utf8PathBuf,
    /// Further directories that are writable.
    pub writable_roots: Vec<Utf8PathBuf>,
    /// Whether the command is granted network access.
    pub network: bool,
    /// The one place it can connect to when it is not, a proxy that reaches
    /// the hosts the user named.
    pub gate: Option<Way>,
    /// Tool cache directories that are writable too, such as `~/.cache`.
    ///
    /// Writable like the other roots, with credentials still masked inside
    /// them, but not searched for nested repositories: a cache is not a
    /// source tree, and walking one before every command would be slow.
    pub cache_roots: Vec<Utf8PathBuf>,
    /// Directories elsewhere that commands may read, for the backend that
    /// allows reading folder by folder. The others allow it everywhere but in
    /// the credential locations.
    pub read_roots: Vec<Utf8PathBuf>,
    /// The folder shown as `/tmp` where the machine's own is hidden. Without one a
    /// command gets an empty `/tmp` that goes with it.
    pub scratch: Option<Utf8PathBuf>,
}

impl SandboxPolicy {
    /// Builds a policy from a workspace and its extra writable roots.
    #[must_use]
    pub fn new(workspace: Utf8PathBuf, writable_roots: Vec<Utf8PathBuf>, network: bool) -> Self {
        Self {
            workspace,
            writable_roots,
            network,
            gate: None,
            cache_roots: Vec::new(),
            read_roots: Vec::new(),
            scratch: None,
        }
    }

    /// Shows this folder as `/tmp` where the machine's own is hidden.
    #[must_use]
    pub fn with_scratch(mut self, folder: Option<Utf8PathBuf>) -> Self {
        self.scratch = folder;
        self
    }

    /// Lets the command connect to this gate and to nothing else.
    #[must_use]
    pub fn with_gate(mut self, gate: Way) -> Self {
        self.gate = Some(gate);
        self
    }

    /// Adds directories commands may read but not write.
    #[must_use]
    pub fn with_read_roots(mut self, roots: Vec<Utf8PathBuf>) -> Self {
        self.read_roots = roots;
        self
    }

    /// Adds tool cache directories commands may write.
    #[must_use]
    pub fn with_cache_roots(mut self, roots: Vec<Utf8PathBuf>) -> Self {
        self.cache_roots = roots;
        self
    }

    /// Adds the cache roots that still resolve to `roots`, skipping any that
    /// vanished since they were found: a missing cache is not a reason to
    /// refuse the command.
    fn with_caches(&self, mut roots: Vec<Utf8PathBuf>) -> Vec<Utf8PathBuf> {
        for cache in &self.cache_roots {
            if let Ok(resolved) = resolve(cache, "a cache directory")
                && !roots.contains(&resolved)
            {
                roots.push(resolved);
            }
        }
        roots
    }

    /// Returns every writable path, the workspace first.
    fn writable(&self) -> impl Iterator<Item = &Utf8PathBuf> {
        std::iter::once(&self.workspace).chain(self.writable_roots.iter())
    }

    /// Resolves the same roots and exceptions used to build backend rules.
    pub fn resolved_paths(&self) -> Result<PolicyPaths> {
        self.paths_with(&existing_credential_paths(&self.workspace))
    }

    fn paths_with(&self, credentials: &[Utf8PathBuf]) -> Result<PolicyPaths> {
        let sources = self
            .writable()
            .map(|path| resolve(path, "a writable path"))
            .collect::<Result<Vec<_>>>()?;
        let protected_paths = protected_paths(&sources)?;
        let writable_roots = self.with_caches(sources);
        Ok(PolicyPaths {
            protected_paths,
            credential_paths: masked_paths(credentials, &writable_roots),
            service_sockets: service_sockets(&writable_roots),
            writable_roots,
            readable_roots: Vec::new(),
        })
    }

    /// Returns the credential locations a command under this policy has
    /// hidden, for a caller to assert against without repeating the list.
    pub fn credential_paths(&self) -> Result<Vec<Utf8PathBuf>> {
        let writable = self.with_caches(
            self.writable()
                .map(|path| resolve(path, "a writable path"))
                .collect::<Result<Vec<_>>>()?,
        );
        Ok(masked_paths(
            &existing_credential_paths(&self.workspace),
            &writable,
        ))
    }

    /// Whether a command under this policy has every credential location on
    /// this host hidden from it.
    ///
    /// One that contains a directory the command works in is left visible, and
    /// without a home directory nothing says where they are.
    #[must_use]
    pub fn hides_every_credential(&self) -> bool {
        home_directory().is_some()
            && self.credential_paths().is_ok_and(|hidden| {
                existing_credential_paths(&self.workspace)
                    .iter()
                    .all(|path| hidden.iter().any(|covered| path.starts_with(covered)))
            })
    }
}

/// Resolved paths used by both sandbox backends and policy diagnostics.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PolicyPaths {
    /// Workspace followed by any additional writable roots.
    pub writable_roots: Vec<Utf8PathBuf>,
    /// Repository paths whose writes are denied, including absent macOS hooks.
    pub protected_paths: Vec<Utf8PathBuf>,
    /// Existing credential locations masked by the backend.
    pub credential_paths: Vec<Utf8PathBuf>,
    /// The only other places a command can read, for a backend that hides
    /// everything it does not name. Empty where reading is open.
    pub readable_roots: Vec<Utf8PathBuf>,
    /// Sockets of host services covered on Linux, when the helper can.
    pub service_sockets: Vec<Utf8PathBuf>,
}

/// A way to restrict what a command can reach.
///
/// `wrap` returns the command to run instead of the prepared one, or an error
/// when the requested restriction cannot be applied. Returning the command
/// unchanged is never an implicit outcome: it requires `allow_unsandboxed`.
pub trait Sandbox {
    /// Returns the backend name, for diagnostics.
    fn name(&self) -> &'static str;

    /// Reports what this host can enforce.
    fn support(&self) -> Support;

    /// Whether a command this backend wraps runs under its restriction. A
    /// partial backend may hold one too, and says what it leaves open.
    fn holds_commands(&self) -> bool {
        self.support().is_full()
    }

    /// Whether a command with a gate reaches that and nothing else, or why
    /// not. A command that has one is refused where this fails.
    fn holds_to_gate(&self) -> std::result::Result<(), String> {
        if self.support().is_full() {
            return Ok(());
        }
        Err(self
            .support()
            .reason()
            .unwrap_or("no sandbox works here")
            .to_owned())
    }

    /// Returns what this command could reach under the policy.
    fn paths(&self, _prepared: &PreparedCommand, policy: &SandboxPolicy) -> Result<PolicyPaths> {
        policy.resolved_paths()
    }

    /// Returns writable scratch directories added by this backend.
    /// These are separate from host workspace grants.
    fn temporary_writable_roots(&self) -> Vec<Utf8PathBuf> {
        Vec::new()
    }

    /// Returns writable device paths added by this backend.
    fn writable_device_paths(&self) -> Vec<Utf8PathBuf> {
        Vec::new()
    }

    /// Wraps a Linux PTY command whose launcher creates a dedicated session.
    /// The host terminal is never inherited; backends must preserve that PTY.
    fn wrap_pty(
        &self,
        _prepared: &PreparedCommand,
        _policy: &SandboxPolicy,
        _allow_unsandboxed: bool,
    ) -> Result<PreparedCommand> {
        Err(RuneError::new(
            ErrorCode::Unsupported,
            "PTY shell mode is only supported on Linux",
        ))
    }

    /// Returns the command that runs under the restriction.
    ///
    /// The returned command keeps the working directory, the environment, and
    /// the reviewed string of the input. Only the argv changes, so a caller can
    /// still verify the route it authorized.
    fn wrap(
        &self,
        prepared: &PreparedCommand,
        policy: &SandboxPolicy,
        allow_unsandboxed: bool,
    ) -> Result<PreparedCommand>;
}

/// Returns the backend for the host.
#[must_use]
pub fn detect() -> Box<dyn Sandbox> {
    if cfg!(target_os = "macos") {
        return Box::new(MacSandbox::detect());
    }
    if cfg!(target_os = "linux") {
        return Box::new(LinuxSandbox::detect());
    }
    #[cfg(windows)]
    if windows_container_chosen() {
        return Box::new(crate::container::WindowsContainer);
    }
    Box::new(NullSandbox)
}

/// Runs every command of this process in the Windows container from now on.
///
/// `helper` is this program, which holds each command as a second process, and
/// `folder` the one contained commands keep temporary files and packages in.
/// Other systems have their own sandbox and ignore the choice.
pub fn choose_windows_container(helper: Utf8PathBuf, folder: Utf8PathBuf) {
    #[cfg(windows)]
    crate::container::choose(helper, folder);
    #[cfg(not(windows))]
    let _ = (helper, folder);
}

/// Whether commands run in the Windows container or not at all.
#[must_use]
pub fn windows_container_chosen() -> bool {
    #[cfg(windows)]
    {
        crate::container::chosen()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// What to tell the user about the shell of the Windows container, when it is
/// not the one commands would run in without it.
#[must_use]
pub fn windows_container_shell_note() -> Option<&'static str> {
    #[cfg(windows)]
    {
        crate::container::shell_note()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Cache directories under the home directory that build tools write.
pub const DEFAULT_CACHE_ROOTS: &[&str] = &[
    "~/.cache",
    "~/Library/Caches",
    "~/.cargo/registry",
    "~/.cargo/git",
    "~/.npm",
    "~/.local/share/pnpm",
    "~/Library/pnpm",
    "~/.yarn",
    "~/.bun/install/cache",
    "~/go/pkg/mod",
    "~/.gradle",
    "~/.m2",
    "~/.local/share/uv",
];

/// Variables naming a cache directory, added to the default list when set.
pub const CACHE_ROOT_VARIABLES: &[&str] = &[
    "GOCACHE",
    "GOMODCACHE",
    "npm_config_cache",
    "PIP_CACHE_DIR",
    "UV_CACHE_DIR",
];

/// Directories under home a cache root may never be, or lie inside.
const PROTECTED_HOME_DIRECTORIES: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".config",
    ".aws",
    ".cargo/bin",
    ".local/bin",
];

/// One writable cache directory and the rule that added it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheRoot {
    /// The resolved directory.
    pub path: Utf8PathBuf,
    /// What added it: `default ~/.cache`, a variable name, `CARGO_HOME`, or
    /// `sandbox_cache_roots`.
    pub rule: String,
}

/// Resolves the cache roots. `configured` replaces the default list when
/// present; an empty list allows none.
///
/// Only existing directories are kept. The second vector holds the entries
/// refused, with why: the home directory itself (its startup files live
/// there), an ancestor of it, or a protected or credential directory.
pub fn cache_roots(
    configured: Option<&[String]>,
    home: Option<&Utf8Path>,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> (Vec<CacheRoot>, Vec<(String, &'static str)>) {
    let expand = |entry: &str| -> Option<Utf8PathBuf> {
        match entry.strip_prefix("~/") {
            Some(rest) => home.map(|home| home.join(rest)),
            None if entry == "~" => home.map(Utf8Path::to_path_buf),
            None => Some(Utf8PathBuf::from(entry)),
        }
    };
    let mut candidates: Vec<(String, Utf8PathBuf, String)> = Vec::new();
    if let Some(entries) = configured {
        for entry in entries {
            if let Some(path) = expand(entry) {
                candidates.push((entry.clone(), path, "sandbox_cache_roots".to_owned()));
            }
        }
    } else {
        for &entry in DEFAULT_CACHE_ROOTS {
            if let Some(path) = expand(entry) {
                candidates.push((entry.to_owned(), path, format!("default {entry}")));
            }
        }
        for &name in CACHE_ROOT_VARIABLES {
            if let Some(value) = lookup(name).filter(|value| !value.is_empty()) {
                candidates.push((value.clone(), Utf8PathBuf::from(value), name.to_owned()));
            }
        }
        if let Some(cargo) = lookup("CARGO_HOME").filter(|value| !value.is_empty()) {
            for sub in ["registry", "git"] {
                let path = Utf8PathBuf::from(&cargo).join(sub);
                candidates.push((path.to_string(), path, "CARGO_HOME".to_owned()));
            }
        }
    }
    let home = home.and_then(|home| home.canonicalize_utf8().ok());
    let protected: Vec<Utf8PathBuf> = home.as_ref().map_or_else(Vec::new, |home| {
        PROTECTED_HOME_DIRECTORIES
            .iter()
            .map(|relative| home.join(relative))
            .chain(credential_locations(home))
            .collect()
    });
    let mut roots: Vec<CacheRoot> = Vec::new();
    let mut refused = Vec::new();
    for (entry, path, rule) in candidates {
        let Ok(resolved) = path.canonicalize_utf8() else {
            continue;
        };
        if !resolved.is_dir() {
            continue;
        }
        if home
            .as_ref()
            .is_some_and(|home| home.starts_with(&resolved))
        {
            refused.push((entry, "not the home directory itself"));
            continue;
        }
        if protected
            .iter()
            .any(|guarded| resolved.starts_with(guarded))
        {
            refused.push((entry, "a protected directory"));
            continue;
        }
        if !roots.iter().any(|root| root.path == resolved) {
            roots.push(CacheRoot {
                path: resolved,
                rule,
            });
        }
    }
    (roots, refused)
}

/// Returns true when this process appears to run inside a container.
///
/// Docker leaves `/.dockerenv`, Podman `/run/.containerenv`, and systemd-nspawn
/// and others set `container`. A container is usually its own isolation
/// boundary, which changes the advice for a refused command.
#[must_use]
pub fn in_container() -> bool {
    in_container_with(
        |path| std::path::Path::new(path).exists(),
        std::env::var("container").ok(),
    )
}

/// [`in_container`] with the file check and the variable supplied.
fn in_container_with(exists: impl Fn(&str) -> bool, variable: Option<String>) -> bool {
    exists("/.dockerenv")
        || exists("/run/.containerenv")
        || variable.is_some_and(|value| !value.is_empty())
}

/// What the namespace helper's failure output most likely means.
fn namespace_failure(helper: &str, observed: &str) -> String {
    const PERMISSION: &[&str] = &[
        "no permissions to create new namespace",
        "operation not permitted",
        "setting up uid map",
        "creating new namespace failed",
    ];
    let lower = observed.to_ascii_lowercase();
    if PERMISSION.iter().any(|marker| lower.contains(marker)) {
        let first = observed.lines().next().unwrap_or(observed).trim();
        format!("unprivileged user namespaces are unavailable here ({first})")
    } else {
        format!("`{helper}` could not build a namespace: {observed}")
    }
}

/// The file Ubuntu uses to restrict unprivileged user namespaces.
const APPARMOR_USERNS: &str = "/proc/sys/kernel/apparmor_restrict_unprivileged_userns";

/// One sentence that tells the user how to get a working backend here, when there is one.
#[must_use]
pub fn guidance(support: &Support) -> Option<String> {
    if support.is_full() {
        return None;
    }
    #[cfg(windows)]
    if windows_container_chosen() {
        return matches!(support, Support::Unsupported { .. })
            .then(|| crate::container::UNAVAILABLE_HINT.to_owned());
    }
    let linux = cfg!(target_os = "linux");
    let os_release = if linux {
        std::fs::read_to_string("/etc/os-release").unwrap_or_default()
    } else {
        String::new()
    };
    let apparmor = if linux {
        std::fs::read_to_string(APPARMOR_USERNS).ok()
    } else {
        None
    };
    guidance_with(
        std::env::consts::OS,
        support,
        &os_release,
        apparmor.as_deref(),
        linux && in_container(),
    )
}

/// [`guidance`] with the operating system and what was read from the host supplied.
fn guidance_with(
    os: &str,
    support: &Support,
    os_release: &str,
    apparmor: Option<&str>,
    container: bool,
) -> Option<String> {
    match (os, support) {
        (_, Support::Full) => None,
        ("macos", _) => Some(
            "sandbox-exec is missing or refused to start; commands need --allow-unsandboxed or allow_unsandboxed = true"
                .to_owned(),
        ),
        ("windows", _) => Some(
            "no sandbox was chosen; commands run under the permission mode only, with --allow-unsandboxed or allow_unsandboxed = true (the Windows default). Set sandbox = \"windows\" to run them in the Windows container"
                .to_owned(),
        ),
        ("linux", Support::Unsupported { .. }) => Some(format!(
            "install bubblewrap: {}",
            install_command(os_release)
        )),
        ("linux", Support::Partial { .. }) => Some(if apparmor.map(str::trim) == Some("1") {
            "Ubuntu's AppArmor blocks unprivileged user namespaces for bwrap; add the AppArmor profile in REFERENCE.md under Linux sandbox or run sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0".to_owned()
        } else if container {
            container_hint()
        } else {
            "this kernel does not allow unprivileged user namespaces; enable them or set allow_unsandboxed = true".to_owned()
        }),
        _ => None,
    }
}

/// The command that installs bubblewrap on the distribution `os-release` names.
///
/// `ID` is tried first and then each entry of `ID_LIKE`, so a derivative such as
/// `ID=pop` gets the command of the distribution it is based on.
fn install_command(os_release: &str) -> &'static str {
    let value = |key: &str| {
        os_release.lines().find_map(|line| {
            let (name, value) = line.split_once('=')?;
            (name.trim() == key).then(|| value.trim().trim_matches(['"', '\'']).to_owned())
        })
    };
    let names: Vec<String> = [value("ID"), value("ID_LIKE")]
        .into_iter()
        .flatten()
        .flat_map(|names| {
            names
                .split_whitespace()
                .map(str::to_ascii_lowercase)
                .collect::<Vec<_>>()
        })
        .collect();
    names
        .iter()
        .find_map(|name| match name.as_str() {
            "debian" | "ubuntu" => Some("sudo apt-get install bubblewrap"),
            "fedora" | "rhel" | "centos" => Some("sudo dnf install bubblewrap"),
            "arch" => Some("sudo pacman -S bubblewrap"),
            "alpine" => Some("sudo apk add bubblewrap"),
            "opensuse" | "suse" => Some("sudo zypper install bubblewrap"),
            _ => None,
        })
        .unwrap_or("install bubblewrap (the bwrap program) with your package manager")
}

/// The advice for a refused command inside a container.
fn container_hint() -> String {
    format!(
        "this looks like a container; pass {UNSANDBOXED_OVERRIDE} to run commands without Rune's sandbox"
    )
}

/// Builds the error for a restriction that cannot be applied.
fn unavailable(backend: &str, support: &Support) -> RuneError {
    with_guidance(
        unavailable_with(backend, support, in_container()),
        guidance(support),
    )
}

/// Puts the way to get a working backend first in a refusal's hint, keeping
/// the override beside it, so a host that cannot have a backend still learns
/// how to run anyway.
fn with_guidance(error: RuneError, guidance: Option<String>) -> RuneError {
    match guidance {
        Some(guidance) if guidance.contains(UNSANDBOXED_OVERRIDE) => error.with_hint(guidance),
        Some(guidance) => {
            let fallback = error.hint().map(str::to_owned).unwrap_or_default();
            error.with_hint(format!("{guidance}; or {fallback}"))
        }
        None => error,
    }
}

/// [`unavailable`] with whether this is a container supplied.
fn unavailable_with(backend: &str, support: &Support, container: bool) -> RuneError {
    let reason = support.reason().unwrap_or("the backend cannot enforce it");
    let refused = match support {
        Support::Full => "the backend reported full enforcement but produced no command",
        Support::Partial { .. } => "the backend cannot restrict every process the command starts",
        Support::Unsupported { .. } => "no usable sandbox backend is on this host",
    };
    RuneError::new(
        ErrorCode::Unsupported,
        format!("{backend} refused to run the command: {refused}: {reason}"),
    )
    .with_hint(if container {
        container_hint()
    } else {
        format!("pass {UNSANDBOXED_OVERRIDE} to run the command with no sandbox")
    })
}

/// The error for a command that nothing here can hold to the hosts the user
/// named. Running it would open every host.
#[must_use]
pub fn not_held(reason: &str) -> RuneError {
    RuneError::new(
        ErrorCode::Unsupported,
        format!("the command was not run: nothing here can hold it to network_hosts: {reason}"),
    )
    .with_hint(if cfg!(windows) && !windows_container_chosen() {
        "set sandbox = \"windows\" to run commands in the Windows container, or remove network_hosts; --network lets commands reach every host for one run"
    } else {
        "--network lets commands reach every host for one run; without network_hosts they run as before"
    })
}

/// Returns the error for a path the backend cannot express a rule about.
fn unresolved(path: &Utf8Path, what: &str) -> RuneError {
    RuneError::new(
        ErrorCode::NotFound,
        format!("{what} `{path}` does not exist or cannot be resolved"),
    )
    .with_hint("the restriction is built from resolved paths, so the path has to exist")
}

/// Resolves a path to the location the kernel sees.
///
/// On macOS a rule for `/tmp/x` does not cover `/private/tmp/x`, so an
/// unresolved path produces a profile that denies the very directory it meant to
/// allow.
fn resolve(path: &Utf8Path, what: &str) -> Result<Utf8PathBuf> {
    path.canonicalize_utf8().map_err(|_| unresolved(path, what))
}

/// Returns the home directory, resolved once.
///
/// A sandbox rule is a fact about this host, so the location is resolved at the
/// point the profile is built rather than being carried on the policy. A policy
/// that named its own home would let a caller move what is hidden.
fn home_directory() -> Option<Utf8PathBuf> {
    rune_core::paths::home_directory().filter(|path| path.is_dir())
}

/// Where credentials lie under a home directory: the private files every part
/// of Rune knows, and Rune's own directories.
fn credential_locations(home: &Utf8Path) -> Vec<Utf8PathBuf> {
    PrivateFiles::new(Some(home), &[])
        .locations(home)
        .into_iter()
        .map(|location| location.path)
        .chain(RUNE_DIRECTORIES.map(|relative| home.join(relative)))
        .collect()
}

/// Resolves the paths that exist to the location the kernel sees.
///
/// That resolution is what makes a rule match: a sandbox rule names a resolved
/// path, and a rule about the spelling a path was built from matches nothing. A
/// path that is not present is skipped, since it holds nothing to protect, and a
/// rule about it is either dead weight or, on Linux, a mount that cannot be
/// created.
fn existing(paths: impl IntoIterator<Item = Utf8PathBuf>) -> Vec<Utf8PathBuf> {
    let mut found = Vec::new();
    for path in paths {
        // A root built from an unset home is relative, and would resolve
        // against whatever directory this process happens to be in.
        if path.is_absolute()
            && let Ok(resolved) = path.canonicalize_utf8()
            && !found.contains(&resolved)
        {
            found.push(resolved);
        }
    }
    found
}

/// Returns the credential paths that exist on this host, for a command that
/// works in `workspace`: the private files, with what the user added to them,
/// and Rune's own directories where this process resolves them and at their
/// defaults.
fn existing_credential_paths(workspace: &Utf8Path) -> Vec<Utf8PathBuf> {
    let own = Paths::from_process();
    existing(
        home_directory()
            .iter()
            .flat_map(|home| credential_locations(home))
            .chain(
                PrivateFiles::current()
                    .locations(workspace)
                    .into_iter()
                    .map(|location| location.path),
            )
            .chain([own.config_root, own.state_root]),
    )
}

/// The sockets of host services a command on Linux is kept from: whoever can
/// reach one acts through the service, outside the sandbox. One in a directory
/// the command works in stays visible, as a credential there does.
#[cfg(target_os = "linux")]
fn service_sockets(writable: &[Utf8PathBuf]) -> Vec<Utf8PathBuf> {
    let user = rustix::process::getuid().as_raw();
    masked_paths(&existing(PrivateFiles::current().sockets(user)), writable)
}

#[cfg(not(target_os = "linux"))]
fn service_sockets(_writable: &[Utf8PathBuf]) -> Vec<Utf8PathBuf> {
    Vec::new()
}

/// Appends the mounts that hide each path. The mask is the same kind of node as
/// what it covers.
fn push_masks(argv: &mut Vec<String>, paths: &[Utf8PathBuf]) {
    for path in paths {
        if path.is_dir() {
            // A directory is covered by an empty filesystem, which hides
            // everything under it in one operation.
            argv.extend(["--tmpfs".to_owned(), path.to_string()]);
        } else {
            // A single file cannot take a tmpfs, because that would turn it
            // into a directory and change what the path is. It is covered by
            // the null device instead, which carries no data. Read-only, so the
            // mask cannot be replaced by a write.
            argv.extend([
                "--ro-bind".to_owned(),
                NULL_DEVICE.to_owned(),
                path.to_string(),
            ]);
        }
    }
}

/// [`existing_credential_paths`] for the Windows container: `home` is found by
/// the variables Windows sets, and `more` are places only Windows has.
#[cfg(windows)]
pub(crate) fn credential_paths_on_windows(
    workspace: &Utf8Path,
    home: Option<&Utf8Path>,
    more: &[&str],
) -> Vec<Utf8PathBuf> {
    let mut paths = existing_credential_paths(workspace);
    if let Some(home) = home {
        paths.extend(existing(credential_locations(home)));
        paths.extend(
            more.iter()
                .map(|relative| home.join(relative))
                .filter(|path| path.exists()),
        );
    }
    paths
}

/// Returns the credential paths a command under a policy has hidden.
///
/// A location that contains a writable root is left out, because covering it
/// would hide the directory the command was started to work in; a narrower
/// entry for the same secret still applies. A location inside another masked
/// directory is left out too, since the directory already hides it and a
/// second mount inside an emptied directory has nothing to cover.
pub(crate) fn masked_paths(
    credentials: &[Utf8PathBuf],
    writable: &[Utf8PathBuf],
) -> Vec<Utf8PathBuf> {
    let reachable: Vec<&Utf8PathBuf> = credentials
        .iter()
        .filter(|credential| !writable.iter().any(|root| root.starts_with(credential)))
        .collect();
    reachable
        .iter()
        .filter(|credential| {
            !reachable.iter().any(|other| {
                other != *credential && other.is_dir() && credential.starts_with(other.as_path())
            })
        })
        .map(|credential| (*credential).clone())
        .collect()
}

/// Returns the repository paths under the writable roots that stay read-only.
///
/// Existing paths are resolved the same way the roots are. On macOS, an absent
/// hooks destination is joined to its resolved `.git` parent and denied as a
/// subtree, without preventing writes to other Git metadata.
/// A `bwrap` bind of a missing path fails.
/// On Linux, an absent hooks directory is protected by binding its existing
/// `.git` parent read-only. This also denies other metadata writes until hooks
/// exist, but leaves source files writable and creates no host directories.
/// Discovery includes nested repositories and fails closed if a source
/// directory cannot be inspected. Symlinks and Git metadata are not traversed.
pub(crate) fn protected_paths(writable: &[Utf8PathBuf]) -> Result<Vec<Utf8PathBuf>> {
    let mut paths = Vec::new();
    let mut pending = writable.to_vec();
    let mut visited = std::collections::BTreeSet::new();
    while let Some(root) = pending.pop() {
        if !visited.insert(root.clone()) {
            continue;
        }
        for relative in PROTECTED_REPOSITORY_PATHS {
            let path = root.join(relative);
            let resolved = path.canonicalize_utf8().or_else(|error| {
                if cfg!(target_os = "linux") && relative == ".git/hooks" {
                    let git = root.join(".git");
                    if git.is_dir() {
                        return git.canonicalize_utf8();
                    }
                }
                if cfg!(target_os = "macos") && relative == ".git/hooks" {
                    let git = root.join(".git");
                    if git.is_dir() {
                        return git.canonicalize_utf8().map(|git| git.join("hooks"));
                    }
                }
                Err(error)
            });
            if let Ok(resolved) = resolved
                && !paths.contains(&resolved)
            {
                paths.push(resolved);
            }
        }
        // Inspect all source directories, including ignored and hidden ones.
        // Git metadata itself needs no walk. Directory symlinks do not expand
        // a writable grant: their targets are scanned through the real path
        // when it is under a writable root. Skipping them also avoids cycles.
        let inspection_error = |error: std::io::Error| {
            RuneError::new(
                ErrorCode::UnsafePath,
                format!("cannot inspect `{root}` for nested repositories: {error}"),
            )
        };
        let entries = std::fs::read_dir(&root).map_err(inspection_error)?;
        let mut directories = Vec::new();
        for entry in entries {
            let entry = entry.map_err(inspection_error)?;
            if entry.file_name() == ".git" {
                continue;
            }
            if entry.file_type().map_err(inspection_error)?.is_dir() {
                let directory = Utf8PathBuf::from_path_buf(entry.path()).map_err(|path| {
                    RuneError::new(
                        ErrorCode::UnsafePath,
                        format!(
                            "cannot inspect non-UTF-8 directory `{}` for nested repositories",
                            path.display()
                        ),
                    )
                })?;
                directories.push(directory);
            }
        }
        // Stable order keeps policy diagnostics and generated rules repeatable.
        directories.sort_unstable();
        pending.extend(directories.into_iter().rev());
    }
    Ok(paths)
}

/// Returns the temporary directories a command on macOS may write.
///
/// A compiler, `mktemp`, and most test runners write a scratch file before
/// anything else, so refusing it fails the command before it does any work.
/// Linux gives a command a private `/tmp` instead, which is why only the
/// Seatbelt profile names these.
fn temporary_roots() -> Vec<Utf8PathBuf> {
    let mut roots: Vec<Utf8PathBuf> = Vec::new();
    // `temp_dir` is named as well as `TMPDIR`: with the variable unset, a
    // program asks the system for its per-user directory under /var/folders,
    // which is where a compiler's scratch files land regardless.
    let candidates = [
        std::env::var("TMPDIR").ok(),
        std::env::temp_dir().to_str().map(str::to_owned),
        Some(String::from("/tmp")),
    ];
    for candidate in candidates.into_iter().flatten() {
        if candidate.is_empty() {
            continue;
        }
        if let Ok(resolved) = Utf8Path::new(&candidate).canonicalize_utf8()
            && resolved.is_dir()
            && !roots.contains(&resolved)
        {
            roots.push(resolved);
        }
    }
    roots
}

/// Returns the Seatbelt rule that covers a resolved path.
///
/// A file is named literally, where a subpath rule would also cover a directory
/// that happened to share its name. An absent protected directory needs a
/// subpath rule so both its creation and future contents are covered.
fn rule_for(resolved: &Utf8Path) -> &'static str {
    if resolved.is_dir() || !resolved.exists() {
        "subpath"
    } else {
        "literal"
    }
}

/// Returns a path as a Seatbelt rule operand.
fn operand(path: &Utf8Path) -> Result<String> {
    Ok(format!("({} {})", rule_for(path), quote(path)?))
}

/// Quotes a path for a Seatbelt profile.
fn quote(path: &Utf8Path) -> Result<String> {
    for bad in ['"', '\\', '\n'] {
        if path.as_str().contains(bad) {
            return Err(RuneError::invalid_field(
                "path",
                format!("`{path}` holds a character a sandbox profile cannot carry"),
            )
            .with_hint("use a workspace path without a quote, a backslash, or a newline"));
        }
    }
    Ok(format!("\"{}\"", path.as_str()))
}

/// Returns the first line of a probe's diagnostic output.
fn observed(output: &Output) -> String {
    let text = String::from_utf8_lossy(&output.stderr);
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("no diagnostic was written");
    format!("{}: {line}", output.status)
}

/// A backend for a platform that has neither capability.
#[derive(Clone, Copy, Debug)]
pub struct NullSandbox;

impl Sandbox for NullSandbox {
    fn name(&self) -> &'static str {
        "null"
    }

    fn support(&self) -> Support {
        Support::Unsupported {
            reason: if cfg!(windows) {
                "windows commands have no sandbox until `sandbox` chooses one".to_owned()
            } else {
                format!("{} has no supported sandbox backend", std::env::consts::OS)
            },
        }
    }

    fn wrap(
        &self,
        prepared: &PreparedCommand,
        policy: &SandboxPolicy,
        allow_unsandboxed: bool,
    ) -> Result<PreparedCommand> {
        if policy.gate.is_some() {
            return Err(not_held("commands have no sandbox"));
        }
        if allow_unsandboxed {
            return Ok(prepared.clone());
        }
        Err(unavailable(self.name(), &self.support()))
    }
}

/// The macOS Seatbelt backend.
#[derive(Clone, Debug)]
pub struct MacSandbox {
    support: Support,
    tool: Utf8PathBuf,
}

impl MacSandbox {
    /// Probes the host by running the tool against a deny-every-write profile.
    ///
    /// The tool is deprecated by Apple, so its presence proves nothing: only an
    /// executed probe says whether this host still enforces the profile.
    #[must_use]
    pub fn detect() -> Self {
        Self {
            support: probe_seatbelt(),
            tool: Utf8PathBuf::from(SEATBELT_TOOL),
        }
    }

    /// Builds a backend with a known probe result.
    #[must_use]
    pub fn with_support(support: Support) -> Self {
        Self {
            support,
            tool: Utf8PathBuf::from(SEATBELT_TOOL),
        }
    }

    /// Returns the generated profile for a policy.
    ///
    /// The profile denies every write and then re-allows the workspace and each
    /// writable root, so an action is granted deliberately rather than being
    /// permitted because no rule mentioned it. Reads are open except for the
    /// credential locations under the home directory, which are denied. Network
    /// is denied unless the policy grants it.
    ///
    /// Two details of the rule language decide the shape of this profile, both
    /// measured against `sandbox-exec` on macOS rather than assumed:
    ///
    /// - A rule matches the path the kernel evaluates, so every path is
    ///   canonicalized before it is named. A rule about the unresolved spelling
    ///   of a path matches nothing, which on macOS is the difference between
    ///   `/tmp/x` and `/private/tmp/x`.
    /// - The last rule that matches decides, so the credential deny is emitted
    ///   after the grant for the readable roots. Otherwise a workspace that
    ///   contains a credential path, which is the case when the home directory
    ///   itself is the workspace, would re-grant the very path that was denied.
    pub fn profile(policy: &SandboxPolicy) -> Result<String> {
        Self::profile_with(policy, &existing_credential_paths(&policy.workspace))
    }

    /// Returns the generated profile for a policy and an explicit credential
    /// list.
    ///
    /// The credential paths are an input rather than resolved inside, so a test
    /// can build a profile over a fixture home without moving this process's own
    /// home directory.
    fn profile_with(policy: &SandboxPolicy, credentials: &[Utf8PathBuf]) -> Result<String> {
        let paths = policy.paths_with(credentials)?;
        let writable = &paths.writable_roots;
        let mut profile = String::new();
        let _ = writeln!(profile, "(version 1)");
        let _ = writeln!(profile, "(allow default)");
        let _ = writeln!(profile, "(deny file-write*)");
        for resolved in writable.iter().chain(temporary_roots().iter()) {
            let _ = writeln!(profile, "(allow file-write* {})", operand(resolved)?);
        }
        // Redirection to these is not a way to change the machine, and denying
        // them breaks almost every command that prints.
        for device in WRITABLE_DEVICES {
            let _ = writeln!(profile, "(allow file-write* (literal \"{device}\"))");
        }
        // After the grants, so the deny is the rule that decides for these.
        for protected in &paths.protected_paths {
            let _ = writeln!(profile, "(deny file-write* {})", operand(protected)?);
        }
        // Reading stays open everywhere else, so a command still reads its own
        // libraries and the files it was pointed at. The roots it works in are
        // named before the deny below, never after it: Seatbelt applies the last
        // matching rule, so a grant emitted after a deny would reopen it, which
        // is what happens when the home directory itself is the workspace.
        //
        // The readable roots and the writable ones are the same paths, so the
        // loop is shared.
        for resolved in writable {
            let _ = writeln!(profile, "(allow file-read* {})", operand(resolved)?);
        }
        // Writes are denied as well as reads. When the home directory is the
        // workspace, a credential location sits under a writable grant, and a
        // command could otherwise add a key to `authorized_keys` or a
        // `ProxyCommand` to the SSH configuration without reading either.
        for credential in &paths.credential_paths {
            let _ = writeln!(profile, "(deny file-read* {})", operand(credential)?);
            let _ = writeln!(profile, "(deny file-write* {})", operand(credential)?);
        }
        if !policy.network {
            let _ = writeln!(profile, "(deny network*)");
            if let Some(gate) = &policy.gate {
                let _ = writeln!(
                    profile,
                    "(allow network-outbound (remote ip \"localhost:{}\"))",
                    gate.port
                );
            }
        }
        Ok(profile)
    }
}

impl Sandbox for MacSandbox {
    fn writable_device_paths(&self) -> Vec<Utf8PathBuf> {
        WRITABLE_DEVICES
            .into_iter()
            .map(Utf8PathBuf::from)
            .collect()
    }

    fn temporary_writable_roots(&self) -> Vec<Utf8PathBuf> {
        temporary_roots()
    }

    fn name(&self) -> &'static str {
        "seatbelt"
    }

    fn support(&self) -> Support {
        self.support.clone()
    }

    fn wrap(
        &self,
        prepared: &PreparedCommand,
        policy: &SandboxPolicy,
        allow_unsandboxed: bool,
    ) -> Result<PreparedCommand> {
        if !self.support.is_full() {
            if let Some(reason) = self.support.reason().filter(|_| policy.gate.is_some()) {
                return Err(not_held(reason));
            }
            if allow_unsandboxed {
                return Ok(prepared.clone());
            }
            return Err(unavailable(self.name(), &self.support));
        }
        let profile = Self::profile(policy)?;
        let mut argv = Vec::with_capacity(prepared.argv.len().saturating_add(3));
        argv.push(self.tool.as_str().to_owned());
        argv.push(String::from("-p"));
        argv.push(profile);
        argv.extend(prepared.argv.iter().cloned());
        Ok(PreparedCommand {
            argv,
            ..prepared.clone()
        })
    }
}

/// Runs the Seatbelt tool once to see whether this host still enforces it.
fn probe_seatbelt() -> Support {
    let tool = Utf8Path::new(SEATBELT_TOOL);
    if !tool.is_file() {
        return Support::Unsupported {
            reason: format!(
                "{SEATBELT_TOOL} is not installed on {}",
                std::env::consts::OS
            ),
        };
    }
    match Command::new(SEATBELT_TOOL)
        .args(["-p", PROBE_PROFILE, PROBE_PROGRAM])
        .stdin(Stdio::null())
        .output()
    {
        Ok(output) if output.status.success() => Support::Full,
        Ok(output) => Support::Unsupported {
            reason: format!(
                "`{SEATBELT_TOOL}` did not enforce a deny-every-write profile: {}",
                observed(&output)
            ),
        },
        Err(err) => Support::Unsupported {
            reason: format!("`{SEATBELT_TOOL}` could not be run: {err}"),
        },
    }
}

/// The Linux namespace backend.
#[derive(Clone, Debug)]
pub struct LinuxSandbox {
    support: Support,
    helper: Option<Utf8PathBuf>,
    /// Whether the helper can cover the sockets of host services. One before
    /// 0.5 cannot mount over anything but a plain file.
    hides_sockets: bool,
}

impl LinuxSandbox {
    /// Probes the host for the namespace helper.
    #[must_use]
    pub fn detect() -> Self {
        let helper = find_on_path(NAMESPACE_HELPER);
        let mut masks = Vec::new();
        push_masks(&mut masks, &service_sockets(&[]));
        let mut support = probe_namespaces(helper.as_deref(), &masks);
        let hides_sockets = support.is_full();
        if !hides_sockets && !masks.is_empty() {
            support = probe_namespaces(helper.as_deref(), &[]);
        }
        Self {
            support,
            helper,
            hides_sockets,
        }
    }

    /// Builds a backend with a known probe result.
    #[must_use]
    pub fn with_support(support: Support) -> Self {
        Self {
            support,
            helper: None,
            hides_sockets: true,
        }
    }

    /// Builds a backend that reports full support and runs the given helper.
    ///
    /// Used by tests to exercise the argv a full-enforcement host would produce
    /// without depending on the helper being installed, since the wrapping is
    /// what is under test rather than whether this machine has the helper.
    #[must_use]
    pub fn with_helper(helper: Utf8PathBuf) -> Self {
        Self {
            support: Support::Full,
            helper: Some(helper),
            hides_sockets: true,
        }
    }

    /// Returns the argv for a policy.
    fn argv(
        helper: &Utf8Path,
        prepared: &PreparedCommand,
        policy: &SandboxPolicy,
        hides_sockets: bool,
    ) -> Result<Vec<String>> {
        let mut argv = vec![
            helper.as_str().to_owned(),
            // The namespaces are torn down with the process, so a command that
            // is killed leaves no restricted state behind.
            String::from("--die-with-parent"),
            // A new session detaches the command from the caller's terminal, so
            // it cannot drive it.
            String::from("--new-session"),
            String::from("--unshare-pid"),
        ];
        if !policy.network {
            argv.push(String::from("--unshare-net"));
        }
        argv.extend([
            String::from("--ro-bind"),
            String::from("/"),
            String::from("/"),
            String::from("--dev-bind"),
            String::from("/dev"),
            String::from("/dev"),
            String::from("--proc"),
            String::from("/proc"),
        ]);
        // The host's temporary directory is deliberately not carried over: it
        // holds what other programs of the user left there.
        match &policy.scratch {
            Some(folder) => argv.extend(["--bind".to_owned(), folder.to_string()]),
            None => argv.push(String::from("--tmpfs")),
        }
        argv.push(String::from("/tmp"));
        let paths = policy.resolved_paths()?;
        // Everything outside the temporary directory can be read already.
        for root in &policy.read_roots {
            if let Ok(resolved) = resolve(root, "a readable directory")
                && resolved.starts_with("/tmp")
            {
                argv.push(String::from("--ro-bind"));
                argv.push(resolved.as_str().to_owned());
                argv.push(resolved.into_string());
            }
        }
        let writable = &paths.writable_roots;
        for resolved in writable {
            argv.push(String::from("--bind"));
            argv.push(resolved.as_str().to_owned());
            argv.push(resolved.as_str().to_owned());
        }
        // Bound again read-only after the writable binds, so the later mount is
        // the one a command sees at these paths.
        for protected in &paths.protected_paths {
            argv.push(String::from("--ro-bind"));
            argv.push(protected.as_str().to_owned());
            argv.push(protected.as_str().to_owned());
        }
        // The credential locations are covered last, so the mask is the rule
        // that applies to a path a writable bind would otherwise expose, which
        // is the case when the home directory is itself the workspace.
        push_masks(&mut argv, &paths.credential_paths);
        if hides_sockets {
            push_masks(&mut argv, &paths.service_sockets);
        }
        let mut inside = Vec::new();
        if let Some(gate) = policy.gate.as_ref().filter(|_| !policy.network) {
            let Some(socket) = &gate.socket else {
                return Err(not_held("its gate has no socket"));
            };
            // The folder of the socket is in the host's own `/tmp`, which is
            // hidden above, so only these two are there. Last, so that nothing
            // covers them again.
            let program = socket.with_file_name("rune");
            for (from, to) in [(&gate.program, &program), (socket, socket)] {
                argv.extend(["--ro-bind".to_owned(), from.to_string(), to.to_string()]);
            }
            inside = Way::step(&program, socket);
        }
        argv.push(String::from("--"));
        argv.extend(inside);
        argv.extend(prepared.argv.iter().cloned());
        Ok(argv)
    }
}

impl Sandbox for LinuxSandbox {
    fn writable_device_paths(&self) -> Vec<Utf8PathBuf> {
        vec![Utf8PathBuf::from("/dev")]
    }

    fn temporary_writable_roots(&self) -> Vec<Utf8PathBuf> {
        vec![Utf8PathBuf::from("/tmp")]
    }

    fn name(&self) -> &'static str {
        "namespaces"
    }

    fn support(&self) -> Support {
        self.support.clone()
    }

    fn wrap_pty(
        &self,
        prepared: &PreparedCommand,
        policy: &SandboxPolicy,
        allow_unsandboxed: bool,
    ) -> Result<PreparedCommand> {
        let mut wrapped = self.wrap(prepared, policy, allow_unsandboxed)?;
        if self.support.is_full() {
            // The launcher already detached from Rune's terminal and assigned
            // a dedicated PTY. A second setsid would discard its controlling
            // terminal. Remove only our helper flag, before the argv separator.
            if let Some(index) = wrapped
                .argv
                .iter()
                .take_while(|arg| *arg != "--")
                .position(|arg| arg == "--new-session")
            {
                wrapped.argv.remove(index);
            }
        }
        Ok(wrapped)
    }

    fn wrap(
        &self,
        prepared: &PreparedCommand,
        policy: &SandboxPolicy,
        allow_unsandboxed: bool,
    ) -> Result<PreparedCommand> {
        if !self.support.is_full() {
            if let Some(reason) = self.support.reason().filter(|_| policy.gate.is_some()) {
                return Err(not_held(reason));
            }
            if allow_unsandboxed {
                return Ok(prepared.clone());
            }
            return Err(unavailable(self.name(), &self.support));
        }
        // The helper found at detection is the only one run: looking it up
        // again here could find a different program than the one probed.
        let Some(helper) = self.helper.clone() else {
            return Err(unavailable(self.name(), &self.support));
        };
        Ok(PreparedCommand {
            argv: Self::argv(&helper, prepared, policy, self.hides_sockets)?,
            ..prepared.clone()
        })
    }
}

/// Looks a program up, such as the sandbox helper, refusing any copy a
/// repository could supply.
///
/// The helper runs outside the sandbox it builds, so a program named `bwrap`
/// in the workspace would run with the user's full authority the moment a
/// command is wrapped. Only absolute `PATH` directories outside the current
/// directory are searched: a relative entry such as `.` names whatever
/// directory Rune runs in. The rest of `PATH` is the user's own, so it
/// decides as it does in their shell.
pub(crate) fn find_on_path(program: &str) -> Option<Utf8PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let cwd = std::env::current_dir().ok();
    let home = rune_core::paths::home_directory();
    let guarded = cwd
        .as_deref()
        .filter(|cwd| guards_path(cwd, home.as_deref().map(Utf8Path::as_std_path)));
    find_helper(program, &path, guarded)
}

/// Whether `PATH` entries under `cwd` are refused. The filesystem root and the
/// home directory or any directory above it hold the user's own tools, not a
/// repository's, and refusing everything under them would refuse every helper.
fn guards_path(cwd: &std::path::Path, home: Option<&std::path::Path>) -> bool {
    cwd.parent().is_some() && home.is_none_or(|home| !home.starts_with(cwd))
}

/// [`find_on_path`] with the search path and current directory given.
fn find_helper(
    program: &str,
    path: &std::ffi::OsStr,
    cwd: Option<&std::path::Path>,
) -> Option<Utf8PathBuf> {
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .filter(|dir| cwd.is_none_or(|cwd| !dir.starts_with(cwd)))
        .find_map(|dir| {
            let candidate = Utf8PathBuf::from_path_buf(dir.join(program)).ok()?;
            candidate.is_file().then_some(candidate)
        })
}

/// Reports what the namespace helper can do on this host.
///
/// A helper that is installed but cannot build a namespace has to be told apart
/// from an absent one: the command would still run, with whatever restriction
/// the host happened to allow.
fn probe_namespaces(helper: Option<&Utf8Path>, masks: &[String]) -> Support {
    let Some(helper) = helper else {
        return Support::Unsupported {
            reason: "the bubblewrap helper (bwrap) is not installed".to_owned(),
        };
    };
    match Command::new(helper.as_str())
        .args(["--ro-bind", "/", "/", "--proc", "/proc"])
        .args(masks)
        .arg(PROBE_NAMESPACE_PROGRAM)
        .stdin(Stdio::null())
        .output()
    {
        Ok(output) if output.status.success() => Support::Full,
        Ok(output) => Support::Partial {
            reason: namespace_failure(helper.as_str(), &observed(&output)),
        },
        Err(err) => Support::Unsupported {
            reason: format!("`{helper}` could not be run: {err}"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_helper_in_the_workspace_or_a_relative_directory_is_never_found() {
        let dir = tempfile::tempdir().expect("tempdir");
        let workspace = dir.path().join("work");
        let elsewhere = dir.path().join("tools");
        for place in [&workspace, &elsewhere] {
            std::fs::create_dir_all(place.join("bin")).expect("dir");
            std::fs::write(place.join("bin").join("fake-helper"), "#!/bin/sh\n").expect("helper");
        }
        // A relative entry and one inside the workspace are both skipped.
        let path = std::env::join_paths([
            std::path::PathBuf::from("bin"),
            workspace.join("bin"),
            elsewhere.join("bin"),
        ])
        .expect("path");
        let found = find_helper("fake-helper", &path, Some(&workspace)).expect("found");
        assert_eq!(
            found.as_std_path(),
            elsewhere.join("bin").join("fake-helper")
        );
        // With only workspace copies on offer, nothing is found.
        let only_workspace = std::env::join_paths([workspace.join("bin")]).expect("path");
        assert!(find_helper("fake-helper", &only_workspace, Some(&workspace)).is_none());
    }

    #[test]
    fn running_from_the_root_or_above_home_still_finds_the_helper() {
        let home = std::path::Path::new("/home/dev");
        assert!(!guards_path(std::path::Path::new("/"), Some(home)));
        assert!(!guards_path(std::path::Path::new("/home"), Some(home)));
        assert!(!guards_path(home, Some(home)));
        assert!(guards_path(&home.join("project"), Some(home)));
        assert!(guards_path(std::path::Path::new("/srv/repo"), Some(home)));
        assert!(guards_path(std::path::Path::new("/srv/repo"), None));
    }
    use std::collections::BTreeMap;

    /// A temporary home with the given directories created under it.
    fn home_with(relative: &[&str]) -> (TempDir, Utf8PathBuf) {
        let (dir, home) = tempdir();
        for path in relative {
            std::fs::create_dir_all(home.join(path)).expect("fixture directory");
        }
        let home = home.canonicalize_utf8().expect("canonical home");
        (dir, home)
    }

    /// Every credential location, relative to the home directory.
    fn credential_names() -> Vec<&'static str> {
        use rune_core::private_files::{HOME_DIRECTORIES, HOME_FILES};
        [HOME_DIRECTORIES, HOME_FILES, &RUNE_DIRECTORIES].concat()
    }

    fn no_variables(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn cache_roots_default_list_keeps_existing_directories() {
        let (_dir, home) = home_with(&[".cache", ".npm"]);
        let (roots, refused) = cache_roots(None, Some(&home), &no_variables);
        let found: Vec<(&Utf8Path, &str)> = roots
            .iter()
            .map(|root| (root.path.as_path(), root.rule.as_str()))
            .collect();
        assert_eq!(
            found,
            [
                (home.join(".cache").as_path(), "default ~/.cache"),
                (home.join(".npm").as_path(), "default ~/.npm"),
            ]
        );
        assert!(refused.is_empty());
    }

    #[test]
    fn cache_roots_from_variables_and_cargo_home() {
        let (_dir, home) = home_with(&["gocache", "cargo/registry", "cargo/git"]);
        let gocache = home.join("gocache").to_string();
        let cargo = home.join("cargo").to_string();
        let lookup = move |name: &str| match name {
            "GOCACHE" => Some(gocache.clone()),
            "CARGO_HOME" => Some(cargo.clone()),
            _ => None,
        };
        let (roots, _) = cache_roots(None, Some(&home), &lookup);
        let rules: Vec<&str> = roots.iter().map(|root| root.rule.as_str()).collect();
        assert_eq!(rules, ["GOCACHE", "CARGO_HOME", "CARGO_HOME"]);
        assert_eq!(roots[1].path, home.join("cargo/registry"));
    }

    #[test]
    fn configured_cache_roots_replace_the_defaults() {
        let (_dir, home) = home_with(&[".cache", "mine"]);
        let configured = vec!["~/mine".to_owned()];
        let (roots, _) = cache_roots(Some(&configured), Some(&home), &no_variables);
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].path, home.join("mine"));
        assert_eq!(roots[0].rule, "sandbox_cache_roots");
    }

    #[test]
    fn cache_roots_never_include_credential_paths() {
        // Every entry exists, as a directory, so only the protection refuses it.
        let names = credential_names();
        let directories: Vec<&str> = names
            .iter()
            .copied()
            .chain([".ssh/keys", ".config/rune/cache", ".cache"])
            .collect();
        let (_dir, home) = home_with(&directories);
        let configured: Vec<String> = names
            .iter()
            .map(|path| format!("~/{path}"))
            .chain(["~/.ssh/keys".to_owned(), "~/.config/rune/cache".to_owned()])
            .collect();
        let variables =
            |name: &str| (name == "UV_CACHE_DIR").then(|| home.join(".aws").to_string());
        let (roots, _) = cache_roots(Some(&configured), Some(&home), &no_variables);
        assert!(roots.is_empty(), "{roots:?}");
        let (defaults, _) = cache_roots(None, Some(&home), &variables);
        assert!(
            defaults.iter().all(|root| !names
                .iter()
                .any(|path| root.path.starts_with(home.join(path)))),
            "{defaults:?}"
        );
    }

    #[test]
    fn an_empty_cache_root_list_allows_none() {
        let (_dir, home) = home_with(&[".cache"]);
        let (roots, refused) = cache_roots(Some(&[]), Some(&home), &no_variables);
        assert!(roots.is_empty() && refused.is_empty());
    }

    #[test]
    fn home_and_protected_directories_are_refused() {
        let (_dir, home) = home_with(&[
            ".cache",
            ".ssh",
            ".cargo/bin",
            ".cargo/registry",
            ".config/gcloud",
        ]);
        let configured: Vec<String> = [
            "~",
            "~/.ssh",
            "~/.cargo/bin",
            "~/.config/gcloud",
            "~/.cargo/registry",
            "~/missing",
        ]
        .map(str::to_owned)
        .to_vec();
        let (roots, refused) = cache_roots(Some(&configured), Some(&home), &no_variables);
        assert_eq!(
            roots
                .iter()
                .map(|root| root.path.clone())
                .collect::<Vec<_>>(),
            [home.join(".cargo/registry")]
        );
        assert_eq!(
            refused,
            [
                ("~".to_owned(), "not the home directory itself"),
                ("~/.ssh".to_owned(), "a protected directory"),
                ("~/.cargo/bin".to_owned(), "a protected directory"),
                ("~/.config/gcloud".to_owned(), "a protected directory"),
            ]
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn cache_roots_are_writable_in_the_seatbelt_profile() {
        let (_dir, dir) = tempdir();
        let cache = dir.join("cache");
        std::fs::create_dir(&cache).expect("cache");
        let workspace = dir.join("workspace");
        std::fs::create_dir(&workspace).expect("workspace");
        let policy = SandboxPolicy::new(workspace, Vec::new(), false)
            .with_cache_roots(vec![cache.clone(), dir.join("vanished")]);
        let profile = MacSandbox::profile(&policy).expect("profile");
        let resolved = cache.canonicalize_utf8().expect("canonical cache");
        assert!(
            profile.contains(&format!("(allow file-write* (subpath \"{resolved}\"))")),
            "{profile}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn seatbelt_profile_escapes_quotes_in_paths() {
        let (_dir, dir) = tempdir();
        // A quote would end the operand early and let the rest of the path
        // become profile text, so a profile is refused rather than written.
        let quoted = dir.join("work\") (allow file-write* (subpath \"/");
        std::fs::create_dir(&quoted).expect("quoted workspace");
        let policy = SandboxPolicy::new(quoted, Vec::new(), false);
        let error = MacSandbox::profile(&policy).expect_err("refused");
        assert!(
            error
                .message()
                .contains("holds a character a sandbox profile cannot carry"),
            "{error}"
        );
        // A parenthesis stays inside the quoted operand.
        let parens = dir.join("work (copy))");
        std::fs::create_dir(&parens).expect("workspace");
        let profile = MacSandbox::profile(&SandboxPolicy::new(parens.clone(), Vec::new(), false))
            .expect("profile");
        let resolved = parens.canonicalize_utf8().expect("canonical");
        assert!(
            profile.contains(&format!("(subpath \"{resolved}\")")),
            "{profile}"
        );
        assert!(!profile.contains("(subpath \"/\")"), "{profile}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cache_roots_are_bound_writable_in_the_linux_argv() {
        let (_dir, dir) = tempdir();
        let cache = dir.join("cache");
        std::fs::create_dir(&cache).expect("cache");
        let workspace = dir.join("workspace");
        std::fs::create_dir(&workspace).expect("workspace");
        let sandbox = LinuxSandbox::with_helper(Utf8PathBuf::from("/usr/bin/bwrap"));
        let policy = SandboxPolicy::new(workspace.clone(), Vec::new(), false)
            .with_cache_roots(vec![cache.clone()]);
        let prepared = prepare("true", &workspace, None, environment()).expect("prepare");
        let wrapped = sandbox.wrap(&prepared, &policy, false).expect("wrap");
        let resolved = cache
            .canonicalize_utf8()
            .expect("canonical cache")
            .to_string();
        assert!(
            wrapped.argv.windows(3).any(|window| window[0] == "--bind"
                && window[1] == resolved
                && window[2] == resolved),
            "{:?}",
            wrapped.argv
        );
    }

    #[test]
    fn container_markers_are_detected() {
        let only = |marker: &'static str| move |path: &str| path == marker;
        assert!(in_container_with(only("/.dockerenv"), None));
        assert!(in_container_with(only("/run/.containerenv"), None));
        assert!(in_container_with(|_| false, Some("podman".to_owned())));
        assert!(!in_container_with(|_| false, Some(String::new())));
        assert!(!in_container_with(|_| false, None));
    }

    #[test]
    fn a_namespace_permission_failure_is_named() {
        let message = "exit status: 1: bwrap: No permissions to create new namespace, likely because the kernel does not allow non-privileged user namespaces";
        let reason = namespace_failure("/usr/bin/bwrap", message);
        assert!(
            reason.starts_with("unprivileged user namespaces are unavailable here ("),
            "{reason}"
        );
        assert!(
            reason.contains("No permissions to create new namespace"),
            "{reason}"
        );
        let other = namespace_failure("/usr/bin/bwrap", "exit status: 1: bwrap: something else");
        assert!(
            other.starts_with("`/usr/bin/bwrap` could not build a namespace"),
            "{other}"
        );
    }

    #[test]
    fn the_container_hint_replaces_the_default_hint() {
        let support = Support::Unsupported {
            reason: "the bubblewrap helper (bwrap) is not installed".to_owned(),
        };
        let container = unavailable_with("namespaces", &support, true);
        assert_eq!(
            container.hint(),
            Some(
                "this looks like a container; pass --allow-unsandboxed to run commands without Rune's sandbox"
            )
        );
        assert!(
            container.message().contains("bwrap) is not installed"),
            "{container}"
        );
        let host = unavailable_with("namespaces", &support, false);
        assert_eq!(
            host.hint(),
            Some("pass --allow-unsandboxed to run the command with no sandbox")
        );
    }

    #[test]
    fn install_command_follows_os_release() {
        for (os_release, expected) in [
            (
                "ID=pop\nID_LIKE=\"ubuntu debian\"\n",
                "sudo apt-get install bubblewrap",
            ),
            (
                "ID=\"rocky\"\nID_LIKE=\"rhel centos fedora\"\n",
                "sudo dnf install bubblewrap",
            ),
            ("ID=arch\n", "sudo pacman -S bubblewrap"),
            ("ID=alpine\nVERSION_ID=3.20.0\n", "sudo apk add bubblewrap"),
            (
                "ID=\"opensuse-tumbleweed\"\nID_LIKE=\"opensuse suse\"\n",
                "sudo zypper install bubblewrap",
            ),
            (
                "ID=nixos\n",
                "install bubblewrap (the bwrap program) with your package manager",
            ),
        ] {
            assert_eq!(install_command(os_release), expected, "{os_release}");
        }
        let missing = Support::Unsupported {
            reason: "the bubblewrap helper (bwrap) is not installed".to_owned(),
        };
        assert_eq!(
            guidance_with("linux", &missing, "ID=debian\n", None, false).as_deref(),
            Some("install bubblewrap: sudo apt-get install bubblewrap")
        );
        assert_eq!(
            guidance_with("linux", &Support::Full, "", None, false),
            None
        );
    }

    #[test]
    fn apparmor_restriction_gets_its_own_guidance() {
        let refused = Support::Partial {
            reason: "unprivileged user namespaces are unavailable here (fixture)".to_owned(),
        };
        let blocked =
            guidance_with("linux", &refused, "ID=ubuntu\n", Some("1\n"), false).expect("guidance");
        assert_eq!(
            blocked,
            "Ubuntu's AppArmor blocks unprivileged user namespaces for bwrap; add the AppArmor profile in REFERENCE.md under Linux sandbox or run sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0"
        );
        assert_eq!(
            guidance_with("linux", &refused, "ID=ubuntu\n", Some("0\n"), false).as_deref(),
            Some(
                "this kernel does not allow unprivileged user namespaces; enable them or set allow_unsandboxed = true"
            )
        );
        assert_eq!(
            guidance_with("linux", &refused, "", None, true).as_deref(),
            Some(
                "this looks like a container; pass --allow-unsandboxed to run commands without Rune's sandbox"
            )
        );
        let mac = Support::Unsupported {
            reason: "fixture".to_owned(),
        };
        assert_eq!(
            guidance_with("macos", &mac, "", None, false).as_deref(),
            Some(
                "sandbox-exec is missing or refused to start; commands need --allow-unsandboxed or allow_unsandboxed = true"
            )
        );
    }

    #[test]
    fn windows_guidance_names_the_permission_mode() {
        let support = NullSandbox.support();
        let guidance = guidance_with("windows", &support, "", None, false).expect("guidance");
        assert_eq!(
            guidance,
            "no sandbox was chosen; commands run under the permission mode only, with --allow-unsandboxed or allow_unsandboxed = true (the Windows default). Set sandbox = \"windows\" to run them in the Windows container"
        );
        #[cfg(windows)]
        {
            let error = NullSandbox
                .wrap(
                    &crate::command::prepare_shell(
                        "echo fixture",
                        Utf8Path::new("."),
                        None,
                        BTreeMap::new(),
                    )
                    .expect("prepare"),
                    &SandboxPolicy::new(Utf8PathBuf::from("."), vec![], false),
                    false,
                )
                .expect_err("refused without allow_unsandboxed");
            assert_eq!(error.hint(), Some(guidance.as_str()));
        }
    }

    use tempfile::TempDir;

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    use std::time::Duration;

    use crate::command::prepare;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    use crate::command::run;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    use crate::command::verify_unchanged;

    /// Returns a condition that never cancels.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn never() -> bool {
        false
    }

    /// Returns a temporary workspace and the guard that owns it.
    fn tempdir() -> (TempDir, Utf8PathBuf) {
        let dir = TempDir::new().expect("temporary directory");
        let path = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("a UTF-8 path");
        (dir, path)
    }

    /// Returns the parent `PATH`, the only variable the tests pass on.
    fn environment() -> BTreeMap<String, String> {
        let mut environment = BTreeMap::new();
        let path = std::env::var("PATH").unwrap_or_else(|_| String::from("/usr/bin:/bin"));
        environment.insert(String::from("PATH"), path);
        environment
    }

    /// Returns a directory outside the temporary roots a command may write,
    /// under the build's own output directory.
    #[cfg(target_os = "macos")]
    fn outside_temporary_roots() -> (TempDir, Utf8PathBuf) {
        let parent = Utf8Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/sandbox-tests");
        std::fs::create_dir_all(&parent).expect("test parent");
        let dir = tempfile::tempdir_in(&parent).expect("tempdir");
        let path = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
            .expect("utf8")
            .canonicalize_utf8()
            .expect("resolved");
        (dir, path)
    }

    /// Returns a policy over one workspace.
    fn policy(workspace: &Utf8Path) -> SandboxPolicy {
        SandboxPolicy::new(workspace.to_owned(), Vec::new(), false)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pty_wrapping_preserves_namespaces_without_detaching_the_terminal() {
        let dir = tempfile::tempdir().expect("workspace");
        let cwd = Utf8PathBuf::from_path_buf(dir.path().to_owned()).expect("UTF-8");
        let prepared = crate::prepare_shell("echo --new-session", &cwd, None, BTreeMap::new())
            .expect("prepare");
        let policy = SandboxPolicy::new(cwd, Vec::new(), false);
        let sandbox = LinuxSandbox::with_helper(Utf8PathBuf::from("/fixture/bwrap"));
        let normal = sandbox.wrap(&prepared, &policy, false).expect("wrap");
        let pty = sandbox
            .wrap_pty(&prepared, &policy, false)
            .expect("PTY wrap");
        let mut expected = normal.argv;
        let index = expected
            .iter()
            .position(|arg| arg == "--new-session")
            .expect("session flag");
        expected.remove(index);
        assert_eq!(pty.argv, expected);
        assert!(pty.argv.iter().any(|arg| arg == "--unshare-pid"));
        assert!(pty.argv.iter().any(|arg| arg == "--unshare-net"));
        assert_eq!(pty.reviewed, prepared.reviewed);
    }

    /// Shared discovery uses native paths; each rule builder is checked on its OS.
    fn reported_paths_fixture() -> (TempDir, SandboxPolicy, Vec<Utf8PathBuf>, PolicyPaths) {
        let (guard, root) = tempdir();
        let workspace = root.join("workspace");
        let extra = root.join("extra");
        let credentials = root.join("credentials");
        for directory in [&workspace, &extra, &credentials] {
            std::fs::create_dir_all(directory.join(".git/hooks")).expect("fixture directories");
            std::fs::write(directory.join(".git/config"), "[core]\n").expect("git config");
        }
        let policy = SandboxPolicy::new(workspace, vec![extra], false);
        let credentials = vec![credentials.canonicalize_utf8().expect("resolved")];
        let paths = policy.paths_with(&credentials).expect("paths");
        (guard, policy, credentials, paths)
    }

    #[test]
    fn reported_paths_include_every_root_repository_and_credential() {
        let (_guard, _policy, credentials, paths) = reported_paths_fixture();
        assert_eq!(paths.writable_roots.len(), 2);
        assert_eq!(paths.protected_paths.len(), 4);
        assert_eq!(paths.credential_paths, credentials);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn reported_paths_match_the_seatbelt_profile() {
        let (_guard, policy, credentials, paths) = reported_paths_fixture();
        let profile = MacSandbox::profile_with(&policy, &credentials).expect("profile");
        for path in &paths.writable_roots {
            assert!(profile.contains(&format!(
                "(allow file-write* {})",
                operand(path).expect("operand")
            )));
        }
        for path in &paths.protected_paths {
            assert!(profile.contains(&format!(
                "(deny file-write* {})",
                operand(path).expect("operand")
            )));
        }
        for path in &paths.credential_paths {
            assert!(profile.contains(&format!(
                "(deny file-read* {})",
                operand(path).expect("operand")
            )));
            assert!(profile.contains(&format!(
                "(deny file-write* {})",
                operand(path).expect("operand")
            )));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reported_paths_match_the_linux_argv() {
        let (_guard, policy, _credentials, _paths) = reported_paths_fixture();
        let prepared =
            prepare("echo fixture", &policy.workspace, None, environment()).expect("prepare");
        let argv = LinuxSandbox::argv(Utf8Path::new("/fixture/bwrap"), &prepared, &policy, true)
            .expect("argv");
        let host_paths = policy.resolved_paths().expect("host paths");
        for path in &host_paths.writable_roots {
            assert!(
                argv.windows(3)
                    .any(|args| args == ["--bind", path.as_str(), path.as_str()])
            );
        }
        for path in &host_paths.protected_paths {
            assert!(
                argv.windows(3)
                    .any(|args| args == ["--ro-bind", path.as_str(), path.as_str()])
            );
        }
        for path in &host_paths.credential_paths {
            assert!(
                argv.windows(2)
                    .any(|args| args == ["--tmpfs", path.as_str()])
                    || argv
                        .windows(3)
                        .any(|args| args == ["--ro-bind", NULL_DEVICE, path.as_str()])
            );
        }
    }

    #[test]
    fn only_full_support_is_full() {
        assert!(Support::Full.is_full());
        assert!(
            !Support::Partial {
                reason: String::from("half")
            }
            .is_full()
        );
        assert!(
            !Support::Unsupported {
                reason: String::from("none")
            }
            .is_full()
        );
        assert_eq!(
            Support::Partial {
                reason: String::from("half")
            }
            .reason(),
            Some("half")
        );
        assert_eq!(Support::Full.reason(), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_full_backend_produces_the_wrapped_argv() {
        let (_dir, dir) = tempdir();
        let sandbox = MacSandbox::with_support(Support::Full);
        let prepared = prepare("echo hello", dir.as_path(), None, environment()).expect("prepare");
        let wrapped = sandbox
            .wrap(&prepared, &policy(dir.as_path()), false)
            .expect("wrap");
        assert_eq!(wrapped.argv[0], SEATBELT_TOOL);
        assert_eq!(wrapped.argv[1], "-p");
        assert!(wrapped.argv[2].contains("(deny file-write*)"));
        assert!(wrapped.argv[2].contains("(deny network*)"));
        assert_eq!(&wrapped.argv[3..], prepared.argv.as_slice());
        assert_eq!(wrapped.reviewed, prepared.reviewed);
        assert_eq!(wrapped.cwd, prepared.cwd);
        assert_eq!(wrapped.environment, prepared.environment);
        assert!(verify_unchanged(&prepared).is_ok());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_profile_grants_writes_under_each_writable_path_and_nowhere_else() {
        let (_dir, dir) = tempdir();
        let extra = dir.join("extra");
        std::fs::create_dir(&extra).expect("extra root");
        let workspace = dir.as_path();
        let policy = SandboxPolicy::new(workspace.to_owned(), vec![extra.clone()], true);
        let profile = MacSandbox::profile(&policy).expect("profile");
        let resolved = std::fs::canonicalize(workspace)
            .expect("canonical workspace")
            .to_string_lossy()
            .into_owned();
        let resolved_extra = std::fs::canonicalize(&extra)
            .expect("canonical root")
            .to_string_lossy()
            .into_owned();
        assert!(
            profile.contains(&format!("(allow file-write* (subpath \"{resolved}\"))")),
            "{profile}"
        );
        assert!(
            profile.contains(&format!(
                "(allow file-write* (subpath \"{resolved_extra}\"))"
            )),
            "{profile}"
        );
        assert!(!profile.contains("(deny network*)"), "{profile}");
    }

    #[test]
    fn a_backend_without_full_support_fails_closed() {
        let (_dir, dir) = tempdir();
        let prepared = prepare("echo hello", dir.as_path(), None, environment()).expect("prepare");
        let backends: Vec<(&str, Box<dyn Sandbox>)> = vec![
            (
                "seatbelt-partial",
                Box::new(MacSandbox::with_support(Support::Partial {
                    reason: String::from("the host refuses the profile"),
                })),
            ),
            (
                "namespaces-unsupported",
                Box::new(LinuxSandbox::with_support(Support::Unsupported {
                    reason: String::from("no helper"),
                })),
            ),
            ("null", Box::new(NullSandbox)),
        ];
        for (name, sandbox) in backends {
            let policy = policy(dir.as_path());
            let error = sandbox
                .wrap(&prepared, &policy, false)
                .expect_err("a backend that cannot enforce");
            assert_eq!(error.code(), ErrorCode::Unsupported, "{name}: {error}");
            // The remedy is carried as a hint rather than folded into the
            // message, so a caller that prints them on separate lines shows it
            // once.
            assert!(
                error
                    .hint()
                    .is_some_and(|h| h.contains(UNSANDBOXED_OVERRIDE)),
                "the refusal does not name the override: {error}"
            );
            assert_eq!(
                sandbox
                    .wrap(&prepared, &policy, true)
                    .expect("the override"),
                prepared,
                "{name} changed the command under the override"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_full_backend_refuses_a_policy_it_cannot_express() {
        let (_dir, dir) = tempdir();
        let prepared = prepare("echo hello", dir.as_path(), None, environment()).expect("prepare");
        let missing = SandboxPolicy::new(Utf8PathBuf::from("/rune-exec/absent"), Vec::new(), false);
        let error = MacSandbox::with_support(Support::Full)
            .wrap(&prepared, &missing, false)
            .expect_err("an unresolvable workspace");
        assert_eq!(error.code(), ErrorCode::NotFound);
        assert!(error.to_string().contains("rune-exec/absent"), "{error}");
    }

    #[test]
    fn guidance_keeps_the_override_in_the_hint() {
        let refusal =
            || unavailable_with("bwrap", &Support::Unsupported { reason: "x".into() }, false);
        let combined = with_guidance(refusal(), Some("sudo apt-get install bubblewrap".into()));
        assert_eq!(
            combined.hint(),
            Some(
                "sudo apt-get install bubblewrap; or pass --allow-unsandboxed to run the command \
                 with no sandbox"
            )
        );
        let named = with_guidance(refusal(), Some("pass --allow-unsandboxed here".into()));
        assert_eq!(named.hint(), Some("pass --allow-unsandboxed here"));
        let plain = with_guidance(refusal(), None);
        assert!(
            plain
                .hint()
                .is_some_and(|hint| hint.contains(UNSANDBOXED_OVERRIDE))
        );
    }

    #[test]
    fn the_null_backend_refuses_and_names_the_override() {
        let (_dir, dir) = tempdir();
        let prepared = prepare("echo hello", dir.as_path(), None, environment()).expect("prepare");
        let error = NullSandbox
            .wrap(&prepared, &policy(dir.as_path()), false)
            .expect_err("no backend");
        assert_eq!(error.code(), ErrorCode::Unsupported);
        assert!(
            error
                .hint()
                .is_some_and(|h| h.contains(UNSANDBOXED_OVERRIDE)),
            "{error}"
        );
        assert!(error.to_string().contains(std::env::consts::OS), "{error}");
        assert_eq!(
            NullSandbox
                .wrap(&prepared, &policy(dir.as_path()), true)
                .expect("override"),
            prepared
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_linux_argv_keeps_the_route_and_carries_the_restriction() {
        let (_dir, dir) = tempdir();
        let helper = Utf8PathBuf::from("/usr/bin/bwrap");
        let sandbox = LinuxSandbox::with_helper(helper.clone());
        let policy = SandboxPolicy::new(dir.as_path().to_owned(), Vec::new(), false);
        let prepared =
            prepare("echo hello | cat", dir.as_path(), None, environment()).expect("prepare");
        let wrapped = sandbox.wrap(&prepared, &policy, false).expect("wrap");
        assert_eq!(wrapped.argv[0], helper.as_str());
        assert!(wrapped.argv.contains(&String::from("--die-with-parent")));
        assert!(wrapped.argv.contains(&String::from("--unshare-pid")));
        assert!(
            wrapped.argv.contains(&String::from("--unshare-net")),
            "network was not restricted: {:?}",
            wrapped.argv
        );
        let separator = wrapped
            .argv
            .iter()
            .position(|argument| argument == "--")
            .expect("a command separator");
        assert_eq!(
            &wrapped.argv[separator.saturating_add(1)..],
            prepared.argv.as_slice(),
            "the wrapped argv changed the command it wraps"
        );
        let bind = wrapped
            .argv
            .iter()
            .position(|argument| argument == "--bind")
            .expect("a writable bind");
        assert_eq!(
            wrapped.argv[bind.saturating_add(1)],
            wrapped.argv[bind.saturating_add(2)],
            "the writable bind is not a pair"
        );
        let (host_shell, _) = crate::command::shell();
        assert!(wrapped.argv.contains(&host_shell), "{:?}", wrapped.argv);
        assert!(verify_unchanged(&prepared).is_ok());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_linux_argv_grants_network_only_when_the_policy_does() {
        let (_dir, dir) = tempdir();
        let sandbox = LinuxSandbox::with_helper(Utf8PathBuf::from("/usr/bin/bwrap"));
        let prepared = prepare("echo hello", dir.as_path(), None, environment()).expect("prepare");
        let granted = SandboxPolicy::new(dir.as_path().to_owned(), Vec::new(), true);
        let wrapped = sandbox.wrap(&prepared, &granted, false).expect("wrap");
        assert!(!wrapped.argv.contains(&String::from("--unshare-net")));
    }

    #[test]
    fn what_cannot_hold_a_command_to_its_gate_refuses_it() {
        let (_dir, dir) = tempdir();
        let prepared = prepare("echo hello", dir.as_path(), None, environment()).expect("prepare");
        let policy = policy(dir.as_path()).with_gate(Way::through(4711));
        let half = || Support::Partial {
            reason: "half of it".to_owned(),
        };
        let backends: [Box<dyn Sandbox>; 3] = [
            Box::new(NullSandbox),
            Box::new(LinuxSandbox::with_support(half())),
            Box::new(MacSandbox::with_support(half())),
        ];
        for backend in backends {
            assert!(backend.holds_to_gate().is_err(), "{}", backend.name());
            // Running it freely would open every host.
            for allow_unsandboxed in [false, true] {
                let error = backend
                    .wrap(&prepared, &policy, allow_unsandboxed)
                    .expect_err("refused");
                assert!(error.message().contains("network_hosts"), "{error}");
                assert!(error.hint().is_some_and(|hint| hint.contains("--network")));
            }
        }
    }

    // The text only: whether the system follows it is seen where it runs.
    #[cfg(unix)]
    #[test]
    fn the_seatbelt_profile_leaves_a_gate_as_the_only_way_out() {
        let (_dir, dir) = tempdir();
        let profile = |policy: &SandboxPolicy| MacSandbox::profile(policy).expect("profile");
        let gate = policy(dir.as_path()).with_gate(Way::through(4711));
        let text = profile(&gate);
        let about_network: Vec<&str> = text
            .lines()
            .filter(|line| line.contains("network"))
            .collect();
        // The last rule that matches decides.
        assert_eq!(
            about_network,
            [
                "(deny network*)",
                "(allow network-outbound (remote ip \"localhost:4711\"))"
            ]
        );
        let open = SandboxPolicy {
            network: true,
            ..gate
        };
        assert!(!profile(&open).contains("network"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_linux_argv_keeps_its_own_network_and_puts_the_gate_in_it() {
        let (_dir, dir) = tempdir();
        let sandbox = LinuxSandbox::with_helper(Utf8PathBuf::from("/usr/bin/bwrap"));
        let prepared = prepare("echo hello", dir.as_path(), None, environment()).expect("prepare");
        let hosts = crate::network::Hosts::new(
            rune_core::hosts::HostList::default(),
            "/fixture/rune".into(),
            &|_| None,
        );
        let gate = crate::network::Gate::open(
            &std::sync::Arc::new(hosts),
            rune_core::hosts::HostList::default(),
        )
        .expect("a gate");
        let policy = policy(dir.as_path()).with_gate(gate.way().clone());
        let argv = sandbox.wrap(&prepared, &policy, false).expect("wrap").argv;
        assert!(argv.contains(&"--unshare-net".to_owned()));
        let separator = argv.iter().position(|arg| arg == "--").expect("separator");
        let socket = gate.way().socket.clone().expect("a socket");
        let program = socket.with_file_name("rune");
        assert_eq!(
            argv[separator.saturating_sub(6)..separator],
            [
                "--ro-bind",
                "/fixture/rune",
                program.as_str(),
                "--ro-bind",
                socket.as_str(),
                socket.as_str()
            ]
        );
        let inside = &argv[separator.saturating_add(1)..];
        assert_eq!(
            inside[..4],
            [program.as_str(), "__relay", "run", socket.as_str()]
        );
        assert_eq!(inside[4..], prepared.argv);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_full_backend_without_a_helper_refuses() {
        let (_dir, dir) = tempdir();
        let sandbox = LinuxSandbox::with_support(Support::Full);
        let prepared = prepare("echo hello", dir.as_path(), None, environment()).expect("prepare");
        // The helper is looked up on PATH, which the parent process here has
        // without the helper, so this either refuses or wraps. It must never
        // return the command as written.
        match sandbox.wrap(&prepared, &policy(dir.as_path()), false) {
            Ok(wrapped) => assert_ne!(wrapped, prepared, "an unstripped command was returned"),
            Err(error) => assert_eq!(error.code(), ErrorCode::Unsupported),
        }
    }

    #[test]
    fn an_absent_namespace_helper_is_reported_by_name() {
        let support = probe_namespaces(None, &[]);
        assert!(!support.is_full());
        assert!(
            support
                .reason()
                .is_some_and(|reason| reason.contains(NAMESPACE_HELPER)),
            "{support:?}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_detected_support_matches_what_the_host_does() {
        let sandbox = MacSandbox::detect();
        let (_dir, dir) = tempdir();
        let prepared =
            prepare("echo sandboxed", dir.as_path(), None, environment()).expect("prepare");
        match sandbox.support() {
            Support::Full => {
                let wrapped = sandbox
                    .wrap(&prepared, &policy(dir.as_path()), false)
                    .expect("a full backend wraps");
                let outcome = run(&wrapped, Duration::from_secs(20), &never).expect("run");
                assert_eq!(outcome.exit, crate::command::Exit::Code(0), "{outcome:?}");
                assert!(outcome.stdout.contains("sandboxed"), "{outcome:?}");
            }
            other => assert!(
                other.reason().is_some_and(|reason| !reason.is_empty()),
                "a non-full result has to say what was observed: {other:?}"
            ),
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_full_seatbelt_backend_denies_a_write_outside_the_workspace() {
        let sandbox = MacSandbox::detect();
        if !sandbox.support().is_full() {
            return;
        }
        let (_dir, dir) = tempdir();
        // Not under the temporary directory, which a command may write.
        let (_outside, outside) = outside_temporary_roots();
        let outside_file = outside.join("escaped.txt");
        let command = format!("/bin/sh -c 'echo escaped > {outside_file}'");
        let prepared = prepare(&command, dir.as_path(), None, environment()).expect("prepare");
        let wrapped = sandbox
            .wrap(&prepared, &policy(dir.as_path()), false)
            .expect("wrap");
        let outcome = run(&wrapped, Duration::from_secs(20), &never).expect("run");
        assert!(
            !outcome.exit.is_success(),
            "a write outside the workspace succeeded: {outcome:?}"
        );
        assert!(
            !outside_file.exists(),
            "the sandboxed command wrote outside the workspace"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_sandboxed_command_can_still_write_inside_the_workspace() {
        // Without this, a backend that denied every write would pass the test
        // above. The pair is what shows the restriction is scoped rather than
        // blanket.
        let sandbox = MacSandbox::detect();
        if !sandbox.support().is_full() {
            return;
        }
        let (_dir, dir) = tempdir();
        let inside = dir.join("written.txt");
        let command = format!("/bin/sh -c 'echo kept > {inside}'");
        let prepared = prepare(&command, dir.as_path(), None, environment()).expect("prepare");
        let wrapped = sandbox
            .wrap(&prepared, &policy(dir.as_path()), false)
            .expect("wrap");
        let outcome = run(&wrapped, Duration::from_secs(20), &never).expect("run");
        assert!(
            outcome.exit.is_success(),
            "a write inside the workspace was refused: {outcome:?}"
        );
        assert!(
            inside.exists(),
            "the sandboxed command did not write inside the workspace"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_sandboxed_command_still_reads_a_path_it_may_read() {
        let sandbox = MacSandbox::detect();
        if !sandbox.support().is_full() {
            return;
        }
        let (_dir, dir) = tempdir();
        let readable = dir.join("input.txt");
        std::fs::write(&readable, "contents").expect("write");
        let command = format!("/bin/cat {readable}");
        let prepared = prepare(&command, dir.as_path(), None, environment()).expect("prepare");
        let wrapped = sandbox
            .wrap(&prepared, &policy(dir.as_path()), false)
            .expect("wrap");
        let outcome = run(&wrapped, Duration::from_secs(20), &never).expect("run");
        assert!(
            outcome.exit.is_success(),
            "reading a permitted path was refused: {outcome:?}"
        );
        assert!(
            outcome.stdout.contains("contents"),
            "the read produced nothing: {outcome:?}"
        );
    }

    /// Returns a home fixture holding one readable path at each credential
    /// location, so a profile can be built over a real directory tree.
    ///
    /// An entry with no separator is made a directory and one with a separator a
    /// file, which exercises both the subpath and the literal rule without the
    /// test restating which credential is which. The exact kinds are not what is
    /// under test; the rule that is emitted for each is.
    #[cfg(target_os = "macos")]
    fn credential_home() -> (TempDir, Utf8PathBuf) {
        let (dir, home) = tempdir();
        for relative in credential_names() {
            let path = home.join(relative);
            if let Some((parent, _)) = relative.rsplit_once('/') {
                std::fs::create_dir_all(home.join(parent)).expect("credential parent");
                std::fs::write(&path, "credential").expect("credential file");
            } else {
                std::fs::create_dir(&path).expect("credential directory");
                std::fs::write(path.join("id_rsa"), "credential").expect("credential file");
            }
        }
        (dir, home)
    }

    /// Returns a profile over a fixture home rather than this process's own.
    #[cfg(target_os = "macos")]
    fn profile_for(home: &Utf8Path, workspace: &Utf8Path) -> String {
        MacSandbox::profile_with(&policy(workspace), &existing(credential_locations(home)))
            .expect("profile")
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_profile_denies_reads_of_the_credential_locations() {
        let (_home_guard, home) = credential_home();
        let (_workspace_guard, workspace) = tempdir();
        let credentials = existing(credential_locations(&home));
        assert_eq!(
            credentials.len(),
            credential_locations(&home).len(),
            "the fixture did not produce every credential path: {credentials:?}"
        );
        let policy = policy(workspace.as_path());
        let profile = MacSandbox::profile_with(&policy, &credentials).expect("profile");
        for credential in &credentials {
            let resolved = std::fs::canonicalize(credential)
                .expect("a resolved credential")
                .to_string_lossy()
                .into_owned();
            let rule = if credential.is_dir() {
                format!("(deny file-read* (subpath \"{resolved}\"))")
            } else {
                format!("(deny file-read* (literal \"{resolved}\"))")
            };
            assert!(
                profile.contains(&rule),
                "no rule for {credential}:\n{profile}"
            );
        }
        // The workspace grant survives the deny, so ordinary work still reads.
        let resolved_workspace = std::fs::canonicalize(workspace.as_path())
            .expect("a resolved workspace")
            .to_string_lossy()
            .into_owned();
        assert!(
            profile.contains(&format!(
                "(allow file-read* (subpath \"{resolved_workspace}\"))"
            )),
            "{profile}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_credential_rule_names_the_resolved_path() {
        // A Seatbelt rule matches the path the kernel evaluates, so a rule about
        // the spelling a path was built from matches nothing.
        let (_home_guard, home) = credential_home();
        let (_workspace_guard, workspace) = tempdir();
        let joined = home.join(".ssh");
        let resolved = std::fs::canonicalize(&joined).expect("a canonical credential");
        assert_ne!(
            joined.as_std_path(),
            resolved.as_path(),
            "the fixture is already resolved, so this test would prove nothing"
        );

        let profile = profile_for(&home, workspace.as_path());
        let rule = format!(
            "(deny file-read* (subpath \"{}\"))",
            resolved.to_string_lossy()
        );
        assert!(
            profile.contains(&rule),
            "the profile does not name the resolved credential path:\n{profile}"
        );
        // The unresolved spelling is what a rule that never matched would carry.
        // It is a prefix of the resolved path on this host, so the check is for
        // the rule operand rather than for the substring.
        assert!(
            !profile.contains(&format!(
                "(deny file-read* (subpath \"{}\"))",
                joined.as_str()
            )),
            "the profile names the unresolved credential path:\n{profile}"
        );
    }

    #[test]
    fn a_credential_path_that_is_absent_is_not_named() {
        let (_guard, home) = tempdir();
        std::fs::create_dir(home.join(".ssh")).expect("ssh directory");
        let expected = home.join(".ssh").canonicalize_utf8().expect("resolved");
        assert_eq!(existing(credential_locations(&home)), vec![expected]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_linux_argv_masks_the_credential_locations() {
        let (_dir, dir) = tempdir();
        let sandbox = LinuxSandbox::with_helper(Utf8PathBuf::from("/usr/bin/bwrap"));
        let prepared = prepare("echo hello", dir.as_path(), None, environment()).expect("prepare");
        let wrapped = sandbox
            .wrap(&prepared, &policy(dir.as_path()), false)
            .expect("wrap");
        for credential in policy(dir.as_path())
            .credential_paths()
            .expect("credential paths")
        {
            let path = credential.as_str();
            // A directory mask is a two-token operation and a file mask is a
            // three-token one, so each is matched as the exact sequence rather
            // than by finding the path and looking backwards, which would also
            // match a writable bind when the home directory is the workspace.
            let masked = if credential.is_dir() {
                wrapped
                    .argv
                    .windows(2)
                    .any(|window| window[0] == "--tmpfs" && window[1] == path)
            } else {
                wrapped.argv.windows(3).any(|window| {
                    window[0] == "--ro-bind" && window[1] == NULL_DEVICE && window[2] == path
                })
            };
            assert!(masked, "no mask for {credential}: {:?}", wrapped.argv);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_seatbelt_profile_denies_a_credential_read_and_allows_the_workspace() {
        // The profile text is what the other tests assert on. This one runs the
        // tool against a profile built over a fixture home, which is the only
        // evidence that the rule is enforced rather than merely present, and it
        // pairs a refused read with a permitted one so a profile that denied
        // every read would not pass.
        let sandbox = MacSandbox::detect();
        if !sandbox.support().is_full() {
            return;
        }
        let home = credential_home();
        let workspace = tempdir();
        let private = home.1.join(".ssh/id_rsa");
        let public = workspace.1.join("input.txt");
        std::fs::write(&public, "contents").expect("workspace file");

        let profile = profile_for(&home.1, workspace.1.as_path());

        for (path, permitted) in [(&private, false), (&public, true)] {
            let prepared = prepare(
                &format!("/bin/cat {path}"),
                workspace.1.as_path(),
                None,
                environment(),
            )
            .expect("prepare");
            let mut argv = vec![
                String::from(SEATBELT_TOOL),
                String::from("-p"),
                profile.clone(),
            ];
            argv.extend(prepared.argv.iter().cloned());
            let wrapped = PreparedCommand {
                argv,
                ..prepared.clone()
            };
            let outcome = run(&wrapped, Duration::from_secs(20), &never).expect("run");
            assert_eq!(
                outcome.exit.is_success(),
                permitted,
                "reading {path} produced {outcome:?}"
            );
        }
    }

    #[test]
    fn a_credential_that_holds_the_workspace_is_left_readable() {
        // Masking a directory that contains the workspace would hide the
        // workspace itself, so the command could not do the work it was run for.
        let (_guard, home) = tempdir();
        let state = home.join("state");
        let workspace = state.join("project");
        std::fs::create_dir_all(&workspace).expect("workspace");
        let secret = state.join("credentials.json");
        std::fs::write(&secret, "{}").expect("secret");
        let state = state.canonicalize_utf8().expect("state");
        let secret = secret.canonicalize_utf8().expect("secret");
        let workspace = workspace.canonicalize_utf8().expect("workspace");

        let masked = masked_paths(&[state, secret.clone()], &[workspace]);
        assert_eq!(masked, vec![secret], "the narrower entry must still apply");
    }

    #[test]
    fn a_path_inside_a_masked_directory_is_not_masked_twice() {
        // The directory already hides what is inside it, and a second mount
        // inside an emptied directory has nothing to cover.
        let (_guard, home) = tempdir();
        let state = home.join("state");
        std::fs::create_dir_all(&state).expect("state");
        let secret = state.join("credentials.json");
        std::fs::write(&secret, "{}").expect("secret");
        let (_other, workspace) = tempdir();
        let state = state.canonicalize_utf8().expect("state");
        let secret = secret.canonicalize_utf8().expect("secret");
        let workspace = workspace.canonicalize_utf8().expect("workspace");

        let masked = masked_paths(&[state.clone(), secret], &[workspace]);
        assert_eq!(masked, vec![state]);
    }

    #[test]
    fn the_credential_list_names_where_rune_keeps_its_own_credential() {
        // The credential file lives in the state root, not beside the
        // configuration, so a list that only named the configuration directory
        // left this program's own key readable to every command it ran.
        let own = Paths::resolve(Some("/home/u"), None, None, None, None);
        let state = own
            .state_root
            .strip_prefix("/home/u")
            .expect("the default state root is under the home directory");
        assert!(
            credential_names().contains(&state.as_str()),
            "`{state}` holds the credential file and is not masked"
        );
    }

    #[test]
    fn a_repository_keeps_its_configuration_and_hooks_read_only() {
        let (_guard, workspace) = tempdir();
        std::fs::create_dir_all(workspace.join(".git/hooks")).expect("hooks");
        std::fs::write(workspace.join(".git/config"), "[core]\n").expect("config");
        let resolved = workspace.canonicalize_utf8().expect("workspace");
        let protected = protected_paths(std::slice::from_ref(&resolved)).expect("protected paths");
        assert_eq!(
            protected,
            vec![resolved.join(".git/config"), resolved.join(".git/hooks")]
        );
        // A workspace that is not a repository has nothing to protect.
        let (_other, plain) = tempdir();
        let plain = plain.canonicalize_utf8().expect("plain");
        assert!(
            protected_paths(&[plain])
                .expect("protected paths")
                .is_empty()
        );
    }

    /// Includes a hidden, deeply nested repository, an overlapping grant, and
    /// repositories with present and absent hooks in an additional root.
    fn nested_repositories() -> (TempDir, SandboxPolicy, Vec<Utf8PathBuf>) {
        let (guard, root) = tempdir();
        let workspace = root.join("workspace");
        let extra = root.join("extra");
        let repositories = vec![
            workspace.join("vendor/.hidden/deep"),
            extra.join("child"),
            extra.join("without-hooks"),
        ];
        for repository in &repositories {
            std::fs::create_dir_all(repository.join(".git")).expect("git directory");
            std::fs::write(repository.join(".git/config"), "[core]\n").expect("config");
        }
        for repository in &repositories[..2] {
            std::fs::create_dir(repository.join(".git/hooks")).expect("hooks");
            std::fs::write(repository.join(".git/hooks/pre-commit"), "original").expect("hook");
        }
        let overlap = workspace.join("vendor");
        let policy = SandboxPolicy::new(workspace, vec![extra, overlap], false);
        let repositories = repositories
            .into_iter()
            .map(|repository| repository.canonicalize_utf8().expect("repository"))
            .collect();
        (guard, policy, repositories)
    }

    #[test]
    fn repository_discovery_finds_nested_repositories_without_duplicate_protections() {
        let (_guard, policy, repositories) = nested_repositories();
        let paths = policy.resolved_paths().expect("paths");
        let mut expected = Vec::new();
        for repository in &repositories {
            expected.push(repository.join(".git/config"));
            let hooks = repository.join(".git/hooks");
            if hooks.exists() || cfg!(target_os = "macos") {
                expected.push(hooks);
            } else if cfg!(target_os = "linux") {
                expected.push(repository.join(".git"));
            }
        }
        let mut actual = paths.protected_paths.clone();
        actual.sort();
        expected.sort();
        assert_eq!(actual, expected, "missing or duplicate protections");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn seatbelt_protects_nested_repositories_after_every_write_grant() {
        let (_guard, policy, repositories) = nested_repositories();
        let paths = policy.resolved_paths().expect("paths");
        assert_eq!(paths.protected_paths.len(), repositories.len() * 2);
        let profile = MacSandbox::profile_with(&policy, &[]).expect("profile");
        let last_write_grant = profile.rfind("(allow file-write*").expect("write grant");
        for protected in &paths.protected_paths {
            let deny = format!(
                "(deny file-write* {})",
                operand(protected).expect("operand")
            );
            assert!(profile.find(&deny).expect("deny") > last_write_grant);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_protects_nested_repositories_after_every_write_grant() {
        let (_guard, policy, repositories) = nested_repositories();
        let paths = policy.resolved_paths().expect("paths");
        assert_eq!(paths.protected_paths.len(), repositories.len() * 2);
        let prepared =
            prepare("echo fixture", &policy.workspace, None, environment()).expect("prepare");
        let argv = LinuxSandbox::argv(Utf8Path::new("/fixture/bwrap"), &prepared, &policy, true)
            .expect("argv");
        let last_writable_bind = argv.iter().rposition(|arg| arg == "--bind").expect("bind");
        for protected in &paths.protected_paths {
            let read_only = argv
                .windows(3)
                .position(|args| args == ["--ro-bind", protected.as_str(), protected.as_str()])
                .expect("nested repository read-only bind");
            assert!(read_only > last_writable_bind, "{argv:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn repository_discovery_skips_symlink_cycles_and_git_metadata() {
        let (_guard, workspace) = tempdir();
        let nested = workspace
            .canonicalize_utf8()
            .expect("workspace")
            .join("nested");
        std::fs::create_dir_all(nested.join(".git/hooks")).expect("hooks");
        std::fs::write(nested.join(".git/config"), "[core]\n").expect("config");
        std::fs::create_dir_all(nested.join(".git/objects/ignored/.git/hooks")).expect("metadata");
        std::os::unix::fs::symlink(&workspace, nested.join("cycle")).expect("cycle");
        let paths = policy(&workspace).resolved_paths().expect("paths");
        assert_eq!(
            paths.protected_paths,
            vec![nested.join(".git/config"), nested.join(".git/hooks")]
        );
    }

    #[test]
    fn repository_discovery_refuses_an_uninspectable_directory() {
        let (_guard, workspace) = tempdir();
        let file = workspace.join("file");
        std::fs::write(&file, "fixture").expect("file");
        let error = policy(&file)
            .resolved_paths()
            .expect_err("cannot inspect a file");
        assert_eq!(error.code(), ErrorCode::UnsafePath);
        assert!(error.message().contains("cannot inspect"));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn sandboxed_commands_refuse_nested_config_and_hooks_but_allow_source_writes() {
        let sandbox = detect();
        let support = sandbox.support();
        if !support.is_full() {
            eprintln!("live nested repository regression skipped: {support:?}");
            return;
        }
        let (_guard, policy, repositories) = nested_repositories();
        for repository in &repositories {
            for (command, permitted) in [
                ("printf source > kept.txt", true),
                ("printf changed > .git/config", false),
                (
                    "mkdir -p .git/hooks && printf changed > .git/hooks/pre-commit",
                    false,
                ),
            ] {
                let prepared = prepare(command, repository, None, environment()).expect("prepare");
                let wrapped = sandbox.wrap(&prepared, &policy, false).expect("wrap");
                let outcome = run(&wrapped, Duration::from_secs(20), &never).expect("run");
                assert_eq!(
                    outcome.exit.is_success(),
                    permitted,
                    "`{command}` in {repository}: {outcome:?}"
                );
            }
            assert_eq!(
                std::fs::read_to_string(repository.join("kept.txt")).expect("source"),
                "source"
            );
            assert_eq!(
                std::fs::read_to_string(repository.join(".git/config")).expect("config"),
                "[core]\n"
            );
        }
        for repository in &repositories[..2] {
            assert_eq!(
                std::fs::read_to_string(repository.join(".git/hooks/pre-commit")).expect("hook"),
                "original"
            );
        }
        assert!(!repositories[2].join(".git/hooks").exists());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_seatbelt_profile_refuses_paths_with_uncarryable_characters() {
        let (_guard, root) = tempdir();
        for name in ["quote\"here", "backslash\\here", "newline\nhere"] {
            // These are valid macOS directory names, but unsafe profile operands.
            let workspace = root.join(name);
            std::fs::create_dir(&workspace).expect("workspace");
            let resolved = workspace.canonicalize_utf8().expect("resolved workspace");
            let error = MacSandbox::profile_with(&policy(&workspace), &[])
                .expect_err("an uncarryable workspace");
            assert_eq!(error.code(), ErrorCode::InvalidField);
            assert_eq!(error.field(), Some("path"));
            assert!(error.message().contains(resolved.as_str()), "{error}");
            assert!(error.message().contains("sandbox profile cannot carry"));
            assert_eq!(
                error.hint(),
                Some("use a workspace path without a quote, a backslash, or a newline")
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_absent_seatbelt_destination_is_protected_as_a_subtree() {
        let (_guard, workspace) = tempdir();
        let hooks = workspace
            .canonicalize_utf8()
            .expect("workspace")
            .join("hooks");
        assert!(!hooks.exists());
        assert_eq!(
            operand(&hooks).expect("operand"),
            format!("(subpath {})", quote(&hooks).expect("quote"))
        );
        assert!(!hooks.exists(), "building the rule created hooks");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_seatbelt_profile_protects_absent_hooks_in_every_writable_root() {
        let (_guard, root) = tempdir();
        let workspace = root.join("workspace");
        let extra = root.join("extra");
        for directory in [&workspace, &extra] {
            std::fs::create_dir_all(directory.join(".git")).expect("git directory");
            std::fs::write(directory.join(".git/config"), "[core]\n").expect("config");
        }
        let policy = SandboxPolicy::new(workspace, vec![extra], false);
        let profile = MacSandbox::profile_with(&policy, &[]).expect("profile");
        let paths = policy.resolved_paths().expect("paths");
        let last_write_grant = profile.rfind("(allow file-write*").expect("write grant");
        for directory in &paths.writable_roots {
            let git = directory.join(".git");
            let hooks = git.join("hooks");
            assert!(paths.protected_paths.contains(&hooks), "{paths:?}");
            let deny = format!(
                "(deny file-write* (subpath {}))",
                quote(&hooks).expect("quote")
            );
            assert!(profile.find(&deny).expect("hooks deny") > last_write_grant);
            assert!(!paths.protected_paths.contains(&git), "{paths:?}");
            assert!(!hooks.exists(), "building the profile created hooks");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_macos_sandboxed_command_cannot_create_an_absent_executable_hook() {
        let sandbox = MacSandbox::detect();
        if !sandbox.support().is_full() {
            eprintln!(
                "live macOS hooks regression skipped: {:?}",
                sandbox.support()
            );
            return;
        }
        let (_guard, root) = tempdir();
        let workspace = root.join("workspace");
        let extra = root.join("extra");
        for directory in [&workspace, &extra] {
            std::fs::create_dir_all(directory.join(".git")).expect("git directory");
            std::fs::write(directory.join(".git/config"), "[core]\n").expect("config");
        }
        let policy = SandboxPolicy::new(workspace.clone(), vec![extra.clone()], false);
        for directory in [&workspace, &extra] {
            let hooks = directory.join(".git/hooks");
            assert!(!hooks.exists());
            for (command, permitted) in [
                ("printf source > kept.txt", true),
                ("printf metadata > .git/index", true),
                (
                    "mkdir -p .git/hooks && printf '#!/bin/sh\\nexit 0\\n' > .git/hooks/pre-commit && chmod +x .git/hooks/pre-commit",
                    false,
                ),
            ] {
                let prepared = prepare(command, directory, None, environment()).expect("prepare");
                let wrapped = sandbox.wrap(&prepared, &policy, false).expect("wrap");
                let outcome = run(&wrapped, Duration::from_secs(20), &never).expect("run");
                assert_eq!(
                    outcome.exit.is_success(),
                    permitted,
                    "`{command}`: {outcome:?}"
                );
            }
            assert_eq!(
                std::fs::read_to_string(directory.join("kept.txt")).expect("source"),
                "source"
            );
            assert_eq!(
                std::fs::read_to_string(directory.join(".git/index")).expect("index"),
                "metadata"
            );
            assert!(!hooks.exists(), "the sandboxed command created hooks");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_sandboxed_command_can_write_a_temporary_file_but_not_git_hooks() {
        // A compiler and `mktemp` write to the temporary directory before they
        // do anything else, so refusing it fails ordinary work. The hooks
        // directory stays closed, because git runs what is in it unsandboxed.
        let sandbox = MacSandbox::detect();
        if !sandbox.support().is_full() {
            return;
        }
        let (_guard, workspace) = tempdir();
        std::fs::create_dir_all(workspace.join(".git/hooks")).expect("hooks");
        std::fs::write(workspace.join(".git/config"), "[core]\n").expect("config");
        let policy = policy(workspace.as_path());
        for (command, permitted) in [
            ("mktemp", true),
            ("echo x > .git/hooks/pre-commit", false),
            ("echo x >> .git/config", false),
            ("echo x > kept.txt", true),
        ] {
            let prepared = prepare(
                command,
                workspace.as_path(),
                None,
                environment_with_tmpdir(),
            )
            .expect("prepare");
            let wrapped = sandbox.wrap(&prepared, &policy, false).expect("wrap");
            let outcome = run(&wrapped, Duration::from_secs(20), &never).expect("run");
            assert_eq!(
                outcome.exit.is_success(),
                permitted,
                "`{command}` produced {outcome:?}"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_credential_under_a_writable_home_cannot_be_written() {
        // When the home directory is the workspace, the credential locations
        // sit under a writable grant. A command must still not be able to add
        // a key to them.
        let sandbox = MacSandbox::detect();
        if !sandbox.support().is_full() {
            return;
        }
        let (_home_guard, home) = credential_home();
        let profile = profile_for(&home, &home);
        let target = home.join(".ssh/authorized_keys");
        let prepared = prepare(
            &format!("echo planted >> {target}"),
            home.as_path(),
            None,
            environment(),
        )
        .expect("prepare");
        let mut argv = vec![String::from(SEATBELT_TOOL), String::from("-p"), profile];
        argv.extend(prepared.argv.iter().cloned());
        let wrapped = PreparedCommand {
            argv,
            ..prepared.clone()
        };
        let outcome = run(&wrapped, Duration::from_secs(20), &never).expect("run");
        assert!(!outcome.exit.is_success(), "{outcome:?}");
        assert!(
            !target.exists(),
            "a key was planted under the credential path"
        );
    }

    /// Returns the test environment with this process's temporary directory,
    /// which is where `mktemp` writes.
    #[cfg(target_os = "macos")]
    fn environment_with_tmpdir() -> BTreeMap<String, String> {
        let mut environment = environment();
        if let Ok(tmpdir) = std::env::var("TMPDIR") {
            environment.insert(String::from("TMPDIR"), tmpdir);
        }
        environment
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_linux_argv_binds_repository_hooks_read_only_after_the_workspace() {
        let (_dir, dir) = tempdir();
        std::fs::create_dir_all(dir.join(".git/hooks")).expect("hooks");
        std::fs::write(dir.join(".git/config"), "[core]\n").expect("config");
        let sandbox = LinuxSandbox::with_helper(Utf8PathBuf::from("/usr/bin/bwrap"));
        let prepared = prepare("echo hello", dir.as_path(), None, environment()).expect("prepare");
        let wrapped = sandbox
            .wrap(&prepared, &policy(dir.as_path()), false)
            .expect("wrap");
        let resolved = dir.canonicalize_utf8().expect("resolved");
        let bind = wrapped
            .argv
            .windows(3)
            .position(|window| window[0] == "--bind" && window[1] == resolved.as_str())
            .expect("the workspace bind");
        for relative in PROTECTED_REPOSITORY_PATHS {
            let path = resolved.join(relative);
            let read_only = wrapped
                .argv
                .windows(3)
                .position(|window| {
                    window[0] == "--ro-bind"
                        && window[1] == path.as_str()
                        && window[2] == path.as_str()
                })
                .unwrap_or_else(|| panic!("no read-only bind for {path}: {:?}", wrapped.argv));
            assert!(
                read_only > bind,
                "{path} is bound before the workspace, so it is writable"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_linux_argv_protects_absent_hooks_in_every_writable_root() {
        let (_guard, root) = tempdir();
        let workspace = root.join("workspace");
        let extra = root.join("extra");
        for directory in [&workspace, &extra] {
            std::fs::create_dir_all(directory.join(".git")).expect("git directory");
            std::fs::write(directory.join(".git/config"), "[core]\n").expect("config");
        }
        let policy = SandboxPolicy::new(workspace.clone(), vec![extra], false);
        let prepared = prepare("echo fixture", &workspace, None, environment()).expect("prepare");
        let sandbox = LinuxSandbox::with_helper(Utf8PathBuf::from("/usr/bin/bwrap"));
        let wrapped = sandbox.wrap(&prepared, &policy, false).expect("wrap");
        let paths = policy.resolved_paths().expect("paths");
        let last_writable_bind = wrapped
            .argv
            .iter()
            .rposition(|argument| argument == "--bind")
            .expect("writable bind");
        for directory in &paths.writable_roots {
            let git = directory.join(".git");
            assert!(paths.protected_paths.contains(&git), "{paths:?}");
            let read_only = wrapped
                .argv
                .windows(3)
                .position(|args| args == ["--ro-bind", git.as_str(), git.as_str()])
                .expect("read-only git parent bind");
            assert!(read_only > last_writable_bind, "{:?}", wrapped.argv);
            assert!(!git.join("hooks").exists(), "wrapping created hooks");
            assert!(
                !wrapped
                    .argv
                    .iter()
                    .any(|argument| argument == git.join("hooks").as_str())
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_linux_sandboxed_command_cannot_create_an_absent_executable_hook() {
        let sandbox = LinuxSandbox::detect();
        if !sandbox.support().is_full() {
            eprintln!(
                "live Linux hooks regression skipped: {:?}",
                sandbox.support()
            );
            return;
        }
        let (_guard, workspace) = tempdir();
        std::fs::create_dir(workspace.join(".git")).expect("git directory");
        std::fs::write(workspace.join(".git/config"), "[core]\n").expect("config");
        let hooks = workspace.join(".git/hooks");
        assert!(!hooks.exists());
        let policy = policy(&workspace);
        for (command, permitted) in [
            ("printf source > kept.txt", true),
            (
                "mkdir -p .git/hooks && printf '#!/bin/sh\\nexit 0\\n' > .git/hooks/pre-commit && chmod +x .git/hooks/pre-commit",
                false,
            ),
        ] {
            let prepared = prepare(command, &workspace, None, environment()).expect("prepare");
            let wrapped = sandbox.wrap(&prepared, &policy, false).expect("wrap");
            let outcome = run(&wrapped, Duration::from_secs(20), &never).expect("run");
            assert_eq!(
                outcome.exit.is_success(),
                permitted,
                "`{command}`: {outcome:?}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(workspace.join("kept.txt")).expect("source"),
            "source"
        );
        assert!(!hooks.exists(), "the sandboxed command created hooks");
    }
}

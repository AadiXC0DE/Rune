//! State, configuration, and data paths.
//!
//! Rune follows the XDG base directory specification rather than placing
//! everything in a single dot directory, so backup, sync, and audit tooling
//! behaves the way it expects. Two variables override the result:
//!
//! - `RUNE_HOME` sets the state root, which is where sessions, usage, logs, and
//!   credentials live.
//! - `RUNE_CONFIG` sets the configuration file path directly.
//!
//! Every created directory is mode 0700 and every created file is mode 0600.
//! A file that has been widened, hard linked, or symlinked is refused rather
//! than read, because these files can contain credentials and transcripts.

use std::fmt;
use std::sync::{Mutex, PoisonError};

use camino::{Utf8Path, Utf8PathBuf};
use serde::{Deserialize, Serialize};

use crate::error::{ErrorCode, Result, RuneError};

/// Directory mode for every directory Rune creates.
pub const DIR_MODE: u32 = 0o700;

/// File mode for every file Rune creates.
pub const FILE_MODE: u32 = 0o600;

/// Names used inside the state root.
pub mod names {
    /// Configuration file in the config root.
    pub const CONFIG_FILE: &str = "config.toml";
    /// Session directory in the state root.
    pub const SESSIONS_DIR: &str = "sessions";
    /// Usage ledger in the state root.
    pub const USAGE_FILE: &str = "usage.jsonl";
    /// Prompt history in the state root.
    pub const HISTORY_FILE: &str = "history.jsonl";
    /// Credential file in the state root.
    pub const CREDENTIALS_FILE: &str = "credentials.json";
    /// Workspace trust records in the state root.
    pub const TRUST_FILE: &str = "trust.json";
    /// Advisory lock for the credential file.
    pub const CREDENTIALS_LOCK: &str = "credentials.lock";
    /// Theme directory in the data root.
    pub const THEMES_DIR: &str = "themes";
    /// Managed skill directory in the data root.
    pub const SKILLS_DIR: &str = "skills";
    /// Log directory in the state root.
    pub const LOGS_DIR: &str = "logs";
    /// Cached models.dev catalog in the state root.
    ///
    /// A cache rather than a fixture, because the capacity of a model is a fact
    /// about the model and changes when a new one is released. Holding it on
    /// disk means a session started without a network still knows the window of
    /// the model it is talking to.
    pub const MODELS_CACHE_FILE: &str = "models-dev.json";
    /// Directory of each MCP server's last tool listing.
    pub const MCP_TOOLS_DIR: &str = "mcp-tools";
    /// Trace file in the log directory.
    pub const TRACE_FILE: &str = "trace.log";
    /// Project instructions file name.
    pub const INSTRUCTIONS_FILE: &str = "AGENTS.md";
    /// Instruction file read in a directory that has no `AGENTS.md`.
    pub const FALLBACK_INSTRUCTIONS_FILE: &str = "CLAUDE.md";
    /// User system prompt override in the config root.
    pub const SYSTEM_PROMPT_FILE: &str = "SYSTEM.md";
    /// Key bindings in the config root.
    pub const KEYS_FILE: &str = "keys.toml";
    /// Project configuration file name.
    pub const PROJECT_CONFIG_FILE: &str = ".rune.toml";
    /// Legacy directory used before the XDG move.
    pub const LEGACY_DIR: &str = ".rune";
}

/// Resolved filesystem layout for one process.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Paths {
    /// Directory holding the configuration file.
    pub config_root: Utf8PathBuf,
    /// Directory holding sessions, usage, logs, and credentials.
    pub state_root: Utf8PathBuf,
    /// Directory holding managed skills and themes.
    pub data_root: Utf8PathBuf,
}

impl Paths {
    /// Resolves paths from the process environment.
    ///
    /// A root that no variable places is built from the home directory, and is
    /// left relative when there is none. A relative root resolves against the
    /// working directory, which is usually a repository, so a process that reads
    /// or writes through these paths confirms them with
    /// [`Paths::require_absolute`] first.
    #[must_use]
    pub fn from_process() -> Self {
        let home = written_home();
        let variable = |name: &str| std::env::var(name).ok();
        let (xdg_config, xdg_state, xdg_data, rune_home, appdata, local_appdata) = (
            variable("XDG_CONFIG_HOME"),
            variable("XDG_STATE_HOME"),
            variable("XDG_DATA_HOME"),
            variable("RUNE_HOME"),
            variable("APPDATA"),
            variable("LOCALAPPDATA"),
        );
        let windows = cfg!(windows);
        let legacy_config_exists = windows
            && home
                .as_deref()
                .is_some_and(|home| home.join(".config").join("rune").exists());
        resolve_roots(&RootInputs {
            home: home.as_deref().map(Utf8Path::as_str),
            xdg_config: xdg_config.as_deref(),
            xdg_state: xdg_state.as_deref(),
            xdg_data: xdg_data.as_deref(),
            rune_home: rune_home.as_deref(),
            appdata: appdata.as_deref(),
            local_appdata: local_appdata.as_deref(),
            legacy_config_exists,
            windows,
        })
    }

    /// Resolves paths from explicit inputs, with the layout every system but
    /// Windows uses.
    ///
    /// Kept separate from [`Paths::from_process`] so the resolution matrix can
    /// be tested without mutating the process environment.
    #[must_use]
    pub fn resolve(
        home: Option<&str>,
        xdg_config: Option<&str>,
        xdg_state: Option<&str>,
        xdg_data: Option<&str>,
        rune_home: Option<&str>,
    ) -> Self {
        let home = home.unwrap_or("");

        let config_root = match non_empty(xdg_config) {
            Some(value) => Utf8PathBuf::from(value).join("rune"),
            None => join_home(home, ".config/rune"),
        };

        // RUNE_HOME wins over the XDG variables, and both win over the default.
        let state_root = match non_empty(rune_home) {
            Some(value) => Utf8PathBuf::from(value),
            None => match non_empty(xdg_state) {
                Some(value) => Utf8PathBuf::from(value).join("rune"),
                None => join_home(home, ".local/state/rune"),
            },
        };

        let data_root = match non_empty(xdg_data) {
            Some(value) => Utf8PathBuf::from(value).join("rune"),
            None => join_home(home, ".local/share/rune"),
        };

        Self {
            config_root,
            state_root,
            data_root,
        }
    }

    /// Returns the paths when every root is absolute.
    ///
    /// A relative root would place the user configuration and the credential
    /// file inside whatever directory the process runs from, so a cloned
    /// repository could supply the user layer and receive the credentials.
    pub fn require_absolute(self) -> Result<Self> {
        for (name, root) in [
            ("configuration", &self.config_root),
            ("state", &self.state_root),
            ("data", &self.data_root),
        ] {
            if !root.is_absolute() {
                return Err(RuneError::new(
                    ErrorCode::UnsafePath,
                    format!("the {name} directory `{root}` is not an absolute path"),
                )
                .with_hint(
                    "set HOME (USERPROFILE on Windows) to the home directory, \
                     or set the XDG base directory variables to absolute paths",
                ));
            }
        }
        Ok(self)
    }

    /// Path of the configuration file, honoring `RUNE_CONFIG`.
    #[must_use]
    pub fn config_file(&self, override_path: Option<&str>) -> Utf8PathBuf {
        match non_empty(override_path) {
            Some(value) => Utf8PathBuf::from(value),
            None => self.config_root.join(names::CONFIG_FILE),
        }
    }

    /// Path of the workspace trust records.
    #[must_use]
    pub fn trust_file(&self) -> Utf8PathBuf {
        self.state_root.join(names::TRUST_FILE)
    }

    /// Path of the optional user system prompt override.
    #[must_use]
    pub fn system_prompt_file(&self) -> Utf8PathBuf {
        self.config_root.join(names::SYSTEM_PROMPT_FILE)
    }

    /// Path of the optional key binding file.
    #[must_use]
    pub fn keys_file(&self) -> Utf8PathBuf {
        self.config_root.join(names::KEYS_FILE)
    }

    /// Path of the directory skills are installed into.
    ///
    /// This is the directory discovery scans, so a skill written here is visible
    /// to the catalog without further registration.
    #[must_use]
    pub fn managed_skills_dir(&self) -> Utf8PathBuf {
        self.config_root.join(names::SKILLS_DIR)
    }

    /// Path of the sessions directory.
    #[must_use]
    pub fn sessions_dir(&self) -> Utf8PathBuf {
        self.state_root.join(names::SESSIONS_DIR)
    }

    /// Path of one session directory.
    #[must_use]
    pub fn session_dir(&self, id: &crate::id::SessionId) -> Utf8PathBuf {
        self.sessions_dir().join(id.as_str())
    }

    /// Path of the usage ledger.
    #[must_use]
    pub fn usage_file(&self) -> Utf8PathBuf {
        self.state_root.join(names::USAGE_FILE)
    }

    /// Path of the prompt history file.
    #[must_use]
    pub fn history_file(&self) -> Utf8PathBuf {
        self.state_root.join(names::HISTORY_FILE)
    }

    /// Path of the credential file.
    #[must_use]
    pub fn credentials_file(&self) -> Utf8PathBuf {
        self.state_root.join(names::CREDENTIALS_FILE)
    }

    /// Path of the file with the sign-in to a ChatGPT plan: that of the provider,
    /// or of a named account there.
    #[must_use]
    pub fn plan_sign_in_file(&self, provider: &str) -> Utf8PathBuf {
        if crate::config::is_account(provider) {
            // A name cannot lead out of the folder.
            let name = provider.replace(['/', '\\', ':'], "_");
            self.plan_accounts_dir().join(format!("{name}.json"))
        } else {
            self.state_root.join("chatgpt.json")
        }
    }

    /// Path of the folder with the sign-ins of named accounts.
    #[must_use]
    pub fn plan_accounts_dir(&self) -> Utf8PathBuf {
        self.state_root.join("chatgpt-accounts")
    }

    /// Path of the credential lock file.
    #[must_use]
    pub fn credentials_lock(&self) -> Utf8PathBuf {
        self.state_root.join(names::CREDENTIALS_LOCK)
    }

    /// Path of the theme directory.
    #[must_use]
    pub fn themes_dir(&self) -> Utf8PathBuf {
        self.data_root.join(names::THEMES_DIR)
    }

    /// Path of the managed skill directory.
    #[must_use]
    pub fn skills_dir(&self) -> Utf8PathBuf {
        self.data_root.join(names::SKILLS_DIR)
    }

    /// Path of the log directory.
    #[must_use]
    pub fn logs_dir(&self) -> Utf8PathBuf {
        self.state_root.join(names::LOGS_DIR)
    }

    /// Path of the cached model catalog.
    #[must_use]
    pub fn models_cache_file(&self) -> Utf8PathBuf {
        self.state_root.join(names::MODELS_CACHE_FILE)
    }

    /// Directory of each MCP server's last tool listing, which a new session
    /// offers before the server has answered.
    #[must_use]
    pub fn mcp_tools_dir(&self) -> Utf8PathBuf {
        self.state_root.join(names::MCP_TOOLS_DIR)
    }

    /// Path of the default trace file.
    #[must_use]
    pub fn trace_file(&self) -> Utf8PathBuf {
        self.logs_dir().join(names::TRACE_FILE)
    }

    /// Path of the legacy directory, used only to warn about a migration.
    #[must_use]
    pub fn legacy_dir(home: Option<&str>) -> Utf8PathBuf {
        join_home(home.unwrap_or(""), names::LEGACY_DIR)
    }

    /// Creates the state and data roots with restrictive permissions.
    ///
    /// Idempotent. Existing directories are verified rather than changed, so a
    /// widened directory is reported instead of silently trusted. The one
    /// exception is described at [`Paths::ensure_config_root`].
    pub fn ensure_roots(&self) -> Result<()> {
        self.ensure_config_root()?;
        for root in [&self.state_root, &self.data_root] {
            create_dir_private(root)?;
        }
        Ok(())
    }

    /// Creates the configuration root with restrictive permissions.
    ///
    /// People make this directory by hand, with the usual mode. When others
    /// could only read it, it is closed to them and then used. It holds settings;
    /// credentials and tokens are kept elsewhere, where any wider mode is refused.
    pub fn ensure_config_root(&self) -> Result<()> {
        close_readable_dir(&self.config_root);
        create_dir_private(&self.config_root)
    }

    /// Returns true when a legacy directory exists and the new layout is unused.
    #[must_use]
    pub fn legacy_migration_needed(home: Option<&str>) -> bool {
        let legacy = Self::legacy_dir(home);
        if !legacy.as_std_path().exists() {
            return false;
        }
        let resolved = Self::from_process();
        !resolved.state_root.as_std_path().exists()
    }
}

impl fmt::Display for Paths {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "config={} state={} data={}",
            self.config_root, self.state_root, self.data_root
        )
    }
}

/// Returns a path as a person or a model should read it: the plain spelling of
/// a Windows `\\?\` path when it names the same file, else the path unchanged.
///
/// A canonical path on Windows carries the prefix, and it stays the stored
/// identity of a workspace; this is only the form that is shown.
#[must_use]
pub fn display_path(path: &str) -> String {
    plain_spelling(path).unwrap_or_else(|| path.to_owned())
}

/// The plain spelling of a Windows `\\?\` path, when it names the same file:
/// `\\?\C:\a` is `C:\a` and `\\?\UNC\host\share\a` is `\\host\share\a`.
///
/// `None` when there is no prefix, or when the plain spelling would mean
/// something else: a path of 260 characters or more, a name that ends in a dot
/// or a space, a name with `/` in it, or a device name such as `NUL` or
/// `com1.txt`, all of which Windows rewrites when the prefix is gone.
#[must_use]
pub fn plain_spelling(path: &str) -> Option<String> {
    let rest = path.strip_prefix("\\\\?\\")?;
    let plain = if let Some(unc) = rest.strip_prefix("UNC\\") {
        format!("\\\\{unc}")
    } else {
        let bytes = rest.as_bytes();
        let drive = bytes.first().is_some_and(u8::is_ascii_alphabetic)
            && bytes.get(1) == Some(&b':')
            && matches!(bytes.get(2), None | Some(&b'\\'));
        if !drive {
            return None;
        }
        rest.to_owned()
    };
    if plain.chars().count() >= 260 || plain.contains('/') {
        return None;
    }
    let names = plain
        .trim_start_matches('\\')
        .split('\\')
        .skip(1)
        .filter(|name| !name.is_empty());
    for name in names {
        if name.ends_with(['.', ' ']) || is_device_name(name) {
            return None;
        }
    }
    Some(plain)
}

/// Why Windows would take a path for another file than it spells, or `None` when
/// it would not: a device such as `nul` or `com1.txt`, a stream (`a:b`), or a
/// name whose last dot or space it drops.
#[must_use]
pub fn windows_name_problem(path: &str) -> Option<String> {
    let rest = path.strip_prefix("\\\\?\\").unwrap_or(path);
    let drive = rest.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        && rest.as_bytes().get(1) == Some(&b':');
    let rest = if drive { &rest[2..] } else { rest };
    rest.split(['/', '\\'])
        .filter(|name| !matches!(*name, "" | "." | ".."))
        .find_map(|name| {
            if is_device_name(name) {
                Some(format!("`{name}` is the name of a device on Windows"))
            } else if name.contains(':') {
                Some(format!(
                    "`{name}` has a `:`, which on Windows names a hidden stream of a file"
                ))
            } else if name.ends_with(['.', ' ']) {
                Some(format!(
                    "`{name}` ends in a dot or a space, which Windows leaves out"
                ))
            } else {
                None
            }
        })
}

/// True for the names Windows treats as devices in any folder, with or
/// without an extension.
fn is_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    let upper = stem.to_ascii_uppercase();
    match upper.as_str() {
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" => true,
        _ => {
            let mut chars = upper.chars();
            let last = chars.next_back();
            matches!(chars.as_str(), "COM" | "LPT")
                && last.is_some_and(|ch| ch.is_ascii_digit() || matches!(ch, '¹' | '²' | '³'))
        }
    }
}

/// Returns the current user's home directory, when it is an absolute path.
///
/// The variable differs by platform: `HOME` is normally unset in a Windows
/// shell, which sets `USERPROFILE`, or `HOMEDRIVE` and `HOMEPATH`, instead.
/// A value that is not absolute is passed over, because a path built on it
/// would resolve against the working directory.
///
/// Links on the way to it are followed, as they are for a project, so that the two
/// can be compared: `/home` is a link on some systems.
#[must_use]
pub fn home_directory() -> Option<Utf8PathBuf> {
    Some(homes()?.1)
}

/// The home directory as the environment has it, and as the system does. A search asks
/// for every file, so the links are followed once.
fn homes() -> Option<(Utf8PathBuf, Utf8PathBuf)> {
    static KNOWN: Mutex<Option<(Utf8PathBuf, Utf8PathBuf)>> = Mutex::new(None);
    let written = written_home()?;
    let mut known = KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(known) = known.as_ref().filter(|known| known.0 == written) {
        return Some(known.clone());
    }
    let real = real_path(&written).filter(|real| !is_same_text(real, &written));
    let found = (written.clone(), real.unwrap_or(written));
    *known = Some(found.clone());
    Some(found)
}

/// The home directory as the environment has it.
fn written_home() -> Option<Utf8PathBuf> {
    home_from(|name| std::env::var(name).ok())
}

/// Whether two paths are written alike, apart from what Windows does not tell apart.
fn is_same_text(one: &Utf8Path, other: &Utf8Path) -> bool {
    let plain = |path: &Utf8Path| path.as_str().replace('\\', "/").to_lowercase();
    one == other || (cfg!(windows) && plain(one) == plain(other))
}

/// `path`, which lies in the home directory, by the name the environment has for
/// that. `None` where the two are the same.
#[must_use]
pub fn by_written_home(path: &Utf8Path) -> Option<Utf8PathBuf> {
    let (written, real) = homes()?;
    if written == real {
        return None;
    }
    let rest = path.strip_prefix(&real).ok()?;
    Some(written.join(rest))
}

/// The path with every link in its existing part followed: the deepest
/// ancestor that exists is resolved, and the rest is joined back on. `None`
/// when nothing along it can be resolved.
#[must_use]
pub fn real_path(path: &Utf8Path) -> Option<Utf8PathBuf> {
    let mut existing = path;
    let mut rest = Vec::new();
    loop {
        if let Ok(real) = existing.canonicalize_utf8() {
            // Windows names a resolved path in its verbatim form, which nobody writes.
            let mut real = plain_spelling(real.as_str()).map_or(real, Utf8PathBuf::from);
            real.extend(rest.iter().rev());
            return Some(real);
        }
        rest.push(existing.file_name()?);
        existing = existing.parent()?;
    }
}

/// Resolves the home directory from an arbitrary lookup.
fn home_from(lookup: impl Fn(&str) -> Option<String>) -> Option<Utf8PathBuf> {
    let read = |name: &str| lookup(name).filter(|value| !value.is_empty());
    let split = || Some(format!("{}{}", read("HOMEDRIVE")?, read("HOMEPATH")?));
    [read("HOME"), read("USERPROFILE"), split()]
        .into_iter()
        .flatten()
        .map(Utf8PathBuf::from)
        .find(|path| path.is_absolute())
}

/// Inputs that decide the roots.
#[derive(Clone, Copy, Debug, Default)]
pub struct RootInputs<'a> {
    /// The home directory.
    pub home: Option<&'a str>,
    /// `XDG_CONFIG_HOME`.
    pub xdg_config: Option<&'a str>,
    /// `XDG_STATE_HOME`.
    pub xdg_state: Option<&'a str>,
    /// `XDG_DATA_HOME`.
    pub xdg_data: Option<&'a str>,
    /// `RUNE_HOME`.
    pub rune_home: Option<&'a str>,
    /// `APPDATA`, the roaming folder on Windows.
    pub appdata: Option<&'a str>,
    /// `LOCALAPPDATA`, the machine-local folder on Windows.
    pub local_appdata: Option<&'a str>,
    /// Whether `<home>/.config/rune` already exists.
    pub legacy_config_exists: bool,
    /// Whether the roots are for Windows.
    pub windows: bool,
}

/// Resolves the roots. On Windows, with no `XDG_*` variable set, no existing
/// `~/.config/rune`, and both application data folders known, configuration
/// lives in `%APPDATA%\rune`, state in `%LOCALAPPDATA%\rune` (unless
/// `RUNE_HOME` places it) and data in `%LOCALAPPDATA%\rune\data`. Everything
/// else keeps the layout of [`Paths::resolve`], so an existing setup is never
/// moved.
#[must_use]
pub fn resolve_roots(inputs: &RootInputs<'_>) -> Paths {
    let any_xdg = [inputs.xdg_config, inputs.xdg_state, inputs.xdg_data]
        .into_iter()
        .any(|value| non_empty(value).is_some());
    if inputs.windows
        && !any_xdg
        && !inputs.legacy_config_exists
        && let (Some(appdata), Some(local)) =
            (non_empty(inputs.appdata), non_empty(inputs.local_appdata))
    {
        let local = Utf8PathBuf::from(local).join("rune");
        return Paths {
            config_root: Utf8PathBuf::from(appdata).join("rune"),
            state_root: non_empty(inputs.rune_home)
                .map_or_else(|| local.clone(), Utf8PathBuf::from),
            data_root: local.join("data"),
        };
    }
    Paths::resolve(
        inputs.home,
        inputs.xdg_config,
        inputs.xdg_state,
        inputs.xdg_data,
        inputs.rune_home,
    )
}

/// Returns the value when it is present and not empty.
fn non_empty(value: Option<&str>) -> Option<&str> {
    value.filter(|v| !v.is_empty())
}

/// Joins a relative path onto a home directory.
fn join_home(home: &str, relative: &str) -> Utf8PathBuf {
    if home.is_empty() {
        Utf8PathBuf::from(relative)
    } else {
        Utf8PathBuf::from(home).join(relative)
    }
}

/// Creates a directory with mode 0700, verifying any existing directory.
///
/// The verification uses metadata without following symlinks, so a symlinked
/// state directory is refused rather than followed.
///
/// Only the final component is verified. Parent directories are system-owned
/// paths such as `~/.local/share` that legitimately carry wider modes, so they
/// are created without a mode check.
pub fn create_dir_private(path: &Utf8Path) -> Result<()> {
    if let Some(parent) = path.parent().filter(|parent| !parent.as_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }

    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(RuneError::new(
                    ErrorCode::UnsafePath,
                    format!("`{path}` is a symbolic link"),
                )
                .with_hint("state directories must be real directories"));
            }
            if !meta.is_dir() {
                return Err(RuneError::new(
                    ErrorCode::UnsafePath,
                    format!("`{path}` exists and is not a directory"),
                ));
            }
            verify_dir_mode(path, &meta)?;
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            // Private from the start: another process of the same user may look at
            // it between two steps, and would refuse a directory others can read.
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true);
            set_dir_mode(&mut builder, DIR_MODE);
            builder.create(path)?;
            set_mode(path, DIR_MODE)?;
            Ok(())
        }
        Err(err) => Err(err.into()),
    }
}

/// Creates one of Rune's directories when it is missing, for its owner alone.
///
/// Whatever writes there first decides the mode, and one that others can read is
/// refused by the next part that keeps something private in it. One that exists is
/// left as it is.
pub fn create_missing_dir(path: &Utf8Path) -> Result<()> {
    if std::fs::symlink_metadata(path).is_ok() {
        return Ok(());
    }
    create_dir_private(path)
}

/// Clears the group and other bits of a directory that others could read but
/// not write to. Nobody else could have put anything in it.
///
/// Anything else is left as it is, for [`create_dir_private`] to judge.
#[cfg(unix)]
fn close_readable_dir(path: &Utf8Path) {
    use std::os::unix::fs::MetadataExt;

    /// Bits that let someone else change what is in the directory.
    const WRITABLE_BY_OTHERS: u32 = 0o022;

    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return;
    };
    let mode = meta.mode() & 0o777;
    if meta.is_dir() && mode & !DIR_MODE != 0 && mode & WRITABLE_BY_OTHERS == 0 {
        // Only its owner can do this. When it fails the check reports the mode.
        let _ = set_mode(path, mode & DIR_MODE);
    }
}

/// Leaves directories alone on platforms without POSIX modes.
#[cfg(not(unix))]
fn close_readable_dir(_path: &Utf8Path) {}

/// Verifies that a directory has no group or other bits set.
///
/// Directory link counts are not checked: a directory's link count is at least
/// two by definition, so a link check belongs on files only.
#[cfg(unix)]
fn verify_dir_mode(path: &Utf8Path, meta: &std::fs::Metadata) -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    let mode = meta.mode() & 0o777;
    if mode & !DIR_MODE != 0 {
        return Err(RuneError::new(
            ErrorCode::UnsafePath,
            format!("`{path}` has mode {mode:o}, expected {DIR_MODE:o} or narrower"),
        )
        .with_hint(format!("run `chmod {DIR_MODE:o} {path}`")));
    }
    Ok(())
}

/// Verifies directory permissions on platforms without POSIX modes.
#[cfg(not(unix))]
fn verify_dir_mode(_path: &Utf8Path, _meta: &std::fs::Metadata) -> Result<()> {
    Ok(())
}

/// Writes a file with mode 0600, refusing to replace a symlink.
pub fn write_private(path: &Utf8Path, contents: &str) -> Result<()> {
    write_private_bytes(path, contents.as_bytes())
}

/// Writes `bytes` to a private file, as [`write_private`] writes text.
pub fn write_private_bytes(path: &Utf8Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;

    // Parent directories are created without a mode check: they may be
    // system-owned paths such as a temp directory, which legitimately carry a
    // wider mode. The file itself is what must be private.
    if let Some(parent) = path.parent().filter(|parent| !parent.as_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }

    let existing = std::fs::symlink_metadata(path);
    if existing.is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(RuneError::new(
            ErrorCode::UnsafePath,
            format!("`{path}` is a symbolic link"),
        ));
    }

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    set_open_mode(&mut options, FILE_MODE);

    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    set_mode(path, FILE_MODE)?;
    Ok(())
}

/// Adds a line or more to the end of a private file, which is made when it is not there.
pub fn append_private(path: &Utf8Path, text: &str) -> Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.append(true).create(true);
    set_open_mode(&mut options, FILE_MODE);
    Ok(options.open(path)?.write_all(text.as_bytes())?)
}

/// What a file holds, and nothing for one that is not there. Any other failure is an
/// error: a file nobody can read just now is not one that is gone.
pub fn content_of(path: &Utf8Path) -> std::io::Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if is_absent(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Whether an error says that there is no such file, also where one of the folders on the
/// way to it is a file.
#[must_use]
pub fn is_absent(error: &std::io::Error) -> bool {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    matches!(error.kind(), NotFound | NotADirectory)
}

/// Makes a file of the user's hold `bytes`, with the folders it needs.
///
/// They are written beside it and moved into its place, so that a full disk or a crash
/// leaves what it held or all of the new, never a part. It keeps the permissions it has;
/// one that is gone gets those of `mode`, as [`mode_bits`] tells them, or what a new file
/// gets. With `at_once` it is on the disk when this returns, which can take as long as a
/// hundred files without.
pub fn put_in_place(
    path: &Utf8Path,
    bytes: &[u8],
    mode: Option<u32>,
    at_once: bool,
) -> std::io::Result<()> {
    use std::io::Write;

    /// Characters of the name that the file beside it carries: a name may be as long as
    /// a file system allows.
    const NAME: usize = 40;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let name: String = path
        .file_name()
        .unwrap_or("file")
        .chars()
        .take(NAME)
        .collect();
    let beside = path.with_file_name(format!(".{name}.rune-restore"));
    // Left by a run that was killed.
    let _ = std::fs::remove_file(&beside);
    let there = std::fs::symlink_metadata(path)
        .ok()
        .filter(std::fs::Metadata::is_file);
    let there = there.map(|meta| meta.permissions());
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    if there.is_some() || mode.is_some() {
        // Nobody else can read it before it has the permissions it is to have.
        set_open_mode(&mut options, FILE_MODE);
    }
    let written = options.open(&beside).and_then(|mut file| {
        file.write_all(bytes)?;
        if at_once {
            file.sync_all()?;
        }
        let as_new = file.metadata()?.permissions();
        if let Some(permissions) = there.or_else(|| Some(with_mode(as_new, mode?))) {
            file.set_permissions(permissions)?;
        }
        drop(file);
        move_into_place(&beside, path)
    });
    written.inspect_err(|_| {
        let _ = std::fs::remove_file(&beside);
    })
}

/// Moves a file into the place of another, also of one that may not be written, which
/// Windows refuses.
pub fn move_into_place(from: &Utf8Path, to: &Utf8Path) -> std::io::Result<()> {
    #[cfg(windows)]
    if let Ok(meta) = std::fs::symlink_metadata(to)
        && meta.permissions().readonly()
    {
        let closed = meta.permissions();
        std::fs::set_permissions(to, with_mode(closed.clone(), 0o644))?;
        return std::fs::rename(from, to).inspect_err(|_| {
            let _ = std::fs::set_permissions(to, closed);
        });
    }
    std::fs::rename(from, to)
}

/// Who may read and change a file, by the bits Unix has for that. Elsewhere they tell
/// only whether it may be changed.
#[must_use]
pub fn mode_bits(meta: &std::fs::Metadata) -> u32 {
    #[cfg(unix)]
    return std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o777;
    #[cfg(not(unix))]
    return if meta.permissions().readonly() {
        0o444
    } else {
        0o644
    };
}

/// Permissions with these bits.
fn with_mode(mut permissions: std::fs::Permissions, mode: u32) -> std::fs::Permissions {
    #[cfg(unix)]
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, mode);
    #[cfg(not(unix))]
    permissions.set_readonly(mode & 0o200 == 0);
    permissions
}

/// Why a file could not be read, written or removed, in words for a person.
#[must_use]
pub fn plain_reason(error: &std::io::Error) -> String {
    use std::io::ErrorKind::{PermissionDenied, StorageFull};
    match (error.kind(), error.raw_os_error()) {
        (StorageFull, _) => "the disk is full".to_owned(),
        (_, Some(32 | 33)) if cfg!(windows) => "another program has it open".to_owned(),
        (PermissionDenied, _) if cfg!(windows) => {
            "another program has it open, or it may not be changed".to_owned()
        }
        (PermissionDenied, _) => "its permissions do not allow it".to_owned(),
        _ => {
            let words = error.to_string();
            words
                .split(" (os error")
                .next()
                .unwrap_or_default()
                .to_owned()
        }
    }
}

/// Acquires an exclusive OS lock on a private, regular, single-linked file.
///
/// Keep the returned handle alive for the entire read/modify/write operation.
/// Closing it releases the lock, including after a process exits. The file must
/// remain on disk so waiting writers all lock the same inode.
pub fn lock_private(path: &Utf8Path) -> Result<std::fs::File> {
    let file = open_lock(path)?;
    file.lock()?;
    Ok(file)
}

/// [`lock_private`], or `None` at once when another handle holds the lock.
pub fn try_lock_private(path: &Utf8Path) -> Result<Option<std::fs::File>> {
    let file = open_lock(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
    }
}

fn open_lock(path: &Utf8Path) -> Result<std::fs::File> {
    verify_replacement_target(path)?;
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    set_open_mode(&mut options, FILE_MODE);
    let file = options.open(path)?;
    verify_replacement_target(path)?;
    verify_mode(path, &file.metadata()?, FILE_MODE)?;
    Ok(file)
}

/// Replaces a private file with a complete, synced file staged in the same
/// directory. An interrupted write leaves the previous file intact.
///
/// Staging files are created exclusively with mode 0600 and removed on errors.
/// A killed process may leave a private staging file, but never publishes it.
pub fn write_private_atomic(path: &Utf8Path, contents: &str) -> Result<()> {
    write_private_atomic_before_replace(path, contents, true, |_| Ok(()))
}

/// [`write_private_atomic`] without waiting for the disk. The end of the process
/// leaves the old file or the new one, but after a power loss it may be neither:
/// only for what is checked when it is read, and can be made again.
pub fn replace_private(path: &Utf8Path, contents: &str) -> Result<()> {
    write_private_atomic_before_replace(path, contents, false, |_| Ok(()))
}

fn write_private_atomic_before_replace(
    path: &Utf8Path,
    contents: &str,
    durable: bool,
    before_replace: impl FnOnce(&Utf8Path) -> Result<()>,
) -> Result<()> {
    use std::io::Write;

    let parent = path
        .parent()
        .filter(|parent| !parent.as_str().is_empty())
        .unwrap_or_else(|| Utf8Path::new("."));
    std::fs::create_dir_all(parent)?;
    verify_replacement_target(path)?;

    let (staging, mut file) = loop {
        let mut random = [0; 16];
        getrandom::getrandom(&mut random).map_err(|err| std::io::Error::other(err.to_string()))?;
        let staging = parent.join(format!(
            ".rune-private-{:032x}.tmp",
            u128::from_le_bytes(random)
        ));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        set_open_mode(&mut options, FILE_MODE);
        match options.open(&staging) {
            Ok(file) => break (PrivateStagingFile(staging), file),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err.into()),
        }
    };

    // The closure owns the handle, closing it before staging cleanup on every
    // error path, including on platforms that cannot unlink an open file.
    (|| {
        file.write_all(contents.as_bytes())?;
        if durable {
            file.sync_all()?;
        }
        drop(file);
        before_replace(&staging.0)?;
        verify_replacement_target(path)?;
        std::fs::rename(&staging.0, path)?;
        #[cfg(unix)]
        if durable {
            std::fs::File::open(parent)?.sync_all()?;
        }
        Ok(())
    })()
}

fn verify_replacement_target(path: &Utf8Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.is_file() || meta.file_type().is_symlink() {
                return Err(RuneError::new(
                    ErrorCode::UnsafePath,
                    format!("`{path}` is not a regular file"),
                ));
            }
            verify_mode(path, &meta, FILE_MODE)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// Removes unpublished staging files on success or failure.
#[derive(Debug)]
struct PrivateStagingFile(Utf8PathBuf);

impl Drop for PrivateStagingFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Reads a private file that may have more than one name. Only for a file the
/// sessions of one user share on purpose, in directories only they can enter.
pub fn read_private_shared(path: &Utf8Path, max_bytes: u64) -> Result<Option<String>> {
    read_regular(path, max_bytes, verify_mode_bits)
}

/// Takes the rights to read a file from everybody but its owner.
///
/// For a file its owner wrote with an editor, which others can read then. One that
/// others can write may hold what they wrote: that is left for
/// [`read_private`] to refuse.
#[cfg(unix)]
pub fn stop_sharing(path: &Utf8Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt as _;
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return Ok(());
    };
    if meta.is_file() && meta.nlink() == 1 && meta.mode() & 0o022 == 0 && meta.mode() & 0o077 != 0 {
        set_mode(path, meta.mode() & 0o700)?;
    }
    Ok(())
}

/// Nothing to do on platforms without POSIX modes.
#[cfg(not(unix))]
pub fn stop_sharing(_path: &Utf8Path) -> Result<()> {
    Ok(())
}

/// Reads a file after verifying it is a regular, single-linked, private file.
pub fn read_private(path: &Utf8Path, max_bytes: u64) -> Result<Option<String>> {
    read_regular(path, max_bytes, verify_mode)
}

fn read_regular(
    path: &Utf8Path,
    max_bytes: u64,
    verify: fn(&Utf8Path, &std::fs::Metadata, u32) -> Result<()>,
) -> Result<Option<String>> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };

    if meta.file_type().is_symlink() {
        return Err(RuneError::new(
            ErrorCode::UnsafePath,
            format!("`{path}` is a symbolic link"),
        )
        .with_hint("remove the link and write a real file"));
    }
    if !meta.is_file() {
        return Err(RuneError::new(
            ErrorCode::UnsafePath,
            format!("`{path}` exists and is not a regular file"),
        ));
    }
    verify(path, &meta, FILE_MODE)?;

    if meta.len() > max_bytes {
        return Err(RuneError::too_large(
            path.as_str(),
            usize::try_from(meta.len()).unwrap_or(usize::MAX),
            usize::try_from(max_bytes).unwrap_or(usize::MAX),
        ));
    }

    Ok(Some(std::fs::read_to_string(path)?))
}

/// Verifies that a file has one name and no group or other bits set.
#[cfg(unix)]
fn verify_mode(path: &Utf8Path, meta: &std::fs::Metadata, expected: u32) -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    verify_mode_bits(path, meta, expected)?;
    if meta.nlink() != 1 {
        return Err(RuneError::new(
            ErrorCode::UnsafePath,
            format!("`{path}` has {} hard links", meta.nlink()),
        )
        .with_hint("Rune refuses files with multiple links"));
    }
    Ok(())
}

/// Verifies that a path's mode has no group or other bits set.
#[cfg(unix)]
fn verify_mode_bits(path: &Utf8Path, meta: &std::fs::Metadata, expected: u32) -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    let mode = meta.mode() & 0o777;
    if mode & !expected != 0 {
        return Err(RuneError::new(
            ErrorCode::UnsafePath,
            format!("`{path}` has mode {mode:o}, expected {expected:o} or narrower"),
        )
        .with_hint(format!("run `chmod {expected:o} {path}`")));
    }
    Ok(())
}

/// Verifies permissions on platforms without POSIX modes.
#[cfg(not(unix))]
fn verify_mode(_path: &Utf8Path, _meta: &std::fs::Metadata, _expected: u32) -> Result<()> {
    Ok(())
}

/// As [`verify_mode`].
#[cfg(not(unix))]
fn verify_mode_bits(_path: &Utf8Path, _meta: &std::fs::Metadata, _expected: u32) -> Result<()> {
    Ok(())
}

/// Applies a mode to a path.
#[cfg(unix)]
fn set_mode(path: &Utf8Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let permissions = std::fs::Permissions::from_mode(mode);
    std::fs::set_permissions(path, permissions)?;
    Ok(())
}

/// Applies a mode to a path.
#[cfg(not(unix))]
fn set_mode(_path: &Utf8Path, _mode: u32) -> Result<()> {
    Ok(())
}

/// Applies a creation mode to a directory builder.
#[cfg(unix)]
fn set_dir_mode(builder: &mut std::fs::DirBuilder, mode: u32) {
    use std::os::unix::fs::DirBuilderExt;
    builder.mode(mode);
}

/// Applies a creation mode to a directory builder.
#[cfg(not(unix))]
fn set_dir_mode(_builder: &mut std::fs::DirBuilder, _mode: u32) {}

/// Applies a creation mode to an open options builder.
#[cfg(unix)]
fn set_open_mode(options: &mut std::fs::OpenOptions, mode: u32) {
    use std::os::unix::fs::OpenOptionsExt;
    options.mode(mode);
}

/// Applies a creation mode to an open options builder.
#[cfg(not(unix))]
fn set_open_mode(_options: &mut std::fs::OpenOptions, _mode: u32) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_is_replaced_whole_and_keeps_who_may_read_and_change_it() {
        let root = tempfile::tempdir().expect("folder");
        let root = Utf8Path::from_path(root.path()).expect("utf8");
        let path = root.join("deep/er/notes.txt");
        put_in_place(&path, b"one", None, true).expect("written with its folders");
        let mut closed = std::fs::metadata(&path).expect("there").permissions();
        closed.set_readonly(true);
        std::fs::set_permissions(&path, closed.clone()).expect("closed");
        put_in_place(&path, b"two", None, false).expect("replaced");
        assert_eq!(
            content_of(&path).expect("read").as_deref(),
            Some(&b"two"[..])
        );
        let now = || std::fs::metadata(&path).expect("there").permissions();
        assert_eq!(now(), closed);
        let left = || std::fs::read_dir(path.parent().expect("folder")).expect("list");
        assert_eq!(left().count(), 1);
        let mode = mode_bits(&std::fs::metadata(&path).expect("there"));
        assert_eq!(mode & 0o222, 0);
        std::fs::remove_file(&path).expect("removed");
        put_in_place(&path, b"three", Some(mode), true).expect("made again");
        assert_eq!(now(), closed);

        // Where it cannot be moved into its place, nothing is left beside it.
        let folder = root.join("folder/file");
        std::fs::create_dir_all(folder.join("in the way")).expect("folder");
        put_in_place(&folder, b"x", None, true).expect_err("a folder is there");
        let left = std::fs::read_dir(root.join("folder")).expect("list");
        assert_eq!(left.count(), 1);
    }

    #[test]
    fn a_file_that_cannot_be_read_is_not_one_that_is_gone() {
        let root = tempfile::tempdir().expect("folder");
        let root = Utf8Path::from_path(root.path()).expect("utf8");
        std::fs::write(root.join("file"), "x").expect("file");
        assert_eq!(content_of(&root.join("none")).expect("absent"), None);
        assert_eq!(content_of(&root.join("file/below")).expect("absent"), None);
        // A folder can be read on no system, and is there.
        assert!(content_of(root).is_err());
        let reason = |code| plain_reason(&std::io::Error::from_raw_os_error(code));
        if cfg!(windows) {
            assert_eq!(reason(32), "another program has it open");
            assert_eq!(reason(112), "the disk is full");
        } else {
            assert_eq!(reason(13), "its permissions do not allow it");
            assert_eq!(reason(28), "the disk is full");
        }
    }

    #[test]
    fn a_displayed_path_drops_the_verbatim_prefix_only_when_safe() {
        assert_eq!(display_path("\\\\?\\C:\\work\\app"), "C:\\work\\app");
        assert_eq!(
            display_path("\\\\?\\UNC\\host\\share\\app"),
            "\\\\host\\share\\app"
        );
        assert_eq!(display_path("/home/ada/app"), "/home/ada/app");
        assert_eq!(display_path("C:\\work"), "C:\\work");
        // A name Windows would rewrite without the prefix keeps it.
        assert_eq!(display_path("\\\\?\\C:\\work\\nul"), "\\\\?\\C:\\work\\nul");
    }

    #[test]
    fn verbatim_paths_have_a_plain_spelling_when_it_means_the_same() {
        let plain = |path: &str| plain_spelling(path);
        assert_eq!(
            plain("\\\\?\\C:\\Users\\ada\\work").as_deref(),
            Some("C:\\Users\\ada\\work")
        );
        assert_eq!(plain("\\\\?\\d:\\").as_deref(), Some("d:\\"));
        assert_eq!(plain("\\\\?\\C:").as_deref(), Some("C:"));
        assert_eq!(
            plain("\\\\?\\UNC\\host\\share\\work").as_deref(),
            Some("\\\\host\\share\\work")
        );
        assert_eq!(
            plain("\\\\?\\C:\\a\\icon.txt\\b").as_deref(),
            Some("C:\\a\\icon.txt\\b")
        );
        assert_eq!(
            plain("\\\\?\\C:\\a\\console").as_deref(),
            Some("C:\\a\\console")
        );
        assert_eq!(
            plain("\\\\?\\C:\\a\\com10").as_deref(),
            Some("C:\\a\\com10")
        );
        // Nothing to drop.
        assert_eq!(plain("C:\\Users\\ada"), None);
        assert_eq!(plain("/home/ada"), None);
        // The plain spelling would name something else.
        for kept in [
            "\\\\?\\Volume{0b1c}\\work",
            "\\\\?\\C:\\a\\trailing.",
            "\\\\?\\C:\\a\\trailing \\b",
            "\\\\?\\C:\\a\\NUL",
            "\\\\?\\C:\\a\\com1.txt",
            "\\\\?\\C:\\a\\con.txt.d\\b",
            "\\\\?\\C:\\a\\Lpt9",
            "\\\\?\\C:\\a\\COM\u{b9}",
            "\\\\?\\C:\\a\\CONOUT$",
            "\\\\?\\C:\\a/b",
            "\\\\?\\UNC\\host\\share\\aux",
        ] {
            assert_eq!(plain(kept), None, "{kept}");
        }
        let long = format!("\\\\?\\C:\\{}", "a".repeat(257));
        assert_eq!(plain(&long), None);
        let fits = format!("\\\\?\\C:\\{}", "a".repeat(256));
        assert_eq!(plain(&fits).map(|path| path.len()), Some(259));
        // A name ending in a multi-byte character is not a device name.
        assert!(plain("\\\\?\\C:\\a\\caf\u{e9}").is_some());
    }

    fn windows_inputs<'a>() -> RootInputs<'a> {
        RootInputs {
            home: Some("C:\\Users\\ada"),
            appdata: Some("C:\\Users\\ada\\AppData\\Roaming"),
            local_appdata: Some("C:\\Users\\ada\\AppData\\Local"),
            windows: true,
            ..RootInputs::default()
        }
    }

    #[test]
    fn windows_uses_appdata_and_localappdata() {
        let paths = resolve_roots(&windows_inputs());
        let roaming = Utf8PathBuf::from("C:\\Users\\ada\\AppData\\Roaming");
        let local = Utf8PathBuf::from("C:\\Users\\ada\\AppData\\Local").join("rune");
        assert_eq!(paths.config_root, roaming.join("rune"));
        assert_eq!(paths.state_root, local);
        assert_eq!(paths.data_root, local.join("data"));
    }

    #[test]
    fn windows_keeps_an_existing_dot_config() {
        let inputs = RootInputs {
            legacy_config_exists: true,
            ..windows_inputs()
        };
        assert_eq!(
            resolve_roots(&inputs),
            Paths::resolve(Some("C:\\Users\\ada"), None, None, None, None)
        );
    }

    #[test]
    fn xdg_variables_win_on_windows() {
        let inputs = RootInputs {
            xdg_config: Some("D:\\xdg"),
            ..windows_inputs()
        };
        let paths = resolve_roots(&inputs);
        assert_eq!(paths.config_root, Utf8PathBuf::from("D:\\xdg").join("rune"));
        assert_eq!(
            paths,
            Paths::resolve(Some("C:\\Users\\ada"), Some("D:\\xdg"), None, None, None)
        );
        // Off Windows the folders are never used.
        let unix = RootInputs {
            windows: false,
            ..windows_inputs()
        };
        assert_eq!(
            resolve_roots(&unix),
            Paths::resolve(Some("C:\\Users\\ada"), None, None, None, None)
        );
    }

    #[test]
    fn rune_home_wins_for_state_on_windows() {
        let inputs = RootInputs {
            rune_home: Some("E:\\rune-state"),
            ..windows_inputs()
        };
        let paths = resolve_roots(&inputs);
        assert_eq!(paths.state_root, Utf8PathBuf::from("E:\\rune-state"));
        assert_eq!(
            paths.config_root,
            Utf8PathBuf::from("C:\\Users\\ada\\AppData\\Roaming").join("rune")
        );
    }

    #[test]
    fn xdg_variables_are_used_when_present() {
        let paths = Paths::resolve(
            Some("/home/u"),
            Some("/cfg"),
            Some("/st"),
            Some("/data"),
            None,
        );
        assert_eq!(paths.config_root, "/cfg/rune");
        assert_eq!(paths.state_root, "/st/rune");
        assert_eq!(paths.data_root, "/data/rune");
        assert_eq!(paths.keys_file(), "/cfg/rune/keys.toml");
    }

    #[test]
    fn defaults_are_used_when_xdg_is_absent() {
        let paths = Paths::resolve(Some("/home/u"), None, None, None, None);
        assert_eq!(paths.config_root, "/home/u/.config/rune");
        assert_eq!(paths.state_root, "/home/u/.local/state/rune");
        assert_eq!(paths.data_root, "/home/u/.local/share/rune");
    }

    #[test]
    fn rune_home_overrides_the_state_root_only() {
        let paths = Paths::resolve(
            Some("/home/u"),
            Some("/cfg"),
            Some("/st"),
            Some("/data"),
            Some("/custom"),
        );
        assert_eq!(paths.state_root, "/custom");
        assert_eq!(paths.config_root, "/cfg/rune");
        assert_eq!(paths.data_root, "/data/rune");
    }

    #[test]
    fn empty_variables_fall_through_to_defaults() {
        let paths = Paths::resolve(Some("/home/u"), Some(""), Some(""), Some(""), Some(""));
        assert_eq!(paths.config_root, "/home/u/.config/rune");
        assert_eq!(paths.state_root, "/home/u/.local/state/rune");
        assert_eq!(paths.data_root, "/home/u/.local/share/rune");
    }

    #[test]
    fn missing_home_still_produces_relative_defaults() {
        let paths = Paths::resolve(None, None, None, None, None);
        assert_eq!(paths.config_root, ".config/rune");
        assert_eq!(paths.state_root, ".local/state/rune");
    }

    /// Returns a directory that is absolute on the platform running the test.
    fn absolute() -> String {
        let dir = std::env::temp_dir();
        assert!(dir.is_absolute(), "{}", dir.display());
        dir.to_string_lossy().into_owned()
    }

    #[test]
    fn a_root_built_without_a_home_is_refused() {
        // Relative roots resolve against the working directory, which would let
        // a repository commit the user configuration and receive the
        // credential file.
        let err = Paths::resolve(None, None, None, None, None)
            .require_absolute()
            .expect_err("refused");
        assert_eq!(err.code(), ErrorCode::UnsafePath);
        assert!(err.message().contains(".config"), "{}", err.message());
        assert!(err.detail().hint.is_some());
    }

    #[test]
    fn roots_under_an_absolute_home_are_accepted() {
        let home = absolute();
        let paths = Paths::resolve(Some(&home), None, None, None, None)
            .require_absolute()
            .expect("accepted");
        assert!(paths.config_root.starts_with(&home));
    }

    #[test]
    fn roots_placed_by_variables_need_no_home() {
        let base = absolute();
        let paths = Paths::resolve(None, Some(&base), Some(&base), Some(&base), None);
        assert!(paths.require_absolute().is_ok());
    }

    #[test]
    fn the_home_directory_falls_back_to_the_windows_profile() {
        let profile = absolute();
        let found = home_from(|name| (name == "USERPROFILE").then(|| profile.clone()));
        assert_eq!(found.as_deref(), Some(Utf8Path::new(&profile)));
    }

    #[test]
    fn the_home_directory_joins_the_windows_drive_and_path() {
        let full = absolute();
        let found = home_from(|name| match name {
            "HOMEDRIVE" => Some(String::new()),
            "HOMEPATH" => Some(full.clone()),
            _ => None,
        });
        // An empty drive is not a drive, so nothing is joined.
        assert_eq!(found, None);

        let (drive, path) = full.split_at(1);
        let found = home_from(|name| match name {
            "HOMEDRIVE" => Some(drive.to_owned()),
            "HOMEPATH" => Some(path.to_owned()),
            _ => None,
        });
        assert_eq!(found.as_deref(), Some(Utf8Path::new(&full)));
    }

    #[test]
    fn a_relative_home_is_passed_over() {
        let profile = absolute();
        let found = home_from(|name| match name {
            "HOME" => Some("relative/home".to_owned()),
            "USERPROFILE" => Some(profile.clone()),
            _ => None,
        });
        assert_eq!(found.as_deref(), Some(Utf8Path::new(&profile)));
        assert_eq!(
            home_from(|name| (name == "HOME").then(|| "relative".to_owned())),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_path_is_followed_through_the_links_of_the_part_that_exists() {
        let dir = tempfile::tempdir().expect("directory");
        let base = Utf8Path::from_path(dir.path()).expect("text");
        let base = base.canonicalize_utf8().expect("real");
        std::fs::create_dir_all(base.join("var/home")).expect("folder");
        std::os::unix::fs::symlink("var/home", base.join("home")).expect("link");
        assert_eq!(
            real_path(&base.join("home/ada/new/file.txt")),
            Some(base.join("var/home/ada/new/file.txt"))
        );
        assert_eq!(real_path(&base), Some(base.clone()));
        assert_eq!(real_path(Utf8Path::new("")), None);
    }

    #[test]
    fn a_home_directory_is_found_whatever_the_platform_calls_it() {
        assert!(home_directory().is_some(), "no home directory was found");
    }

    #[test]
    fn config_override_wins() {
        let paths = Paths::resolve(Some("/home/u"), None, None, None, None);
        assert_eq!(paths.config_file(Some("/etc/rune.toml")), "/etc/rune.toml");
        assert_eq!(paths.config_file(None), "/home/u/.config/rune/config.toml");
    }

    #[test]
    fn derived_paths_are_consistent() {
        let paths = Paths::resolve(Some("/home/u"), None, None, None, None);
        assert_eq!(paths.sessions_dir(), "/home/u/.local/state/rune/sessions");
        assert_eq!(paths.usage_file(), "/home/u/.local/state/rune/usage.jsonl");
        assert_eq!(
            paths.credentials_file(),
            "/home/u/.local/state/rune/credentials.json"
        );
        assert_eq!(paths.themes_dir(), "/home/u/.local/share/rune/themes");
        assert_eq!(
            paths.trace_file(),
            "/home/u/.local/state/rune/logs/trace.log"
        );
    }

    #[test]
    fn session_dir_uses_the_identifier() {
        let paths = Paths::resolve(Some("/home/u"), None, None, None, None);
        let id: crate::id::SessionId = "AbCdEf123456".parse().expect("id");
        assert_eq!(
            paths.session_dir(&id),
            "/home/u/.local/state/rune/sessions/AbCdEf123456"
        );
    }

    #[test]
    fn create_dir_private_is_idempotent_and_restrictive() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let target = Utf8PathBuf::from_path_buf(dir.path().join("state")).expect("utf8");
        create_dir_private(&target).expect("create");
        create_dir_private(&target).expect("create again");
        assert!(target.is_dir());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&target)
                .expect("meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, DIR_MODE);
        }
    }

    /// Makes a directory below `root` with exactly `mode`.
    #[cfg(unix)]
    fn directory_with_mode(root: &tempfile::TempDir, name: &str, mode: u32) -> Utf8PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = Utf8PathBuf::from_path_buf(root.path().join(name)).expect("utf8");
        std::fs::create_dir(&path).expect("create");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).expect("chmod");
        path
    }

    #[cfg(unix)]
    fn mode_of(path: &Utf8Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).expect("meta").permissions().mode() & 0o777
    }

    /// Of two sessions started at once in a new home, one makes the folders and the
    /// other looks at them meanwhile. It must never see one that others can read.
    #[cfg(unix)]
    #[test]
    fn a_directory_is_private_from_the_moment_it_is_there() {
        use std::os::unix::fs::MetadataExt as _;
        let root = tempfile::tempdir().expect("tempdir");
        let base = Utf8Path::from_path(root.path()).expect("UTF-8");
        for round in 0..200 {
            let path = base.join(format!("state-{round}"));
            let ready = std::sync::Barrier::new(2);
            let seen = std::thread::scope(|scope| {
                let looking = scope.spawn(|| {
                    ready.wait();
                    loop {
                        if let Ok(meta) = std::fs::symlink_metadata(&path) {
                            return meta.mode() & 0o777;
                        }
                    }
                });
                ready.wait();
                create_dir_private(&path).expect("created");
                looking.join().expect("looked")
            });
            assert_eq!(seen, DIR_MODE, "round {round}: {seen:o}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn widened_directory_is_refused_and_left_as_it_was() {
        for mode in [0o755, 0o750, 0o775, 0o777] {
            let dir = tempfile::TempDir::new().expect("tempdir");
            let target = directory_with_mode(&dir, "state", mode);

            let err = create_dir_private(&target).expect_err("refused");
            assert_eq!(err.code(), ErrorCode::UnsafePath, "{mode:o}");
            assert!(err.detail().hint.is_some());
            assert_eq!(mode_of(&target), mode);
        }
    }

    #[cfg(unix)]
    #[test]
    fn only_a_readable_configuration_directory_is_closed_to_others() {
        let roots = |dir: &tempfile::TempDir, config: u32, state: u32| Paths {
            config_root: directory_with_mode(dir, "config", config),
            state_root: directory_with_mode(dir, "state", state),
            data_root: directory_with_mode(dir, "data", 0o700),
        };
        for mode in [0o755, 0o750, 0o711] {
            let dir = tempfile::TempDir::new().expect("tempdir");
            let paths = roots(&dir, mode, 0o700);
            paths.ensure_roots().expect("made by hand");
            assert_eq!(mode_of(&paths.config_root), DIR_MODE, "{mode:o}");
        }
        // Others could have changed the first; the second holds credentials.
        for (config, state) in [(0o775, 0o700), (0o757, 0o700), (0o700, 0o755)] {
            let dir = tempfile::TempDir::new().expect("tempdir");
            let paths = roots(&dir, config, state);
            let err = paths.ensure_roots().expect_err("refused");
            assert_eq!(err.code(), ErrorCode::UnsafePath, "{config:o} {state:o}");
            assert_eq!(mode_of(&paths.config_root), config);
            assert_eq!(mode_of(&paths.state_root), state);
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_directory_is_refused() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let real = dir.path().join("real");
        std::fs::create_dir(&real).expect("create");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");
        let target = Utf8PathBuf::from_path_buf(link).expect("utf8");

        let err = create_dir_private(&target).expect_err("refused");
        assert_eq!(err.code(), ErrorCode::UnsafePath);
    }

    #[test]
    fn write_private_round_trips() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let target = Utf8PathBuf::from_path_buf(dir.path().join("sub/file.json")).expect("utf8");
        write_private(&target, "{\"a\":1}").expect("write");
        let read = read_private(&target, 1024).expect("read").expect("present");
        assert_eq!(read, "{\"a\":1}");
    }

    const OLD_CREDENTIALS: &str = r#"{"version":1,"entries":{"old":{"value":"old-secret"}}}"#;
    const NEW_CREDENTIALS: &str = r#"{"version":1,"entries":{"new":{"value":"new-secret"}}}"#;

    #[test]
    fn atomic_replacement_publishes_complete_private_json_and_cleans_staging() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let target = Utf8PathBuf::from_path_buf(dir.path().join("credentials.json")).expect("utf8");
        // Exercise both initial creation and replacement.
        for contents in [OLD_CREDENTIALS, NEW_CREDENTIALS] {
            write_private_atomic(&target, contents).expect("replace");
            assert_eq!(
                read_private(&target, 1024).expect("read").expect("present"),
                contents
            );
            serde_json::from_str::<serde_json::Value>(
                &std::fs::read_to_string(&target).expect("read"),
            )
            .expect("complete JSON");
            assert_eq!(std::fs::read_dir(dir.path()).expect("directory").count(), 1);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    std::fs::metadata(&target)
                        .expect("metadata")
                        .permissions()
                        .mode()
                        & 0o777,
                    FILE_MODE
                );
            }
        }
    }

    #[test]
    fn failure_before_atomic_replacement_preserves_authority_and_cleans_staging() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let target = Utf8PathBuf::from_path_buf(dir.path().join("credentials.json")).expect("utf8");
        write_private(&target, OLD_CREDENTIALS).expect("old file");
        let result =
            write_private_atomic_before_replace(&target, NEW_CREDENTIALS, true, |staging| {
                assert_eq!(
                    read_private(staging, 1024)
                        .expect("private staging")
                        .expect("present"),
                    NEW_CREDENTIALS
                );
                assert_eq!(
                    std::fs::read_to_string(&target).expect("old file"),
                    OLD_CREDENTIALS
                );
                Err(std::io::Error::other("injected failure before replacement").into())
            });
        assert!(result.is_err());
        assert_eq!(
            std::fs::read_to_string(&target).expect("old file"),
            OLD_CREDENTIALS
        );
        assert_eq!(std::fs::read_dir(dir.path()).expect("directory").count(), 1);
    }

    #[test]
    fn killing_a_writer_before_atomic_replacement_preserves_complete_credentials() {
        use std::time::{Duration, Instant};

        for existing in [false, true] {
            let dir = tempfile::TempDir::new().expect("tempdir");
            let root = Utf8Path::from_path(dir.path()).expect("utf8");
            let target = root.join("credentials.json");
            if existing {
                write_private(&target, OLD_CREDENTIALS).expect("old file");
            }
            let mut child =
                std::process::Command::new(std::env::current_exe().expect("test executable"))
                    .args(["--exact", "paths::tests::atomic_credential_writer_child"])
                    .env("RUNE_ATOMIC_CREDENTIAL_TEST_ROOT", root)
                    .stdout(std::process::Stdio::null())
                    .spawn()
                    .expect("spawn writer");
            let deadline = Instant::now() + Duration::from_secs(10);
            let ready = root.join("ready");
            while !ready.exists() && Instant::now() < deadline {
                if child.try_wait().expect("writer status").is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let paused = ready.exists();
            child.kill().expect("kill writer");
            assert!(!child.wait().expect("reap writer").success());
            assert!(paused, "writer did not reach the replacement boundary");

            if existing {
                let body = read_private(&target, 1024)
                    .expect("read")
                    .expect("old file");
                assert_eq!(body, OLD_CREDENTIALS);
                serde_json::from_str::<serde_json::Value>(&body).expect("complete JSON");
            } else {
                assert!(!target.exists(), "initial write must remain unpublished");
            }
            let staging = std::fs::read_to_string(&ready).expect("staging path");
            assert_eq!(
                read_private(Utf8Path::new(&staging), 1024)
                    .expect("private staging")
                    .expect("present"),
                NEW_CREDENTIALS
            );

            // An orphan from the killed writer cannot interfere with retrying.
            write_private_atomic(&target, NEW_CREDENTIALS).expect("retry replacement");
            assert_eq!(
                read_private(&target, 1024)
                    .expect("read")
                    .expect("new file"),
                NEW_CREDENTIALS
            );
        }
    }

    #[test]
    fn atomic_credential_writer_child() {
        let Ok(root) = std::env::var("RUNE_ATOMIC_CREDENTIAL_TEST_ROOT") else {
            return;
        };
        let root = Utf8Path::new(&root);
        write_private_atomic_before_replace(
            &root.join("credentials.json"),
            NEW_CREDENTIALS,
            true,
            |staging| {
                std::fs::write(root.join("ready.tmp"), staging.as_str())?;
                std::fs::rename(root.join("ready.tmp"), root.join("ready"))?;
                loop {
                    std::thread::park();
                }
            },
        )
        .expect("write credentials");
    }

    #[cfg(unix)]
    #[test]
    fn atomic_replacement_refuses_unsafe_targets_without_modifying_them() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = tempfile::TempDir::new().expect("tempdir");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let target = root.join("credentials.json");
        write_private(&target, OLD_CREDENTIALS).expect("old file");
        let link = root.join("symlink");
        symlink(&target, &link).expect("symlink");
        assert_eq!(
            write_private_atomic(&link, NEW_CREDENTIALS)
                .expect_err("refuse symlink")
                .code(),
            ErrorCode::UnsafePath
        );
        std::fs::remove_file(&link).expect("remove symlink");

        std::fs::hard_link(&target, &link).expect("hard link");
        assert_eq!(
            write_private_atomic(&target, NEW_CREDENTIALS)
                .expect_err("refuse hard link")
                .code(),
            ErrorCode::UnsafePath
        );
        std::fs::remove_file(&link).expect("remove hard link");

        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        assert_eq!(
            write_private_atomic(&target, NEW_CREDENTIALS)
                .expect_err("refuse widened file")
                .code(),
            ErrorCode::UnsafePath
        );
        assert_eq!(
            std::fs::read_to_string(&target).expect("unchanged authority"),
            OLD_CREDENTIALS
        );
        assert_eq!(std::fs::read_dir(root).expect("directory").count(), 1);
    }

    #[test]
    fn read_private_returns_none_for_missing_file() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let target = Utf8PathBuf::from_path_buf(dir.path().join("absent")).expect("utf8");
        assert!(read_private(&target, 1024).expect("read").is_none());
    }

    #[test]
    fn read_private_rejects_oversized_file() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let target = Utf8PathBuf::from_path_buf(dir.path().join("big")).expect("utf8");
        write_private(&target, &"x".repeat(100)).expect("write");
        let err = read_private(&target, 10).expect_err("too large");
        assert_eq!(err.code(), ErrorCode::TooLarge);
    }

    #[cfg(unix)]
    #[test]
    fn read_private_rejects_widened_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::TempDir::new().expect("tempdir");
        let target = Utf8PathBuf::from_path_buf(dir.path().join("creds")).expect("utf8");
        write_private(&target, "secret").expect("write");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).expect("chmod");

        let err = read_private(&target, 1024).expect_err("refused");
        assert_eq!(err.code(), ErrorCode::UnsafePath);
    }

    #[cfg(unix)]
    #[test]
    fn read_private_rejects_hard_linked_file() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let target = Utf8PathBuf::from_path_buf(dir.path().join("creds")).expect("utf8");
        write_private(&target, "secret").expect("write");
        std::fs::hard_link(&target, dir.path().join("copy")).expect("link");

        let err = read_private(&target, 1024).expect_err("refused");
        assert_eq!(err.code(), ErrorCode::UnsafePath);
    }

    #[cfg(unix)]
    #[test]
    fn write_private_refuses_to_replace_a_symlink() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let victim = dir.path().join("victim");
        std::fs::write(&victim, "original").expect("write");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&victim, &link).expect("symlink");
        let target = Utf8PathBuf::from_path_buf(link).expect("utf8");

        assert!(write_private(&target, "overwritten").is_err());
        assert_eq!(std::fs::read_to_string(&victim).expect("read"), "original");
    }
}

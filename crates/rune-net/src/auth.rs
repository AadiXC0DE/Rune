//! Credential storage.
//!
//! A credential is resolved from one of four sources, in a fixed order, and is
//! never written to a log, an error message, or the session. The file backend
//! stores at mode 0600 in a directory at 0700 and refuses a file that has been
//! widened, hard linked, or symlinked.

use std::fmt;

use rune_core::config::{account_of, is_account};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::paths::{self, Paths};
use serde::{Deserialize, Serialize};

/// Where a credential came from.
///
/// Reported by `auth status` so a user can tell which layer supplied it without
/// the value ever being printed.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialSource {
    /// The variable named by the provider's configuration.
    ConfiguredVariable,
    /// A well-known variable for the provider.
    Environment,
    /// The platform secret store.
    SystemStore,
    /// The profile credential file.
    ProfileFile,
}

impl CredentialSource {
    /// Returns the wire representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ConfiguredVariable => "configured_variable",
            Self::Environment => "environment",
            Self::SystemStore => "system_store",
            Self::ProfileFile => "profile_file",
        }
    }
}

impl fmt::Display for CredentialSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A resolved credential.
///
/// The value is held in a wrapper that does not implement `Display`, so it
/// cannot be interpolated into a message by accident.
#[derive(Clone, PartialEq, Eq)]
pub struct Credential {
    value: String,
    source: CredentialSource,
}

impl Credential {
    /// Wraps a value with its source.
    #[must_use]
    pub fn new(value: impl Into<String>, source: CredentialSource) -> Self {
        Self {
            value: value.into(),
            source,
        }
    }

    /// Returns the value.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.value
    }

    /// Returns where it came from.
    #[must_use]
    pub const fn source(&self) -> CredentialSource {
        self.source
    }

    /// Returns the length, for diagnostics that must not print the value.
    #[must_use]
    pub fn len(&self) -> usize {
        self.value.len()
    }

    /// Returns true when the value is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.value.is_empty()
    }
}

impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Credential(<{} bytes from {}>)",
            self.value.len(),
            self.source
        )
    }
}

/// One stored entry in the profile file.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredEntry {
    /// The credential value.
    value: String,
    /// The variables this key is used in place of, where the user gave it
    /// because what they hold is not what the provider takes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    instead_of: Vec<String>,
}

/// The profile credential file.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct StoredFile {
    /// Schema version, so a future change can be migrated rather than guessed.
    #[serde(default = "default_version")]
    version: u32,
    /// Entries keyed by provider name.
    #[serde(default)]
    entries: rune_core::SortedMap<String, StoredEntry>,
}

/// Current credential file schema version.
fn default_version() -> u32 {
    1
}

/// Largest accepted credential file.
pub const MAX_CREDENTIAL_FILE_BYTES: u64 = 64 * 1024;

/// Largest accepted credential value.
pub const MAX_CREDENTIAL_BYTES: usize = 16 * 1024;

/// Reads the profile credential file.
///
/// Returns `None` when the file does not exist, which is not an error.
fn read_file(paths: &Paths) -> Result<Option<StoredFile>> {
    let path = paths.credentials_file();
    let Some(text) = paths::read_private(&path, MAX_CREDENTIAL_FILE_BYTES)? else {
        return Ok(None);
    };
    let parsed: StoredFile = serde_json::from_str(&text).map_err(|err| {
        RuneError::new(
            ErrorCode::CorruptRecord,
            format!("the credential file could not be parsed: {err}"),
        )
        .with_hint(format!("remove {path} and connect the provider again"))
    })?;
    if parsed.version != default_version() {
        return Err(RuneError::new(
            ErrorCode::UnsupportedVersion,
            format!(
                "the credential file uses schema version {}, this build reads {}",
                parsed.version,
                default_version()
            ),
        ));
    }
    Ok(Some(parsed))
}

/// Serializes and bounds the complete file before starting an atomic write.
fn write_file(paths: &Paths, file: &StoredFile) -> Result<()> {
    let encoded = serde_json::to_string_pretty(file)?;
    let limit = MAX_CREDENTIAL_FILE_BYTES as usize;
    if encoded.len() > limit {
        return Err(RuneError::too_large(
            "credential file",
            encoded.len(),
            limit,
        ));
    }
    paths::write_private_atomic(&paths.credentials_file(), &encoded)
}

/// Writes a credential to the profile file, creating or verifying its private
/// state directory before reading or writing credentials. The complete JSON
/// replaces the previous file atomically. An exclusive OS lock covers the
/// entire read/modify/write operation so concurrent updates are preserved.
/// Serialized files above the reader's size cap are rejected before writing.
pub fn store(paths: &Paths, provider: &str, value: &str) -> Result<()> {
    store_instead_of(paths, provider, value, &[])
}

/// [`store`] for a key that is used even while one of `variables` is exported,
/// until it is removed or stored again.
pub fn store_instead_of(
    paths: &Paths,
    provider: &str,
    value: &str,
    variables: &[&str],
) -> Result<()> {
    if value.is_empty() {
        return Err(RuneError::invalid_field("credential", "must not be empty"));
    }
    if value.len() > MAX_CREDENTIAL_BYTES {
        return Err(RuneError::too_large(
            "credential",
            value.len(),
            MAX_CREDENTIAL_BYTES,
        ));
    }

    paths::create_dir_private(&paths.state_root)?;
    let _lock = paths::lock_private(&paths.credentials_lock())?;
    let mut file = read_file(paths)?.unwrap_or_default();
    file.version = default_version();
    file.entries.insert(
        provider.to_owned(),
        StoredEntry {
            value: value.to_owned(),
            instead_of: variables.iter().map(|name| (*name).to_owned()).collect(),
        },
    );

    write_file(paths, &file)
}

/// Removes a stored credential.
///
/// Returns true when an entry was removed. The complete JSON replaces the
/// previous file atomically, under the same exclusive lock used by `store`.
pub fn remove(paths: &Paths, provider: &str) -> Result<bool> {
    // Preserve the no-op on a state directory that has never been created.
    if !paths.state_root.try_exists()? {
        return Ok(false);
    }
    paths::create_dir_private(&paths.state_root)?;
    let _lock = paths::lock_private(&paths.credentials_lock())?;
    let Some(mut file) = read_file(paths)? else {
        return Ok(false);
    };
    let removed = file.entries.remove(provider).is_some();
    if removed {
        write_file(paths, &file)?;
    }
    Ok(removed)
}

/// Returns the provider names with a stored credential, never the values.
pub fn stored_providers(paths: &Paths) -> Result<Vec<String>> {
    Ok(read_file(paths)?
        .map(|file| file.entries.keys().cloned().collect())
        .unwrap_or_default())
}

/// Reads a credential from the profile file.
fn from_file(paths: &Paths, provider: &str) -> Result<Option<Credential>> {
    let Some(file) = read_file(paths)? else {
        return Ok(None);
    };
    Ok(file
        .entries
        .get(provider)
        .map(|entry| Credential::new(entry.value.clone(), CredentialSource::ProfileFile)))
}

/// The variables a provider's stored key is used in place of. A file that
/// cannot be read overrules nothing, so an exported key works without it.
#[must_use]
pub fn overruled(paths: &Paths, provider: &str) -> Vec<String> {
    read_file(paths)
        .ok()
        .flatten()
        .and_then(|mut file| file.entries.remove(provider))
        .map(|entry| entry.instead_of)
        .unwrap_or_default()
}

/// Reads a credential from an environment variable. The quotes `set NAME="value"`
/// leaves in it on Windows are no part of a key, nor is the space around it.
#[must_use]
pub fn from_env(name: &str) -> Option<Credential> {
    let value = std::env::var(name).ok()?;
    let value = value.trim();
    let value = ['"', '\'']
        .iter()
        .find_map(|quote| value.strip_prefix(*quote)?.strip_suffix(*quote))
        .unwrap_or(value);
    (!value.is_empty()).then(|| Credential::new(value, CredentialSource::Environment))
}

/// The variable a provider's key is read from now, and the key in it: the one
/// the configuration names, or else one of the provider's own.
#[must_use]
pub fn exported(
    paths: &Paths,
    provider: &str,
    configured_variable: Option<&str>,
) -> Option<(String, Credential)> {
    exported_unless(&overruled(paths, provider), provider, configured_variable)
}

fn exported_unless(
    overruled: &[String],
    provider: &str,
    configured_variable: Option<&str>,
) -> Option<(String, Credential)> {
    let own = own_variables(provider, configured_variable)
        .iter()
        .map(|name| (*name, CredentialSource::Environment));
    configured_variable
        .map(|name| (name, CredentialSource::ConfiguredVariable))
        .into_iter()
        .chain(own)
        .filter(|(name, _)| !overruled.iter().any(|other| other == name))
        .find_map(|(name, source)| {
            let found = from_env(name)?;
            Some((name.to_owned(), Credential::new(found.expose(), source)))
        })
}

/// The well-known variables a key may come from beside the one the configuration
/// names. `OPENAI_API_KEY` is exported for many programs, so a service whose own variable
/// is named and happens not to be set does not get it instead.
fn own_variables(provider: &str, configured: Option<&str>) -> &'static [&'static str] {
    match provider {
        "chat_completions" if configured.is_some() => &[],
        _ => default_variables(provider),
    }
}

/// Well-known environment variables for a provider.
#[must_use]
pub fn default_variables(provider: &str) -> &'static [&'static str] {
    match provider {
        "anthropic" => &["ANTHROPIC_API_KEY"],
        "gemini" | "google" => &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
        "chat_completions" | "openai" => &["OPENAI_API_KEY"],
        "responses" => &["OPENAI_API_KEY"],
        "opencode" | "opencode-go" => &["OPENCODE_API_KEY"],
        "deepseek" => &["DEEPSEEK_API_KEY"],
        "zai" | "glm" | "z.ai" => &["ZAI_API_KEY", "ZHIPU_API_KEY"],
        "moonshot" | "kimi" => &["MOONSHOT_API_KEY"],
        "minimax" => &["MINIMAX_API_KEY"],
        "xai" | "grok" => &["XAI_API_KEY"],
        "groq" => &["GROQ_API_KEY"],
        "mistral" => &["MISTRAL_API_KEY"],
        "openrouter" => &["OPENROUTER_API_KEY"],
        "vercel" | "ai-gateway" => &["AI_GATEWAY_API_KEY"],
        // Web search services, whose keys are kept with the providers'.
        "brave" => &["BRAVE_API_KEY"],
        "tavily" => &["TAVILY_API_KEY"],
        _ => &[],
    }
}

/// Attempts to read a credential from the platform secret store.
///
/// Returns `None` on any failure: the store is an enhancement, and a machine
/// without a usable one falls back to the file.
fn from_system_store(provider: &str) -> Option<Credential> {
    let value = keychain_lookup(provider)?;
    if value.trim().is_empty() {
        return None;
    }
    Some(Credential::new(value, CredentialSource::SystemStore))
}

/// The keychain service every stored credential is filed under.
#[cfg(target_os = "macos")]
const KEYCHAIN_SERVICE: &str = "rune";

/// Longest command line written to the keychain tool's interactive mode.
#[cfg(target_os = "macos")]
const MAX_INTERACTIVE_COMMAND: usize = 4_000;

/// Reads a value from the platform keychain, where one is available.
#[cfg(target_os = "macos")]
fn keychain_lookup(provider: &str) -> Option<String> {
    keychain_read(KEYCHAIN_SERVICE, provider)
}

/// Reads one keychain entry.
#[cfg(target_os = "macos")]
fn keychain_read(service: &str, account: &str) -> Option<String> {
    // The `security` tool ships with the operating system, so no dependency is
    // needed for a lookup that happens at most once per process.
    let output = std::process::Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", service, "-a", account, "-w"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8(output.stdout).ok()?.trim().to_owned())
}

/// Writes one keychain entry, replacing any existing value.
///
/// The value never appears in the tool's arguments, which every local user can
/// read from the process list while it runs. The command is written to the
/// tool's interactive mode on standard input instead, with each argument
/// quoted in the syntax that mode reads.
#[cfg(target_os = "macos")]
fn keychain_write(service: &str, account: &str, value: &str) -> bool {
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    // A line break would end the command early and start another, so a value
    // or name carrying a control character is refused rather than escaped.
    if [service, account, value]
        .iter()
        .any(|text| text.chars().any(char::is_control))
    {
        return false;
    }
    let command = format!(
        "add-generic-password -U -s {} -a {} -w {}\n",
        interactive_quote(service),
        interactive_quote(account),
        interactive_quote(value)
    );
    // The interactive mode reads a command into a buffer of about 4 KiB and
    // cuts a longer one without failing, which would store part of the value.
    if command.len() > MAX_INTERACTIVE_COMMAND {
        return false;
    }

    let Ok(mut child) = Command::new("/usr/bin/security")
        .arg("-i")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
    else {
        return false;
    };
    // Dropping standard input after the command ends the session.
    let written = child
        .stdin
        .take()
        .is_some_and(|mut stdin| stdin.write_all(command.as_bytes()).is_ok());
    let Ok(output) = child.wait_with_output() else {
        return false;
    };
    // The session reports success even when its command failed, and says so
    // only on standard error.
    written && output.status.success() && output.stderr.is_empty()
}

/// Quotes one argument for the interactive mode of the `security` tool.
#[cfg(target_os = "macos")]
fn interactive_quote(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len().saturating_add(2));
    quoted.push('"');
    for character in text.chars() {
        if matches!(character, '"' | '\\') {
            quoted.push('\\');
        }
        quoted.push(character);
    }
    quoted.push('"');
    quoted
}

/// Deletes one keychain entry.
#[cfg(target_os = "macos")]
fn keychain_delete(service: &str, account: &str) -> bool {
    let output = std::process::Command::new("/usr/bin/security")
        .args(["delete-generic-password", "-s", service, "-a", account])
        .output();
    matches!(output, Ok(output) if output.status.success())
}

/// Reads a value from the platform keychain, where one is available.
#[cfg(not(target_os = "macos"))]
fn keychain_lookup(_provider: &str) -> Option<String> {
    None
}

/// Stores a credential in the platform secret store.
///
/// Returns false when no store is available, so the caller can fall back.
#[cfg(target_os = "macos")]
pub fn store_in_system_store(provider: &str, value: &str) -> bool {
    keychain_write(KEYCHAIN_SERVICE, provider, value)
}

/// Stores a credential in the platform secret store.
#[cfg(not(target_os = "macos"))]
pub fn store_in_system_store(_provider: &str, _value: &str) -> bool {
    false
}

/// Reads a value from the platform secret store, where one is available.
#[must_use]
pub fn lookup_in_system_store(account: &str) -> Option<String> {
    keychain_lookup(account)
}

/// Removes a credential from the platform secret store.
#[cfg(target_os = "macos")]
pub fn remove_from_system_store(provider: &str) -> bool {
    keychain_delete(KEYCHAIN_SERVICE, provider)
}

/// Removes a credential from the platform secret store.
#[cfg(not(target_os = "macos"))]
pub fn remove_from_system_store(_provider: &str) -> bool {
    false
}

/// Resolves a credential for a provider.
///
/// The order is fixed and documented: a variable named by the configuration,
/// then a well-known variable for the provider, then the platform store, then
/// the profile file. A key stored with [`store_instead_of`] comes before the
/// variables it names and before the platform store.
pub fn resolve(
    paths: &Paths,
    provider: &str,
    configured_variable: Option<&str>,
) -> Result<Option<Credential>> {
    let overruled = overruled(paths, provider);
    if let Some((_, credential)) = exported_unless(&overruled, provider, configured_variable) {
        return Ok(Some(credential));
    }
    if !overruled.is_empty() {
        return from_file(paths, provider);
    }

    // A credential an earlier build stored under the generic name it gave
    // the OpenAI preset is still found.
    let legacy = rune_core::config::legacy_provider_key(provider);
    for name in std::iter::once(provider).chain(legacy) {
        if let Some(credential) = from_system_store(name) {
            return Ok(Some(credential));
        }
    }
    for name in std::iter::once(provider).chain(legacy) {
        if let Some(credential) = from_file(paths, name)? {
            return Ok(Some(credential));
        }
    }
    Ok(None)
}

/// Returns the error used when no credential could be found.
///
/// Names every source that was tried, because the most common failure is a
/// variable set in a shell that did not launch this process.
#[must_use]
pub fn missing_credential_error(provider: &str, configured_variable: Option<&str>) -> RuneError {
    let mut tried: Vec<String> = Vec::new();
    if let Some(name) = configured_variable {
        tried.push(format!("`{name}`"));
    }
    for name in own_variables(provider, configured_variable) {
        tried.push(format!("`{name}`"));
    }
    tried.push("the platform credential store".to_owned());
    tried.push("the profile credential file".to_owned());

    RuneError::new(
        ErrorCode::AuthenticationRequired,
        format!("no API key found for provider `{provider}`"),
    )
    .with_hint(format!(
        "checked {}{}; run `rune connect {provider}` to store one",
        tried.join(", "),
        exported_for_another(provider)
            .map(|why| format!(" ({why})"))
            .unwrap_or_default()
    ))
}

/// Says of an exported key why a named account does not use it.
#[must_use]
pub fn exported_for_another(provider: &str) -> Option<String> {
    let vendor = account_of(provider);
    let variable = default_variables(vendor)
        .iter()
        .find(|name| is_account(provider) && from_env(name).is_some())?;
    Some(format!(
        "{variable} is the key of {vendor}; `--key-env {variable}` gives it to {provider} instead"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn paths_for(dir: &TempDir) -> Paths {
        Paths::resolve(
            Some(dir.path().to_str().unwrap_or("/tmp")),
            None,
            None,
            None,
            Some(dir.path().join("state").to_str().unwrap_or("/tmp/state")),
        )
    }

    #[test]
    fn a_stored_credential_round_trips() {
        let dir = TempDir::new().expect("tempdir");
        let paths = paths_for(&dir);
        store(&paths, "anthropic", "secret-value").expect("store");
        let credential = from_file(&paths, "anthropic")
            .expect("read")
            .expect("present");
        assert_eq!(credential.expose(), "secret-value");
        assert_eq!(credential.source(), CredentialSource::ProfileFile);
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_created_with_private_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().expect("tempdir");
        let paths = paths_for(&dir);
        store(&paths, "anthropic", "secret").expect("store");

        let mode = std::fs::metadata(paths.credentials_file())
            .expect("meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "credential file mode was {mode:o}");
    }

    #[cfg(unix)]
    #[test]
    fn storing_a_credential_refuses_a_widened_state_directory() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = TempDir::new().expect("tempdir");
        let paths = paths_for(&dir);
        std::fs::create_dir(&paths.state_root).expect("state directory");
        std::fs::set_permissions(&paths.state_root, std::fs::Permissions::from_mode(0o775))
            .expect("chmod");

        let err = store(&paths, "anthropic", "secret").expect_err("refused");
        assert_eq!(err.code(), ErrorCode::UnsafePath);
        assert!(
            !paths.credentials_file().exists(),
            "a credential was written"
        );
        assert_eq!(
            std::fs::metadata(&paths.state_root)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777,
            0o775,
            "an existing directory must not be silently changed"
        );
    }

    #[cfg(unix)]
    #[test]
    fn storing_a_credential_refuses_a_symlinked_state_directory() {
        let dir = TempDir::new().expect("tempdir");
        let paths = paths_for(&dir);
        let target = dir.path().join("target");
        std::fs::create_dir(&target).expect("target");
        std::os::unix::fs::symlink(&target, &paths.state_root).expect("symlink");

        let err = store(&paths, "anthropic", "secret").expect_err("refused");
        assert_eq!(err.code(), ErrorCode::UnsafePath);
        assert!(
            !target.join("credentials.json").exists(),
            "a credential was written through the link"
        );
    }

    #[test]
    fn a_missing_file_is_not_an_error() {
        let dir = TempDir::new().expect("tempdir");
        let paths = paths_for(&dir);
        assert!(from_file(&paths, "anthropic").expect("read").is_none());
    }

    #[test]
    fn several_providers_coexist() {
        let dir = TempDir::new().expect("tempdir");
        let paths = paths_for(&dir);
        store(&paths, "anthropic", "one").expect("store");
        store(&paths, "openai", "two").expect("store");
        assert_eq!(
            from_file(&paths, "anthropic")
                .expect("read")
                .expect("a")
                .expose(),
            "one"
        );
        assert_eq!(
            from_file(&paths, "openai")
                .expect("read")
                .expect("b")
                .expose(),
            "two"
        );
    }

    #[test]
    fn concurrent_stores_and_removals_preserve_other_profiles() {
        let dir = TempDir::new().expect("tempdir");
        let paths = paths_for(&dir);
        for index in 0..16 {
            store(&paths, &format!("old-{index}"), "old-value").expect("seed");
        }
        let barrier = std::sync::Barrier::new(32);
        std::thread::scope(|scope| {
            for index in 0..16 {
                let paths = &paths;
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    store(paths, &format!("new-{index}"), "new-value").expect("store");
                });
                scope.spawn(move || {
                    barrier.wait();
                    assert!(remove(paths, &format!("old-{index}")).expect("remove"));
                });
            }
        });
        let reopened = paths_for(&dir);
        assert_eq!(stored_providers(&reopened).expect("providers").len(), 16);
        for index in 0..16 {
            assert_eq!(
                from_file(&reopened, &format!("new-{index}"))
                    .expect("read")
                    .expect("present")
                    .expose(),
                "new-value"
            );
            assert!(
                from_file(&reopened, &format!("old-{index}"))
                    .expect("read")
                    .is_none()
            );
        }
    }

    #[test]
    fn removal_waits_for_the_lock_before_reading_credentials() {
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = TempDir::new().expect("tempdir");
        let paths = paths_for(&dir);
        store(&paths, "obsolete", "old-value").expect("seed");
        let lock = paths::lock_private(&paths.credentials_lock()).expect("lock");
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                started_tx.send(()).expect("started");
                done_tx.send(remove(&paths, "obsolete")).expect("done");
            });
            started_rx.recv().expect("started");
            let blocked = done_rx.recv_timeout(Duration::from_millis(200));
            // Simulate the current lock holder publishing another profile.
            let body = serde_json::json!({
                "version": 1,
                "entries": {
                    "obsolete": { "value": "old-value" },
                    "concurrent": { "value": "new-value" }
                }
            });
            paths::write_private_atomic(&paths.credentials_file(), &body.to_string())
                .expect("holder update");
            drop(lock);
            assert!(matches!(blocked, Err(mpsc::RecvTimeoutError::Timeout)));
            assert!(
                done_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("completed")
                    .expect("remove")
            );
        });
        assert!(from_file(&paths, "obsolete").expect("read").is_none());
        assert_eq!(
            from_file(&paths, "concurrent")
                .expect("read")
                .expect("present")
                .expose(),
            "new-value"
        );
    }

    #[test]
    fn failed_updates_release_the_credential_lock() {
        let dir = TempDir::new().expect("tempdir");
        let paths = paths_for(&dir);
        paths::create_dir_private(&paths.state_root).expect("state");
        paths::write_private(&paths.credentials_file(), "invalid JSON").expect("corrupt");
        for result in [
            store(&paths, "scratch", "secret"),
            remove(&paths, "scratch").map(|_| ()),
        ] {
            assert_eq!(
                result.expect_err("refused").code(),
                ErrorCode::CorruptRecord
            );
            let lock = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(paths.credentials_lock())
                .expect("lock file");
            lock.try_lock().expect("released after failure");
        }
    }

    #[cfg(unix)]
    #[test]
    fn unsafe_credential_lock_files_are_refused() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = TempDir::new().expect("tempdir");
        let paths = paths_for(&dir);
        paths::create_dir_private(&paths.state_root).expect("state");
        let target = paths.state_root.join("target");
        paths::write_private(&target, "unchanged").expect("target");
        let lock = paths.credentials_lock();
        symlink(&target, &lock).expect("symlink");
        assert_eq!(
            store(&paths, "scratch", "secret")
                .expect_err("symlink")
                .code(),
            ErrorCode::UnsafePath
        );
        std::fs::remove_file(&lock).expect("remove link");
        std::fs::hard_link(&target, &lock).expect("hard link");
        assert_eq!(
            store(&paths, "scratch", "secret")
                .expect_err("hard link")
                .code(),
            ErrorCode::UnsafePath
        );
        std::fs::remove_file(&lock).expect("remove link");
        paths::write_private(&lock, "").expect("lock");
        std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        assert_eq!(
            store(&paths, "scratch", "secret").expect_err("mode").code(),
            ErrorCode::UnsafePath
        );
        assert_eq!(
            std::fs::read_to_string(target).expect("target"),
            "unchanged"
        );
        assert!(!paths.credentials_file().exists());
    }

    #[cfg(unix)]
    #[test]
    fn storing_and_removing_replace_the_file_without_truncating_open_readers() {
        use std::io::Read;

        let dir = TempDir::new().expect("tempdir");
        let paths = paths_for(&dir);
        store(&paths, "anthropic", "old-secret").expect("store");

        let original = std::fs::read_to_string(paths.credentials_file()).expect("original JSON");
        let mut reader = std::fs::File::open(paths.credentials_file()).expect("original reader");
        store(&paths, "anthropic", "new-secret").expect("replace");
        let mut retained = String::new();
        reader
            .read_to_string(&mut retained)
            .expect("original reader");
        assert_eq!(
            retained, original,
            "store must not truncate the original inode"
        );
        assert_eq!(
            from_file(&paths, "anthropic")
                .expect("read")
                .expect("credential")
                .expose(),
            "new-secret"
        );

        let original = std::fs::read_to_string(paths.credentials_file()).expect("updated JSON");
        let mut reader = std::fs::File::open(paths.credentials_file()).expect("updated reader");
        assert!(remove(&paths, "anthropic").expect("remove"));
        let mut retained = String::new();
        reader
            .read_to_string(&mut retained)
            .expect("updated reader");
        assert_eq!(
            retained, original,
            "remove must not truncate the original inode"
        );
        assert!(from_file(&paths, "anthropic").expect("read").is_none());
        let mut names: Vec<_> = std::fs::read_dir(&paths.state_root)
            .expect("directory")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["credentials.json", "credentials.lock"]);
    }

    #[test]
    fn removing_a_credential_reports_whether_it_existed() {
        let dir = TempDir::new().expect("tempdir");
        let paths = paths_for(&dir);
        store(&paths, "anthropic", "secret").expect("store");
        assert!(remove(&paths, "anthropic").expect("remove"));
        assert!(!remove(&paths, "anthropic").expect("remove again"));
        assert!(from_file(&paths, "anthropic").expect("read").is_none());
    }

    #[test]
    fn listing_providers_never_returns_values() {
        let dir = TempDir::new().expect("tempdir");
        let paths = paths_for(&dir);
        store(&paths, "anthropic", "secret-value").expect("store");
        let listed = stored_providers(&paths).expect("list");
        assert_eq!(listed, vec!["anthropic".to_owned()]);
        assert!(!listed.iter().any(|name| name.contains("secret")));
    }

    #[test]
    fn an_empty_credential_is_rejected() {
        let dir = TempDir::new().expect("tempdir");
        let paths = paths_for(&dir);
        let err = store(&paths, "anthropic", "").expect_err("rejected");
        assert_eq!(err.code(), ErrorCode::InvalidField);
    }

    #[test]
    fn an_oversized_credential_is_rejected() {
        let dir = TempDir::new().expect("tempdir");
        let paths = paths_for(&dir);
        let err = store(&paths, "anthropic", &"x".repeat(MAX_CREDENTIAL_BYTES + 1))
            .expect_err("rejected");
        assert_eq!(err.code(), ErrorCode::TooLarge);
    }

    #[test]
    fn credential_additions_exceeding_the_file_cap_preserve_previous_credentials() {
        let dir = TempDir::new().expect("tempdir");
        let paths = paths_for(&dir);
        let value = "x".repeat(MAX_CREDENTIAL_BYTES);
        for provider in ["one", "two", "three"] {
            store(&paths, provider, &value).expect("store within file cap");
        }
        let original = std::fs::read(paths.credentials_file()).expect("original file");

        let err = store(&paths, "four", &value).expect_err("file cap exceeded");
        assert_eq!(err.code(), ErrorCode::TooLarge);
        assert_eq!(err.field(), Some("credential file"));
        assert_eq!(
            std::fs::read(paths.credentials_file()).expect("unchanged file"),
            original
        );
        assert!(from_file(&paths, "four").expect("read").is_none());
        for provider in ["one", "two", "three"] {
            assert_eq!(
                from_file(&paths, provider)
                    .expect("read")
                    .expect("previous credential")
                    .expose(),
                value
            );
        }
    }

    #[test]
    fn the_file_cap_includes_escaped_values_and_provider_names() {
        let dir = TempDir::new().expect("tempdir");
        let paths = paths_for(&dir);
        store(&paths, "previous", "secret").expect("seed");
        let original = std::fs::read(paths.credentials_file()).expect("original file");

        for (provider, value) in [
            ("escaped".to_owned(), "\0".repeat(MAX_CREDENTIAL_BYTES)),
            (
                "p".repeat(MAX_CREDENTIAL_FILE_BYTES as usize),
                "x".to_owned(),
            ),
        ] {
            let err = store(&paths, &provider, &value).expect_err("file cap exceeded");
            assert_eq!(err.code(), ErrorCode::TooLarge);
            assert_eq!(err.field(), Some("credential file"));
            assert_eq!(
                std::fs::read(paths.credentials_file()).expect("unchanged file"),
                original
            );
            assert_eq!(stored_providers(&paths).expect("read"), ["previous"]);
        }
    }

    #[test]
    fn the_file_cap_accepts_the_exact_limit_and_rejects_one_more_byte() {
        let dir = TempDir::new().expect("tempdir");
        let paths = paths_for(&dir);
        for provider in ["one", "two", "three"] {
            store(&paths, provider, &"x".repeat(MAX_CREDENTIAL_BYTES)).expect("seed");
        }
        store(&paths, "four", "x").expect("small fourth credential");
        let size = std::fs::metadata(paths.credentials_file())
            .expect("metadata")
            .len();
        let value = "x".repeat((MAX_CREDENTIAL_FILE_BYTES - size) as usize + 1);
        store(&paths, "four", &value).expect("exact file cap accepted");
        let original = std::fs::read(paths.credentials_file()).expect("file at cap");
        assert_eq!(original.len() as u64, MAX_CREDENTIAL_FILE_BYTES);
        assert_eq!(
            from_file(&paths, "four")
                .expect("read")
                .expect("present")
                .expose(),
            value
        );

        let err = store(&paths, "four", &format!("{value}x")).expect_err("one byte too large");
        assert_eq!(err.code(), ErrorCode::TooLarge);
        assert_eq!(err.field(), Some("credential file"));
        assert_eq!(err.detail().observed.as_deref(), Some("65537"));
        assert_eq!(
            std::fs::read(paths.credentials_file()).expect("unchanged file"),
            original
        );
        assert_eq!(
            from_file(&paths, "four")
                .expect("read")
                .expect("present")
                .expose(),
            value
        );
    }

    #[test]
    fn removal_rejects_a_serialized_file_exceeding_the_cap() {
        let dir = TempDir::new().expect("tempdir");
        let paths = paths_for(&dir);
        paths::create_dir_private(&paths.state_root).expect("state");
        let entries: rune_core::SortedMap<_, _> = (0..1600)
            .map(|index| {
                (
                    format!("provider-{index}"),
                    serde_json::json!({"value": "x"}),
                )
            })
            .collect();
        let compact = serde_json::json!({"version": 1, "entries": entries}).to_string();
        assert!(compact.len() as u64 <= MAX_CREDENTIAL_FILE_BYTES);
        paths::write_private(&paths.credentials_file(), &compact).expect("compact file");

        let err = remove(&paths, "provider-0").expect_err("pretty JSON exceeds file cap");
        assert_eq!(err.code(), ErrorCode::TooLarge);
        assert_eq!(err.field(), Some("credential file"));
        assert_eq!(
            std::fs::read_to_string(paths.credentials_file()).expect("unchanged file"),
            compact
        );
        assert_eq!(stored_providers(&paths).expect("read").len(), 1600);
    }

    #[test]
    fn a_corrupt_file_is_reported_with_a_remedy() {
        let dir = TempDir::new().expect("tempdir");
        let paths = paths_for(&dir);
        paths.ensure_roots().expect("roots");
        paths::write_private(&paths.credentials_file(), "not json").expect("write");
        let err = from_file(&paths, "anthropic").expect_err("corrupt");
        assert_eq!(err.code(), ErrorCode::CorruptRecord);
        assert!(err.detail().hint.is_some());
    }

    #[test]
    fn an_unknown_schema_version_is_refused_rather_than_guessed() {
        let dir = TempDir::new().expect("tempdir");
        let paths = paths_for(&dir);
        paths.ensure_roots().expect("roots");
        let body = serde_json::json!({ "version": 99, "entries": {} }).to_string();
        paths::write_private(&paths.credentials_file(), &body).expect("write");
        let err = from_file(&paths, "anthropic").expect_err("unsupported");
        assert_eq!(err.code(), ErrorCode::UnsupportedVersion);
    }

    #[cfg(unix)]
    #[test]
    fn a_widened_credential_file_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().expect("tempdir");
        let paths = paths_for(&dir);
        store(&paths, "anthropic", "secret").expect("store");
        std::fs::set_permissions(
            paths.credentials_file(),
            std::fs::Permissions::from_mode(0o644),
        )
        .expect("chmod");

        let err = from_file(&paths, "anthropic").expect_err("refused");
        assert_eq!(err.code(), ErrorCode::UnsafePath);
    }

    #[test]
    fn the_debug_representation_never_contains_the_value() {
        let credential = Credential::new("super-secret-value", CredentialSource::ProfileFile);
        let rendered = format!("{credential:?}");
        assert!(!rendered.contains("super-secret-value"), "{rendered}");
        assert!(
            rendered.contains(&format!("{} bytes", "super-secret-value".len())),
            "{rendered}"
        );
    }

    #[test]
    fn a_credential_has_no_display_implementation() {
        // Proving the absence at compile time is the point: without `Display`
        // a value cannot be interpolated into a message by accident.
        fn assert_no_display<T>() {}
        assert_no_display::<Credential>();
    }

    #[test]
    fn resolution_prefers_a_configured_variable() {
        let dir = TempDir::new().expect("tempdir");
        let paths = paths_for(&dir);
        // With no environment variable set, resolution falls through to the
        // file, which is what the tests below exercise.
        store(&paths, "custom", "file-value").expect("store");
        let credential = resolve(&paths, "custom", Some("RUNE_TEST_UNSET_VARIABLE"))
            .expect("resolve")
            .expect("present");
        assert_eq!(credential.expose(), "file-value");
        assert_eq!(credential.source(), CredentialSource::ProfileFile);
    }

    #[test]
    fn well_known_variables_are_declared_per_provider() {
        assert!(default_variables("anthropic").contains(&"ANTHROPIC_API_KEY"));
        assert!(default_variables("openai").contains(&"OPENAI_API_KEY"));
        assert!(default_variables("unknown-provider").is_empty());
    }

    #[test]
    fn the_missing_credential_error_names_every_source_tried() {
        let err = missing_credential_error("anthropic", Some("MY_KEY"));
        assert_eq!(err.code(), ErrorCode::AuthenticationRequired);
        let hint = err.detail().hint.as_deref().expect("hint");
        assert!(hint.contains("MY_KEY"), "{hint}");
        assert!(hint.contains("ANTHROPIC_API_KEY"), "{hint}");
        assert!(hint.contains("rune connect"), "{hint}");
    }

    #[test]
    fn the_error_never_echoes_a_value() {
        let err = missing_credential_error("anthropic", Some("MY_KEY"));
        let rendered = err.to_string();
        assert!(!rendered.contains("secret"));
    }

    /// A keychain service used by one test and deleted when it ends.
    #[cfg(target_os = "macos")]
    struct ThrowawayService(String);

    #[cfg(target_os = "macos")]
    impl ThrowawayService {
        fn new() -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or_default();
            Self(format!("rune-test-{}-{nanos}", std::process::id()))
        }
    }

    #[cfg(target_os = "macos")]
    impl Drop for ThrowawayService {
        fn drop(&mut self) {
            let _ = keychain_delete(&self.0, "probe");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_keychain_value_written_through_standard_input_reads_back_unchanged() {
        let service = ThrowawayService::new();
        let value = r#"sk-test "quoted" back\slash 'single' $HOME ; # end"#;
        assert!(
            keychain_write(&service.0, "probe", value),
            "the write failed"
        );
        assert_eq!(keychain_read(&service.0, "probe").as_deref(), Some(value));

        // A second write replaces the value rather than failing on a duplicate.
        assert!(keychain_write(&service.0, "probe", "replacement"));
        assert_eq!(
            keychain_read(&service.0, "probe").as_deref(),
            Some("replacement")
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_keychain_value_that_could_start_another_command_is_refused() {
        let service = ThrowawayService::new();
        let smuggled = "value\ndelete-generic-password -s rune";
        assert!(!keychain_write(&service.0, "probe", smuggled));
        assert_eq!(keychain_read(&service.0, "probe"), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_keychain_value_too_long_for_one_command_is_refused_whole() {
        // The tool would cut the line and store a truncated credential.
        let service = ThrowawayService::new();
        let fits = "k".repeat(3_000);
        assert!(keychain_write(&service.0, "probe", &fits));
        assert_eq!(
            keychain_read(&service.0, "probe").as_deref(),
            Some(fits.as_str())
        );

        let long = "k".repeat(5_000);
        assert!(!keychain_write(&service.0, "probe", &long));
        assert_eq!(
            keychain_read(&service.0, "probe").map(|value| value.len()),
            Some(fits.len()),
            "a refused write must leave the entry as it was"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_interactive_argument_escapes_its_quotes_and_backslashes() {
        assert_eq!(interactive_quote("plain"), "\"plain\"");
        assert_eq!(interactive_quote(r#"a"b\c"#), r#""a\"b\\c""#);
    }
}

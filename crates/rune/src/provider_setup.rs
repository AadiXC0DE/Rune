//! Connecting a provider and listing the models it offers.
//!
//! Authenticated connections write credentials to the private profile file
//! without echoing them. The endpoint, the model, and the variable a credential
//! comes from are reported, so a user can see what the harness will use without
//! reading the stored secret.

use std::fmt::Write as _;

use rune_core::SortedMap;
use rune_core::config::{Provider, Settings, account_of, is_account};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::paths::Paths;
use rune_net::auth::{self, CredentialSource};
use rune_net::catalog::{Catalog, CatalogSource, ModelMetadata};
use rune_net::compat::DataPolicy;
use rune_net::error::{FailureKind, NetError, NetResult};
use rune_net::providers;
pub use rune_net::providers::{dialect_for, endpoint};

use crate::config_edit;
use crate::config_lines::Edit;
use crate::model_limits::LimitSource;

/// Endpoint used when a provider is connected without one given.
///
/// A provider whose dialect is OpenAI-compatible has no single home, so it has
/// no default: requiring the endpoint is what keeps a request from being sent
/// somewhere the user never named.
#[must_use]
pub fn default_base_url(provider: &Provider) -> Option<&'static str> {
    // Read from the provider table rather than restated, so the endpoint the
    // connection command offers and the one the transport uses cannot drift.
    // A compatible or named endpoint has no single home and returns `None`,
    // because guessing one would send a request somewhere never named.
    providers::base_url(provider.as_str())
}

/// Returns the endpoint a configured provider is reached at.
///
/// A configured `base_url` wins. A provider the table knows falls back to its
/// published endpoint, so naming the provider in a flag, a variable, or a
/// hand-written configuration is enough, and `rune connect` writing the URL
/// down is a convenience rather than a requirement.
#[must_use]
pub fn configured_base_url(settings: &Settings) -> Option<String> {
    if crate::chatgpt::signs_in(settings.provider.as_str()) {
        return Some(crate::chatgpt::api_url());
    }
    settings.base_url.clone().or_else(|| {
        default_base_url(&settings.provider)
            .map(|usual| own_address(settings.provider.as_str(), usual))
    })
}

/// Where a local server listens on this machine: at its usual address, unless
/// the variable the server itself reads says another.
pub fn own_address(name: &str, usual: &str) -> String {
    (name == "ollama")
        .then(|| std::env::var("OLLAMA_HOST").ok())
        .flatten()
        .and_then(|host| providers::ollama_address(&host))
        .unwrap_or_else(|| usual.to_owned())
}

/// Returns the endpoint a configured provider is reached at, or why there is
/// none.
pub fn require_base_url(settings: &Settings) -> Result<String> {
    settings.require_valid_user_config()?;
    configured_base_url(settings).ok_or_else(|| {
        if !settings.provider.is_configured() {
            return RuneError::new(ErrorCode::InvalidConfiguration, "no provider is connected")
                .with_hint("run `rune connect` to set one up");
        }
        RuneError::new(
            ErrorCode::InvalidConfiguration,
            format!(
                "no endpoint is configured for provider `{}`",
                settings.provider
            ),
        )
        .with_hint("set `base_url` in the user config, or run `rune connect`")
    })
}

/// Resolves the configured endpoint, skipping all credential sources when anonymous.
pub fn configured_endpoint(
    settings: &Settings,
    paths: &Paths,
) -> Result<rune_net::transport::Endpoint> {
    let base_url = require_base_url(settings)?;
    let agreed = agreed_plain_http(settings, &base_url);
    rune_net::transport::validate_url_agreed(&base_url, agreed.as_deref())?;
    let configured = configured_headers(settings);
    if settings.anonymous {
        let mut anonymous =
            rune_net::transport::Endpoint::anonymous_agreed(&base_url, agreed.as_deref())?;
        anonymous.headers = endpoint(
            &settings.provider,
            &base_url,
            "",
            settings.offline,
            &configured,
        )
        .headers;
        return traced(settings, anonymous.offline(settings.offline));
    }
    let provider = settings.provider.as_str();
    // Both would be given the key of the other. No server can be connected under such a
    // name now, but one may be from before.
    if let Some(service) = crate::search_service::Service::named(provider) {
        return Err(RuneError::new(
            ErrorCode::InvalidConfiguration,
            format!(
                "nothing was sent: {provider} is also the name of a search service, and its key \
                 would go to this server"
            ),
        )
        .with_hint(format!(
            "give the server another name: `rune connect my-{} --url {base_url}`",
            service.name()
        )));
    }
    let signs_in = crate::chatgpt::signs_in(provider);
    let credential = if signs_in {
        // Read for each request instead: it lasts an hour, a session longer.
        crate::chatgpt::account::check(paths, provider)?;
        String::new()
    } else {
        auth::resolve(paths, provider, settings.api_key_env.as_deref())?
            .ok_or_else(|| {
                auth::missing_credential_error(provider, settings.api_key_env.as_deref())
            })?
            .expose()
            .to_owned()
    };
    let mut endpoint = endpoint(
        &settings.provider,
        &base_url,
        &credential,
        settings.offline,
        &configured,
    );
    endpoint.plain_http = agreed;
    if signs_in {
        let (paths, provider) = (paths.clone(), provider.to_owned());
        endpoint.renewed = Some(std::sync::Arc::new(move || {
            let token = crate::chatgpt::account::token(&paths, &provider)?;
            keep_from_trace(&token);
            Ok(token)
        }));
    }
    traced(settings, endpoint)
}

/// Returns the address of `base_url` when it is the private one the user agreed
/// to reach over plain HTTP for the active provider.
pub fn agreed_plain_http(settings: &Settings, base_url: &str) -> Option<String> {
    let canonical = rune_net::compat::canonical_preset(settings.provider.as_str());
    let agreed = settings
        .provider_settings(&canonical)
        .and_then(|(_, provider)| provider.plain_http.clone())?;
    rune_net::transport::private_http_host(base_url).filter(|host| *host == agreed)
}

/// The address the user's file says a provider may be reached at over plain HTTP.
pub fn saved_plain_http(paths: &Paths, name: &str) -> Option<String> {
    let text = std::fs::read_to_string(config_edit::user_file(paths)).ok()?;
    let document = crate::config_lines::parse(&text).ok()?;
    let provider = document.get("providers")?.get(name)?;
    provider.get("plain_http")?.as_str().map(str::to_owned)
}

/// The headers the active provider's `[providers.<name>.headers]` table adds.
fn configured_headers(settings: &Settings) -> Vec<(String, String)> {
    let canonical = rune_net::compat::canonical_preset(settings.provider.as_str());
    settings
        .provider_settings(&canonical)
        .map(|(_, provider)| provider.into_owned().headers)
        .unwrap_or_default()
}

/// The trace every endpoint of this process writes to, so numbering is shared.
static TRACE: std::sync::Mutex<Option<std::sync::Arc<rune_net::trace::TraceSink>>> =
    std::sync::Mutex::new(None);

/// Attaches the trace directory, when one is configured.
fn traced(
    settings: &Settings,
    mut endpoint: rune_net::transport::Endpoint,
) -> Result<rune_net::transport::Endpoint> {
    let Some(dir) = settings.trace_dir.as_deref() else {
        return Ok(endpoint);
    };
    let secrets: Vec<String> = std::iter::once(endpoint.credential.clone())
        .chain(
            endpoint
                .headers
                .iter()
                .filter(|(name, _)| rune_net::redact::is_secret_header(name))
                .map(|(_, value)| value.clone()),
        )
        .collect();
    let mut held = TRACE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let sink = if let Some(sink) = held.as_ref().filter(|sink| sink.dir() == dir) {
        sink.add_secrets(secrets);
        std::sync::Arc::clone(sink)
    } else {
        let sink = rune_net::trace::TraceSink::open(dir, secrets)?;
        eprintln!("rune: tracing provider requests to {dir} (credentials redacted)");
        *held = Some(std::sync::Arc::clone(&sink));
        sink
    };
    endpoint.trace = Some(sink);
    Ok(endpoint)
}

/// Makes sure that a credential which came later is not in the trace either.
fn keep_from_trace(secret: &str) {
    let held = TRACE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(sink) = held.as_ref() {
        sink.add_secrets(vec![secret.to_owned()]);
    }
}

/// How long a local server has to accept a connection.
const LOCAL_SERVER_WAIT: std::time::Duration = std::time::Duration::from_millis(250);

/// A provider that can be connected with what is already on this machine.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Ready {
    /// The provider.
    pub entry: &'static providers::KnownProvider,
    /// What was found, such as `ANTHROPIC_API_KEY is set`.
    pub because: String,
}

/// Finds the providers whose key is exported, then the local model servers
/// that are running, each in table order. A variable the user gave another key
/// in place of does not count.
///
/// Nothing leaves this machine: a key is only looked for, and what listens where
/// a local server usually does is asked for its models, since any other program
/// may be there as well.
pub fn ready_connections(paths: &Paths) -> Vec<Ready> {
    let set = |name: &str| auth::from_env(name).is_some();
    let mut ready = ready_among(&set, &serves_models);
    ready.retain(|found| {
        found.entry.key_variable.is_none()
            || auth::exported(paths, found.entry.name, None).is_some()
    });
    ready
}

/// Whether a server that lists models is at an address of this machine. One that
/// is too busy to say so in time is taken for the one that usually is there.
fn serves_models(name: &str, url: &str) -> bool {
    if !rune_net::transport::is_listening(url, LOCAL_SERVER_WAIT) {
        return false;
    }
    let Ok(endpoint) = rune_net::transport::Endpoint::anonymous(url) else {
        return false;
    };
    match list_endpoint(
        &rune_core::config::parse_provider(name),
        &endpoint,
        LOCAL_SERVER_WAIT,
    ) {
        Ok(_) => true,
        Err(error) => error.kind() == FailureKind::Timeout,
    }
}

/// [`ready_connections`] over the given ways to look: which variables are set, and
/// whether the server of a name is at an address.
fn ready_among(
    set: &dyn Fn(&str) -> bool,
    running: &(dyn Fn(&str, &str) -> bool + Sync),
) -> Vec<Ready> {
    let offered = || {
        providers::KNOWN_PROVIDERS
            .iter()
            .filter(|entry| entry.implemented)
    };
    // An entry with no endpoint of its own shares its variable with a vendor,
    // and the key alone does not say where to send it.
    let mut ready: Vec<Ready> = offered()
        .filter(|entry| {
            entry.credential == providers::CredentialKind::ApiKey && entry.base_url.is_some()
        })
        .filter_map(|entry| {
            let name = auth::default_variables(entry.name)
                .iter()
                .find(|name| set(name))?;
            Some(Ready {
                entry,
                because: format!("{name} is set"),
            })
        })
        .collect();
    // Asked all at once: a closed port can take the whole wait to say so.
    let local: Vec<_> = offered()
        .filter(|entry| entry.credential == providers::CredentialKind::AnonymousLoopback)
        .filter_map(|entry| Some((entry, own_address(entry.name, entry.base_url?))))
        .collect();
    std::thread::scope(|scope| {
        let asked: Vec<_> = local
            .iter()
            .map(|(entry, url)| (*entry, url, scope.spawn(move || running(entry.name, url))))
            .collect();
        for (entry, url, answer) in asked {
            if answer.join().unwrap_or(false) {
                ready.push(Ready {
                    entry,
                    because: format!(
                        "a server is running at {}",
                        rune_net::transport::authority(url)
                    ),
                });
            }
        }
    });
    ready
}

/// The address a user typed, with what may be left out: `localhost:11434` is
/// `http://localhost:11434/v1`, and so is a number of the user's own network, which hardly
/// ever has a certificate. A name is reached with encryption.
#[must_use]
pub fn typed_address(typed: &str) -> String {
    let typed = typed.trim().trim_end_matches('/');
    // What a server prints that listens to everybody is no address to reach it at.
    let (scheme, place) = typed.split_once("://").unwrap_or(("", typed));
    if let Some(rest) = place.strip_prefix("0.0.0.0")
        && (rest.is_empty() || rest.starts_with([':', '/']))
    {
        let here = format!("127.0.0.1{rest}");
        return typed_address(&if scheme.is_empty() {
            here
        } else {
            format!("{scheme}://{here}")
        });
    }
    if typed.contains("://") {
        return typed.to_owned();
    }
    if typed.is_empty() {
        return String::new();
    }
    let plain = format!("http://{typed}");
    if !rune_net::transport::is_loopback_url(&plain)
        && rune_net::transport::private_http_host(&plain).is_none()
    {
        // A key pasted here is no name: looking it up would tell it to the network.
        if rune_core::secrets::key_among(typed).is_some()
            || rune_core::secrets::may_be_key(typed)
            || !typed.contains('.')
        {
            return typed.to_owned();
        }
        return format!("https://{typed}");
    }
    if typed.contains('/') {
        plain
    } else {
        format!("{plain}/v1")
    }
}

/// What the user is told before, and whenever they look at, a connection over
/// plain HTTP.
#[must_use]
pub fn plain_http_warning(host: &str) -> String {
    format!(
        "requests to {host} are not encrypted: your key, your code and the answers can be read and changed by anyone on that network"
    )
}

/// Writes one key into the user configuration.
///
/// Changes the lines that hold the key and no other, so the rest of the file,
/// its comments included, stays as the user wrote it. Honors `RUNE_CONFIG`. A
/// value of `None` removes the key.
pub fn save_key(paths: &Paths, key: &str, value: Option<toml::Value>) -> Result<()> {
    let edit = match value {
        Some(value) => Edit::set(&[key], value),
        None => Edit::remove(&[key]),
    };
    config_edit::change(&config_edit::user_file(paths), |_| vec![edit.clone()])
}

/// Writes the provider selection into the user configuration.
///
/// Only the lines the selection names are changed, so everything else the user
/// wrote is preserved. Honors `RUNE_CONFIG`.
pub fn save_selection(paths: &Paths, selection: &Selection) -> Result<()> {
    config_edit::change(&config_edit::user_file(paths), |document| {
        selection_edits(document, selection)
    })
}

/// Writes the model of a provider that is not selected with it.
pub fn save_model(paths: &Paths, selection: &Selection) -> Result<()> {
    config_edit::change(&config_edit::user_file(paths), |document| {
        model_edit(document, selection).into_iter().collect()
    })
}

/// Returns what a selection changes in the configuration as it stands.
fn selection_edits(document: &toml::Table, selection: &Selection) -> Vec<Edit> {
    let text = |value: &str| toml::Value::String(value.to_owned());
    let anonymous = selection.anonymous
        || providers::lookup(&selection.provider)
            .is_some_and(|entry| entry.credential == providers::CredentialKind::AnonymousLoopback);
    let previous = document.get("provider").and_then(toml::Value::as_str);
    // A model chosen while a run is on another account than the file, for its
    // project or by a flag, says nothing of where the next one starts.
    let model_alone = selection.base_url.is_none()
        && previous.is_some_and(|previous| {
            previous != selection.provider
                && (is_account(previous) || is_account(&selection.provider))
        });

    if model_alone {
        return model_edit(document, selection).into_iter().collect();
    }
    let mut edits = vec![Edit::set(&["provider"], text(&selection.provider))];
    // The address is that of the provider it was set for. Kept, it would be sent the
    // key of the new one.
    if let Some(base_url) = &selection.base_url {
        edits.push(Edit::set(&["base_url"], text(base_url)));
    } else if previous.is_some_and(|previous| previous != selection.provider) {
        edits.push(Edit::remove(&["base_url"]));
    }
    if anonymous {
        edits.push(Edit::set(&["anonymous"], toml::Value::Boolean(true)));
    } else if previous != Some(selection.provider.as_str()) {
        edits.push(Edit::remove(&["anonymous"]));
    }
    // The variable names the key of the provider it was set for. Kept, it
    // would send that key to the new one.
    if let Some(variable) = &selection.api_key_env {
        edits.push(Edit::set(&["api_key_env"], text(variable)));
    } else if previous.is_some_and(|previous| previous != selection.provider) {
        edits.push(Edit::remove(&["api_key_env"]));
    }
    edits.extend(model_edit(document, selection));
    edits
}

/// Returns what the model of a selection changes.
///
/// The model is selected by a table keyed on the provider, not by a bare key, so
/// writing it anywhere else produces a file the loader refuses. An entry that
/// already names the model keeps what else it declares about it.
fn model_edit(document: &toml::Table, selection: &Selection) -> Option<Edit> {
    let model = selection.model.as_ref()?;
    let key =
        rune_core::config::provider_key(&rune_core::config::parse_provider(&selection.provider));
    let declared = document
        .get("models")
        .and_then(|models| models.get(&key))
        .and_then(|entry| entry.get("id"))
        .and_then(toml::Value::as_str);
    (declared != Some(model.as_str()))
        .then(|| Edit::set(&["models", &key], toml::Value::String(model.clone())))
}

/// What a connection writes into the configuration.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Selection {
    /// Provider name as the user wrote it.
    pub provider: String,
    /// Model to select, when one was given.
    pub model: Option<String>,
    /// Endpoint to use, when one was given or is known.
    pub base_url: Option<String>,
    /// Variable the key is read from, when it is not one of the provider's own.
    pub api_key_env: Option<String>,
    /// Whether requests carry no key. A local server preset implies it.
    pub anonymous: bool,
}

/// Stores a credential for a provider.
///
/// The value is written to the profile file, which is created private. An empty
/// value is refused rather than stored, because a stored empty credential reads
/// back as configured and then fails at the endpoint.
pub fn connect(paths: &Paths, provider: &str, value: &str) -> Result<()> {
    connect_instead_of(paths, provider, value, &[])
}

/// [`connect`] with a key that is used even while one of `variables` is set.
pub fn connect_instead_of(
    paths: &Paths,
    provider: &str,
    value: &str,
    variables: &[&str],
) -> Result<()> {
    if value.trim().is_empty() {
        return Err(
            RuneError::invalid_field("credential", "a credential cannot be empty")
                .with_hint("pass the value the provider issued, or leave it unset"),
        );
    }
    auth::store_instead_of(paths, provider, value.trim(), variables)
}

/// Removes a stored credential.
///
/// Reports whether one was there, so a caller can say which happened rather than
/// always reporting success.
pub fn disconnect(paths: &Paths, provider: &str) -> Result<bool> {
    auth::remove(paths, provider)
}

/// The other connections with what each is reached with: the providers that can
/// be used right now, then every other stored key, such as a search service's.
#[must_use]
pub fn other_connections(settings: &Settings, paths: &Paths) -> Vec<(String, String)> {
    let mut others: Vec<(String, String)> = crate::connections::Connections::load(paths)
        .others(settings, paths)
        .iter()
        .map(|other| {
            let name = rune_core::config::provider_key(&other.provider);
            (name, credential_text(other, paths))
        })
        .collect();
    let current = rune_core::config::provider_key(&settings.provider);
    for name in auth::stored_providers(paths).unwrap_or_default() {
        if name != current && !others.iter().any(|(other, _)| *other == name) {
            others.push((name, "set (from the profile file)".to_owned()));
        }
    }
    others
}

/// Says what a provider is reached with, never the secret itself.
fn credential_text(settings: &Settings, paths: &Paths) -> String {
    let provider = settings.provider.to_string();
    if settings.anonymous {
        return "anonymous (this machine or network only)".to_owned();
    }
    if crate::chatgpt::signs_in(&provider) {
        return match crate::chatgpt::account::described(paths, &provider) {
            Some(account) => format!("signed in as {account}"),
            None => format!("not signed in; run `rune connect {provider}`"),
        };
    }
    // The length is reported rather than the value, so the output can be pasted
    // into a report without carrying the secret.
    auth::resolve(paths, &provider, settings.api_key_env.as_deref())
        .ok()
        .flatten()
        .map_or_else(
            || "not set".to_owned(),
            |credential| {
                let instead = crate::connect_flow::set_and_overruled(paths, &provider)
                    .map(|variable| format!(", instead of {variable}"))
                    .unwrap_or_default();
                format!(
                    "set ({} characters, from {}{instead})",
                    credential.len(),
                    source_name(credential.source())
                )
            },
        )
}

/// Reports what the harness will use for a provider, and what else is connected.
#[must_use]
pub fn render_connection(settings: &Settings, paths: &Paths) -> String {
    let provider = settings.provider.to_string();
    let mut out = String::new();
    let _ = writeln!(out, "provider  {provider}");
    let _ = writeln!(out, "model     {}", settings.model);

    match &configured_base_url(settings) {
        Some(url) => {
            let _ = writeln!(out, "endpoint  {url}");
            if let Some(host) = agreed_plain_http(settings, url) {
                let _ = writeln!(out, "warning   {}", plain_http_warning(&host));
            }
        }
        None => {
            let _ = writeln!(out, "endpoint  not set");
        }
    }
    match compat_for(settings, &settings.model).map(|it| it.endpoint.data_policy) {
        Ok(DataPolicy::Any) => {}
        Ok(policy) => {
            let _ = writeln!(out, "data      {}", policy.as_str());
        }
        Err(error) => {
            let _ = writeln!(out, "warning   {error}");
        }
    }

    let credential = credential_text(settings, paths);
    let _ = writeln!(out, "credential {credential}");
    if !settings.anonymous
        && crate::chatgpt::signs_in(&provider)
        && crate::chatgpt::account::is_signed_in(paths, &provider)
    {
        let _ = writeln!(out, "usage     {}", rune_net::chatgpt::USAGE_PAGE);
    }
    let others = other_connections(settings, paths);
    if !others.is_empty() {
        let _ = writeln!(
            out,
            "\nalso connected (`rune auth logout <name>` removes a key):"
        );
        let width = others.iter().map(|(name, _)| name.len()).max().unwrap_or(0);
        for (name, credential) in others {
            let _ = writeln!(out, "  {name:width$}  {credential}");
        }
    }
    let unused = unused_keys(settings, paths);
    if !unused.is_empty() {
        let _ = writeln!(out, "\nset in this shell and not connected:");
        for (variable, name) in unused {
            let _ = writeln!(out, "  {variable}, for `--provider {name}`");
        }
    }
    out.trim_end().to_owned()
}

/// Returns the readable name of where a credential came from.
#[must_use]
pub const fn source_name(source: CredentialSource) -> &'static str {
    match source {
        CredentialSource::ConfiguredVariable => "the configured variable",
        CredentialSource::Environment => "the environment",
        CredentialSource::SystemStore => "the system secret store",
        CredentialSource::ProfileFile => "the profile file",
    }
}

/// Returns the catalog for the configured provider.
///
/// Configuration names one model per provider rather than a table of metadata,
/// so the catalog holds the configured identifier described by the compiled
/// defaults. It is not filled in from a request: nothing here reaches a network.
#[must_use]
pub fn catalog_for(settings: &Settings) -> Catalog {
    let provider = settings.provider.to_string();
    let mut catalog = Catalog::new(provider);
    // Nothing here contacts an endpoint, so the source says where the entries
    // actually came from rather than the default the type happens to carry.
    catalog.source = CatalogSource::Configured;
    if !settings.model.trim().is_empty() {
        catalog
            .models
            .push(ModelMetadata::new(settings.model.clone()));
    }
    catalog
}

/// Checks configured controls without creating a conversation or using credentials.
pub fn validate_selection(settings: &Settings) -> Result<()> {
    require_model(settings)?;
    validate_controls(settings)
}

/// Refuses a run without a provider or a model. Where a key is exported it says how to use
/// it: two keys are common, so none is taken without being named.
pub fn require_model(settings: &Settings) -> Result<()> {
    settings.require_model().map_err(|err| {
        if settings.provider.is_configured() {
            return err;
        }
        let keys = exported_keys();
        let [(variable, first), rest @ ..] = keys.as_slice() else {
            return err;
        };
        let mut hint =
            format!("{variable} is set: add --provider {first}, or set RUNE_PROVIDER={first}");
        for (variable, name) in rest {
            let _ = write!(hint, ", or --provider {name} for {variable}");
        }
        err.with_hint(hint)
    })
}

/// The keys that are exported and the provider each is for, in the order of the table. One
/// key that two providers take is named once.
fn exported_keys() -> Vec<(&'static str, &'static str)> {
    let mut keys: Vec<(&'static str, &'static str)> = Vec::new();
    for entry in providers::KNOWN_PROVIDERS {
        let set = |name: &&&str| auth::from_env(name).is_some();
        let variable = auth::default_variables(entry.name).iter().find(set);
        if let Some(variable) = variable.filter(|_| entry.base_url.is_some())
            && !keys.iter().any(|(known, _)| known == variable)
        {
            keys.push((variable, entry.name));
        }
    }
    keys
}

/// The exported keys of providers that are not connected, which a run can use.
#[must_use]
pub fn unused_keys(settings: &Settings, paths: &Paths) -> Vec<(&'static str, &'static str)> {
    let current = rune_core::config::provider_key(&settings.provider);
    let known = crate::connections::Connections::load(paths);
    let mut keys = exported_keys();
    keys.retain(|(_, name)| *name != current && !known.has(name));
    keys
}

/// Validates controls even when an interactive model picker has yet to run.
pub fn validate_controls(settings: &Settings) -> Result<()> {
    let mut plan = selection_plan(settings);
    if plan.model.trim().is_empty() {
        "unselected".clone_into(&mut plan.model);
    }
    plan.compat = compat_for(settings, &plan.model)?.endpoint;
    dialect_for(&settings.provider).validate(&plan)
}

/// Resolves how requests to a model on the active provider are shaped, with
/// the user's `[providers.<name>.compat]` settings applied over the built-in
/// rules.
pub fn compat_for(settings: &Settings, model: &str) -> Result<rune_net::compat::Resolution> {
    let provider = settings.provider.as_str();
    let mut resolution =
        rune_net::compat::explain(provider, configured_base_url(settings).as_deref(), model);
    let canonical = rune_net::compat::canonical_preset(provider);
    if let Some((name, entry)) = settings.provider_settings(&canonical) {
        rune_net::compat::apply_overrides(&mut resolution, name, &entry.compat)?;
        if let Some(written) = &entry.data_policy {
            let field = || format!("providers.{name}.data_policy");
            resolution.endpoint.data_policy = DataPolicy::parse(written).ok_or_else(|| {
                RuneError::invalid_field(field(), format!("`{written}` is not a data policy"))
                    .with_hint("use one of: any, no-training, no-retention")
            })?;
        }
    }
    Ok(resolution)
}

/// What decides how requests to the active provider are shaped, kept so each
/// request resolves the model it is actually sent to.
#[derive(Clone, Debug, Default)]
pub struct CompatSource {
    provider: String,
    base_url: Option<String>,
    name: String,
    overrides: SortedMap<String, String>,
    data_policy: Option<String>,
}

impl CompatSource {
    /// Captures the provider, endpoint and the user's compatibility settings.
    #[must_use]
    pub fn from_settings(settings: &Settings) -> Self {
        let provider = settings.provider.as_str().to_owned();
        let canonical = rune_net::compat::canonical_preset(&provider);
        let (name, overrides, data_policy) = settings
            .provider_settings(&canonical)
            .map(|(name, entry)| {
                (
                    name.to_owned(),
                    entry.compat.clone(),
                    entry.data_policy.clone(),
                )
            })
            .unwrap_or_default();
        Self {
            provider,
            base_url: configured_base_url(settings),
            name,
            overrides,
            data_policy,
        }
    }

    /// Resolves the request shape for a model.
    ///
    /// The overrides were validated when the session started, so one that
    /// fails here leaves the built-in table in force rather than failing a
    /// request.
    #[must_use]
    pub fn resolve(
        &self,
        model: &str,
    ) -> (
        rune_net::compat::EndpointCompat,
        rune_net::compat::ModelTraits,
    ) {
        let resolution = rune_net::compat::explain(&self.provider, self.base_url.as_deref(), model);
        let mut adjusted = resolution.clone();
        let mut chosen =
            match rune_net::compat::apply_overrides(&mut adjusted, &self.name, &self.overrides) {
                Ok(()) => adjusted,
                Err(_) => resolution,
            };
        // A word that is not known asks for something, so it is not taken for
        // permission.
        if let Some(written) = &self.data_policy {
            chosen.endpoint.data_policy =
                DataPolicy::parse(written).unwrap_or(DataPolicy::NoRetention);
        }
        (chosen.endpoint, chosen.model)
    }
}

/// Projects the selected controls onto an empty preflight request.
pub fn selection_plan(settings: &Settings) -> rune_net::provider::RequestPlan {
    let mut plan = rune_net::provider::RequestPlan::new(&settings.model);
    plan.effort = settings.effort;
    plan.fast_mode = settings.fast_mode;
    plan.provider_order.clone_from(&settings.provider_order);
    plan.provider_strict = settings.provider_strict;
    plan
}

/// Fetches the models the configured endpoint serves.
///
/// The list comes from the endpoint rather than a compiled table, because the
/// identifier has to be one the endpoint will accept and no table this build
/// ships can name models released after it. A provider whose dialect has no
/// listing path reports that instead of being asked for one.
pub fn fetch_catalog(
    settings: &Settings,
    paths: &Paths,
    timeout: std::time::Duration,
) -> Result<Catalog> {
    let endpoint = configured_endpoint(settings, paths)?;
    let mut catalog =
        list_endpoint(&settings.provider, &endpoint, timeout).map_err(|err| err.to_rune_error())?;
    // A local server's models are its own, and no published catalog has them.
    if settings.provider.as_str() == "ollama" {
        return Ok(catalog);
    }
    // An endpoint listing carries identifiers and little else, so the capacity
    // of each model is filled in from the published catalog. Doing it here means
    // every caller sees the same catalogue, rather than each having to remember.
    enrich_with_capacity(settings, paths, &mut catalog);
    Ok(catalog)
}

/// Fetches the models an endpoint serves for a list that is already open.
///
/// As [`fetch_catalog`], except that sizes and prices come from the cached
/// catalog alone: whoever is looking at the list would rather read that one is
/// unknown than wait for a download.
pub fn fetch_catalog_quickly(
    settings: &Settings,
    paths: &Paths,
    timeout: std::time::Duration,
) -> Result<Catalog> {
    let endpoint = configured_endpoint(settings, paths)?;
    let mut catalog =
        list_endpoint(&settings.provider, &endpoint, timeout).map_err(|err| err.to_rune_error())?;
    enrich_from_cache(settings, paths, &mut catalog.models);
    Ok(catalog)
}

/// Fills in sizes and prices from what is on this machine, never the network, and
/// returns the published list they came from.
pub fn enrich_from_cache(
    settings: &Settings,
    paths: &Paths,
    models: &mut [ModelMetadata],
) -> Option<rune_net::models_dev::ProviderLimits> {
    let key = rune_net::models_dev::catalog_key(settings.provider.as_str())?;
    let cached = read_cached_limits(&paths.models_cache_file(), key);
    fill_in(cached.as_ref(), key, models);
    without_plan_prices(settings, models);
    cached.or_else(|| rune_net::models_dev::built_in(key))
}

/// Downloads the published catalog when none is cached, for no longer than
/// `patience`, so the first session after connecting knows its window.
pub fn prime_catalog(settings: &Settings, paths: &Paths, patience: std::time::Duration) {
    if let Some(key) = rune_net::models_dev::catalog_key(settings.provider.as_str()) {
        let _ = fetch_provider_limits(settings, paths, key, patience);
    }
}

/// Asks an endpoint for its models, in the way its provider lists them.
fn list_endpoint(
    provider: &Provider,
    endpoint: &rune_net::transport::Endpoint,
    timeout: std::time::Duration,
) -> NetResult<Catalog> {
    let client = rune_net::transport::agent();
    if provider.as_str() == "ollama" {
        return rune_net::ollama::fetch_catalog(&client, endpoint, timeout);
    }
    let dialect = dialect_for(provider);
    let body = rune_net::transport::list_models(&client, endpoint, dialect.as_ref(), timeout)?;
    rune_net::catalog::from_endpoint_listing(provider.as_str(), &body).ok_or_else(|| {
        NetError::new(
            FailureKind::ProtocolViolation,
            "the endpoint's model list was not in a shape this build reads",
        )
        .with_hint("the configured model is used as given")
    })
}

/// How an endpoint answered a new connection's request for its models.
#[derive(Debug)]
pub enum Answer {
    /// It listed them.
    Listed(Catalog),
    /// It refused the key, or asked for one where none was sent.
    Refused(RuneError),
    /// It answered, but not with a list: this key may not have it, or there is
    /// none.
    Unlisted(RuneError),
    /// Nothing answered at its address, or only something on the way to it.
    Silent(RuneError),
}

/// Asks the endpoint of a connection that is not saved yet for its models.
///
/// `settings` name the provider and the endpoint; `credential` is the key in
/// hand, or `None` for an anonymous server.
pub fn ask_for_models(
    settings: &Settings,
    credential: Option<&str>,
    timeout: std::time::Duration,
) -> Result<Answer> {
    let base_url = require_base_url(settings)?;
    let agreed = agreed_plain_http(settings, &base_url);
    rune_net::transport::validate_url_agreed(&base_url, agreed.as_deref())?;
    let mut target = endpoint(
        &settings.provider,
        &base_url,
        credential.unwrap_or_default(),
        settings.offline,
        &configured_headers(settings),
    );
    if credential.is_none() {
        let headers = std::mem::take(&mut target.headers);
        target = rune_net::transport::Endpoint::anonymous_agreed(&base_url, agreed.as_deref())?
            .offline(settings.offline);
        target.headers = headers;
    }
    target.plain_http = agreed;
    let target = traced(settings, target)?;
    Ok(match list_endpoint(&settings.provider, &target, timeout) {
        Ok(catalog) => {
            // A list that is open to anybody says nothing about the key.
            let refused = providers::key_check(settings.provider.as_str())
                .filter(|_| credential.is_some())
                .and_then(|path| {
                    let client = rune_net::transport::agent();
                    let dialect = dialect_for(&settings.provider);
                    rune_net::transport::check_key(
                        &client,
                        &target,
                        dialect.as_ref(),
                        path,
                        timeout,
                    )
                    .err()
                })
                .filter(NetError::refuses_key);
            match refused {
                Some(err) => Answer::Refused(err.to_rune_error()),
                None => Answer::Listed(catalog),
            }
        }
        Err(err)
            if matches!(err.status(), Some(407 | 502..=504))
                || err.status().is_none()
                    && matches!(
                        err.kind(),
                        FailureKind::Timeout | FailureKind::Network | FailureKind::Unreachable
                    ) =>
        {
            Answer::Silent(err.to_rune_error())
        }
        Err(err) if err.refuses_key() => Answer::Refused(err.to_rune_error()),
        Err(err) => Answer::Unlisted(err.to_rune_error()),
    })
}

/// The address with the `/v1` that most servers want at its end, for one that has no
/// path of its own.
fn with_version(base_url: &str) -> Option<String> {
    let base_url = base_url.trim_end_matches('/');
    let (_, place) = base_url.split_once("://")?;
    (!place.contains('/')).then(|| format!("{base_url}/v1"))
}

/// [`ask_for_models`], which asks once more at `/v1` where an address without a path
/// gives no list. `settings` keep the address that answered.
pub fn find_models(
    settings: &mut Settings,
    credential: Option<&str>,
    timeout: std::time::Duration,
) -> Result<Answer> {
    let answer = ask_for_models(settings, credential, timeout)?;
    let longer = settings.base_url.as_deref().and_then(with_version);
    let (Answer::Unlisted(err), Some(longer)) = (&answer, longer) else {
        return Ok(answer);
    };
    let typed = settings.base_url.replace(longer);
    let there = ask_for_models(settings, credential, timeout)?;
    if matches!(there, Answer::Listed(_) | Answer::Refused(_)) {
        return Ok(there);
    }
    settings.base_url = typed;
    let why = format!(
        "{}; most servers want /v1 at the end of their address",
        err.message()
    );
    Ok(Answer::Unlisted(RuneError::new(err.code(), why)))
}

/// Returns the first listed model that can call tools.
///
/// A model the listing or the published catalog says cannot is passed over, and
/// one the catalog says can comes before one nothing is known about: a vendor's
/// list also names models for speech, images and embeddings. The catalog is
/// downloaded when none is cached, for no longer than `patience`.
pub fn first_with_tools(
    settings: &Settings,
    paths: &Paths,
    catalog: &Catalog,
    patience: std::time::Duration,
) -> Option<String> {
    let limits = rune_net::models_dev::catalog_key(settings.provider.as_str())
        .and_then(|key| fetch_provider_limits(settings, paths, key, patience));
    let published = |id: &str| limits.as_ref()?.get(id)?.tools;
    let able = || {
        catalog
            .models
            .iter()
            .filter(|model| model.capabilities.tools)
    };
    able()
        .find(|model| published(&model.id) == Some(true))
        .or_else(|| able().find(|model| published(&model.id).is_none()))
        .map(|model| model.id.clone())
}

/// The models a picker offers when the endpoint could not list its own: the
/// configured one, or else the one its provider starts on.
///
/// Empty only for an endpoint that serves models nobody can name in advance.
#[must_use]
pub fn catalog_without_listing(settings: &Settings) -> Catalog {
    let mut catalog = catalog_for(settings);
    if catalog.models.is_empty()
        && let Some(model) = default_model(settings.provider.as_str())
    {
        catalog.models.push(ModelMetadata::new(model));
    }
    catalog
}

/// Returns the model a new connection to a provider starts on, when the
/// provider table names one.
#[must_use]
pub fn default_model(provider: &str) -> Option<&'static str> {
    providers::lookup(provider).and_then(|entry| entry.default_model)
}

/// Fills in the capacity of each model from the published catalog.
///
/// An OpenAI-compatible listing carries an identifier and nothing else, so
/// without this every model is budgeted against the compiled default and a
/// model serving a million tokens reports as though it held a hundred and
/// twenty-eight thousand. A figure the listing already stated is kept, because
/// the endpoint describing its own model is the better authority.
///
/// Nothing here fails a listing: an unreachable catalog, an unreadable cache,
/// and a provider the catalog does not describe all leave the models exactly as
/// the endpoint listed them.
pub fn enrich_with_capacity(settings: &Settings, paths: &Paths, catalog: &mut Catalog) {
    let provider_name = settings.provider.to_string();
    let Some(key) = rune_net::models_dev::catalog_key(&provider_name) else {
        return;
    };
    let published = fetch_provider_limits(settings, paths, key, MODELS_DEV_TIMEOUT);
    fill_in(published.as_ref(), key, &mut catalog.models);
    without_plan_prices(settings, &mut catalog.models);
}

/// Takes out what a request with a key would cost where a plan covers it.
fn without_plan_prices(settings: &Settings, models: &mut [ModelMetadata]) {
    if rune_net::chatgpt::is_plan(settings.provider.as_str()) {
        for model in models {
            model.prices = None;
        }
    }
}

/// Copies what is published about each model into what its endpoint left
/// unsaid: from the catalog, or else from the table in this binary.
fn fill_in(
    published: Option<&rune_net::models_dev::ProviderLimits>,
    key: &str,
    models: &mut [ModelMetadata],
) {
    let built_in = rune_net::models_dev::built_in(key);
    for model in models {
        let from = |limits: Option<&rune_net::models_dev::ProviderLimits>, source| {
            Some((limits?.get(&model.id)?, source))
        };
        let Some((limit, source)) = from(published, "models.dev:limit.context")
            .or_else(|| from(built_in.as_ref(), "built_in:limit.context"))
        else {
            continue;
        };
        if model.context_window.is_none() {
            model.context_window = limit.context;
            if limit.context.is_some() {
                model.context_source = Some(source.to_owned());
            }
        }
        if model.max_output_tokens.is_none() {
            model.max_output_tokens = limit.output;
        }
        model.prices = match (model.prices, limit.prices) {
            (Some(listed), Some(published)) if model.prices_listed => {
                Some(as_listed(listed, published))
            }
            (known, published) => published.or(known),
        };
    }
}

/// The prices an endpoint lists, with what a list of models leaves out and is published,
/// such as the price of a long prompt. That holds only while both say the same of the
/// rest: what is published can be older.
fn as_listed(
    listed: rune_net::models_dev::Prices,
    published: rune_net::models_dev::Prices,
) -> rune_net::models_dev::Prices {
    if (listed.input, listed.output) != (published.input, published.output) {
        return listed;
    }
    rune_net::models_dev::Prices {
        cache_read: listed.cache_read.or(published.cache_read),
        cache_write: listed.cache_write.or(published.cache_write),
        ..published
    }
}

/// URL the published catalog is served from.
const MODELS_DEV_URL: &str = "https://models.dev/api.json";

/// The published catalog's address. Debug builds read `RUNE_MODELS_DEV_URL`, so
/// a test can serve a catalog of its own.
fn models_dev_url() -> String {
    #[cfg(debug_assertions)]
    if let Some(url) = std::env::var("RUNE_MODELS_DEV_URL")
        .ok()
        .filter(|url| !url.is_empty())
    {
        return url;
    }
    MODELS_DEV_URL.to_owned()
}

/// How long the catalog fetch waits.
const MODELS_DEV_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// Returns the published capacity for one provider.
///
/// The cache is read first, so a session does not pay a multi-megabyte download
/// every time it starts, and the fetch happens only when there is no cache. A
/// cached document is used whatever its age: a model's window does not change,
/// and a stale entry for a model that has been retired costs nothing.
fn fetch_provider_limits(
    settings: &Settings,
    paths: &Paths,
    key: &str,
    timeout: std::time::Duration,
) -> Option<rune_net::models_dev::ProviderLimits> {
    let cache = paths.models_cache_file();
    if let Some(limits) = read_cached_limits(&cache, key) {
        return Some(limits);
    }
    // Nothing cached and no network permitted means nothing to add, which the
    // caller treats as an unenriched listing rather than a failure. A catalog
    // the user turned off is fetched only when they ask for it by name.
    if settings.offline || !settings.model_catalog || timeout.is_zero() {
        return None;
    }

    let fetched =
        rune_net::transport::fetch_url(&models_dev_url(), "application/json", timeout).ok()?;
    if fetched.status != 200 {
        return None;
    }
    let body = String::from_utf8(fetched.body).ok()?;
    let limits = rune_net::models_dev::parse(&body, key)?;
    // Written after it parses, so a partial or error body is never cached and
    // the next run tries again rather than reading a failure forever.
    let _ = write_cached_catalog(paths, &body);
    Some(limits)
}

/// Returns what is published about a model without reaching the network, and
/// where it was found: the cached catalog, or else the table in this binary.
pub fn published(
    settings: &Settings,
    paths: &Paths,
    model: &str,
) -> Option<(rune_net::models_dev::Limits, LimitSource)> {
    let key = rune_net::models_dev::catalog_key(settings.provider.as_str())?;
    if let Some(limits) =
        read_cached_limits(&paths.models_cache_file(), key).and_then(|cached| cached.get(model))
    {
        return Some((limits, LimitSource::Catalog));
    }
    let limits = rune_net::models_dev::built_in(key)?.get(model)?;
    Some((limits, LimitSource::BuiltIn))
}

/// Returns the prices of the configured model, as [`prices_of`] does.
pub fn cached_prices(settings: &Settings, paths: &Paths) -> Option<rune_net::models_dev::Prices> {
    prices_of(settings, paths, &settings.model)
}

/// Returns the configured model's prices, downloading the catalog when nothing
/// on this machine states them.
///
/// For a caller that cannot go on without a price. Absent offline, with the
/// catalog turned off, and for a model the catalog does not list.
pub fn find_prices(settings: &Settings, paths: &Paths) -> Option<rune_net::models_dev::Prices> {
    cached_prices(settings, paths).or_else(|| {
        rune_net::models_dev::catalog_key(settings.provider.as_str())?;
        if settings.offline || !settings.model_catalog {
            return None;
        }
        download_catalog(paths, MODELS_DEV_TIMEOUT).ok()?;
        cached_prices(settings, paths)
    })
}

/// Returns the prices of a model of the configured provider.
///
/// Never reaches the network, so a caller on the request path can price a run
/// without delaying it. Absent when nothing states them: the configuration, the
/// cached catalog, or the table in this binary.
pub fn prices_of(
    settings: &Settings,
    paths: &Paths,
    model: &str,
) -> Option<rune_net::models_dev::Prices> {
    if rune_net::chatgpt::is_plan(settings.provider.as_str()) {
        return None;
    }
    // Prices declared for the model come first: they exist for endpoints the
    // catalog does not price, or prices it has wrong.
    if let Some(declared) = settings.prices_declared_for(model) {
        return Some(rune_net::models_dev::Prices {
            input: declared.input,
            output: declared.output,
            cache_read: declared.cache_read,
            cache_write: declared.cache_write,
            ..rune_net::models_dev::Prices::default()
        });
    }
    let published = published(settings, paths, model).and_then(|(limits, _)| limits.prices);
    // A gateway lists its prices, also those of models newer than what is published, and
    // what it lists is what it asks for.
    let known = crate::connections::Connections::load(paths);
    let name = rune_core::config::provider_key(&settings.provider);
    let listed = (known.models(&name).iter())
        .find(|listed| listed.id == model)
        .and_then(|listed| Some((listed.prices?, listed.prices_listed)));
    match (listed, published) {
        (Some((listed, true)), Some(published)) => Some(as_listed(listed, published)),
        (Some((listed, _)), None) => Some(listed),
        (_, published) => published,
    }
}

/// Returns whether the configured model takes images, without the network.
///
/// Absent when nothing published on this machine lists the model's inputs, and
/// its vendor's documentation, as this build knows it, does not say either.
pub fn cached_vision(settings: &Settings, paths: &Paths) -> Option<bool> {
    published(settings, paths, &settings.model)
        .and_then(|(limits, _)| limits.vision)
        .or_else(
            || match compat_for(settings, &settings.model).ok()?.model.images {
                rune_net::compat::Images::Yes => Some(true),
                rune_net::compat::Images::No => Some(false),
                rune_net::compat::Images::Unknown => None,
            },
        )
}

/// What shell commands receive beyond the minimal environment: the configured
/// `shell_env` names, never the active provider's credential variables.
#[must_use]
pub fn command_environment(settings: &Settings) -> std::sync::Arc<rune_tools::EnvironmentPolicy> {
    let vendor = account_of(settings.provider.as_str());
    let mut withheld: Vec<String> = auth::default_variables(vendor)
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    if let Some(name) = &settings.api_key_env {
        withheld.push(name.clone());
    }
    std::sync::Arc::new(rune_tools::EnvironmentPolicy {
        passthrough: settings.shell_env.clone(),
        withheld,
    })
}

/// Reads a provider's capacity out of the cache.
pub(crate) fn read_cached_limits(
    path: &camino::Utf8Path,
    key: &str,
) -> Option<rune_net::models_dev::ProviderLimits> {
    let text = rune_core::paths::read_private(path, MAX_CACHED_CATALOG_BYTES as u64).ok()??;
    rune_net::models_dev::parse(&text, key)
}

/// Writes the catalog to the cache.
fn write_cached_catalog(paths: &Paths, body: &str) -> Result<()> {
    if body.len() > MAX_CACHED_CATALOG_BYTES {
        return Err(RuneError::too_large(
            "models-dev.json",
            body.len(),
            MAX_CACHED_CATALOG_BYTES,
        ));
    }
    let path = paths.models_cache_file();
    if let Some(parent) = path.parent() {
        rune_core::paths::create_dir_private(parent)?;
    }
    // Staged and renamed, so a process reading the cache meanwhile sees the old
    // document or the new one, never part of one.
    rune_core::paths::write_private_atomic(&path, body)
}

/// How old the cached catalog may grow before a run refreshes it.
const CATALOG_REFRESH_AGE: std::time::Duration = std::time::Duration::from_hours(24);

/// Returns whether the cache at `path` is missing or older than a day at `now`.
fn refresh_due(path: &camino::Utf8Path, now: std::time::SystemTime) -> bool {
    let Ok(modified) = std::fs::metadata(path).and_then(|meta| meta.modified()) else {
        return true;
    };
    now.duration_since(modified)
        .is_ok_and(|age| age >= CATALOG_REFRESH_AGE)
}

/// Refreshes the cached catalog on a detached thread when it is due.
///
/// Returns whether a refresh was started. Nothing waits for it and every
/// failure is dropped: the cache is an improvement on unknown limits, never a
/// reason to delay or fail a run. Skipped offline, when `model_catalog` is
/// off, and for a provider the catalog does not describe, whose limits it can
/// never supply.
pub fn refresh_catalog_in_background(settings: &Settings, paths: &Paths) -> bool {
    if settings.offline
        || !settings.model_catalog
        || rune_net::models_dev::catalog_key(&settings.provider.to_string()).is_none()
        || !refresh_due(&paths.models_cache_file(), std::time::SystemTime::now())
    {
        return false;
    }
    let paths = paths.clone();
    std::thread::Builder::new()
        .name("catalog-refresh".to_owned())
        .spawn(move || {
            let _ = download_catalog(&paths, MODELS_DEV_TIMEOUT);
        })
        .is_ok()
}

/// What a catalog download wrote.
#[derive(Clone, Debug)]
pub struct RefreshedCatalog {
    /// Providers the document describes.
    pub providers: usize,
    /// Bytes written.
    pub bytes: usize,
    /// Where the cache was written.
    pub path: camino::Utf8PathBuf,
}

/// Downloads the published catalog now and writes it to the cache.
///
/// Refused offline with the same error as any other outbound request.
pub fn refresh_catalog(settings: &Settings, paths: &Paths) -> Result<RefreshedCatalog> {
    if settings.offline {
        return Err(
            NetError::new(FailureKind::PolicyDenied, "outbound requests are disabled")
                .with_hint("remove the offline setting to reach a provider")
                .to_rune_error(),
        );
    }
    download_catalog(paths, REFRESH_TIMEOUT).map_err(|err| {
        RuneError::new(
            err.code(),
            format!(
                "the model catalog could not be refreshed: {}",
                err.message()
            ),
        )
        .with_hint("check the network, or try again later")
    })
}

/// How long `rune models --refresh` waits for the catalog.
const REFRESH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Fetches the catalog, checks it parses, and writes it to the cache.
fn download_catalog(paths: &Paths, timeout: std::time::Duration) -> Result<RefreshedCatalog> {
    let fetched = rune_net::transport::fetch_url(&models_dev_url(), "application/json", timeout)
        .map_err(|err| err.to_rune_error())?;
    if fetched.status != 200 {
        return Err(RuneError::new(
            ErrorCode::TransportFailure,
            format!("the catalog answered with status {}", fetched.status),
        ));
    }
    let body = String::from_utf8(fetched.body)
        .map_err(|_| RuneError::new(ErrorCode::ProtocolViolation, "the catalog is not UTF-8"))?;
    let providers = catalog_providers(&body).ok_or_else(|| {
        RuneError::new(
            ErrorCode::ProtocolViolation,
            "the catalog was not in a shape this build reads",
        )
    })?;
    write_cached_catalog(paths, &body)?;
    Ok(RefreshedCatalog {
        providers,
        bytes: body.len(),
        path: paths.models_cache_file(),
    })
}

/// Counts the providers a catalog document describes, or `None` when it is not one.
fn catalog_providers(body: &str) -> Option<usize> {
    let document: serde_json::Value = serde_json::from_str(body).ok()?;
    let providers = document
        .as_object()?
        .values()
        .filter(|provider| {
            provider
                .get("models")
                .is_some_and(serde_json::Value::is_object)
        })
        .count();
    (providers > 0).then_some(providers)
}

/// Largest cached catalog accepted.
///
/// The published document is a few megabytes and grows as models are added. The
/// ceiling is generous enough to survive that and tight enough that a wrong
/// address or a corrupt file cannot fill memory on the next start.
const MAX_CACHED_CATALOG_BYTES: usize = rune_net::models_dev::MAX_CATALOG_BYTES;

/// Renders a catalog for a terminal.
#[must_use]
pub fn render_catalog(catalog: &Catalog) -> String {
    if catalog.models.is_empty() {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "no models are declared for provider `{}`",
            catalog.provider
        );
        if let Some(endpoint) = &catalog.endpoint {
            let _ = writeln!(out, "endpoint  {endpoint}");
        }
        let _ = writeln!(out, "the configured model is used as given");
        return out;
    }

    let mut out = String::new();
    let _ = writeln!(out, "{}", catalog.provider);
    if let Some(endpoint) = &catalog.endpoint {
        let _ = writeln!(out, "endpoint  {endpoint}");
    }
    for model in &catalog.models {
        let _ = write!(out, "  {}", model.id);
        if let Some(window) = model.context_window {
            let _ = write!(out, "  context {window}");
        }
        if let Some(source) = &model.context_source {
            let _ = write!(out, "  context source {source}");
        }
        if let Some(max) = model.max_output_tokens {
            let _ = write!(out, "  max output {max}");
        }
        let flags = capability_names(model);
        if !flags.is_empty() {
            let _ = write!(out, "  [{}]", flags.join(", "));
        }
        out.push('\n');
    }
    out.trim_end().to_owned()
}

/// Names the capabilities a model declares.
fn capability_names(model: &ModelMetadata) -> Vec<&'static str> {
    let mut names = Vec::new();
    if model.capabilities.tools {
        names.push("tools");
    }
    if model.capabilities.vision {
        names.push("vision");
    }
    if model.capabilities.reasoning {
        names.push("reasoning");
    }
    names
}

/// Returns the endpoint already configured for a provider, when there is one.
///
/// The configured endpoint belongs to the provider that was configured, so it
/// is only reused for a connection to that same provider. Reusing it for
/// another one would point the new provider at the old provider's host, which
/// succeeds and then sends every request somewhere the user never named.
#[must_use]
pub fn inherited_endpoint(
    configured_provider: &Provider,
    configured_url: Option<&str>,
    connecting: &str,
) -> Option<String> {
    if configured_provider.as_str() != connecting {
        return None;
    }
    configured_url.map(str::to_owned)
}

/// Resolves the endpoint a connection should use.
pub fn resolve_endpoint(provider: &Provider, configured: Option<&str>) -> Result<String> {
    let url = configured
        .map(str::to_owned)
        .or_else(|| default_base_url(provider).map(|usual| own_address(provider.as_str(), usual)))
        .ok_or_else(|| {
            RuneError::new(
                ErrorCode::InvalidConfiguration,
                "this provider has no default endpoint",
            )
            .with_hint("pass the endpoint, or set `base_url` in the config")
        })?;
    // Whether plain HTTP to a private address is agreed to is asked next.
    let private = rune_net::transport::private_http_host(&url);
    rune_net::transport::validate_url_agreed(&url, private.as_deref())?;
    Ok(url)
}

/// The connected provider's own `head_timeout_ms`, from its `[providers.<name>]`
/// table.
#[must_use]
pub fn provider_head_timeout_ms(settings: &Settings) -> Option<u64> {
    let canonical = rune_net::compat::canonical_preset(settings.provider.as_str());
    settings
        .provider_settings(&canonical)
        .and_then(|(_, provider)| provider.head_timeout_ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune_core::config::Provider;
    use rune_net::providers::auth_style;

    /// A settings value for a provider, with no network permitted.
    fn offline_settings(provider: &str) -> Settings {
        Settings {
            provider: rune_core::config::parse_provider(provider),
            offline: true,
            ..Settings::default()
        }
    }

    #[test]
    fn an_address_on_this_machine_may_leave_out_what_is_always_the_same() {
        for (typed, address) in [
            ("localhost:11434", "http://localhost:11434/v1"),
            (" 127.0.0.1:8080/ ", "http://127.0.0.1:8080/v1"),
            ("[::1]:8000", "http://[::1]:8000/v1"),
            ("localhost:4000/api", "http://localhost:4000/api"),
            ("http://localhost:4000", "http://localhost:4000"),
            ("https://host.example/v1/", "https://host.example/v1"),
            // A name is reached with encryption. A number of the user's own network is
            // asked about before anything goes there without.
            ("host.example/v1", "https://host.example/v1"),
            ("192.168.1.20:11434", "http://192.168.1.20:11434/v1"),
            ("8.8.8.8", "https://8.8.8.8"),
            // As a server prints it that listens to everybody.
            ("0.0.0.0:8000", "http://127.0.0.1:8000/v1"),
            ("http://0.0.0.0:8000/v1", "http://127.0.0.1:8000/v1"),
            ("0.0.0.0.example.com", "https://0.0.0.0.example.com"),
            ("", ""),
            // What cannot be the name of a host stays as it is, and is refused.
            ("gateway", "gateway"),
            (
                "k3Vx9Qm2Tz7Lp4Wb8Rn5Hd6Jc1Fg0Sa",
                "k3Vx9Qm2Tz7Lp4Wb8Rn5Hd6Jc1Fg0Sa",
            ),
        ] {
            assert_eq!(typed_address(typed), address, "{typed}");
        }
    }

    #[test]
    fn only_a_server_that_lists_models_is_one() {
        use rune_testkit::routes::{Reply, RouteServer};
        let at = |server: &RouteServer| format!("{}/v1", server.address());
        let models = RouteServer::start(|asked| match asked.path.as_str() {
            "/v1/models" => Reply::json(&serde_json::json!({"data": [{"id": "m"}]})),
            _ => Reply::missing(),
        });
        assert!(serves_models("vllm", &at(&models)));
        // What a developer runs on the same port.
        let page = RouteServer::start(|_| Reply::missing());
        assert!(!serves_models("vllm", &at(&page)));
        assert!(!serves_models("llamacpp", &at(&page)));
        assert!(!serves_models("vllm", "http://127.0.0.1:1/v1"));
    }

    #[test]
    fn exported_keys_and_running_servers_are_found_in_table_order() {
        let ready = ready_among(
            &|name| matches!(name, "XAI_API_KEY" | "OPENAI_API_KEY" | "GOOGLE_API_KEY"),
            &|name, url| (name, url) == ("lmstudio", "http://127.0.0.1:1234/v1"),
        );
        let found: Vec<(&str, &str)> = ready
            .iter()
            .map(|found| (found.entry.name, found.because.as_str()))
            .collect();
        assert_eq!(
            found,
            [
                // Not `chat_completions`, which reads the same variable but
                // does not say where to send it.
                ("openai", "OPENAI_API_KEY is set"),
                ("gemini", "GOOGLE_API_KEY is set"),
                ("xai", "XAI_API_KEY is set"),
                ("lmstudio", "a server is running at 127.0.0.1:1234"),
            ]
        );
        assert!(ready_among(&|_| false, &|_, _| false).is_empty());
    }

    fn temp_paths(root: &camino::Utf8Path) -> Paths {
        // The state root must be private, and a tempdir is created world
        // readable, so it is tightened before anything writes beneath it.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(
                root,
                std::fs::Permissions::from_mode(rune_core::paths::DIR_MODE),
            );
        }
        Paths::resolve(Some(root.as_str()), None, None, None, Some(root.as_str()))
    }

    /// Accepts one request on a free port and hands back its head, lowercased.
    ///
    /// The answer is an empty object rather than a stream, so the caller stops
    /// after the one request. A request that never arrives yields an empty head
    /// rather than a hang.
    fn capture_one_request() -> (u16, std::thread::JoinHandle<String>) {
        use std::io::{Read as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let port = listener.local_addr().expect("addr").port();
        let handle = std::thread::spawn(move || {
            let deadline = std::time::Instant::now()
                .checked_add(std::time::Duration::from_secs(10))
                .expect("deadline");
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(_) if std::time::Instant::now() < deadline => {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(_) => return String::new(),
                }
            };
            stream.set_nonblocking(false).expect("blocking");
            let mut head = Vec::new();
            let mut byte = [0_u8; 1];
            while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).expect("read") == 1 {
                head.push(byte[0]);
            }
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}",
            );
            String::from_utf8_lossy(&head).to_lowercase()
        });
        (port, handle)
    }

    #[test]
    fn every_provider_presents_its_credential_the_way_it_expects() {
        use rune_net::transport::AuthStyle;

        assert_eq!(auth_style(&Provider::Anthropic), AuthStyle::ApiKeyHeader);
        assert_eq!(auth_style(&Provider::Gemini), AuthStyle::GoogleApiKeyHeader);
        let gemini = endpoint(
            &Provider::Gemini,
            "https://example.invalid/v1beta",
            "k",
            false,
            &[],
        );
        assert_eq!(gemini.auth.header(), "x-goog-api-key");
        assert_eq!(
            default_base_url(&Provider::Gemini),
            Some("https://generativelanguage.googleapis.com/v1beta")
        );
        for provider in [
            Provider::ChatCompletions,
            Provider::Responses,
            rune_core::config::parse_provider("openrouter"),
        ] {
            assert_eq!(auth_style(&provider), AuthStyle::Bearer, "{provider}");
        }
        let built = endpoint(
            &Provider::Anthropic,
            "https://example.invalid",
            "k",
            false,
            &[],
        );
        assert_eq!(built.auth, AuthStyle::ApiKeyHeader);
    }

    #[test]
    fn a_request_to_anthropic_carries_the_key_in_its_own_header() {
        // Anthropic refuses a bearer token, so every path that builds its
        // endpoint here has to send the key in the header Anthropic reads.
        let (port, captured) = capture_one_request();
        let built = endpoint(
            &Provider::Anthropic,
            &format!("http://127.0.0.1:{port}"),
            "sk-ant-captured",
            false,
            &[],
        );
        let mut plan = rune_net::provider::RequestPlan::new("claude-test");
        plan.messages = rune_net::transport::one_shot_messages("hello");
        let sent = rune_net::transport::stream_completion(
            &rune_net::transport::agent(),
            &built,
            &rune_net::anthropic::Anthropic,
            &plan,
            std::time::Duration::from_secs(5),
            &|| false,
        );

        let head = captured.join().expect("captured");
        assert!(
            head.contains("\r\nx-api-key: sk-ant-captured\r\n"),
            "the key was not sent in x-api-key ({:?}):\n{head}",
            sent.err()
        );
        assert!(
            !head.contains("\r\nauthorization:"),
            "a bearer token was sent to anthropic:\n{head}"
        );
    }

    #[test]
    fn configured_headers_reach_every_request() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = dir.path().join("config.toml");
        let (port, captured) = capture_one_request();
        std::fs::write(
            &config,
            format!(
                "provider = \"opencode-go\"\nbase_url = \"http://127.0.0.1:{port}/v1\"\n\
                 [providers.opencode-go.headers]\n\"User-Agent\" = \"my-tool/1\"\n\
                 \"X-Title\" = \"my-tool\"\nAuthorization = \"Bearer gateway-secret\"\n\
                 \"Content-Type\" = \"text/plain\"\n"
            ),
        )
        .expect("config");
        let path = camino::Utf8PathBuf::from_path_buf(config).expect("utf8");
        let mut settings = rune_core::config::load(
            None,
            Some(path.as_path()),
            &rune_core::config::EnvironmentOverrides::default(),
        );
        assert!(
            settings.diagnostics.iter().any(|diagnostic| {
                diagnostic.key.as_deref() == Some("providers.opencode-go.headers.Content-Type")
                    && diagnostic.message == "`Content-Type` cannot be set here"
            }),
            "{:?}",
            settings.diagnostics
        );
        settings.anonymous = true;
        let root = camino::Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8");
        let built = configured_endpoint(&settings, &temp_paths(&root)).expect("endpoint");
        assert!(
            !format!("{built:?}").contains("gateway-secret"),
            "a credential header was shown: {built:?}"
        );

        let mut plan = rune_net::provider::RequestPlan::new("m");
        plan.messages = rune_net::transport::one_shot_messages("hello");
        let sent = rune_net::transport::stream_completion(
            &rune_net::transport::agent(),
            &built,
            &rune_net::chat_completions::ChatCompletions,
            &plan,
            std::time::Duration::from_secs(5),
            &|| false,
        );

        let head = captured.join().expect("captured");
        let detail = format!("({:?}):\n{head}", sent.err());
        assert!(head.contains("\r\nx-title: my-tool\r\n"), "{detail}");
        assert!(
            head.contains("\r\nauthorization: bearer gateway-secret\r\n"),
            "{detail}"
        );
        // The session header names this conversation, never a constant.
        let session = format!(
            "\r\nx-opencode-session: {}\r\n",
            providers::conversation_id().to_lowercase()
        );
        assert!(head.contains(&session), "{detail}");
        assert!(
            !head.contains("\r\nx-opencode-session: rune\r\n"),
            "{detail}"
        );
        assert!(head.contains("\r\nuser-agent: my-tool/1\r\n"), "{detail}");
        assert_eq!(head.matches("\r\nuser-agent:").count(), 1, "{detail}");
        assert!(!head.contains("text/plain"), "{detail}");
    }

    #[test]
    fn a_cached_catalog_supplies_the_capacity_the_listing_omitted() {
        // An OpenAI-compatible listing carries identifiers and little else, so
        // without this every model is budgeted against the compiled default.
        let dir = tempfile::tempdir().expect("temp");
        let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
        let paths = temp_paths(root);
        paths.ensure_roots().expect("roots");
        let doc = r#"{"opencode-go":{"models":{
            "grok-4.7":{"limit":{"context":500000,"output":500000}}}}}"#;
        write_cached_catalog(&paths, doc).expect("cached");

        let settings = offline_settings("opencode-go");
        let mut catalog = Catalog::new("opencode-go".to_owned());
        catalog.models.push(ModelMetadata::new("grok-4.7"));
        catalog.models.push(ModelMetadata::new("unknown-model"));
        enrich_with_capacity(&settings, &paths, &mut catalog);

        assert_eq!(catalog.models[0].context_window, Some(500_000));
        assert_eq!(catalog.models[0].max_output_tokens, Some(500_000));
        // A model the catalog does not describe is left as it was rather than
        // given a made-up figure.
        assert_eq!(catalog.models[1].context_window, None);
    }

    #[test]
    fn a_figure_the_endpoint_stated_is_not_replaced() {
        // The endpoint describing its own model is the better authority, so a
        // figure it stated survives enrichment.
        let dir = tempfile::tempdir().expect("temp");
        let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
        let paths = temp_paths(root);
        paths.ensure_roots().expect("roots");
        let doc = r#"{"opencode-go":{"models":{
            "m":{"limit":{"context":111,"output":222}}}}}"#;
        write_cached_catalog(&paths, doc).expect("cached");

        let settings = offline_settings("opencode-go");
        let mut catalog = Catalog::new("opencode-go".to_owned());
        let mut entry = ModelMetadata::new("m");
        entry.context_window = Some(4096);
        catalog.models.push(entry);
        enrich_with_capacity(&settings, &paths, &mut catalog);

        assert_eq!(catalog.models[0].context_window, Some(4096));
        // The output ceiling was not stated, so it is filled in.
        assert_eq!(catalog.models[0].max_output_tokens, Some(222));
    }

    #[test]
    fn an_offline_run_with_no_cache_adds_nothing_and_does_not_fail() {
        // No network permitted and nothing cached means nothing to add, which
        // is an unenriched listing rather than an error.
        let dir = tempfile::tempdir().expect("temp");
        let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
        let paths = temp_paths(root);
        paths.ensure_roots().expect("roots");

        let settings = offline_settings("opencode-go");
        let mut catalog = Catalog::new("opencode-go".to_owned());
        catalog.models.push(ModelMetadata::new("grok-4.7"));
        enrich_with_capacity(&settings, &paths, &mut catalog);
        assert_eq!(catalog.models[0].context_window, None);
    }

    #[test]
    fn a_provider_the_catalog_does_not_describe_is_left_alone() {
        let dir = tempfile::tempdir().expect("temp");
        let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
        let paths = temp_paths(root);
        paths.ensure_roots().expect("roots");
        let doc = r#"{"opencode-go":{"models":{"m":{"limit":{"context":9}}}}}"#;
        write_cached_catalog(&paths, doc).expect("cached");

        // A self-hosted endpoint is not described by any published catalog.
        let settings = offline_settings("chat_completions");
        let mut catalog = Catalog::new("chat_completions".to_owned());
        catalog.models.push(ModelMetadata::new("m"));
        enrich_with_capacity(&settings, &paths, &mut catalog);
        assert_eq!(catalog.models[0].context_window, None);
    }

    #[test]
    fn a_corrupt_cache_is_ignored_rather_than_fatal() {
        let dir = tempfile::tempdir().expect("temp");
        let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
        let paths = temp_paths(root);
        paths.ensure_roots().expect("roots");
        write_cached_catalog(&paths, "not json at all").expect("cached");

        let settings = offline_settings("opencode-go");
        let mut catalog = Catalog::new("opencode-go".to_owned());
        catalog.models.push(ModelMetadata::new("grok-4.7"));
        enrich_with_capacity(&settings, &paths, &mut catalog);
        assert_eq!(catalog.models[0].context_window, None);
    }

    #[test]
    fn a_second_provider_does_not_inherit_the_first_endpoint() {
        // Connecting another provider while one is configured used to carry the
        // configured endpoint over, so the new provider pointed at the old
        // provider's host and every request went somewhere never named.
        let configured = rune_core::config::parse_provider("anthropic");
        let url = Some("https://api.anthropic.com");

        assert_eq!(
            inherited_endpoint(&configured, url, "anthropic").as_deref(),
            Some("https://api.anthropic.com"),
            "the same provider should reuse its endpoint"
        );
        assert_eq!(
            inherited_endpoint(&configured, url, "chat_completions"),
            None,
            "a different provider must not inherit another one's endpoint"
        );
    }

    #[test]
    fn a_provider_with_no_configured_endpoint_inherits_nothing() {
        let configured = rune_core::config::parse_provider("anthropic");
        assert_eq!(inherited_endpoint(&configured, None, "anthropic"), None);
    }

    fn paths(root: &camino::Utf8Path) -> Paths {
        let resolved = Paths::resolve(
            Some(root.as_str()),
            Some(root.as_str()),
            Some(root.as_str()),
            Some(root.as_str()),
            None,
        );
        resolved.ensure_roots().expect("roots");
        resolved
    }

    #[test]
    fn a_provider_with_a_single_home_has_a_default_endpoint() {
        assert_eq!(
            default_base_url(&Provider::Anthropic),
            Some("https://api.anthropic.com")
        );
        assert_eq!(
            default_base_url(&Provider::Responses),
            Some("https://api.openai.com/v1")
        );
    }

    #[test]
    fn an_openai_compatible_provider_has_no_default_endpoint() {
        // There is no one home for a compatible dialect, so a request must name
        // one rather than being sent somewhere the user never chose.
        assert_eq!(default_base_url(&Provider::ChatCompletions), None);
        assert_eq!(default_base_url(&Provider::Unconfigured), None);
    }

    #[test]
    fn resolving_without_a_default_or_a_value_names_the_remedy() {
        let err = resolve_endpoint(&Provider::ChatCompletions, None).expect_err("refused");
        assert_eq!(err.code(), ErrorCode::InvalidConfiguration);
        assert!(err.hint().is_some(), "no remedy was given");
    }

    #[test]
    fn a_configured_endpoint_wins_over_the_default() {
        let resolved = resolve_endpoint(&Provider::Anthropic, Some("http://127.0.0.1:9/v1"))
            .expect("resolved");
        assert_eq!(resolved, "http://127.0.0.1:9/v1");
    }

    #[test]
    fn a_malformed_endpoint_is_refused() {
        assert!(resolve_endpoint(&Provider::Anthropic, Some("not a url")).is_err());
    }

    #[test]
    fn an_empty_credential_is_refused_rather_than_stored() {
        let dir = tempfile::tempdir().expect("temp");
        let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
        let err = connect(&paths(root), "anthropic", "   ").expect_err("refused");
        assert_eq!(err.code(), ErrorCode::InvalidField);
    }

    #[test]
    fn anonymous_endpoint_ignores_stored_credentials_and_survives_model_selection() {
        let dir = tempfile::tempdir().expect("temp");
        let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
        let paths = paths(root);
        rune_core::paths::create_dir_private(&paths.state_root).expect("state");
        rune_core::paths::write_private(&paths.credentials_file(), "invalid JSON")
            .expect("unreadable credential record");
        let settings = Settings {
            provider: Provider::ChatCompletions,
            base_url: Some("http://127.0.0.1:8000/v1".to_owned()),
            anonymous: true,
            ..Settings::default()
        };
        let endpoint = configured_endpoint(&settings, &paths).expect("no credential lookup");
        assert_eq!(endpoint.auth, rune_net::transport::AuthStyle::Anonymous);
        assert!(endpoint.credential.is_empty());
        assert_eq!(
            std::fs::read_to_string(paths.credentials_file()).expect("record"),
            "invalid JSON"
        );

        rune_core::paths::create_dir_private(&paths.config_root).expect("config root");
        let file = paths.config_file(None);
        rune_core::paths::write_private(
            &file,
            "provider = \"chat_completions\"\nanonymous = true\n",
        )
        .expect("config");
        let mut selection = Selection {
            provider: "chat_completions".to_owned(),
            model: Some("local-model".to_owned()),
            base_url: None,
            ..Selection::default()
        };
        save_selection(&paths, &selection).expect("model selected");
        let config: rune_core::config::UserConfig =
            toml::from_str(&std::fs::read_to_string(&file).expect("config")).expect("parsed");
        assert_eq!(config.anonymous, Some(true));
        selection.provider = "anthropic".to_owned();
        save_selection(&paths, &selection).expect("provider switched");
        let config: rune_core::config::UserConfig =
            toml::from_str(&std::fs::read_to_string(&file).expect("config")).expect("parsed");
        assert_eq!(config.anonymous, None);
    }

    #[test]
    fn a_credential_round_trips_and_is_removed() {
        let dir = tempfile::tempdir().expect("temp");
        let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
        let paths = paths(root);

        connect(&paths, "anthropic", "sk-test-1234").expect("stored");
        let stored = auth::resolve(&paths, "anthropic", None)
            .expect("resolved")
            .expect("present");
        assert_eq!(stored.expose(), "sk-test-1234");

        assert!(disconnect(&paths, "anthropic").expect("removed"));
        assert!(
            auth::resolve(&paths, "anthropic", None)
                .expect("resolved")
                .is_none()
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_stored_credential_file_is_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("temp");
        let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
        let paths = paths(root);
        connect(&paths, "anthropic", "sk-test-1234").expect("stored");

        let mode = std::fs::metadata(paths.credentials_file())
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "the credential file is readable by others");
    }

    #[test]
    fn saving_a_selection_writes_the_provider_and_endpoint() {
        let dir = tempfile::tempdir().expect("temp");
        let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
        let paths = paths(root);
        save_selection(
            &paths,
            &Selection {
                provider: "anthropic".to_owned(),
                model: Some("claude-test".to_owned()),
                base_url: Some("https://api.anthropic.com".to_owned()),
                ..Selection::default()
            },
        )
        .expect("saved");

        let written = std::fs::read_to_string(paths.config_file(None)).expect("read");
        assert!(written.contains(r#"provider = "anthropic""#), "{written}");
        assert!(
            written.contains(r#"base_url = "https://api.anthropic.com""#),
            "{written}"
        );
        // The model lives in a table keyed on the provider, which is where the
        // loader looks for it.
        assert!(written.contains("[models]"), "{written}");
        assert!(
            written.contains(r#"anthropic = "claude-test""#),
            "{written}"
        );
    }

    #[test]
    fn a_saved_selection_is_a_configuration_the_loader_accepts() {
        // The loader rejects an unknown key and selects the model from a table
        // keyed on the provider, so a bare `model` key would make the file
        // unreadable and lose every setting in it.
        let dir = tempfile::tempdir().expect("temp");
        let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
        let paths = paths(root);
        save_selection(
            &paths,
            &Selection {
                provider: "anthropic".to_owned(),
                model: Some("claude-test".to_owned()),
                base_url: Some("https://api.anthropic.com".to_owned()),
                ..Selection::default()
            },
        )
        .expect("saved");

        let loaded = rune_core::config::load(
            None,
            Some(&paths.config_file(None)),
            &rune_core::config::EnvironmentOverrides::default(),
        );
        assert!(
            loaded.diagnostics.is_empty(),
            "the written configuration was refused: {:#?}",
            loaded.diagnostics
        );
        assert_eq!(loaded.provider, Provider::Anthropic);
        assert_eq!(loaded.model, "claude-test");
    }

    #[test]
    fn every_preset_round_trips_through_the_config() {
        for entry in providers::KNOWN_PROVIDERS {
            let dir = tempfile::tempdir().expect("temp");
            let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
            let paths = paths(root);
            // Saved the way a connection saves it: the table's endpoint, or one
            // the user gave when the table has none.
            let endpoint = entry.base_url.unwrap_or("http://127.0.0.1:9000/v1");
            save_selection(
                &paths,
                &Selection {
                    provider: entry.name.to_owned(),
                    model: None,
                    base_url: Some(endpoint.to_owned()),
                    ..Selection::default()
                },
            )
            .expect("saved");

            let loaded = rune_core::config::load(
                None,
                Some(&paths.config_file(None)),
                &rune_core::config::EnvironmentOverrides::default(),
            );
            assert!(
                loaded.diagnostics.is_empty(),
                "{}: {:#?}",
                entry.name,
                loaded.diagnostics
            );
            assert_eq!(loaded.provider, entry.provider(), "{}", entry.name);
            assert_eq!(
                configured_base_url(&loaded).as_deref(),
                Some(endpoint),
                "{}",
                entry.name
            );
            assert_eq!(
                auth::default_variables(loaded.provider.as_str())
                    .first()
                    .copied(),
                entry.key_variable,
                "{}",
                entry.name
            );
            assert_eq!(
                loaded.anonymous,
                entry.credential == providers::CredentialKind::AnonymousLoopback,
                "{}",
                entry.name
            );
        }
    }

    #[test]
    fn a_preset_named_only_in_the_environment_finds_its_endpoint() {
        let env = rune_core::config::EnvironmentOverrides::from_lookup(|key| {
            (key == "RUNE_PROVIDER").then(|| "deepseek".to_owned())
        });
        let loaded = rune_core::config::load(None, None, &env);
        assert_eq!(
            configured_base_url(&loaded).as_deref(),
            Some("https://api.deepseek.com")
        );
        assert_eq!(
            auth::default_variables(loaded.provider.as_str()),
            &["DEEPSEEK_API_KEY"]
        );
    }

    #[test]
    fn saving_a_selection_preserves_keys_it_does_not_set() {
        // A whole-file write would discard whatever the user configured by hand.
        let dir = tempfile::tempdir().expect("temp");
        let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
        let paths = paths(root);
        let file = paths.config_file(None);
        if let Some(parent) = file.parent() {
            rune_core::paths::create_dir_private(parent).expect("dir");
        }
        rune_core::paths::write_private(&file, "permission_mode = \"ask\"\n").expect("seed");

        save_selection(
            &paths,
            &Selection {
                provider: "anthropic".to_owned(),
                model: None,
                base_url: None,
                ..Selection::default()
            },
        )
        .expect("saved");

        let written = std::fs::read_to_string(&file).expect("read");
        assert!(written.contains("permission_mode"), "{written}");
        assert!(written.contains("anthropic"), "{written}");
    }

    #[test]
    fn saving_over_a_corrupt_config_refuses_rather_than_discarding_it() {
        let dir = tempfile::tempdir().expect("temp");
        let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
        let paths = paths(root);
        let file = paths.config_file(None);
        if let Some(parent) = file.parent() {
            rune_core::paths::create_dir_private(parent).expect("dir");
        }
        rune_core::paths::write_private(&file, "this is not = = toml").expect("seed");

        let err = save_selection(
            &paths,
            &Selection {
                provider: "anthropic".to_owned(),
                model: None,
                base_url: None,
                ..Selection::default()
            },
        )
        .expect_err("refused");
        assert_eq!(err.code(), ErrorCode::CorruptRecord);
        assert!(
            std::fs::read_to_string(&file)
                .expect("read")
                .contains("not = ="),
            "the corrupt file was overwritten"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_config_file_written_by_a_selection_is_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("temp");
        let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
        let paths = paths(root);
        save_selection(
            &paths,
            &Selection {
                provider: "anthropic".to_owned(),
                model: None,
                base_url: None,
                ..Selection::default()
            },
        )
        .expect("saved");

        let mode = std::fs::metadata(paths.config_file(None))
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "the config file is readable by others");
    }

    #[test]
    fn a_surrounding_whitespace_is_trimmed_rather_than_stored() {
        let dir = tempfile::tempdir().expect("temp");
        let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
        let paths = paths(root);
        connect(&paths, "anthropic", "  sk-padded  ").expect("stored");
        let stored = auth::resolve(&paths, "anthropic", None)
            .expect("resolved")
            .expect("present");
        assert_eq!(stored.expose(), "sk-padded");
    }

    #[test]
    fn removing_a_credential_that_is_not_there_reports_so() {
        let dir = tempfile::tempdir().expect("temp");
        let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
        assert!(!disconnect(&paths(root), "anthropic").expect("checked"));
    }

    #[test]
    fn the_connection_report_names_the_provider_and_model() {
        let dir = tempfile::tempdir().expect("temp");
        let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
        let settings = Settings {
            provider: Provider::Anthropic,
            model: "claude-test".to_owned(),
            ..Settings::default()
        };
        let rendered = render_connection(&settings, &paths(root));
        assert!(rendered.contains("anthropic"), "{rendered}");
        assert!(rendered.contains("claude-test"), "{rendered}");
        assert!(rendered.contains("credential not set"), "{rendered}");
    }

    #[test]
    fn the_connection_report_never_shows_the_credential() {
        let dir = tempfile::tempdir().expect("temp");
        let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
        let paths = paths(root);
        connect(&paths, "anthropic", "sk-super-secret-9999").expect("stored");

        let settings = Settings {
            provider: Provider::Anthropic,
            ..Settings::default()
        };
        let rendered = render_connection(&settings, &paths);
        assert!(
            !rendered.contains("sk-super-secret-9999"),
            "the report carries the secret: {rendered}"
        );
        assert!(rendered.contains("credential set"), "{rendered}");
        assert!(rendered.contains("20 characters"), "{rendered}");
    }

    #[test]
    fn every_credential_source_has_a_readable_name() {
        for source in [
            CredentialSource::ConfiguredVariable,
            CredentialSource::Environment,
            CredentialSource::SystemStore,
            CredentialSource::ProfileFile,
        ] {
            assert!(!source_name(source).is_empty());
        }
    }

    #[test]
    fn a_declared_model_appears_in_the_catalog() {
        let dir = tempfile::tempdir().expect("temp");
        let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
        let _ = paths(root);
        let settings = Settings {
            provider: Provider::Anthropic,
            model: "claude-test".to_owned(),
            ..Settings::default()
        };
        let catalog = catalog_for(&settings);
        assert_eq!(catalog.models.len(), 1);
        assert!(catalog.get("claude-test").is_some());
    }

    #[test]
    fn a_catalog_with_no_model_configured_says_so() {
        let settings = Settings {
            model: String::new(),
            ..Settings::default()
        };
        let catalog = catalog_for(&settings);
        assert!(catalog.models.is_empty());
        let rendered = render_catalog(&catalog);
        assert!(rendered.contains("no models are declared"), "{rendered}");
    }

    #[test]
    fn the_rendered_catalog_names_the_configured_model() {
        let settings = Settings {
            provider: Provider::Anthropic,
            model: "claude-test".to_owned(),
            ..Settings::default()
        };
        let rendered = render_catalog(&catalog_for(&settings));
        assert!(rendered.contains("claude-test"), "{rendered}");
    }

    #[test]
    fn the_catalog_reports_where_its_entries_came_from() {
        // Reporting an endpoint that was never contacted would misdescribe
        // where the metadata came from.
        let settings = Settings {
            provider: Provider::Anthropic,
            model: "claude-test".to_owned(),
            ..Settings::default()
        };
        let catalog = catalog_for(&settings);
        assert_eq!(catalog.source, CatalogSource::Configured);
    }

    #[test]
    fn the_catalog_falls_back_to_the_compiled_context_window() {
        let settings = Settings {
            provider: Provider::Anthropic,
            model: "claude-test".to_owned(),
            ..Settings::default()
        };
        let catalog = catalog_for(&settings);
        let model = catalog.get("claude-test").expect("present");
        // Nothing declared a window, so the compiled default applies rather
        // than a zero that would make every request look too large.
        assert!(model.usable_context() > 0);
    }

    /// A session on another account than the file, for its project or by a flag,
    /// saves the model of that account and leaves where the next one starts.
    #[test]
    fn a_model_chosen_on_another_account_does_not_move_the_default() {
        let chosen = |provider: &str, base_url: Option<&str>| Selection {
            provider: provider.to_owned(),
            model: Some("m".to_owned()),
            base_url: base_url.map(str::to_owned),
            ..Selection::default()
        };
        let file: toml::Table = toml::from_str(
            "provider = 'anthropic'
base_url = 'https://a.test'
api_key_env = 'OWN'
",
        )
        .expect("toml");
        let model_alone = [Edit::set(
            &["models", "anthropic@work"],
            toml::Value::String("m".to_owned()),
        )];
        assert_eq!(
            selection_edits(&file, &chosen("anthropic@work", None)),
            model_alone
        );
        // Going there to stay, and any other provider, is as it was.
        let provider = |selection: &Selection| {
            selection_edits(&file, selection).contains(&Edit::set(
                &["provider"],
                toml::Value::String(selection.provider.clone()),
            ))
        };
        assert!(provider(&chosen("anthropic@work", Some("https://b.test"))));
        assert!(provider(&chosen("openai", None)));
        let left = Edit::remove(&["base_url"]);
        assert!(selection_edits(&file, &chosen("openai", None)).contains(&left));
        assert!(!selection_edits(&file, &chosen("anthropic", None)).contains(&left));
        assert!(provider(&chosen("anthropic", None)));
    }

    #[test]
    fn a_known_provider_is_reached_at_its_published_endpoint() {
        // Naming the provider is enough: an unset `base_url` falls back to the
        // table rather than refusing a session the table can already describe.
        let settings = Settings {
            provider: Provider::Named(String::from("opencode-go")),
            ..Settings::default()
        };
        assert_eq!(
            require_base_url(&settings).expect("resolved"),
            "https://opencode.ai/zen/go/v1"
        );
    }

    #[test]
    fn a_configured_endpoint_wins_over_the_published_one() {
        let settings = Settings {
            provider: Provider::Anthropic,
            base_url: Some(String::from("http://127.0.0.1:9000/v1")),
            ..Settings::default()
        };
        assert_eq!(
            configured_base_url(&settings).as_deref(),
            Some("http://127.0.0.1:9000/v1")
        );
    }

    #[test]
    fn a_compatible_endpoint_still_has_to_be_named() {
        // An OpenAI-compatible provider has no single home, so guessing one
        // would send the request somewhere the user never named.
        let settings = Settings {
            provider: Provider::ChatCompletions,
            ..Settings::default()
        };
        let err = require_base_url(&settings).expect_err("refused");
        assert_eq!(err.code(), ErrorCode::InvalidConfiguration);
    }

    #[test]
    fn a_fresh_cache_is_not_refreshed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = camino::Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8");
        let paths = temp_paths(&root);
        let cache = paths.models_cache_file();
        // Nothing cached yet is due.
        assert!(refresh_due(&cache, std::time::SystemTime::now()));
        write_cached_catalog(&paths, r#"{"anthropic":{"models":{}}}"#).expect("written");
        let written = std::fs::metadata(&cache)
            .and_then(|meta| meta.modified())
            .expect("modified");
        let hour = std::time::Duration::from_hours(1);
        assert!(!refresh_due(&cache, written + hour));
        assert!(!refresh_due(&cache, written + 23 * hour));
        assert!(refresh_due(&cache, written + 24 * hour));
        assert!(refresh_due(&cache, written + 25 * hour));
        // A fresh cache starts no thread.
        let online = Settings {
            provider: Provider::Anthropic,
            ..Settings::default()
        };
        assert!(!refresh_catalog_in_background(&online, &paths));
    }

    #[test]
    fn a_catalog_turned_off_is_never_refreshed_in_the_background() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = camino::Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8");
        let paths = temp_paths(&root);
        // Nothing is cached, so only the setting stops the refresh.
        let off = Settings {
            provider: Provider::Anthropic,
            model_catalog: false,
            ..Settings::default()
        };
        assert!(!refresh_catalog_in_background(&off, &paths));
        assert!(!paths.models_cache_file().exists());
    }

    #[test]
    fn an_offline_run_never_refreshes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = camino::Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8");
        let paths = temp_paths(&root);
        // Nothing is cached, so only the offline setting stops the refresh.
        assert!(refresh_due(
            &paths.models_cache_file(),
            std::time::SystemTime::now()
        ));
        assert!(!refresh_catalog_in_background(
            &offline_settings("anthropic"),
            &paths
        ));
        let err = refresh_catalog(&offline_settings("anthropic"), &paths).expect_err("refused");
        assert_eq!(err.code(), ErrorCode::PermissionDenied);
        assert!(!paths.models_cache_file().exists());
    }

    #[test]
    fn a_catalog_document_counts_its_providers() {
        assert_eq!(
            catalog_providers(r#"{"a":{"models":{}},"b":{"models":{"m":{}}},"c":1}"#),
            Some(2)
        );
        assert_eq!(catalog_providers("{}"), None);
        assert_eq!(catalog_providers("not json"), None);
    }
}

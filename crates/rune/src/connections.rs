//! What this machine remembers about the providers it has been connected to.
//!
//! The configuration holds one connection, the one in use. Choosing among all
//! of them needs a little more: where each provider is reached, which variable
//! its key comes from, the models it listed last, and which models were used
//! most recently. None of it is a secret, and losing it costs a listing.

use rune_core::SortedMap;

use rune_core::config::{Layer, Provider, Settings, provider_key};
use rune_core::paths::Paths;
use rune_net::catalog::ModelMetadata;
use serde::{Deserialize, Serialize};

use crate::config_lines::Edit;

/// The format written by this build.
const VERSION: u32 = 1;

/// Largest file read back.
const MAX_BYTES: u64 = 8 * 1024 * 1024;

/// Models kept for one provider. A gateway lists several hundred.
const MAX_MODELS: usize = 2_000;

/// Models remembered as used, over every provider.
const MAX_USED: usize = 8;

/// Where they are kept.
#[must_use]
pub fn file(paths: &Paths) -> camino::Utf8PathBuf {
    paths.state_root.join("connections.json")
}

/// The remembered connections.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Connections {
    version: u32,
    /// By the provider's settings key.
    #[serde(default)]
    providers: SortedMap<String, Known>,
    /// Newest first.
    #[serde(default)]
    used: Vec<Used>,
    /// Hosts that the user said may have the key exported for a vendor, as [`agreed`]
    /// writes them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    key_hosts: Vec<String>,
}

impl Default for Connections {
    fn default() -> Self {
        Self {
            version: VERSION,
            providers: SortedMap::new(),
            used: Vec::new(),
            key_hosts: Vec::new(),
        }
    }
}

/// One provider as it was last connected.
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
struct Known {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    api_key_env: Option<String>,
    /// Whether it is used without a key.
    #[serde(default)]
    anonymous: bool,
    /// Whether the address came from the environment, for one run alone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    for_one_run: bool,
    /// What it listed the last time it answered.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    models: Vec<ModelMetadata>,
}

impl Known {
    /// Records where the provider is, and returns whether that is now what is known.
    ///
    /// An address from the environment is for the run that has it. It is kept
    /// apart, so that a later run without it does not send the stored key there,
    /// and it does not take the place of one the user connected.
    fn is_at(&mut self, settings: &Settings) -> bool {
        let base_url = crate::provider_setup::configured_base_url(settings);
        let for_one_run = settings.source_of("base_url") == Layer::Environment;
        if for_one_run && self.base_url.is_some() && !self.for_one_run {
            return self.base_url == base_url;
        }
        // Another address serves other models.
        if self.base_url != base_url {
            self.models.clear();
        }
        self.base_url = base_url;
        self.api_key_env.clone_from(&settings.api_key_env);
        self.anonymous = settings.anonymous;
        self.for_one_run = for_one_run;
        true
    }
}

/// A model that was used, and where.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Used {
    /// The provider's settings key.
    pub provider: String,
    /// The model's identifier there.
    pub model: String,
}

impl Connections {
    /// Reads what is remembered: nothing when the file is missing, unreadable
    /// or from another format.
    #[must_use]
    pub fn load(paths: &Paths) -> Self {
        rune_core::paths::read_private(&file(paths), MAX_BYTES)
            .ok()
            .flatten()
            .and_then(|text| serde_json::from_str::<Self>(&text).ok())
            .filter(|read| read.version == VERSION)
            .unwrap_or_default()
    }

    /// The models used most recently, newest first.
    #[must_use]
    pub fn used(&self) -> &[Used] {
        &self.used
    }

    /// Whether the user said that a host may have the key in a variable.
    #[must_use]
    pub fn may_have_key(&self, variable: &str, host: &str) -> bool {
        let said = agreed(variable, host);
        self.key_hosts.contains(&said)
    }

    /// The address the user connected a provider at last.
    #[must_use]
    pub fn address(&self, provider: &str) -> Option<&str> {
        let known = self.providers.get(provider)?;
        known.base_url.as_deref().filter(|_| !known.for_one_run)
    }

    /// The server of the user's own that was connected at an address before.
    #[must_use]
    pub fn server_at(&self, base_url: &str) -> Option<&str> {
        let own = |name: &str| {
            name == crate::connect_flow::OWN_SERVER || rune_net::providers::lookup(name).is_none()
        };
        let address = base_url.trim_end_matches('/');
        self.providers
            .keys()
            .filter(|name| own(name))
            .find(|name| {
                self.address(name)
                    .is_some_and(|known| known.trim_end_matches('/') == address)
            })
            .map(String::as_str)
    }

    /// Whether a provider was connected before.
    #[must_use]
    pub fn has(&self, provider: &str) -> bool {
        self.providers.contains_key(provider)
    }

    /// Whether one of the connections is a named account.
    #[must_use]
    pub fn has_accounts(&self) -> bool {
        self.providers
            .keys()
            .any(|name| rune_core::config::is_account(name))
    }

    /// The models a provider listed the last time it answered.
    #[must_use]
    pub fn models(&self, provider: &str) -> &[ModelMetadata] {
        self.providers
            .get(provider)
            .map_or(&[], |known| known.models.as_slice())
    }

    /// How long ago a provider was used last, counted in models used since.
    #[must_use]
    pub fn last_used(&self, provider: &str) -> Option<usize> {
        self.used.iter().position(|used| used.provider == provider)
    }

    /// The model to go on with at a provider: the one used there last, the one
    /// configured for it, the preset's own, or the first it listed.
    pub fn model_for(&self, settings: &Settings, provider: &str) -> Option<String> {
        self.last_used(provider)
            .and_then(|at| self.used.get(at))
            .map(|used| used.model.clone())
            .or_else(|| {
                let model = settings.configured_models.get(provider)?;
                Some(model.id().to_owned())
            })
            .or_else(|| {
                let entry = rune_net::providers::lookup(provider)?;
                entry.default_model.map(str::to_owned)
            })
            .or_else(|| Some(self.models(provider).first()?.id.clone()))
    }

    /// The settings of every other provider that can be used right now: one
    /// that was connected before, whose address is known and whose key is
    /// still there. A key that is only exported does not count, because its
    /// provider was never chosen and must not be contacted yet.
    #[must_use]
    pub fn others(&self, settings: &Settings, paths: &Paths) -> Vec<Settings> {
        let current = provider_key(&settings.provider);
        let mut names: Vec<String> = self.providers.keys().cloned().collect();
        names.extend(rune_net::auth::stored_providers(paths).unwrap_or_default());
        names.sort_unstable();
        names.dedup();
        names
            .into_iter()
            .filter(|name| *name != current)
            .filter_map(|name| self.usable(settings, paths, &name))
            .collect()
    }

    /// The settings of another provider, when its address is known and its key,
    /// or the sign-in it takes instead, is there.
    #[must_use]
    pub fn usable(&self, settings: &Settings, paths: &Paths, name: &str) -> Option<Settings> {
        let known = self
            .providers
            .get(name)
            .filter(|known| !known.for_one_run)
            .cloned()
            .unwrap_or_default();
        let base_url = known.base_url.or_else(|| {
            let usual = rune_net::providers::base_url(name)?;
            Some(crate::provider_setup::own_address(name, usual))
        })?;
        let mut target = crate::connect_flow::target_settings(settings, name, &base_url);
        // One that was added in this session was agreed to after its settings were read.
        if let Some(host) = rune_net::transport::private_http_host(&base_url)
            && crate::provider_setup::saved_plain_http(paths, name).as_ref() == Some(&host)
        {
            crate::connect_flow::allow_plain_http(&mut target, host);
        }
        target.api_key_env = known.api_key_env;
        target.anonymous |= known.anonymous;
        target.model =
            rune_core::config::configured_model(&target.configured_models, &target.provider)
                .map(|model| model.id().to_owned())
                .unwrap_or_default();
        target.context_window = None;
        if crate::chatgpt::signs_in(name) {
            return crate::chatgpt::account::is_signed_in(paths, name).then_some(target);
        }
        let usable = target.anonymous
            || rune_net::auth::resolve(paths, name, target.api_key_env.as_deref())
                .is_ok_and(|credential| credential.is_some());
        usable.then_some(target)
    }
}

/// Another provider that can be used right now.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Other {
    /// Its settings key.
    pub provider: String,
    /// The model to go on with there, when one is known.
    pub model: Option<String>,
}

/// The connected providers besides the one in use, the one used last first.
#[must_use]
pub fn elsewhere(settings: &Settings, paths: &Paths) -> Vec<Other> {
    let known = Connections::load(paths);
    let mut others: Vec<Other> = known
        .others(settings, paths)
        .into_iter()
        .map(|target| {
            let provider = provider_key(&target.provider);
            let model = known.model_for(settings, &provider);
            Other { provider, model }
        })
        .collect();
    rune_core::sort::by_key(&mut others, |other| {
        known.last_used(&other.provider).unwrap_or(usize::MAX)
    });
    others
}

/// The settings that lead to where a provider was connected, none when it was not.
#[must_use]
pub fn place(paths: &Paths, provider: &Provider) -> Vec<Edit> {
    let known = Connections::load(paths)
        .providers
        .remove(&provider_key(provider))
        .filter(|known| !known.for_one_run);
    let Some(known) = known else {
        return Vec::new();
    };
    let text = |key: &str, value| Edit::set(&[key], toml::Value::String(value));
    let address = known.base_url.map(|url| text("base_url", url));
    let variable = known.api_key_env.map(|name| text("api_key_env", name));
    let anonymous = known
        .anonymous
        .then(|| Edit::set(&["anonymous"], true.into()));
    [address, variable, anonymous]
        .into_iter()
        .flatten()
        .collect()
}

/// Names one of several: `a`, `a or b`, `a, b or c`.
#[must_use]
pub fn either(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [only] => only.clone(),
        [first @ .., last] => format!("{} or {last}", first.join(", ")),
    }
}

/// Points settings that were just switched to another provider by name at the
/// place it was connected at before, and at a model there when none is named.
/// The name alone finds only the providers Rune ships with.
pub fn reach(settings: &mut Settings, paths: &Paths) {
    let mut connections = Connections::load(paths);
    let provider = provider_key(&settings.provider);
    if settings.model.is_empty()
        && let Some(model) = connections.model_for(settings, &provider)
    {
        settings.model = model;
    }
    let Some(known) = connections.providers.remove(&provider) else {
        return;
    };
    if settings.base_url.is_none() && known.base_url.is_some() && !known.for_one_run {
        settings.base_url = known.base_url;
        // One named for this run is meant.
        settings.api_key_env = settings.api_key_env.take().or(known.api_key_env);
        settings.anonymous = known.anonymous;
    }
}

/// Takes the reviewer's, the summarizer's, the image and the subagents' model out
/// of the settings when their provider does not serve them, and returns a line for
/// each, to tell the user.
///
/// They are named once, for the provider in use then, and stay in the file when
/// the user moves on: elsewhere each request to one would fail. After a move
/// (`moved`) one goes unless the provider listed it. Otherwise it goes only when
/// another provider listed it and this one, asked as well, did not: a model the
/// user wrote for this provider may be missing from its list.
///
/// A spending limit that does nothing here has a line as well.
pub fn keep_served_helpers(settings: &mut Settings, paths: &Paths, moved: bool) -> Vec<String> {
    let provider = provider_key(&settings.provider);
    let known = Connections::load(paths);
    let lists =
        |name: &str, model: &str| known.models(name).iter().any(|listed| listed.id == model);
    let foreign = |model: &str| {
        // One that names its provider stays with it.
        rune_core::config::split_model(model).0.is_none()
            && !lists(&provider, model)
            && (moved
                || (!known.models(&provider).is_empty()
                    && known.providers.keys().any(|name| lists(name, model))))
    };
    let mut lines = Vec::new();
    for (key, value, instead) in [
        (
            "review_model",
            &mut settings.review_model,
            "the provider's own choice reviews",
        ),
        (
            "compaction_model",
            &mut settings.compaction_model,
            "the session's model summarizes",
        ),
        (
            "vision_model",
            &mut settings.vision_model,
            "images are not described",
        ),
        (
            "child_model",
            &mut settings.child_model,
            "subagents run on the session's model",
        ),
    ] {
        if let Some(model) = value.take_if(|model| foreign(model)) {
            lines.push(format!(
                "{key} {model} is not known to be served by {provider}; {instead} here"
            ));
        }
    }
    let limit = rune_core::budget::LimitName::SessionSpendCents;
    if settings.limits.get(limit).value().is_some() && !settings.model.is_empty() {
        lines.extend(crate::chatgpt::spend_limit_note(settings).or_else(|| {
            crate::spend::PriceBook::new(settings, paths)
                .limit_note(settings.provider.as_str(), &settings.model)
        }));
    }
    lines
}

/// Changes what is remembered. A failure is dropped: nothing here is worth
/// interrupting a session for.
fn change(paths: &Paths, edit: impl FnOnce(&mut Connections)) {
    let _ = rune_core::paths::create_dir_private(&paths.state_root);
    // Held across the read and the write, so two sessions keep both changes.
    let _lock = rune_core::paths::lock_private(&paths.state_root.join("connections.lock")).ok();
    let before = Connections::load(paths);
    let mut after = before.clone();
    edit(&mut after);
    if after == before {
        return;
    }
    if let Ok(text) = serde_json::to_string(&after) {
        let _ = rune_core::paths::write_private_atomic(&file(paths), &text);
    }
}

/// Remembers the connection `settings` describe, and its model as the one
/// used last.
pub fn remember(paths: &Paths, settings: &Settings) {
    if !settings.provider.is_configured() {
        return;
    }
    let provider = provider_key(&settings.provider);
    change(paths, |connections| {
        let known = connections.providers.entry(provider.clone()).or_default();
        known.is_at(settings);
        let model = settings.model.trim();
        if !model.is_empty() {
            let used = Used {
                provider,
                model: model.to_owned(),
            };
            connections.used.retain(|earlier| *earlier != used);
            connections.used.insert(0, used);
            connections.used.truncate(MAX_USED);
        }
    });
}

/// Forgets a provider: its key, where it is, what it listed, and that new sessions
/// start on it.
///
/// # Errors
///
/// Fails when its key or its place in the settings cannot be removed.
pub fn forget(paths: &Paths, provider: &str) -> rune_core::error::Result<()> {
    let own = rune_net::providers::lookup(provider).is_none_or(|entry| entry.base_url.is_none());
    crate::config_edit::change(&crate::config_edit::user_file(paths), |document| {
        let mut edits = Vec::new();
        let selected = document.get("provider").and_then(toml::Value::as_str);
        if selected
            .is_some_and(|name| provider_key(&rune_core::config::parse_provider(name)) == provider)
        {
            let place = ["provider", "base_url", "api_key_env", "anonymous"];
            edits.extend(place.iter().map(|key| Edit::remove(&[*key])));
        }
        // What was agreed and chosen for a server of one's own is no word about the next
        // one of its name, and a header of it can be a secret.
        if own {
            edits.push(Edit::remove(&["providers", provider]));
            edits.push(Edit::remove(&["models", provider]));
        }
        edits
    })?;
    rune_net::auth::remove(paths, provider)?;
    change(paths, |connections| {
        connections.providers.remove(provider);
        connections.used.retain(|used| used.provider != provider);
    });
    Ok(())
}

/// How it is written down that a host may have the key in a variable. The host stands
/// alone for the key of OpenAI, the only one there was a question about at first.
fn agreed(variable: &str, host: &str) -> String {
    if variable == crate::connect_flow::OPENAI_KEY {
        host.to_owned()
    } else {
        format!("{variable} {host}")
    }
}

/// Remembers that a host may have the key in a variable.
pub fn allow_key(paths: &Paths, variable: &str, host: &str) {
    change(paths, |connections| {
        if !connections.may_have_key(variable, host) {
            connections.key_hosts.push(agreed(variable, host));
        }
    });
}

/// Remembers what a provider listed.
pub fn remember_models(paths: &Paths, settings: &Settings, models: &[ModelMetadata]) {
    if !settings.provider.is_configured() {
        return;
    }
    change(paths, |connections| {
        let known = connections
            .providers
            .entry(provider_key(&settings.provider))
            .or_default();
        if known.is_at(settings) {
            known.models = models.iter().take(MAX_MODELS).cloned().collect();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths_in(dir: &tempfile::TempDir) -> Paths {
        let root = camino::Utf8PathBuf::from_path_buf(dir.path().join("state")).expect("utf8");
        Paths {
            config_root: root.join("config"),
            data_root: root.join("data"),
            state_root: root,
        }
    }

    fn settings(provider: &str, base_url: &str, model: &str) -> Settings {
        Settings {
            provider: rune_core::config::parse_provider(provider),
            base_url: Some(base_url.to_owned()),
            model: model.to_owned(),
            ..Settings::default()
        }
    }

    #[test]
    fn a_provider_left_behind_can_be_used_again_at_its_own_address() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = paths_in(&dir);
        let mut first = settings("my-gateway", "https://one.invalid/v1", "alpha");
        first.api_key_env = Some("RUNE_CONNECTIONS_TEST_UNSET".to_owned());
        remember(&paths, &first);
        remember_models(&paths, &first, &[ModelMetadata::new("alpha")]);
        let second = settings("deepseek", "https://two.invalid", "beta");
        remember(&paths, &second);

        let known = Connections::load(&paths);
        assert_eq!(known.models("my-gateway")[0].id, "alpha");
        assert_eq!(
            known
                .used()
                .iter()
                .map(|used| (used.provider.as_str(), used.model.as_str()))
                .collect::<Vec<_>>(),
            [("deepseek", "beta"), ("my-gateway", "alpha")]
        );
        // Without a key it is remembered and not offered.
        assert!(known.others(&second, &paths).is_empty());

        rune_net::auth::store(&paths, "my-gateway", "key").expect("store");
        let others = known.others(&second, &paths);
        assert_eq!(others.len(), 1);
        assert_eq!(others[0].provider.as_str(), "my-gateway");
        assert_eq!(
            others[0].base_url.as_deref(),
            Some("https://one.invalid/v1")
        );
        assert_eq!(
            others[0].api_key_env.as_deref(),
            Some("RUNE_CONNECTIONS_TEST_UNSET")
        );
        assert!(others[0].model.is_empty(), "another provider's model");
    }

    /// `RUNE_BASE_URL` is for the run that has it. Coming back to the provider
    /// later must not send its stored key to that address.
    #[test]
    fn an_address_from_the_environment_is_not_used_again() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = paths_in(&dir);
        for name in ["openai", "my-gateway"] {
            rune_net::auth::store(&paths, name, "key").expect("store");
        }
        let once = |provider: &str| {
            let mut settings = settings(provider, "https://trial.invalid/v1", "alpha");
            settings.sources.record("base_url", Layer::Environment);
            settings
        };
        let address = |provider: &str| {
            let elsewhere = settings("deepseek", "https://two.invalid", "beta");
            let offered = Connections::load(&paths)
                .others(&elsewhere, &paths)
                .into_iter()
                .find(|other| other.provider.as_str() == provider)
                .and_then(|other| other.base_url);
            let mut named = Settings {
                provider: rune_core::config::parse_provider(provider),
                ..Settings::default()
            };
            reach(&mut named, &paths);
            (offered, named.base_url)
        };
        remember(&paths, &once("openai"));
        remember(&paths, &once("my-gateway"));
        let (offered, named) = address("openai");
        assert!(
            offered.is_some_and(|url| url.contains("api.openai.com")),
            "the provider's own address"
        );
        assert_eq!(named, None);
        assert_eq!(
            address("my-gateway"),
            (None, None),
            "it has no other address"
        );

        // One the user connected stays, whatever a later run was given.
        let connected = Some("https://mine.invalid/v1".to_owned());
        remember(
            &paths,
            &settings("my-gateway", "https://mine.invalid/v1", "alpha"),
        );
        remember(&paths, &once("my-gateway"));
        remember_models(&paths, &once("my-gateway"), &[ModelMetadata::new("trial")]);
        assert_eq!(address("my-gateway"), (connected.clone(), connected));
        assert!(Connections::load(&paths).models("my-gateway").is_empty());
    }

    #[test]
    fn a_new_address_forgets_the_models_of_the_old_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = paths_in(&dir);
        let first = settings("deepseek", "https://one.invalid", "alpha");
        remember_models(&paths, &first, &[ModelMetadata::new("alpha")]);
        remember(&paths, &first);
        assert_eq!(Connections::load(&paths).models("deepseek").len(), 1);
        remember(
            &paths,
            &settings("deepseek", "https://two.invalid", "alpha"),
        );
        assert!(Connections::load(&paths).models("deepseek").is_empty());
    }

    #[test]
    fn a_file_from_another_format_is_ignored() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = paths_in(&dir);
        rune_core::paths::create_dir_private(&paths.state_root).expect("state");
        for text in ["not json", "{\"version\": 99, \"used\": []}"] {
            rune_core::paths::write_private(&paths.state_root.join("connections.json"), text)
                .expect("write");
            assert_eq!(Connections::load(&paths), Connections::default());
        }
    }
}

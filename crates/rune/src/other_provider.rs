//! Sending to another provider than the one in use.
//!
//! A session that moves and a child that runs elsewhere than its parent both
//! start here: the key, the address, the shape of requests and the limits of a
//! provider come from one [`Settings`] value that describes that provider, so
//! none of them can be another's.

use rune_core::config::{
    Settings, account_of, is_account, parse_provider, provider_key, split_model,
};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::paths::Paths;
use rune_net::catalog::ModelMetadata;
use rune_net::compat::DataSwitch;
use rune_net::provider::Provider;
use rune_net::transport::Endpoint;

use crate::connections::{Connections, either};
use crate::model_limits::ModelLimits;
use crate::provider_setup::{self, CompatSource};

/// How long a provider may take to list its models before a request to one is
/// sent without having seen the list.
const LISTING_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// How many models an error names.
const NAMED_MODELS: usize = 5;

/// A provider with one of its models, ready to be sent to.
pub struct Connection {
    /// The settings that describe it.
    pub settings: Settings,
    pub endpoint: Endpoint,
    pub dialect: Box<dyn Provider>,
    /// How requests are shaped, per model.
    pub compat: CompatSource,
    pub limits: ModelLimits,
    /// Whether the model takes images, when the provider said.
    pub vision: Option<bool>,
}

impl Connection {
    /// Finds everything a request to the provider and model of `settings` needs.
    /// `listed` is the model as the provider listed it. Never reaches the network.
    pub fn open(settings: Settings, paths: &Paths, listed: Option<&ModelMetadata>) -> Result<Self> {
        Ok(Self {
            endpoint: endpoint(&settings, paths)?,
            dialect: provider_setup::dialect_for(&settings.provider),
            compat: CompatSource::from_settings(&settings),
            limits: crate::model_limits::resolve(&settings, paths, &settings.model, listed),
            vision: known_vision(listed),
            settings,
        })
    }

    /// The model and where it runs, as a person reads it.
    pub fn name(&self) -> String {
        format!(
            "{} on {}",
            self.settings.model,
            provider_key(&self.settings.provider)
        )
    }
}

/// Finds the endpoint of the settings, which a session with a terminal can do
/// without a model.
///
/// It can ask for one before its first turn, which is what makes `rune` alone
/// work on a connection that was made without naming a model. The refusal still
/// happens for a caller that cannot be asked, because a turn sent with an
/// empty identifier fails at the endpoint with nothing to act on.
pub fn endpoint(settings: &Settings, paths: &Paths) -> Result<Endpoint> {
    settings.require_provider()?;
    provider_setup::validate_controls(settings)?;
    provider_setup::configured_endpoint(settings, paths)
}

/// Whether a model takes images, when its catalog entry says: an entry that
/// only names the model leaves every capability at its unknown default.
pub fn known_vision(model: Option<&ModelMetadata>) -> Option<bool> {
    model
        .map(|model| model.capabilities)
        .filter(|capabilities| *capabilities != rune_net::catalog::Capabilities::unknown())
        .map(|capabilities| capabilities.vision)
}

/// Why nothing can be sent to `provider` now, when it cannot be.
pub fn problem(settings: &Settings, paths: &Paths, provider: &str) -> Option<RuneError> {
    find(settings, paths, provider).err()
}

/// The settings of another provider that can be used now, without a model.
///
/// One the user names needs no more than its key: it does not have to be
/// connected first when that key is exported.
fn find(settings: &Settings, paths: &Paths, provider: &str) -> Result<Settings> {
    let target = Connections::load(paths)
        .usable(settings, paths, provider)
        .ok_or_else(|| {
            RuneError::new(
                ErrorCode::AuthenticationRequired,
                format!("{provider} is not connected"),
            )
            .with_hint(format!("run `rune connect {provider}`"))
        })?;
    let here = provider_setup::configured_base_url(&target)
        .is_some_and(|url| rune_net::transport::is_loopback_url(&url));
    if settings.offline && !here {
        return Err(RuneError::new(
            ErrorCode::Unsupported,
            format!("{provider} cannot be reached in offline mode"),
        ));
    }
    Ok(target)
}

/// Opens the way to `model` of another provider for work the session hands over.
///
/// What was chosen for the session's own provider stays behind: its window and
/// output overrides, fast mode, and helper models this one does not list.
pub fn connect(
    settings: &Settings,
    paths: &Paths,
    provider: &str,
    model: &str,
) -> Result<Connection> {
    let mut target = find(settings, paths, provider)?;
    model.clone_into(&mut target.model);
    target.context_window_override = None;
    target.max_output_override = None;
    target.fast_mode = false;
    // The levels of another model; what the request asks for is set beside it.
    target.effort = rune_core::config::Effort::Auto;
    let shape = provider_setup::compat_for(&target, model)?.endpoint;
    if shape.data_switch == DataSwitch::None {
        // No gateway, so nothing there chooses among upstream providers.
        target.provider_order.clear();
        target.provider_strict = false;
    }
    let _ = crate::connections::keep_served_helpers(&mut target, paths, true);
    let listed = served(&target, paths)?;
    Connection::open(target, paths, listed.as_ref())
}

/// Checks that the provider of `settings` serves their model, and returns it as
/// it was listed.
///
/// Known from the configuration, the last listing or the published catalog, it
/// is taken without a question. Otherwise the provider is asked for its list,
/// before it is sent any work. One that does not list its models is taken at its
/// word when the request comes.
pub fn served(settings: &Settings, paths: &Paths) -> Result<Option<ModelMetadata>> {
    let model = settings.model.trim();
    let provider = provider_key(&settings.provider);
    if model.is_empty() {
        return Err(RuneError::invalid_field(
            "model",
            format!("no model of {provider} is named"),
        ));
    }
    let known = Connections::load(paths);
    let listed = |models: &[ModelMetadata]| {
        // A gateway takes a variant of a model it lists, as in `vendor/name:free`.
        let is_it = |entry: &&ModelMetadata| {
            model
                .strip_prefix(entry.id.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(':'))
        };
        let mut entry = models.iter().find(is_it).cloned()?;
        provider_setup::enrich_from_cache(settings, paths, std::slice::from_mut(&mut entry));
        Some(entry)
    };
    if let Some(entry) = listed(known.models(&provider)) {
        return Ok(Some(entry));
    }
    let declared = settings
        .configured_models
        .get(&provider)
        .is_some_and(|entry| entry.id() == model);
    if declared || provider_setup::published(settings, paths, model).is_some() {
        return Ok(None);
    }
    let Ok(catalog) = provider_setup::fetch_catalog_quickly(settings, paths, LISTING_WAIT) else {
        return Ok(None);
    };
    if catalog.models.is_empty() {
        return Ok(None);
    }
    if known.has(&provider) {
        crate::connections::remember_models(paths, settings, &catalog.models);
    }
    if let Some(entry) = listed(&catalog.models) {
        return Ok(Some(entry));
    }
    let mut names: Vec<String> = catalog
        .models
        .iter()
        .take(NAMED_MODELS)
        .map(|entry| entry.id.clone())
        .collect();
    let more = catalog.models.len().saturating_sub(names.len());
    if more > 0 {
        names.push(format!("{more} more"));
    }
    Err(RuneError::new(
        ErrorCode::NotFound,
        format!("{provider} does not list a model `{model}`"),
    )
    .with_hint(format!("it lists {}", either(&names))))
}

/// A model of another provider: the settings that reach it, its name there and
/// what that provider said about it.
pub type There = (Settings, String, Option<ModelMetadata>);

/// The other provider a model belongs to: the one it is written with, as in
/// `anthropic@work::claude`, or the one that is known to serve it when the one in
/// use is not. An error is the name of a provider that is not connected. `in_use`
/// is the model the session is on.
///
/// Another account at the provider in use is only ever named: a model that is
/// missing here does not change who pays.
pub fn serving(
    settings: &Settings,
    paths: &Paths,
    in_use: &str,
    model: &str,
) -> Option<std::result::Result<There, String>> {
    let connections = Connections::load(paths);
    let current = provider_key(&settings.provider);
    let listed = |provider: &str, id: &str| {
        connections
            .models(provider)
            .iter()
            .find(|listed| listed.id == id)
            .cloned()
    };
    if model == in_use || listed(&current, model).is_some() {
        return None;
    }
    let mut others = connections.others(settings, paths);
    if let (Some(provider), id) = split_model(model) {
        let named = key(provider);
        if named == current {
            return None;
        }
        if let Some(at) = others
            .iter()
            .position(|other| provider_key(&other.provider) == named)
        {
            let target = others.swap_remove(at);
            return Some(Ok((target, id.to_owned(), listed(&named, id))));
        }
        if is_account(&named) || rune_net::providers::lookup(&named).is_some() {
            return Some(Err(named));
        }
    }
    // Of several accounts at the provider it is, the one used last.
    let used = |name: &str| {
        connections
            .used()
            .iter()
            .position(|used| used.provider == name)
    };
    let mut found: Option<(usize, There)> = None;
    for target in others {
        let name = provider_key(&target.provider);
        let Some(entry) =
            listed(&name, model).filter(|_| account_of(&name) != account_of(&current))
        else {
            continue;
        };
        let at = used(&name).unwrap_or(usize::MAX);
        let better = found.as_ref().is_none_or(|(best, (known, ..))| {
            account_of(known.provider.as_str()) == account_of(&name) && at < *best
        });
        if better {
            found = Some((at, (target, model.to_owned(), Some(entry))));
        }
    }
    found.map(|(_, there)| Ok(there))
}

/// A model without the provider in use, when it is written with that.
pub fn here<'a>(settings: &Settings, model: &'a str) -> &'a str {
    match split_model(model) {
        (Some(provider), id) if key(provider) == provider_key(&settings.provider) => id,
        _ => model,
    }
}

/// The model set for plan mode.
pub fn plan_model(settings: &Settings) -> Option<&str> {
    settings
        .plan_model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
}

/// A model to plan on: the settings of its provider when that is another one, and
/// its name there.
pub type ToPlan = (Option<Settings>, String);

/// Where a session on `in_use` plans, when the user set a model for it. An error
/// says why it cannot: its provider is not connected, or does not list the model.
pub fn to_plan(
    settings: &Settings,
    paths: &Paths,
    in_use: &str,
) -> Option<std::result::Result<ToPlan, String>> {
    let wanted = plan_model(settings)?;
    let (there, model) = match serving(settings, paths, in_use, wanted) {
        Some(Ok((there, model, Some(_)))) => return Some(Ok((Some(there), model))),
        Some(Ok((there, model, None))) => (Some(there), model),
        Some(Err(named)) => {
            return Some(Err(format!(
                "{named} is not connected; run `rune connect {named}`"
            )));
        }
        None => (None, here(settings, wanted).to_owned()),
    };
    if there.is_none() && model == in_use {
        return Some(Ok((None, model)));
    }
    let mut asked = there.clone().unwrap_or_else(|| settings.clone());
    asked.model.clone_from(&model);
    Some(match served(&asked, paths) {
        Ok(_) => Ok((there, model)),
        Err(error) => Err(error.message().to_owned()),
    })
}

/// The settings key of a provider as a person wrote its name.
pub fn key(name: &str) -> String {
    provider_key(&parse_provider(name))
}

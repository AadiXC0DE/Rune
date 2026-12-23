//! Sending to another provider than the one in use.
//!
//! A session that moves starts here: the key, the address, the shape of requests and the limits of a
//! provider come from one [`Settings`] value that describes that provider, so
//! none of them can be another's.

use rune_core::config::Settings;
use rune_core::error::Result;
use rune_core::paths::Paths;
use rune_net::catalog::ModelMetadata;
use rune_net::provider::Provider;
use rune_net::transport::Endpoint;

use crate::model_limits::ModelLimits;
use crate::provider_setup;

/// A provider with one of its models, ready to be sent to.
pub struct Connection {
    /// The settings that describe it.
    pub settings: Settings,
    pub endpoint: Endpoint,
    pub dialect: Box<dyn Provider>,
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
            limits: crate::model_limits::resolve(&settings, paths, &settings.model, listed),
            vision: known_vision(listed),
            settings,
        })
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

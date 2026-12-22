//! What an editor session knows about the models of the configured provider.

use rune_acp::models::{ModelProfile, Models};
use rune_core::config::{Settings, provider_key};
use rune_core::paths::Paths;

use crate::provider_setup::CompatSource;

/// Describes models from the settings and the cached catalog, exactly as `ask`
/// and the terminal do.
pub struct ConfiguredModels {
    settings: Settings,
    paths: Paths,
    compat: CompatSource,
}

impl ConfiguredModels {
    /// Captures the provider and its settings.
    #[must_use]
    pub fn new(settings: &Settings, paths: &Paths) -> Self {
        Self {
            settings: settings.clone(),
            paths: paths.clone(),
            compat: CompatSource::from_settings(settings),
        }
    }
}

impl Models for ConfiguredModels {
    fn profile(&self, model: &str) -> ModelProfile {
        let (endpoint, traits) = self.compat.resolve(model);
        let limits = crate::model_limits::resolve(&self.settings, &self.paths, model, None);
        ModelProfile {
            endpoint,
            traits,
            context_window: limits.context_window,
            max_output: limits.max_output,
        }
    }

    fn observed_overflow(&self, model: &str, tokens: u64) {
        let provider = provider_key(&self.settings.provider);
        crate::model_limits::record_observed(&self.paths, &provider, model, tokens);
    }
}

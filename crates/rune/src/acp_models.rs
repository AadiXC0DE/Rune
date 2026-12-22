//! What an editor session knows about the models of the configured provider.

use rune_acp::models::{ModelProfile, Models};
use rune_core::config::{Settings, provider_key};
use rune_core::paths::Paths;
use rune_net::stream::Usage;
use rune_session::usage::HelperKind;

use crate::helper_usage::HelperUsage;
use crate::provider_setup::CompatSource;

/// Describes models from the settings and the cached catalog, exactly as `ask`
/// and the terminal do.
pub struct ConfiguredModels {
    settings: Settings,
    paths: Paths,
    compat: CompatSource,
    /// Requests made outside a turn's own, waiting to be counted.
    helpers: HelperUsage,
}

impl ConfiguredModels {
    /// Captures the provider and its settings.
    #[must_use]
    pub fn new(settings: &Settings, paths: &Paths, helpers: HelperUsage) -> Self {
        Self {
            settings: settings.clone(),
            paths: paths.clone(),
            compat: CompatSource::from_settings(settings),
            helpers,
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

    fn served_window(
        &self,
        host: &dyn rune_agent::turn::Host,
        client: &dyn rune_net::fetch::Fetch,
        plan: &rune_net::provider::RequestPlan,
    ) -> Option<rune_agent::compaction::ServedWindow> {
        crate::served_window::before_request(host, &self.settings, &self.paths, client, plan)
    }

    fn observed_overflow(&self, model: &str, tokens: u64) {
        let provider = provider_key(&self.settings.provider);
        crate::model_limits::record_observed(&self.paths, &provider, model, tokens);
    }

    fn used(&self, kind: HelperKind, model: &str, usage: &Usage, requests: u64) {
        // Images the server had described for a model that sees none were
        // requests too, made inside the turn this one belongs to.
        let mut finished = vec![(kind, model.to_owned(), *usage, requests)];
        finished.extend(
            self.helpers
                .drain()
                .into_iter()
                .map(|(kind, model, usage)| (kind, model, usage, 1)),
        );
        for (kind, model, usage, requests) in finished {
            let cost = crate::helper_usage::cost(&self.settings, &self.paths, &model, &usage);
            if let Err(err) = crate::helper_usage::append_to_ledger(
                &self.paths,
                kind,
                &model,
                &usage,
                requests,
                cost,
            ) {
                // Standard output carries the protocol.
                eprintln!("rune: usage was not recorded: {err}");
            }
        }
    }
}

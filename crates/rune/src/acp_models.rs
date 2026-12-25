//! What an editor session knows about the models of the configured provider.

use rune_acp::models::{ModelProfile, Models};
use rune_core::config::{Settings, parse_provider, provider_key};
use rune_core::paths::Paths;
use rune_net::cost::Tally;
use rune_net::stream::Usage;
use rune_session::usage::{HelperKind, Place};

use crate::helper_usage::HelperUsage;
use crate::provider_setup::CompatSource;
use crate::spend::PriceBook;

/// Describes models from the settings and the cached catalog, exactly as `ask`
/// and the terminal do.
pub struct ConfiguredModels {
    settings: Settings,
    paths: Paths,
    compat: CompatSource,
    /// Requests made outside a turn's own, waiting to be counted.
    helpers: HelperUsage,
    prices: PriceBook,
}

impl ConfiguredModels {
    /// Captures the provider and its settings.
    #[must_use]
    pub fn new(
        settings: &Settings,
        paths: &Paths,
        compat: CompatSource,
        prices: PriceBook,
        helpers: HelperUsage,
    ) -> Self {
        Self {
            settings: settings.clone(),
            paths: paths.clone(),
            compat,
            helpers,
            prices,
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
            images: crate::provider_setup::cached_vision(
                &Settings {
                    model: model.to_owned(),
                    ..self.settings.clone()
                },
                &self.paths,
            )
            .unwrap_or(false),
        }
    }

    fn cost(&self, provider: Option<&str>, model: &str, usage: &Usage) -> Option<u64> {
        let provider = provider.unwrap_or_else(|| self.settings.provider.as_str());
        self.prices.cost_now(provider, model, usage)
    }

    fn charge(&self, spent: &mut Tally, provider: Option<&str>, model: &str, usage: &Usage) {
        let provider = provider.unwrap_or_else(|| self.settings.provider.as_str());
        let cost = self.cost(Some(provider), model, usage);
        spent.add(provider, model, usage, cost);
    }

    fn settle(&self, place: Place<'_>, spent: &mut Tally) {
        for (kind, model, usage) in self.helpers.drain() {
            self.charge(spent, None, &model, &usage);
            self.used(place, kind, None, &model, &usage, 1);
        }
        spent.settle(|provider, model, usage, at| self.prices.cost(provider, model, usage, at));
    }

    fn recall(&self, session: &str, spent: &mut Tally) {
        for record in crate::helper_usage::of_sessions(&self.paths, &[session.to_owned()]) {
            spent.add_all(
                record.provider.as_deref().unwrap_or_default(),
                &record.model,
                &crate::helper_usage::usage_of(&record),
                self.prices.cost_of(&record),
                record.request_count,
            );
        }
        // They are not of the next answer.
        let _ = spent.take_tokens();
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

    fn used(
        &self,
        place: Place<'_>,
        kind: HelperKind,
        provider: Option<&str>,
        model: &str,
        usage: &Usage,
        requests: u64,
    ) {
        let provider = provider.map_or_else(|| self.settings.provider.clone(), parse_provider);
        let cost = self.prices.cost_now(provider.as_str(), model, usage);
        if let Err(err) = crate::helper_usage::append_to_ledger(
            &self.paths,
            place,
            &provider,
            kind,
            model,
            usage,
            requests,
            cost,
        ) {
            // Standard output carries the protocol.
            eprintln!("rune: usage was not recorded: {err}");
        }
    }
}

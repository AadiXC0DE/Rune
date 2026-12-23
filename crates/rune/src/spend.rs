//! Prices, shared by every way Rune runs.

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};
use std::time::SystemTime;

use jiff::Timestamp;
use rune_core::config::Settings;
use rune_core::paths::Paths;
use rune_net::models_dev::Prices;
use rune_net::stream::Usage;
use rune_session::usage::{HelperKind, UsageRecord};

/// What each model costs at the provider that serves it.
///
/// The one place a request is priced, so the terminal, `ask`, an editor and
/// `rune usage` name the same amount for it. The cached catalog is several
/// megabytes, so an answer is kept until that file changes, which is how a list
/// that arrives while a session runs is noticed.
pub struct PriceBook {
    settings: Settings,
    paths: Paths,
    known: Mutex<Known>,
}

#[derive(Default)]
struct Known {
    /// Time and size of the cached catalog the answers came from.
    catalog: Option<(SystemTime, u64)>,
    /// By provider and model.
    prices: BTreeMap<(String, String), Option<Prices>>,
}

impl PriceBook {
    /// Opens the prices `settings` declare and the published ones.
    #[must_use]
    pub fn new(settings: &Settings, paths: &Paths) -> Self {
        Self {
            settings: settings.clone(),
            paths: paths.clone(),
            known: Mutex::default(),
        }
    }

    /// Returns the prices of a model, when any source states them.
    pub fn prices(&self, provider: &str, model: &str) -> Option<Prices> {
        let catalog = std::fs::metadata(self.paths.models_cache_file())
            .ok()
            .and_then(|meta| Some((meta.modified().ok()?, meta.len())));
        let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        if known.catalog != catalog {
            *known = Known {
                catalog,
                prices: BTreeMap::new(),
            };
        }
        let key = (provider.to_owned(), model.to_owned());
        *known.prices.entry(key).or_insert_with(|| {
            let mut settings = self.settings.clone();
            settings.provider = rune_core::config::parse_provider(provider);
            crate::provider_setup::prices_of(&settings, &self.paths, model)
        })
    }

    /// Returns what a request made at a moment cost, in millionths of a dollar.
    /// Absent when the model has no known price or the provider counted nothing,
    /// unless a gateway said what it charged.
    pub fn cost(&self, provider: &str, model: &str, usage: &Usage, at: Timestamp) -> Option<u64> {
        rune_net::models_dev::cost_of(self.prices(provider, model), usage, at)
    }

    /// Returns what a request that just ended cost.
    pub fn cost_now(&self, provider: &str, model: &str, usage: &Usage) -> Option<u64> {
        self.cost(provider, model, usage, rune_net::transport::now_timestamp())
    }
}

/// Prices the saved requests that were made before their price was known.
pub fn price_records(records: &mut [UsageRecord], settings: &Settings, paths: &Paths) {
    let book = PriceBook::new(settings, paths);
    for record in records
        .iter_mut()
        .filter(|record| record.total_cost.is_none())
    {
        let Some(provider) = record.provider.clone() else {
            continue;
        };
        let usage = Usage {
            input_tokens: record.input_tokens,
            output_tokens: record.output_tokens,
            cache_read_tokens: record.cache_read_tokens,
            cache_write_tokens: record.cache_write_tokens,
            reasoning_tokens: record.reasoning_tokens,
            // Of a summary, two requests can be counted as one.
            summed: record.request_count != 1 || record.helper == HelperKind::Compaction,
            ..Usage::default()
        };
        let at = Timestamp::from_millisecond(record.created_at_ms).unwrap_or_default();
        record.total_cost = book
            .cost(&provider, &record.model, &usage, at)
            .map(rune_net::models_dev::dollars);
    }
}

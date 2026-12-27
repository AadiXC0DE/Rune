//! Prices, shared by every way Rune runs.

use std::sync::{Mutex, PoisonError};
use std::time::SystemTime;

use jiff::Timestamp;
use rune_core::SortedMap;
use rune_core::config::Settings;
use rune_core::paths::Paths;
use rune_net::cost::Tally;
use rune_net::models_dev::Prices;
use rune_net::stream::Usage;
use rune_session::usage::UsageRecord;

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
    /// Time and size of the cached catalog the answers came from, and of what the
    /// providers listed.
    sources: [Option<(SystemTime, u64)>; 2],
    /// By provider and model.
    prices: SortedMap<(String, String), Option<Prices>>,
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
        let sources = [
            self.paths.models_cache_file(),
            crate::connections::file(&self.paths),
        ]
        .map(|file| {
            let meta = std::fs::metadata(file).ok()?;
            Some((meta.modified().ok()?, meta.len()))
        });
        let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        if known.sources != sources {
            *known = Known {
                sources,
                prices: SortedMap::new(),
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

    /// Returns what a request in the ledger cost, in millionths of a dollar: what was
    /// written down for it, or what it comes to at the prices known by now.
    pub fn cost_of(&self, record: &UsageRecord) -> Option<u64> {
        if let Some(cost) = &record.total_cost {
            return micros(cost);
        }
        let at = Timestamp::from_millisecond(record.created_at_ms).unwrap_or_default();
        self.cost(
            record.provider.as_deref()?,
            &record.model,
            &crate::helper_usage::usage_of(record),
            at,
        )
    }

    /// Returns what these sessions have cost together, as far as the ledger has it.
    pub fn spent_by(&self, sessions: &[String]) -> Tally {
        let mut spent = Tally::default();
        for record in crate::helper_usage::of_sessions(&self.paths, sessions) {
            spent.add_all(
                record.provider.as_deref().unwrap_or_default(),
                &record.model,
                &crate::helper_usage::usage_of(&record),
                self.cost_of(&record),
                record.request_count,
            );
        }
        // They are not of the next answer.
        let _ = spent.take_tokens();
        spent
    }

    /// Says that a spending limit does nothing for a model, when no price is known
    /// for it and what serves it does not say what it charged.
    pub fn limit_note(&self, provider: &str, model: &str) -> Option<String> {
        if rune_net::chatgpt::is_plan(provider) || self.prices(provider, model).is_some() {
            return None;
        }
        let mut settings = self.settings.clone();
        settings.provider = rune_core::config::parse_provider(provider);
        let billed = crate::provider_setup::compat_for(&settings, model)
            .is_ok_and(|compat| compat.endpoint.billed_cost);
        (!billed).then(|| {
            format!(
                "the spending limit does nothing while no price is known for {model}; declare one under [models.{}] in config.toml",
                rune_core::config::provider_key(&settings.provider)
            )
        })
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
        record.total_cost = book.cost_of(record).map(rune_net::models_dev::dollars);
    }
}

/// Reads an amount of dollars as millionths of one. Nothing for what is no amount.
#[must_use]
pub fn micros(dollars: &str) -> Option<u64> {
    let dollars: f64 = dollars.parse().ok()?;
    (0.0..1e9)
        .contains(&dollars)
        .then(|| (dollars * 1_000_000.0).round() as u64)
}

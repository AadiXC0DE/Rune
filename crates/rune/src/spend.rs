//! Prices and spending limits, shared by every way Rune runs.

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};
use std::time::SystemTime;

use jiff::Timestamp;
use rune_core::budget::LimitName;
use rune_core::config::Settings;
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::paths::Paths;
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
            billed_micros: None,
        };
        let at = Timestamp::from_millisecond(record.created_at_ms).unwrap_or_default();
        record.total_cost = book
            .cost(&provider, &record.model, &usage, at)
            .map(rune_net::models_dev::dollars);
    }
}

/// Refuses another request once `spent` reaches `limit` (both in millionths of
/// a dollar).
///
/// Either side unknown means no stop: without prices nothing is known to have
/// been spent, and without a limit there is nothing to reach.
pub fn check(spent: Option<u64>, limit: Option<u64>, scope: &str) -> Result<()> {
    match (spent, limit) {
        (Some(spent), Some(limit)) if spent >= limit => Err(RuneError::new(
            ErrorCode::LimitExceeded,
            format!(
                "this {scope} has spent about ${}, which reaches its ${} limit",
                rune_net::models_dev::dollars(spent),
                rune_net::models_dev::dollars(limit)
            ),
        )
        .with_invariant(LimitName::SessionSpendCents.as_str())),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spending_below_the_limit_passes() {
        assert!(check(Some(99), Some(100), "run").is_ok());
    }

    #[test]
    fn spending_at_the_limit_stops_with_the_invariant() {
        let err = check(Some(100), Some(100), "run").expect_err("at the limit");
        assert_eq!(err.code(), ErrorCode::LimitExceeded);
        assert_eq!(
            err.detail().invariant.as_deref(),
            Some("session_spend_cents")
        );
        assert!(
            err.message()
                .starts_with("this run has spent about $0.000100"),
            "{err}"
        );
    }

    #[test]
    fn an_unknown_side_never_stops() {
        assert!(check(None, Some(0), "run").is_ok());
        assert!(check(Some(u64::MAX), None, "run").is_ok());
        assert!(check(None, None, "session").is_ok());
    }
}

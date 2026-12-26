//! What a session used and spent, and the limit on it: `/cost` and `/budget`.

use std::fmt::Write as _;
use std::sync::Mutex;

use rune_agent::turn::Host;
use rune_core::error::Result;
use rune_core::{SortedMap, SortedSet};
use rune_net::cost::{Cost, Tally, short_dollars};
use rune_session::usage::HelperKind;
use rune_term::footer;

use super::status::SessionInfo;
use super::{SessionHost, lock_value, spending};

/// What this session used and spent, and where it stops.
#[derive(Default)]
pub(super) struct Costs {
    /// Estimated spend, in millionths of a dollar, at which requests stop.
    pub(super) limit: Mutex<Option<u64>>,
    /// Whether that was set in the session, and not only by the settings.
    pub(super) limit_set: std::sync::atomic::AtomicBool,
    /// What was said last of a limit that does nothing.
    told: Mutex<String>,
    /// What the main model used in this turn so far.
    pub(super) main_usage: crate::helper_usage::MainUsage,
    /// What those of them that are written down already cost.
    written: Mutex<Vec<Option<u64>>>,
    /// What this session has spent, for `/cost`.
    pub(super) totals: Mutex<Totals>,
    /// The same money as a limit counts it.
    pub(super) spending: Mutex<spending::Spending>,
}

impl Costs {
    /// Counts up to this many millionths of a dollar.
    pub(super) fn new(limit: Option<u64>) -> Self {
        Self {
            limit: Mutex::new(limit),
            ..Self::default()
        }
    }

    /// Where requests stop.
    pub(super) fn limit(&self) -> Option<u64> {
        *lock_value(&self.limit)
    }

    /// The limit as the log keeps it, when it was set in the session.
    pub(super) fn chosen_limit(&self) -> Option<u64> {
        let set = self.limit_set.load(std::sync::atomic::Ordering::Relaxed);
        set.then(|| self.limit().unwrap_or(0))
    }

    /// Sets the limit for this session, as the log keeps it.
    pub(super) fn set_limit(&self, micros: u64) {
        *lock_value(&self.limit) = Some(micros).filter(|micros| *micros > 0);
        self.limit_set
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

impl SessionHost {
    /// Counts what the turn that just ended used, however it ended, and returns
    /// what all of it cost since `before`: the requests of the main model and those
    /// of reviewers, subagents and other helpers.
    pub(super) fn settle_turn(&self, before: Cost) -> Cost {
        let main = self.settle_main_usage();
        self.absorb_helper_usage();
        let now = self.spend();
        // A price that became known meanwhile is for what was asked earlier too.
        if now.unpriced < before.unpriced {
            return Cost {
                known: main,
                ..Cost::default()
            };
        }
        Cost {
            known: now
                .known
                .map(|known| known.saturating_sub(before.known.unwrap_or(0)))
                .filter(|known| *known > 0 || main.is_some()),
            unpriced: now.unpriced.saturating_sub(before.unpriced),
            // What a plan covers has no price to show.
            covered: 0,
        }
    }

    /// Counts what the main model used in the turn, and returns its estimated cost.
    fn settle_main_usage(&self) -> Option<u64> {
        self.write_main_usage();
        let written = std::mem::take(&mut *lock_value(&self.costs.written));
        if written.is_empty() {
            return None;
        }
        written.into_iter().sum()
    }

    /// Adds one finished request of the turn.
    pub(super) fn count_main_request(&self, usage: &rune_net::stream::Usage) {
        if self.costs.main_usage.add(*usage) {
            self.write_main_usage();
        }
    }

    fn write_main_usage(&self) {
        let (usage, requests) = self.costs.main_usage.take();
        if requests > 0 {
            // The model is read back rather than captured at start, so a turn that
            // ran after `/model` is billed to the model that ran.
            let cost = self.charge(HelperKind::Main, &self.model(), &usage, requests);
            lock_value(&self.costs.written).push(cost);
        }
    }

    /// Adds requests to one model, of a turn or of a helper, to the session's
    /// totals and the usage ledger, and returns what they cost.
    ///
    /// A ledger write must never end a session, so a failure is only reported.
    pub(super) fn charge(
        &self,
        kind: HelperKind,
        model: &str,
        usage: &rune_net::stream::Usage,
        requests: u64,
    ) -> Option<u64> {
        self.charge_at(
            &self.permission_settings.provider,
            kind,
            model,
            usage,
            requests,
        )
    }

    /// Counts a summary under the model that wrote it: the one the conversation
    /// left, `by`, or the session's own.
    pub(super) fn charge_summary(
        &self,
        usage: &rune_net::stream::Usage,
        by: Option<&rune_agent::earlier::Earlier>,
    ) {
        let left = by.and_then(|by| {
            Some((
                rune_core::config::parse_provider(by.provider.as_ref()?),
                &by.model,
            ))
        });
        match left {
            Some((provider, model)) => {
                self.charge_at(&provider, HelperKind::Compaction, model, usage, 1);
            }
            None => {
                self.charge(HelperKind::Compaction, &self.model(), usage, 1);
            }
        }
        self.absorb_helper_usage();
    }

    /// [`Self::charge`], for requests `provider` served.
    pub(super) fn charge_at(
        &self,
        provider: &rune_core::config::Provider,
        kind: HelperKind,
        model: &str,
        usage: &rune_net::stream::Usage,
        requests: u64,
    ) -> Option<u64> {
        let cost = self.prices.cost_now(provider.as_str(), model, usage);
        self.count_in(
            &mut lock_value(&self.costs.totals),
            provider,
            kind,
            model,
            usage,
            cost,
            requests,
        );
        lock_value(&self.costs.spending)
            .tally(&self.session_id_name())
            .add_all(provider.as_str(), model, usage, cost, requests);
        if let Some(paths) = &self.usage_paths
            && let Err(error) = crate::helper_usage::append_to_ledger(
                paths,
                rune_session::usage::Place {
                    folder: &self.workspace,
                    session: &self.session_id_name(),
                },
                provider,
                kind,
                model,
                usage,
                requests,
                cost,
            )
        {
            self.draw_notice(&format!("usage was not recorded: {error}"));
        }
        cost
    }

    /// Adds requests to `totals`, in the row they are shown in.
    #[allow(clippy::too_many_arguments)]
    fn count_in(
        &self,
        totals: &mut Totals,
        provider: &rune_core::config::Provider,
        kind: HelperKind,
        model: &str,
        usage: &rune_net::stream::Usage,
        cost: Option<u64>,
        requests: u64,
    ) {
        // Only a child is served by another provider than the one in use. What a
        // named account paid is told apart from the rest in any case.
        let elsewhere = (rune_core::config::is_account(provider.as_str())
            || kind == HelperKind::Main && *provider != self.permission_settings.provider)
            .then(|| rune_core::config::provider_key(provider));
        totals.record(
            crate::helper_usage::label(kind),
            &Served {
                provider: provider.as_str(),
                elsewhere: elsewhere.as_deref(),
                model,
            },
            usage,
            cost,
            requests,
        );
    }

    /// Counts what a saved session had cost before it was opened here, against the
    /// limit too, and returns what `/cost` shows of it.
    ///
    /// The log says how many requests there were and what they used, and the ledger
    /// which model served them and at what cost. A request only the log knows, made by
    /// an earlier version or longer ago than the ledger reaches, stays without a cost.
    pub(super) fn recall_spending(&self, state: &rune_session::store::SessionState) -> Totals {
        let own = state.id.to_string();
        let sessions = state.with_origins();
        let records = (self.usage_paths.as_ref())
            .map(|paths| crate::helper_usage::of_sessions(paths, &sessions))
            .unwrap_or_default();
        let mut totals = Totals::default();
        let mut tallies: SortedMap<&str, Tally> = SortedMap::new();
        // The requests of the turns themselves: the ones the log knows of as well.
        let mut in_turns = Totals::default();
        let mut before = 0_u64;
        for record in &records {
            let Some(session) = record.session.as_deref() else {
                continue;
            };
            let usage = crate::helper_usage::usage_of(record);
            let provider =
                rune_core::config::parse_provider(record.provider.as_deref().unwrap_or_default());
            let cost = self.prices.cost_of(record);
            tallies.entry(session).or_default().add_all(
                provider.as_str(),
                &record.model,
                &usage,
                cost,
                record.request_count,
            );
            let count = |totals: &mut Totals| {
                self.count_in(
                    totals,
                    &provider,
                    record.helper,
                    &record.model,
                    &usage,
                    cost,
                    record.request_count,
                );
            };
            match (session == own, record.helper == HelperKind::Main) {
                (true, main) => {
                    count(&mut totals);
                    if main {
                        count(&mut in_turns);
                    }
                }
                (false, true) => before = before.saturating_add(record.request_count),
                (false, false) => {}
            }
        }
        let saved = Totals::from_saved(state);
        totals.earlier = saved.requests.saturating_sub(in_turns.requests);
        totals.requests = totals.requests.saturating_add(totals.earlier);
        let missing = saved.input_tokens.saturating_sub(in_turns.input_tokens);
        totals.input_tokens = totals.input_tokens.saturating_add(missing);
        let missing = saved.output_tokens.saturating_sub(in_turns.output_tokens);
        totals.output_tokens = totals.output_tokens.saturating_add(missing);

        let unknown = totals.earlier.saturating_sub(before);
        let mut spending = lock_value(&self.costs.spending);
        for session in &sessions {
            let tally = tallies.remove(session.as_str()).unwrap_or_default();
            spending.recall(session, tally, if *session == own { unknown } else { 0 });
        }
        totals
    }

    /// Writes what a request of the turn used that is no answer of its own.
    pub(super) fn log_usage(&self, usage: &rune_net::stream::Usage) {
        if let Some(recorder) = &self.recorder {
            let mut recorder = lock_value(recorder);
            if let Err(error) = recorder.usage(usage) {
                recorder.journal_failed(error);
                self.interrupt();
            }
        }
    }

    /// Moves finished helper requests into the session total and the ledger,
    /// and prices what was made before its price was known.
    pub(super) fn absorb_helper_usage(&self) {
        for (kind, model, usage) in self.helper_usage.drain() {
            self.charge(kind, &model, &usage, 1);
        }
        lock_value(&self.costs.totals).settle(&self.prices);
        lock_value(&self.costs.spending).settle(&self.prices);
    }

    /// Returns what the session has cost, as far as it is known.
    pub(super) fn spend(&self) -> Cost {
        lock_value(&self.costs.totals).cost()
    }

    /// Returns what counts against the spending limit: what the sessions reached
    /// from one another since the start or since `/new` have cost.
    pub(super) fn counted(&self) -> Cost {
        lock_value(&self.costs.spending).counted()
    }

    /// Says that the spending limit does nothing for the model in use, when there is
    /// one and it does not.
    pub(super) fn limit_note(&self) -> Option<String> {
        self.costs.limit()?;
        self.prices.limit_note(self.provider_name(), &self.model())
    }

    /// The same, where it was not said yet of this model.
    pub(super) fn new_limit_note(&self) -> Option<String> {
        let note = self.limit_note()?;
        let mut told = lock_value(&self.costs.told);
        (*told != note).then(|| {
            told.clone_from(&note);
            note
        })
    }

    /// Refuses another request once the session has spent its limit.
    ///
    /// Spend is what earlier turns were priced at, so the request that crosses
    /// the limit completes and the one after it is refused.
    pub(super) fn check_spend(&self) -> Result<()> {
        self.check_spend_with(0)
    }

    /// [`Self::check_spend`], with `unsettled` spent beyond the totals.
    pub(super) fn check_spend_with(&self, unsettled: u64) -> Result<()> {
        self.absorb_helper_usage();
        let limit = self.costs.limit();
        let spent = match self.counted().known {
            None if unsettled == 0 => None,
            spent => Some(spent.unwrap_or_default().saturating_add(unsettled)),
        };
        rune_agent::spend_limit::check(spent, limit, "session").map_err(|err| {
            err.with_hint("raise it with /budget <dollars> or session_spend_cents, or start /new")
        })
    }
}

/// Renders what this session has spent.
///
/// Amounts are estimates from the prices known for each model. A request no
/// price is known for is counted as unknown, never as free.
#[must_use]
pub(super) fn render_cost(info: &SessionInfo<'_>) -> String {
    let totals = &info.totals;
    if totals.requests == 0 {
        return "no requests have been made in this session yet".to_owned();
    }
    let cost = totals.cost();
    let words = |cost: Cost| cost.words(short_dollars).unwrap_or_default();
    let mut out = String::new();
    // A turn makes a request for each step, so the two are told apart.
    let count = |count: u64, what| format!("{count} {what}{}", if count == 1 { "" } else { "s" });
    let turns = match info.turns {
        0 => String::new(),
        turns => count(turns, "turn") + ", ",
    };
    let _ = writeln!(
        out,
        "{} this session ({turns}{}, {} in, {} out)",
        spent_words(cost),
        count(totals.requests, "request"),
        footer::format_tokens(totals.input_tokens),
        footer::format_tokens(totals.output_tokens)
    );
    if cost.unpriced > 0 && cost.known.is_some() {
        let _ = writeln!(
            out,
            "no price is known for {} of these requests",
            cost.unpriced
        );
    }
    let row = |out: &mut String, model: &str, used: &ModelTotals| {
        let percent = (used.cached.saturating_mul(100))
            .checked_div(used.input)
            .unwrap_or(0);
        let _ = writeln!(
            out,
            "  {model}   {} req   in {}  cached {} ({percent}%)  out {}  reasoning {}   {}",
            used.requests,
            footer::format_tokens(used.input),
            footer::format_tokens(used.cached),
            footer::format_tokens(used.output),
            footer::format_tokens(used.reasoning),
            words(used.tally.cost())
        );
    };
    for (model, used) in &totals.by_model {
        row(&mut out, model, used);
    }
    if !totals.helper_models.is_empty() {
        out.push_str("helpers\n");
        for (model, used) in &totals.helper_models {
            row(&mut out, model, used);
        }
    }
    if let Some(limit) = info.spend_limit {
        let cost = info.counted;
        let left = limit.saturating_sub(cost.known.unwrap_or(0));
        let _ = writeln!(
            out,
            "budget {}: {}{} left",
            short_dollars(limit),
            if cost.unpriced > 0 { "at most " } else { "" },
            short_dollars(left)
        );
        if cost.covered > 0 {
            out.push_str(BUDGET_AND_PLAN);
        }
    }
    out.trim_end().to_owned()
}

/// Says what a session spent: `spent $0.12`, or `cost unknown`.
fn spent_words(cost: Cost) -> String {
    match cost.words(short_dollars) {
        Some(words) if words != rune_net::cost::UNKNOWN && cost.known.is_some() => {
            format!("spent {words}")
        }
        Some(words) => words,
        None => "nothing spent yet".to_owned(),
    }
}

/// What a budget does not hold back.
const BUDGET_AND_PLAN: &str = "the budget does not apply to requests that your ChatGPT plan covers";

pub(super) fn set_budget(host: &SessionHost, requested: Option<&str>) -> String {
    let mut spent = spent_words(host.counted());
    if rune_net::chatgpt::is_plan(host.provider_name()) {
        spent = format!("{spent}; {BUDGET_AND_PLAN}");
    }
    let Some(requested) = requested else {
        let said = match host.costs.limit() {
            Some(limit) => format!("spend limit {}; {spent}", short_dollars(limit)),
            None => format!("no spend limit; {spent}"),
        };
        return with_note(said, host);
    };
    if requested == "off" {
        host.costs.set_limit(0);
        host.keep_choice();
        return format!("spend limit removed; {spent}");
    }
    let asked = crate::spend::micros(requested.trim_start_matches('$'));
    let Some(limit) = asked.filter(|micros| *micros > 0) else {
        return format!("`{requested}` is not an amount; use /budget 0.50 or /budget off");
    };
    host.costs.set_limit(limit);
    host.keep_choice();
    let said = format!("spend limit set to {}; {spent}", short_dollars(limit));
    with_note(said, host)
}

/// Adds that the limit does nothing for the model in use, when it does not.
fn with_note(said: String, host: &SessionHost) -> String {
    match host.limit_note() {
        Some(note) => {
            lock_value(&host.costs.told).clone_from(&note);
            format!("{said}\n{note}")
        }
        None => said,
    }
}

/// Token and request totals for one session.
#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub(super) struct Totals {
    /// Requests the session has made.
    pub(super) requests: u64,
    /// Input tokens reported across those requests.
    pub(super) input_tokens: u64,
    /// Output tokens reported across those requests.
    pub(super) output_tokens: u64,
    /// Prompt-cache reads reported across those requests.
    pub(super) cache_read_tokens: u64,
    /// Prompt-cache writes reported across those requests.
    pub(super) cache_write_tokens: u64,
    /// Reasoning tokens reported across those requests.
    pub(super) reasoning_tokens: u64,
    /// The main requests of this session, by the model that served them.
    pub(super) by_model: SortedMap<String, ModelTotals>,
    /// The helper requests of this session, by model and helper label.
    pub(super) helper_models: SortedMap<String, ModelTotals>,
    /// Requests made before the session was resumed that only its log knows of. It
    /// keeps their tokens but not their model, so they can never be priced.
    pub(super) earlier: u64,
}

/// What one model has used in a session.
#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub(super) struct ModelTotals {
    /// Requests made.
    requests: u64,
    /// Input tokens reported.
    input: u64,
    /// Input tokens read from the prompt cache.
    cached: u64,
    /// Output tokens reported.
    output: u64,
    /// Reasoning tokens reported.
    reasoning: u64,
    /// What those requests cost.
    tally: Tally,
}

impl ModelTotals {
    /// Adds requests whose usage and cost are one sum.
    fn add(
        &mut self,
        provider: &str,
        model: &str,
        usage: &rune_net::stream::Usage,
        cost: Option<u64>,
        requests: u64,
    ) {
        self.requests = self.requests.saturating_add(requests);
        self.input = self.input.saturating_add(usage.input_tokens.unwrap_or(0));
        self.cached = self
            .cached
            .saturating_add(usage.cache_read_tokens.unwrap_or(0));
        self.output = self.output.saturating_add(usage.output_tokens.unwrap_or(0));
        self.reasoning = self
            .reasoning
            .saturating_add(usage.reasoning_tokens.unwrap_or(0));
        self.tally.add_all(provider, model, usage, cost, requests);
    }
}

/// What served a request.
#[derive(Clone, Copy)]
struct Served<'a> {
    provider: &'a str,
    /// Its name in the row of the model, when it is not the provider in use.
    elsewhere: Option<&'a str>,
    model: &'a str,
}

impl Totals {
    /// Restores persisted counts without dropping usage covered by compaction.
    pub(super) fn from_saved(state: &rune_session::store::SessionState) -> Self {
        use rune_session::event::SessionEvent;

        // A legacy final message has no finish marker. Explicit boundaries
        // and streaming journals prevent partial answers from counting as one.
        let events = state.events.iter();
        let journalled: SortedSet<u64> = events
            .filter_map(|frame| match frame.event {
                SessionEvent::AssistantDelta { turn, .. }
                | SessionEvent::AssistantReset { turn }
                | SessionEvent::TurnFinished { turn }
                | SessionEvent::TurnCancelled { turn }
                | SessionEvent::TurnFailed { turn, .. }
                | SessionEvent::TurnInterrupted { turn } => Some(turn),
                _ => None,
            })
            .collect();
        // For each turn, its responses and the counts written with them. A
        // request may have only one of the two: one that was cut off has no
        // response, and some providers count nothing. A log of an earlier
        // version has one of each for the whole turn.
        let mut made: SortedMap<u64, (u64, u64)> = SortedMap::new();
        let mut current_turn = None;
        for frame in &state.events {
            match frame.event {
                SessionEvent::TurnStarted { turn } => current_turn = Some(turn),
                SessionEvent::TurnFinished { turn } => {
                    let made = made.entry(turn).or_default();
                    made.0 = made.0.max(1);
                }
                SessionEvent::AssistantMessage { turn, .. } if !journalled.contains(&turn) => {
                    let made = made.entry(turn).or_default();
                    made.0 = made.0.max(1);
                }
                SessionEvent::AssistantContent { .. } => {
                    if let Some(turn) = current_turn {
                        let made = made.entry(turn).or_default();
                        made.0 = made.0.saturating_add(1);
                    }
                }
                SessionEvent::UsageRecorded { .. } => {
                    if let Some(turn) = current_turn {
                        let made = made.entry(turn).or_default();
                        made.1 = made.1.saturating_add(1);
                    }
                }
                _ => {}
            }
        }
        let requests = made
            .values()
            .fold(0_u64, |sum, made| sum.saturating_add(made.0.max(made.1)));
        Self {
            requests,
            earlier: requests,
            input_tokens: state.usage.input_tokens,
            output_tokens: state.usage.output_tokens,
            ..Self::default()
        }
    }

    /// Returns what the session has cost, as far as it is known.
    pub(super) fn cost(&self) -> Cost {
        let earlier = Cost {
            known: None,
            unpriced: self.earlier,
            covered: 0,
        };
        self.by_model
            .values()
            .chain(self.helper_models.values())
            .fold(earlier, |cost, row| cost.plus(row.tally.cost()))
    }

    /// Prices the requests that were made before their price was known.
    fn settle(&mut self, prices: &crate::spend::PriceBook) {
        for row in self
            .by_model
            .values_mut()
            .chain(self.helper_models.values_mut())
        {
            row.tally
                .settle(|provider, model, usage, at| prices.cost(provider, model, usage, at));
        }
    }

    /// Adds one turn's usage, or one helper's under its label, to the totals and
    /// to the row of the model that served it, which names the provider when it
    /// was served `elsewhere`.
    ///
    /// A provider that reports no count leaves that field as it was rather than
    /// adding zero, so an absent figure does not look like a measured zero.
    fn record(
        &mut self,
        label: Option<&'static str>,
        at: &Served<'_>,
        usage: &rune_net::stream::Usage,
        cost: Option<u64>,
        requests: u64,
    ) {
        let Served {
            provider, model, ..
        } = *at;
        let name = match at.elsewhere {
            Some(provider) => format!("{model} on {provider}"),
            None => model.to_owned(),
        };
        match label {
            Some(label) => self.helper_models.entry(format!("{name} ({label})")),
            None => self.by_model.entry(name),
        }
        .or_default()
        .add(provider, model, usage, cost, requests);
        self.requests = self.requests.saturating_add(requests);
        if let Some(value) = usage.input_tokens {
            self.input_tokens = self.input_tokens.saturating_add(value);
        }
        if let Some(value) = usage.output_tokens {
            self.output_tokens = self.output_tokens.saturating_add(value);
        }
        if let Some(value) = usage.cache_read_tokens {
            self.cache_read_tokens = self.cache_read_tokens.saturating_add(value);
        }
        if let Some(value) = usage.cache_write_tokens {
            self.cache_write_tokens = self.cache_write_tokens.saturating_add(value);
        }
        if let Some(value) = usage.reasoning_tokens {
            self.reasoning_tokens = self.reasoning_tokens.saturating_add(value);
        }
    }
}

#[cfg(test)]
mod tests {
    use camino::Utf8Path;
    use rune_core::error::ErrorCode;
    use rune_core::paths::Paths;

    use super::*;

    fn at<'a>(elsewhere: Option<&'a str>, provider: &'a str, model: &'a str) -> Served<'a> {
        Served {
            provider,
            elsewhere,
            model,
        }
    }
    use crate::session::test_support::{test_host, test_info_with};
    use crate::session_log;

    #[test]
    fn the_cost_command_counts_only_what_was_reported() {
        // An absent count must not be added as zero, or a provider that reports
        // nothing looks like a provider that charged nothing.
        let mut totals = Totals::default();
        assert_eq!(
            render_cost(&test_info_with(totals.clone())),
            "no requests have been made in this session yet"
        );
        for (input_tokens, output_tokens) in [(Some(1200), Some(450)), (None, Some(50))] {
            let usage = rune_net::stream::Usage {
                input_tokens,
                output_tokens,
                ..rune_net::stream::Usage::default()
            };
            totals.record(None, &at(None, "p", "m"), &usage, None, 1);
        }
        let rendered = render_cost(&test_info_with(totals));
        assert!(
            rendered.starts_with("cost unknown this session (2 requests, 1.2k in, 500 out)"),
            "{rendered}"
        );
    }

    #[test]
    fn helper_usage_appears_under_its_label_in_cost() {
        let host = test_host();
        host.charge(
            HelperKind::Main,
            "m",
            &rune_net::stream::Usage {
                input_tokens: Some(1_000),
                output_tokens: Some(100),
                ..rune_net::stream::Usage::default()
            },
            1,
        );
        let usage = |input, output| rune_net::stream::Usage {
            input_tokens: Some(input),
            output_tokens: Some(output),
            ..rune_net::stream::Usage::default()
        };
        host.helper_usage
            .record(HelperKind::PermissionReview, "small", usage(200, 10));
        host.helper_usage
            .record(HelperKind::PermissionReview, "small", usage(300, 20));
        host.helper_usage
            .record(HelperKind::Vision, "eyes", usage(1_500, 90));
        host.absorb_helper_usage();
        host.context_replaced(
            &rune_agent::compaction::CompactionReport {
                kind: rune_agent::compaction::CompactionKind::Checkpoint,
                pruned_results: 0,
                removed_turns: 1,
                remaining_turns: 1,
                usage: usage(2_000, 400),
            },
            None,
        );
        assert_eq!(
            render_cost(&host.info("p", "e")),
            "cost unknown this session (5 requests, 5.0k in, 620 out)\n  \
             m   1 req   in 1.0k  cached 0 (0%)  out 100  reasoning 0   cost unknown\n\
             helpers\n  \
             eyes (image analysis)   1 req   in 1.5k  cached 0 (0%)  out 90  reasoning 0   cost unknown\n  \
             small (permission review)   2 req   in 500  cached 0 (0%)  out 30  reasoning 0   cost unknown\n  \
             test (compaction)   1 req   in 2.0k  cached 0 (0%)  out 400  reasoning 0   cost unknown"
        );
        assert!(host.helper_usage.drain().is_empty());
    }

    #[test]
    fn a_priced_helper_adds_to_the_session_cost_and_shows_its_own() {
        let mut totals = Totals::default();
        let usage = rune_net::stream::Usage {
            input_tokens: Some(100),
            output_tokens: Some(10),
            ..rune_net::stream::Usage::default()
        };
        totals.record(
            Some("image analysis"),
            &at(None, "p", "m"),
            &usage,
            Some(1_500_000),
            1,
        );
        totals.record(
            Some("image analysis"),
            &at(None, "p", "m"),
            &usage,
            Some(500_000),
            1,
        );
        totals.record(
            Some("permission review"),
            &at(None, "p", "m"),
            &usage,
            None,
            1,
        );
        let cost = totals.cost();
        assert_eq!((cost.known, cost.unpriced), (Some(2_000_000), 1));
        assert_eq!(totals.requests, 3);
        let rendered = render_cost(&test_info_with(totals));
        assert!(
            rendered.starts_with(
                "spent at least $2.00 this session (3 requests, 300 in, 30 out)\n\
                 no price is known for 1 of these requests\n"
            ),
            "{rendered}"
        );
        assert!(
            rendered.contains(
                "  m (image analysis)   2 req   in 200  cached 0 (0%)  out 20  reasoning 0   $2.00\n"
            ),
            "{rendered}"
        );
        assert!(
            rendered.ends_with(
                "  m (permission review)   1 req   in 100  cached 0 (0%)  out 10  reasoning 0   cost unknown"
            ),
            "{rendered}"
        );
    }

    #[test]
    fn requests_counted_as_one_sum_are_still_each_a_request() {
        let mut totals = Totals::default();
        let usage = rune_net::stream::Usage {
            input_tokens: Some(100),
            ..rune_net::stream::Usage::default()
        };
        totals.record(None, &at(None, "p", "m"), &usage, Some(1_500_000), 1);
        totals.record(None, &at(None, "p", "m"), &usage, None, 9);
        let mut info = test_info_with(totals);
        info.turns = 2;
        let rendered = render_cost(&info);
        assert!(
            rendered.contains(
                " this session (2 turns, 10 requests, 200 in, 0 out)
"
            ),
            "{rendered}"
        );
        assert!(
            rendered.contains(
                "no price is known for 9 of these requests
"
            ),
            "{rendered}"
        );
        assert!(rendered.contains("  m   10 req   "), "{rendered}");
    }

    #[test]
    fn the_status_row_never_shows_an_unknown_or_tiny_cost_as_nothing() {
        let host = test_host();
        let usage = rune_net::stream::Usage {
            input_tokens: Some(10),
            ..rune_net::stream::Usage::default()
        };
        let review = |cost| {
            lock_value(&host.costs.totals).record(
                Some("permission review"),
                &at(None, "p", "m"),
                &usage,
                Some(cost),
                1,
            );
        };
        review(40);
        let tiny = host.status_line_in(200, None);
        assert!(tiny.contains("<$0.0001"), "{tiny}");
        // The answer has no price yet, so what the reviewer cost is only a part.
        host.record_child_usage(None, "unpriced", &usage);
        let part = host.status_line_in(200, None);
        assert!(!part.contains('$'), "{part}");
        review(1_960);
        let part = host.status_line_in(200, None);
        assert!(part.contains("at least $0.0020"), "{part}");
    }

    #[test]
    fn cost_lists_each_model_and_helpers() {
        let mut totals = Totals::default();
        let usage = rune_net::stream::Usage {
            input_tokens: Some(1_000),
            output_tokens: Some(100),
            cache_read_tokens: Some(500),
            reasoning_tokens: Some(20),
            ..rune_net::stream::Usage::default()
        };
        for (elsewhere, provider, model) in [
            (None, "p", "alpha"),
            (None, "p", "beta"),
            (Some("q"), "q", "alpha"),
        ] {
            totals.record(None, &at(elsewhere, provider, model), &usage, None, 1);
        }
        totals.record(
            Some("permission review"),
            &at(None, "p", "small"),
            &usage,
            None,
            1,
        );
        let rendered = render_cost(&test_info_with(totals));
        assert_eq!(
            rendered,
            "cost unknown this session (4 requests, 4.0k in, 400 out)\n  \
             alpha   1 req   in 1.0k  cached 500 (50%)  out 100  reasoning 20   cost unknown\n  \
             alpha on q   1 req   in 1.0k  cached 500 (50%)  out 100  reasoning 20   cost unknown\n  \
             beta   1 req   in 1.0k  cached 500 (50%)  out 100  reasoning 20   cost unknown\n\
             helpers\n  \
             small (permission review)   1 req   in 1.0k  cached 500 (50%)  out 100  reasoning 20   cost unknown"
        );
    }

    #[test]
    fn budget_line_shows_what_is_left() {
        let mut totals = Totals::default();
        let usage = rune_net::stream::Usage {
            input_tokens: Some(10),
            ..rune_net::stream::Usage::default()
        };
        totals.record(None, &at(None, "p", "alpha"), &usage, Some(250_000), 1);
        let mut info = test_info_with(totals);
        info.spend_limit = Some(1_000_000);
        let rendered = render_cost(&info);
        assert!(rendered.ends_with("budget $1.00: $0.75 left"), "{rendered}");
    }

    #[test]
    fn new_usage_accumulates_onto_restored_cost_totals() {
        use rune_session::{SessionEvent, SessionStore};

        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let paths = Paths {
            state_root: root.join("state"),
            config_root: root.join("config"),
            data_root: root.join("data"),
        };
        let id = "restorecost1".parse().expect("id");
        let store = SessionStore::create(&paths, &id).expect("session");
        for turn in 1_u64..=3 {
            store
                .append(SessionEvent::TurnStarted { turn })
                .expect("start");
            store
                .append(SessionEvent::UsageRecorded {
                    input_tokens: turn.saturating_mul(100),
                    output_tokens: turn.saturating_mul(10),
                })
                .expect("usage");
            store
                .append(SessionEvent::TurnFinished { turn })
                .expect("finish");
        }
        drop(store);
        let state = session_log::inspect(&paths, &id).expect("saved state");
        let host = test_host();
        *host.costs.totals.lock().expect("totals") = Totals::from_saved(&state);
        host.charge(
            HelperKind::Main,
            "m",
            &rune_net::stream::Usage {
                input_tokens: Some(100),
                output_tokens: Some(10),
                ..rune_net::stream::Usage::default()
            },
            1,
        );
        assert_eq!(
            render_cost(&host.info("p", "e")),
            "cost unknown this session (4 requests, 700 in, 70 out)\n  \
             m   1 req   in 100  cached 0 (0%)  out 10  reasoning 0   cost unknown"
        );
    }

    #[test]
    fn usage_from_a_turn_is_added_to_the_session_total() {
        let host = test_host();
        host.charge(
            HelperKind::Main,
            "m",
            &rune_net::stream::Usage {
                input_tokens: Some(10),
                output_tokens: Some(4),
                ..rune_net::stream::Usage::default()
            },
            1,
        );
        host.charge(
            HelperKind::Main,
            "m",
            &rune_net::stream::Usage {
                input_tokens: Some(5),
                output_tokens: Some(1),
                cache_read_tokens: Some(3),
                ..rune_net::stream::Usage::default()
            },
            1,
        );
        let info = host.info("p", "e");
        assert_eq!(info.totals.requests, 2);
        assert_eq!(info.totals.input_tokens, 15);
        assert_eq!(info.totals.output_tokens, 5);
        assert_eq!(info.totals.cache_read_tokens, 3);
    }

    #[test]
    fn a_spent_limit_refuses_the_next_request_until_it_is_raised() {
        let host = test_host();
        assert_eq!(
            set_budget(&host, Some("0.05")),
            "spend limit set to $0.05; nothing spent yet\n\
             the spending limit does nothing while no price is known for test; \
             declare one under [models.unconfigured] in config.toml"
        );
        assert!(host.check_spend().is_ok());
        let usage = rune_net::stream::Usage {
            billed_micros: Some(60_000),
            ..rune_net::stream::Usage::default()
        };
        host.charge(HelperKind::Main, "m", &usage, 1);
        let err = host.check_spend().expect_err("over the limit");
        assert_eq!(err.code(), ErrorCode::LimitExceeded);
        assert!(err.message().contains("$0.06"), "{}", err.message());
        assert!(set_budget(&host, Some("1")).starts_with("spend limit set to $1.00;"));
        assert!(host.check_spend().is_ok());
        assert!(set_budget(&host, Some("lots")).contains("is not an amount"));
        assert_eq!(
            set_budget(&host, Some("off")),
            "spend limit removed; spent $0.06"
        );
    }
}

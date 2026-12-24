//! Shortening a conversation for the model it moves to, with the model it
//! leaves.
//!
//! A conversation can be longer than the window of the model the user has just
//! chosen. That model could only summarize what is left of it once it is cut to
//! fit. The one that held the conversation until now can still read all of it.

use rune_core::config::Effort;
use rune_core::error::Result;
use rune_net::compat::{EndpointCompat, ModelTraits};
use rune_net::fetch::Fetch;
use rune_net::provider::{Provider, RequestPlan};
use rune_net::stream::Usage;
use rune_net::transport::Endpoint;

use crate::compaction::{CompactionReport, Window, compact_now, request_estimate};
use crate::history::History;
use crate::turn::{Event, Host};

/// The model that held a conversation until another was chosen, and how to
/// reach it.
pub struct Earlier {
    /// The provider that serves it, when the host knows its name.
    pub provider: Option<String>,
    /// The dialect of its endpoint.
    pub dialect: Box<dyn Provider>,
    /// Its endpoint.
    pub endpoint: Endpoint,
    /// Its identifier.
    pub model: String,
    /// The effort it was asked for.
    pub effort: Effort,
    /// How requests to it are shaped.
    pub compat: (EndpointCompat, ModelTraits),
    /// Its window, when known.
    pub context_window: Option<u64>,
    /// Its longest answer, when known.
    pub max_output: Option<u64>,
    /// The upstream providers to prefer behind a gateway, and whether requests
    /// may go to no other.
    pub routing: (Vec<String>, bool),
    /// How long its endpoint may take to start answering, when it has its own.
    pub head_timeout_ms: Option<u64>,
}

impl std::fmt::Debug for Earlier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Earlier")
            .field("dialect", &self.dialect.name())
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

/// Shortens `history` with `earlier`, when the request `plan` of `host` is too
/// long for `window`, and rebuilds the request.
///
/// Whatever goes wrong is only told: the host then makes room as it does for any
/// conversation that is too long.
pub fn make_room(
    history: &mut History,
    plan: &mut RequestPlan,
    host: &dyn Host,
    client: &dyn Fetch,
    window: Window,
    earlier: &Earlier,
) -> Result<()> {
    let limits = host.limits();
    let Some(ceiling) = crate::tokens::ceiling(window.0, &limits) else {
        return Ok(());
    };
    if (earlier.model == plan.model && earlier.endpoint.base_url == host.endpoint().base_url)
        || request_estimate(host.dialect(), plan, window, history.anchor())?.input_tokens < ceiling
    {
        return Ok(());
    }
    host.emit(Event::Notice {
        text: format!(
            "the conversation is longer than {} can read; {} shortens it first",
            plan.model, earlier.model
        ),
    });
    let reader = Reader { host, earlier };
    match compact_now(history, &reader, client, ceiling) {
        Ok(_) => {
            plan.instructions = host.instructions();
            plan.messages = history.to_messages();
        }
        Err(err) => {
            host.cancellation().check()?;
            host.emit(Event::Notice {
                text: format!("{} could not shorten it: {}", earlier.model, err.message()),
            });
        }
    }
    Ok(())
}

/// `host` with the model and endpoint of `earlier`, for summaries alone: it
/// runs no turn.
struct Reader<'a> {
    host: &'a dyn Host,
    earlier: &'a Earlier,
}

impl Host for Reader<'_> {
    // A summary is all it is asked for.
    crate::host_without!(
        fast_mode,
        prepare_request,
        compact_now,
        observed_overflow,
        observe_response,
        turn_end,
        answer_note,
        refused,
        step_appendix,
        step_results,
        record_child_usage,
        request_cut,
        late_work,
        host_refused,
        check_spending,
        other_providers,
        limit_wait,
        pre_tool_outcome,
        post_tool_effect,
        retry_policy,
        tool_attachments,
        accepts_images,
        cache_key,
        temperature
    );

    fn dialect(&self) -> &dyn Provider {
        self.earlier.dialect.as_ref()
    }
    fn endpoint(&self) -> std::borrow::Cow<'_, Endpoint> {
        std::borrow::Cow::Borrowed(&self.earlier.endpoint)
    }
    fn model(&self) -> String {
        self.earlier.model.clone()
    }
    fn compat(&self, _model: &str) -> (EndpointCompat, ModelTraits) {
        self.earlier.compat
    }
    fn effort(&self) -> Effort {
        self.earlier.effort
    }
    fn context_window(&self) -> Option<u64> {
        self.earlier.context_window
    }
    fn max_output_tokens(&self) -> Option<u64> {
        self.earlier.max_output
    }
    fn lowest_effort(&self) -> Effort {
        crate::turn::lowest_accepted_effort(self)
    }
    fn instructions(&self) -> String {
        self.host.instructions()
    }
    fn stable_instructions_len(&self) -> usize {
        self.host.stable_instructions_len()
    }
    fn tools(&self) -> Vec<rune_net::message::ToolSpec> {
        self.host.tools()
    }
    fn fetch(&self) -> Box<dyn Fetch> {
        self.host.fetch()
    }
    fn provider_order(&self) -> Vec<String> {
        self.earlier.routing.0.clone()
    }
    fn provider_strict(&self) -> bool {
        self.earlier.routing.1
    }
    fn provider_head_timeout_ms(&self) -> Option<u64> {
        self.earlier.head_timeout_ms
    }
    fn conversation(&self) -> Option<String> {
        self.host.conversation()
    }
    fn before_compaction(&self, history: &History) {
        self.host.before_compaction(history);
    }
    fn pre_compact(&self, automatic: bool) {
        self.host.pre_compact(automatic);
    }
    fn context_replaced(&self, report: &CompactionReport, _by: Option<&Earlier>) {
        self.host.context_replaced(report, Some(self.earlier));
    }
    fn compaction_abandoned(&self, usage: &Usage, _by: Option<&Earlier>) {
        self.host.compaction_abandoned(usage, Some(self.earlier));
    }
    fn step_cost(&self, _provider: Option<&str>, model: &str, usage: &Usage) -> Option<u64> {
        self.host
            .step_cost(self.earlier.provider.as_deref(), model, usage)
    }
    fn journal(&self, entry: &crate::turn::JournalEntry) {
        self.host.journal(entry);
    }
    fn emit(&self, event: Event) {
        self.host.emit(event);
    }
    fn objective_tokens_remaining(&self) -> Option<u64> {
        self.host.objective_tokens_remaining()
    }
    fn account_objective_tokens(&self, tokens: u64) -> Result<()> {
        self.host.account_objective_tokens(tokens)
    }
    fn limits(&self) -> rune_core::budget::BudgetSet {
        self.host.limits()
    }
    fn context(&self) -> rune_tools::contract::ExecutionContext {
        self.host.context()
    }
    fn cancellation(&self) -> crate::steering::Cancellation {
        self.host.cancellation()
    }
    fn steering(&self) -> &crate::steering::SteeringQueue {
        self.host.steering()
    }
    fn execute(
        &self,
        name: &str,
        arguments: &serde_json::Value,
    ) -> Result<rune_tools::contract::ToolOutput> {
        self.host.execute(name, arguments)
    }
    fn decide(&self, name: &str, target: Option<&str>) -> (rune_policy::decision::Outcome, String) {
        self.host.decide(name, target)
    }
}

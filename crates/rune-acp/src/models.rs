//! What the server asks about a model before it sends a request to it.

use rune_core::config::Effort;
use rune_net::compat::{EndpointCompat, ModelTraits};
use rune_net::cost::Tally;
use rune_net::stream::Usage;
use rune_session::usage::{HelperKind, Place};

/// How requests to one model are shaped, and what it can take and give.
#[derive(Clone, Debug, Default)]
pub struct ModelProfile {
    /// How the endpoint wants its requests.
    pub endpoint: EndpointCompat,
    /// How the model behaves.
    pub traits: ModelTraits,
    /// Input capacity in tokens, when known.
    pub context_window: Option<u64>,
    /// Largest answer in tokens, when known.
    pub max_output: Option<u64>,
    /// Whether it is known to take images, so one a tool reads is shown to it.
    pub images: bool,
}

impl ModelProfile {
    /// Returns the effort to send for the one asked for: the model's own
    /// default when none was, then the nearest level it accepts.
    #[must_use]
    pub fn effort(&self, requested: Effort) -> Effort {
        rune_net::compat::effective_effort(requested, requested != Effort::Auto, &self.traits)
    }
}

/// Answers what the server needs to know about models.
///
/// A client changes the model of a running session, so this is asked for the
/// model a turn uses rather than answered once.
pub trait Models: Send + Sync {
    /// Describes a model of the configured provider. Never reaches the network.
    fn profile(&self, model: &str) -> ModelProfile;

    /// Returns what a request that just ended cost, in millionths of a dollar,
    /// when its price is known. `provider` is as in [`Models::charge`]. Never
    /// reaches the network.
    fn cost(&self, _provider: Option<&str>, _model: &str, _usage: &Usage) -> Option<u64> {
        None
    }

    /// Adds a finished request to what a session has cost. One nobody can price
    /// yet is kept there, to be priced later. `provider` names the one that served
    /// it when that is another than the one in use. Never reaches the network.
    fn charge(&self, _spent: &mut Tally, _provider: Option<&str>, _model: &str, _usage: &Usage) {}

    /// Adds the requests that were made beside the server's own, such as images
    /// described for a model that sees none, and prices the ones that had no
    /// price before: a price list may arrive after the first requests. Never
    /// reaches the network.
    fn settle(&self, _place: Place<'_>, _spent: &mut Tally) {}

    /// Returns what a stored session and those it was branched from had cost before it
    /// was opened, as far as a record of spending has it: a limit counts the
    /// conversation, not the connection.
    fn spent_before(&self, _sessions: &[String]) -> Tally {
        Tally::default()
    }

    /// Returns the window a server of the user's own loaded the model of `host`
    /// with. The one question here that may reach the network, asked when a
    /// request is about to go there anyway.
    fn served_window(
        &self,
        _host: &dyn rune_agent::turn::Host,
        _client: &dyn rune_net::fetch::Fetch,
        _plan: &rune_net::provider::RequestPlan,
    ) -> Option<rune_agent::compaction::ServedWindow> {
        None
    }

    /// Learns that the provider refused a request of this size as too long.
    fn observed_overflow(&self, _model: &str, _tokens: u64) {}

    /// Counts what `requests` finished requests to a model used, in whatever
    /// record of spending the program that embeds this server keeps. `provider`
    /// is as in [`Models::charge`].
    fn used(
        &self,
        _place: Place<'_>,
        _kind: HelperKind,
        _provider: Option<&str>,
        _model: &str,
        _usage: &Usage,
        _requests: u64,
    ) {
    }
}

/// Settings of every request, whichever model it goes to.
#[derive(Clone, Debug, Default)]
pub struct RequestSettings {
    /// Upstream providers to prefer, in order.
    pub provider_order: Vec<String>,
    /// Whether requests are restricted to those.
    pub provider_strict: bool,
    /// Whether fast mode is requested.
    pub fast_mode: bool,
    /// Sampling temperature, when one is set.
    pub temperature: Option<f64>,
    /// How long a response may take to start, in milliseconds.
    pub head_timeout_ms: Option<u64>,
    /// The model that summarizes a conversation, when it is not the session's.
    pub compaction_model: Option<String>,
}

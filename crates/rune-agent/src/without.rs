//! What a host leaves out, said in one place.

pub use rune_core::config::Effort;
pub use rune_core::error::Result;
pub use rune_net::compat::{EndpointCompat, ModelTraits};
pub use rune_net::fetch::Fetch;
pub use rune_net::message::ContentPart;
pub use rune_net::provider::RequestPlan;
pub use rune_net::stream::Usage;
pub use rune_net::transport::StreamOutcome;
pub use rune_tools::hosts::HostAnswer;
pub use serde_json::Value;

/// Names, inside an `impl Host`, the parts of [`Host`](crate::Host) a host does
/// not have.
///
/// These parts have no default in the trait, because a host that merely forgot
/// one still compiled and ran without it. A host writes the ones it has and
/// lists the others here, so what it lacks can be read in its code, and a part
/// added to the trait later is an error until each host has said something about
/// it.
///
/// Left out, a part does nothing: requests keep their plain form, nothing is
/// compacted, hooked, recorded or limited, and what a model is known for is
/// unknown.
///
/// ```ignore
/// impl Host for Embedded {
///     rune_agent::host_without!(step_results, journal, check_spending);
///     // ... the parts it has
/// }
/// ```
#[macro_export]
macro_rules! host_without {
    (@ effort) => {
        fn effort(&self) -> $crate::without::Effort {
            $crate::without::Effort::Auto
        }
    };
    (@ max_output_tokens) => {
        fn max_output_tokens(&self) -> Option<u64> {
            None
        }
    };
    (@ context_window) => {
        fn context_window(&self) -> Option<u64> {
            None
        }
    };
    (@ fast_mode) => {
        fn fast_mode(&self) -> bool {
            false
        }
    };
    (@ provider_order) => {
        fn provider_order(&self) -> Vec<String> {
            Vec::new()
        }
    };
    (@ provider_strict) => {
        fn provider_strict(&self) -> bool {
            false
        }
    };
    (@ compat) => {
        fn compat(&self, _model: &str) -> ($crate::without::EndpointCompat, $crate::without::ModelTraits) {
            ($crate::without::EndpointCompat::default(), $crate::without::ModelTraits::default())
        }
    };
    (@ prepare_request) => {
        fn prepare_request(
            &self,
            _history: &mut $crate::History,
            _plan: &mut $crate::without::RequestPlan,
            _client: &dyn $crate::without::Fetch,
        ) -> $crate::without::Result<()> {
            Ok(())
        }
    };
    (@ compact_now) => {
        fn compact_now(
            &self,
            _history: &mut $crate::History,
            _client: &dyn $crate::without::Fetch,
            _reason: $crate::turn::CompactReason,
        ) -> $crate::without::Result<bool> {
            Ok(false)
        }
    };
    (@ observed_overflow) => {
        fn observed_overflow(&self, _model: &str, _tokens: u64) {}
    };
    (@ context_replaced) => {
        fn context_replaced(
            &self,
            _report: &$crate::compaction::CompactionReport,
            _by: Option<&$crate::earlier::Earlier>,
        ) {
        }
    };
    (@ compaction_abandoned) => {
        fn compaction_abandoned(
            &self,
            _usage: &$crate::without::Usage,
            _by: Option<&$crate::earlier::Earlier>,
        ) {
        }
    };
    (@ observe_response) => {
        fn observe_response(&self, _outcome: &$crate::without::StreamOutcome) {}
    };
    (@ pre_compact) => {
        fn pre_compact(&self, _automatic: bool) {}
    };
    (@ turn_end) => {
        fn turn_end(&self, _text: &str, _continues: u32) -> Option<(String, String)> {
            None
        }
    };
    (@ answer_note) => {
        fn answer_note(&self, _text: &str) -> Option<(&'static str, String)> {
            None
        }
    };
    (@ refused) => {
        fn refused(&self, _category: Option<&str>) {}
    };
    (@ step_appendix) => {
        fn step_appendix(&self, _history: &$crate::History, _results: &[$crate::turn::CallResult]) -> Option<$crate::turn::Appendix> {
            None
        }
    };
    (@ journal) => {
        fn journal(&self, _entry: &$crate::turn::JournalEntry) {}
    };
    (@ step_results) => {
        fn step_results(&self, _results: &[$crate::turn::CallResult]) {}
    };
    (@ request_cut) => {
        fn request_cut(&self, _usage: &$crate::without::Usage) {}
    };
    (@ record_child_usage) => {
        fn record_child_usage(&self, _provider: Option<&str>, _model: &str, _usage: &$crate::without::Usage) {}
    };
    (@ late_work) => {
        fn late_work(&self) -> Option<&dyn $crate::turn::LateWork> {
            None
        }
    };
    (@ host_refused) => {
        fn host_refused(&self, _host: &str, _arguments: &$crate::without::Value) -> $crate::without::HostAnswer {
            $crate::without::HostAnswer::Unanswered
        }
    };
    (@ check_spending) => {
        fn check_spending(&self) -> $crate::without::Result<()> {
            Ok(())
        }
    };
    (@ step_cost) => {
        fn step_cost(&self, _provider: Option<&str>, _model: &str, _usage: &$crate::without::Usage) -> Option<u64> {
            None
        }
    };
    (@ other_providers) => {
        fn other_providers(&self) -> Vec<String> {
            Vec::new()
        }
    };
    (@ limit_wait) => {
        fn limit_wait(&self) -> Option<&$crate::limit::LimitWait> {
            None
        }
    };
    (@ pre_tool_outcome) => {
        fn pre_tool_outcome(&self, _call: &$crate::turn::PreparedCall) -> $crate::without::Result<$crate::turn::PreToolOutcome> {
            Ok($crate::turn::PreToolOutcome::Allow)
        }
    };
    (@ post_tool_effect) => {
        fn post_tool_effect(&self, _result: &$crate::turn::CallResult) -> Option<$crate::turn::PostToolEffect> {
            None
        }
    };
    (@ retry_policy) => {
        fn retry_policy(&self, max_attempts: usize) -> $crate::retry::RetryPolicy {
            $crate::retry::RetryPolicy::interactive(max_attempts)
        }
    };
    (@ tool_attachments) => {
        fn tool_attachments(&self, _result: &$crate::turn::CallResult) -> Vec<$crate::without::ContentPart> {
            Vec::new()
        }
    };
    (@ accepts_images) => {
        fn accepts_images(&self) -> bool {
            false
        }
    };
    (@ provider_head_timeout_ms) => {
        fn provider_head_timeout_ms(&self) -> Option<u64> {
            None
        }
    };
    (@ cache_key) => {
        fn cache_key(&self) -> Option<String> {
            None
        }
    };
    (@ conversation) => {
        fn conversation(&self) -> Option<String> {
            None
        }
    };
    (@ temperature) => {
        fn temperature(&self) -> Option<f64> {
            None
        }
    };
    ($($part:ident),+ $(,)?) => {
        $($crate::host_without!(@ $part);)+
    };
}

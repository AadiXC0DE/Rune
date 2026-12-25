//! The agent turn loop, history, compaction, steering, and subagents.

#![forbid(unsafe_code)]
#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used, clippy::panic))]

pub mod acting;
pub mod compaction;
pub mod earlier;
pub mod history;
pub mod ledger;
pub mod limit;
pub mod prune;
pub mod repair;
pub mod retry;
pub mod spend_limit;
pub mod steering;
pub mod subagent;
pub mod subagent_role;
pub mod subagent_tool;
pub mod text_calls;
pub mod tokens;
pub mod turn;
pub mod verify;
mod views;
pub mod without;

pub use compaction::{CompactionStats, Plan, Trigger};
pub use history::{History, JournalQueue, Turn};
pub use steering::{Boundary, Cancellation, Steering, SteeringQueue};
pub use subagent::{
    Admission, AdmissionVerdict, Authority, AuthoritySource, Child, ChildBrief, ChildId, ChildKind,
    ChildOutcome, ChildPermission, ChildStep, ChildWork, Feedback, FeedbackMessage,
    MAX_INSTRUCTIONS_BYTES, MAX_MODEL_BYTES, MAX_PROMPT_BYTES, Registry, SubagentAction,
    SubagentRequest, run_child,
};
pub use subagent_tool::{Delegate, Subagent, Unsupported as UnsupportedDelegate};
pub use turn::{Event, Host, StopReason, TurnOutcome, run_turn};

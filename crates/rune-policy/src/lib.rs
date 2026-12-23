//! Permission policy: rule evaluation, admission, and command classification.

#![forbid(unsafe_code)]
#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used, clippy::panic))]

pub mod approval;
pub mod checks;
pub mod command;
pub mod command_line;
pub mod command_pattern;
mod contained;
pub mod decision;
pub mod effects;
pub mod git_use;
pub mod reach;
pub mod review;
pub mod rules;
pub mod settings;
mod text_tools;
pub mod trust;

pub use approval::{ApprovalOutcome, Grants, Prompt, Resolution, Scope, SessionGrant};
pub use command::{Classification, CommandKind, classify};
pub use decision::{Decision, Layer, Outcome};
pub use review::{
    ReviewBudget, ReviewDecision, ReviewOutcome, ReviewRequest, ReviewSession, Reviewer,
    ReviewerKind, reviewer_for,
};
pub use rules::{Rule, RuleSet};
pub use trust::{ProjectRequest, TrustDecision, TrustStore, WorkspaceTrust, decide};

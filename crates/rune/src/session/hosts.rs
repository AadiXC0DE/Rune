//! Asking about a host a command was refused.

use rune_tools::hosts::HostAnswer;

use super::*;

/// The name the question goes by in the approval prompt.
pub(super) const TOOL: &str = "network_host";

impl SessionHost {
    /// Asks whether commands may reach `host`, a name with its port. No rule,
    /// mode or reviewer answers this.
    pub(super) fn ask_about_host(&self, host: &str) -> HostAnswer {
        let asked = crate::sandbox::project_asks_for(&self.permission_settings, host);
        let (outcome, _) = self.request_approval_with(
            TOOL,
            host,
            format!(
                "the command failed after it was refused this host{asked}; it runs again if you \
                 allow it"
            ),
            Some("let the command reach this host?"),
        );
        let lasting = self
            .grants
            .lock()
            .is_ok_and(|grants| grants.allows(TOOL, host));
        match outcome {
            Outcome::Allow if lasting => HostAnswer::Session,
            Outcome::Allow => HostAnswer::Once,
            Outcome::Deny if !self.cancellation.is_cancelled() => HostAnswer::No,
            _ => HostAnswer::Unanswered,
        }
    }
}

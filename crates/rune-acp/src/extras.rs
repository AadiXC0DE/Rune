//! What the program around the server adds to a session.

use camino::Utf8Path;
use rune_agent::turn::Host;
use rune_core::error::Result;
use rune_tools::contract::{ExecutionContext, ToolOutput};
use serde_json::Value;

use crate::server::ServerConfig;

/// Builds what a session in this folder runs with: the settings, rules and
/// tools of that folder rather than of the one the server was started in.
pub type SessionSetup =
    std::sync::Arc<dyn Fn(&Utf8Path) -> Result<ServerConfig> + Send + Sync + 'static>;

/// The parts of a session this crate knows nothing about.
///
/// They come from the program that embeds the server, which has them for its
/// own sessions already. One value belongs to one session. No method has a
/// default, so a program that supplies the value says what each part does.
pub trait Extras: Send + Sync {
    /// What to tell the user when the session opens, such as a setting that is
    /// there and does not apply.
    fn notices(&self) -> Vec<String>;

    /// Runs a tool that is not simply called through the registry. `None`
    /// leaves it to the registry.
    fn execute(
        &self,
        host: &(dyn Host + Sync),
        setup: &ServerConfig,
        name: &str,
        arguments: &Value,
        context: &ExecutionContext,
    ) -> Option<Result<ToolOutput>>;
}

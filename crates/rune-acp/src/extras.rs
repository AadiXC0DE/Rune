//! What the program around the server adds to a session.

use camino::Utf8Path;
use rune_agent::History;
use rune_agent::turn::{Appendix, CallResult, Host};
use rune_core::error::Result;
use rune_net::message::ToolSpec;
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

    /// The tools the model is offered before those of the client, the same for
    /// every request of the session.
    fn tools(&self) -> Vec<ToolSpec>;

    /// Called when a turn is about to run on `model`.
    fn turn_begins(&self, model: &str);

    /// The instructions a request opens with, in place of the server's own. They
    /// stay the same bytes until [`Extras::context_replaced`].
    fn instructions(&self) -> String;

    /// How many leading bytes of the instructions are the same in every
    /// workspace.
    fn stable_instructions_len(&self) -> usize;

    /// What changed since the last request that the model should hear of with
    /// the next prompt, one line each.
    fn news(&self) -> Vec<String>;

    /// What a step's results end with, such as the instruction files of the
    /// folders its calls worked in.
    fn step_appendix(&self, history: &History, results: &[CallResult]) -> Option<Appendix>;

    /// Called after a summary replaced earlier turns.
    fn context_replaced(&self);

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

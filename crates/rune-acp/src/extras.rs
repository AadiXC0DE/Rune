//! What the program around the server adds to a session.

use camino::Utf8Path;
use rune_agent::History;
use rune_agent::turn::{
    Appendix, Arrival, CallResult, Host, PostToolEffect, PreToolOutcome, PreparedCall, TurnOutcome,
};
use rune_core::config::PermissionMode;
use rune_core::error::{Result, RuneError};
use rune_net::message::ToolSpec;
use rune_policy::rules::RuleSet;
use rune_session::event::SessionEvent;
use rune_tools::contract::{ExecutionContext, ToolOutput};
use serde_json::Value;

use crate::server::ServerConfig;

/// What a client said it can show beyond what every client can.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Abilities {
    /// Notices to the user that are no part of the conversation.
    pub notices: bool,
    /// A form with questions of the model.
    pub questions: bool,
    /// That a conversation is being summarized.
    pub compaction: bool,
}

impl Abilities {
    /// Reads them from the parameters of `initialize`.
    #[must_use]
    pub fn of(handshake: &Value) -> Self {
        let has = |name: &str| {
            handshake
                .get("clientCapabilities")
                .and_then(|said| said.pointer(name))
                .is_some_and(|said| !said.is_null())
        };
        Self {
            notices: has("/session/notices"),
            questions: has("/elicitation/form"),
            compaction: has("/session/compaction"),
        }
    }
}

/// Builds what a session in this folder runs with: the settings, rules and
/// tools of that folder rather than of the one the server was started in. The
/// second argument is the provider a stored session was on, if it says; the last is
/// what the client can show. With `questions`, a tool named
/// [`QUESTION_TOOL`] in the registry is put to the user by the server.
pub type SessionSetup = std::sync::Arc<
    dyn Fn(&Utf8Path, Option<&str>, Abilities) -> Result<ServerConfig> + Send + Sync + 'static,
>;

/// The tool by which the model asks the user something.
pub const QUESTION_TOOL: &str = "ask_user_question";

/// A model a session can be put on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelChoice {
    /// The provider that serves it.
    pub provider: String,
    /// Its identifier there.
    pub id: String,
    /// What a user would choose it by.
    pub description: Option<String>,
}

/// Appends an event to the session's log.
pub type Record = std::sync::Arc<dyn Fn(SessionEvent) -> Result<()> + Send + Sync + 'static>;

/// A command of the program itself that a prompt can start with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OwnCommand {
    /// Its name, without the slash.
    pub name: &'static str,
    /// What it does.
    pub description: &'static str,
    /// What may follow it.
    pub hint: Option<&'static str>,
}

/// A tool call the server asks about.
#[derive(Clone, Copy, Debug)]
pub struct AskedCall<'a> {
    /// The tool.
    pub name: &'a str,
    /// What permission rules match the call by.
    pub target: Option<&'a str>,
    /// Its arguments, null when they are not known.
    pub arguments: &'a Value,
    /// The rules in force, what the session was granted included.
    pub rules: &'a RuleSet,
    /// The session's permission mode.
    pub mode: PermissionMode,
}

/// How a call is settled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Settled {
    /// It runs, for this reason.
    Allow(String),
    /// It does not, for this reason.
    Deny(String),
    /// The user decides; the reason is shown when there is one.
    Ask(Option<String>),
}

/// The turn something is asked for.
pub struct TurnScope<'a> {
    /// The turn's host, for its folder, its cancellation and what to tell the
    /// user: a notice it is sent reaches the client.
    pub host: &'a (dyn Host + Sync),
    /// The session's identifier.
    pub session: &'a str,
    /// The turn's number in the session's log; the last turn's before it began.
    pub number: u64,
}

impl std::fmt::Debug for TurnScope<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnScope")
            .field("session", &self.session)
            .field("number", &self.number)
            .finish_non_exhaustive()
    }
}

/// What becomes of a prompt.
#[derive(Debug, PartialEq, Eq)]
pub enum Submitted {
    /// It is sent.
    Send {
        /// The text to send instead of the user's.
        prompt: Option<String>,
        /// What to add after it.
        context: Option<String>,
    },
    /// It is not sent, for this reason.
    Blocked(String),
}

/// What the result of a turn rests on: the check that passed after the last
/// change, or what nothing has checked.
#[derive(Clone, PartialEq, Debug)]
pub struct Proof {
    /// One line for the user.
    pub line: String,
    /// The same for a program, sent with the turn's answer.
    pub facts: Value,
}

/// A model to plan on, with its provider when that is not the one in use.
pub type PlanModel = (Option<String>, String);

/// The parts of a session this crate knows nothing about.
///
/// They come from the program that embeds the server, which has them for its
/// own sessions already. One value belongs to one session. No method has a
/// default, so a program that supplies the value says what each part does.
pub trait Extras: Send + Sync {
    /// What to tell the user when the session opens, such as a setting that is
    /// there and does not apply.
    /// Each is returned once.
    fn notices(&self) -> Vec<String>;

    /// Adds something to tell the user when the session opens.
    fn add_notice(&self, notice: String);

    /// The models the session can be put on, of every connected provider, the
    /// most likely first. Asks no provider.
    fn models(&self) -> Vec<ModelChoice>;

    /// The model a session on `in_use` plans on, when the user set one: its
    /// provider when that is another one, and its name there. An error says why it
    /// cannot be used.
    fn plan_model(&self, in_use: &str) -> Option<std::result::Result<PlanModel, String>> {
        let _ = in_use;
        None
    }

    /// Builds what the session runs with on a model of another provider. What
    /// the session holds goes along: running commands, taken from the registry
    /// of `from`, servers and checkpoints. On an error `from` is as it was.
    fn move_to(&self, provider: &str, model: &str, from: &mut ServerConfig)
    -> Result<ServerConfig>;

    /// The tools the model is offered before those of the client, the same for
    /// every request of the session.
    fn tools(&self) -> Vec<ToolSpec>;

    /// Called once the session is open. `resumed` says that it has a past.
    /// `record` writes to the session's log.
    fn opened(&self, session: &str, resumed: bool, record: Record);

    /// Called when the session is closed or the connection ends.
    fn closed(&self, session: &str);

    /// Decides what becomes of a prompt before anything is recorded.
    fn user_prompt(&self, turn: &TurnScope<'_>, prompt: &str) -> Submitted;

    /// Names a session after its first prompt, when sessions get names.
    fn title(&self, prompt: &str) -> Option<String>;

    /// The commands the user can start a prompt with, besides custom ones.
    fn commands(&self) -> Vec<OwnCommand>;

    /// Runs one of those commands between two turns and returns what to show.
    /// `None` when `text`, a prompt without its slash, is none of them.
    fn command(&self, text: &str) -> Option<String>;

    /// Called when a turn is about to run. `typed` is what the user wrote of its
    /// prompt, without what a command of the project, a file or a hook added.
    fn turn_begins(&self, turn: &TurnScope<'_>, typed: &str);

    /// Called when the user's correction reached the running turn.
    fn steered(&self, text: &str);

    /// Runs `run`, which is the turn itself, with what has to be there around it,
    /// such as the threads of work it leaves going. Calls it exactly once.
    fn around_turn(&self, turn: &TurnScope<'_>, setup: &ServerConfig, run: &mut dyn FnMut());

    /// See [`LateWork::ready`](rune_agent::turn::LateWork::ready).
    fn late_ready(&self) -> bool;

    /// See [`LateWork::take`](rune_agent::turn::LateWork::take).
    fn late_take(&self, turn: &TurnScope<'_>, setup: &ServerConfig) -> Vec<Arrival>;

    /// See [`LateWork::wait`](rune_agent::turn::LateWork::wait).
    fn late_wait(&self, turn: &TurnScope<'_>) -> bool;

    /// Called with what a turn did, also one that was stopped, before
    /// [`Self::turn_ended`].
    fn turn_ran(&self, turn: &TurnScope<'_>, outcome: &TurnOutcome);

    /// Called when the turn is over, with what came of it.
    fn turn_ended(&self, turn: &TurnScope<'_>, outcome: Result<&TurnOutcome, &RuneError>);

    /// What the result of a finished turn rests on, when it changed something.
    fn proof(&self, outcome: &TurnOutcome) -> Option<Proof>;

    /// Settles a call by the rules and, where they leave it open, in whatever
    /// other way the program has.
    fn settle(&self, turn: &TurnScope<'_>, setup: &ServerConfig, call: &AskedCall<'_>) -> Settled;

    /// See [`Host::pre_tool_outcome`].
    fn pre_tool(&self, turn: &TurnScope<'_>, call: &PreparedCall) -> Result<PreToolOutcome>;

    /// See [`Host::before_replacing`].
    fn before_replacing(&self, turn: &TurnScope<'_>, raw: &str, path: &Utf8Path, mixed: bool);

    /// See [`Host::post_tool_effect`].
    fn post_tool(&self, turn: &TurnScope<'_>, result: &CallResult) -> Option<PostToolEffect>;

    /// See [`Host::turn_end`].
    fn turn_end(
        &self,
        turn: &TurnScope<'_>,
        text: &str,
        continues: u32,
    ) -> Option<(String, String)>;

    /// See [`Host::pre_compact`].
    fn pre_compact(&self, turn: &TurnScope<'_>, automatic: bool);

    /// Called when the user is waited for.
    fn notify(&self, turn: &TurnScope<'_>, kind: &str, message: &str);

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
        turn: &TurnScope<'_>,
        setup: &ServerConfig,
        name: &str,
        arguments: &Value,
        context: &ExecutionContext,
    ) -> Option<Result<ToolOutput>>;
}

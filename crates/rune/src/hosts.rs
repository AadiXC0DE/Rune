//! What each way of running Rune goes without, and why, in one place.
//!
//! [`parts::ready`](crate::parts::ready) reads these values to decide what it
//! builds, so what is said here is what happens. There is no default: a part
//! added to [`Host`] is an error in every constant below until each says
//! something about it. The table test in `tests/host_table.rs` takes the reasons
//! from here, so this file uses nothing but itself.

/// Whether a host has a part, and why not when it does not.
#[derive(Clone, Copy, Debug)]
pub enum Part {
    /// It has it.
    Has,
    /// It does not, for this reason.
    Without(#[allow(dead_code)] &'static str),
}

use Part::{Has, Without};

impl Part {
    /// Whether the host has the part.
    pub const fn is_there(self) -> bool {
        matches!(self, Has)
    }
}

/// The parts of a session that some host goes without. What is not here, every
/// host has.
#[derive(Clone, Copy, Debug)]
pub struct Host {
    /// Someone answers a question the model asks with its tool for that. The host
    /// supplies who, so this is only said here.
    #[allow(dead_code)]
    pub questions: Part,
    /// The model can add a skill to the user's.
    pub new_skills: Part,
    /// The model can hand work to another conversation.
    pub subagents: Part,
    /// The configured MCP servers are started.
    pub servers: Part,
    /// A model settles in `auto` mode what no rule decides.
    pub reviewer: Part,
    /// The mode can change while the session runs, so what another mode needs is
    /// there from the start.
    pub other_modes: Part,
    /// `/model` offers what the session ran on first.
    pub remembered: Part,
}

const NOBODY_THERE: Part = Without("nobody is there to be asked");
const READS_ONLY: Part =
    Without("a review reads and changes nothing, so it is given nothing that acts");
const ONE_MODE: Part = Without("a run keeps the mode it was started in");
const NOT_THE_USERS: Part =
    Without("a script's choice of model is not what the user worked with last");

/// The session in a terminal.
pub const TERMINAL: Host = Host {
    questions: Has,
    new_skills: Has,
    subagents: Has,
    servers: Has,
    reviewer: Has,
    other_modes: Has,
    remembered: Has,
};

/// `rune ask` and `rune run`, and with them each task of `rune bench`.
pub const ASK: Host = Host {
    questions: NOBODY_THERE,
    new_skills: NOBODY_THERE,
    subagents: Has,
    servers: Has,
    reviewer: Has,
    other_modes: ONE_MODE,
    remembered: NOT_THE_USERS,
};

/// `rune review`.
pub const REVIEW: Host = Host {
    questions: NOBODY_THERE,
    new_skills: NOBODY_THERE,
    subagents: READS_ONLY,
    servers: READS_ONLY,
    reviewer: READS_ONLY,
    other_modes: ONE_MODE,
    remembered: NOT_THE_USERS,
};

/// A session of `rune acp`, and of the bindings that run it.
pub const EDITOR: Host = Host {
    // Asked of a client that says it can show a form.
    questions: Without("this client did not say that it can show a question"),
    new_skills: Has,
    subagents: Has,
    servers: Has,
    reviewer: Has,
    other_modes: Has,
    remembered: Has,
};

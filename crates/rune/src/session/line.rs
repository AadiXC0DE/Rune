//! What a submitted line does: a command, a message to the model, a command of
//! the user's own, or a note.

use std::sync::{Arc, Mutex};

use rune_agent::history::History;
use rune_core::error::Result;

use rune_term::shell::{Input, InputSource};
use rune_term::transcript;

use super::commands::{Step, report};
use super::screen::LockedSink;
use super::setup::{KEY_NOT_SENT, gives_key, is_key};
use super::{SessionHost, Standing, lock_value};
use crate::session_log::Recorder;

/// The conversation a line is part of, on one connection.
pub(super) struct Conversation<'a> {
    pub(super) host: &'a SessionHost,
    pub(super) config: &'a Standing,
    pub(super) commands: &'a rune_context::commands::Discovery,
    pub(super) recorder: &'a Arc<Mutex<Recorder>>,
    pub(super) history: &'a mut History,
    /// The prompts typed before, in every session.
    pub(super) history_file: &'a mut Option<crate::prompt_history::History>,
    /// Whether the next prompt names the session.
    pub(super) is_first_prompt: &'a mut bool,
    pub(super) provider_name: String,
    pub(super) endpoint_url: String,
}

/// Reads a line typed at the prompt. A word that leaves other programs, with
/// nothing else on the line, leaves this one too instead of costing a request.
pub(super) fn typed_line(line: &str) -> Input {
    leaving(Input::parse(line))
}

/// The same for a line that was read already.
pub(super) fn leaving(input: Input) -> Input {
    match input {
        Input::Prompt(text) if matches!(text.as_str(), "exit" | "quit" | ":q") => Input::Command {
            name: "quit".to_owned(),
            arguments: String::new(),
        },
        input => input,
    }
}

/// Where a line came from, which is also where a question it leads to is answered.
pub(super) struct Keys<'a> {
    pub(super) reader: &'a mut rune_term::input::KeyReader,
    /// The Escape gesture spans presses, so it outlives a single read.
    pub(super) gesture: &'a mut rune_term::shell::EscapeGesture,
    /// The lines of an accessible session, which has no keys.
    pub(super) lines: Option<&'a mut dyn InputSource>,
}

/// A command as it was typed, in one line.
pub(super) fn typed_command(name: &str, arguments: &str) -> String {
    let first = arguments.trim().lines().next().unwrap_or_default();
    transcript::sanitize(format!("/{name} {first}").trim_end())
}

impl Conversation<'_> {
    /// Does what a line asks for, and says what the loop is left to do.
    ///
    /// One handler for every input path, so a keystroke and a piped line mean
    /// exactly the same thing.
    ///
    /// The model commands are reported to the caller rather than acted on here,
    /// because choosing one needs the input reader to run a picker and the
    /// status line to be redrawn, both of which belong to the loop.
    pub(super) fn handle(
        &mut self,
        input: Input,
        sink: &mut LockedSink,
        keys: &mut Keys<'_>,
    ) -> Result<Step> {
        // An empty line continues a resumed turn that stopped part way.
        let input = match input {
            Input::Empty if lock_value(&self.host.continue_offer).is_some() => {
                Input::Prompt(String::new())
            }
            input => input,
        };
        // Where keys are read it never gets this far.
        let connected = self.host.setup.is_connected();
        let secret = match &input {
            Input::Prompt(text) | Input::Memory(text) => gives_key(text, connected),
            Input::Shell(line) | Input::LocalShell(line) => is_key(line),
            Input::Command { name, arguments } => {
                gives_key(&format!("/{name} {arguments}"), connected)
            }
            Input::Empty => false,
        };
        self.host.answers(match &input {
            // A pipe has its lines before it, and a key is never shown.
            Input::Command { name, arguments } if keys.reader.is_active() && !secret => {
                Some(typed_command(name, arguments))
            }
            _ => None,
        });
        if secret {
            let how = if connected {
                format!("/connect {} asks for one", self.provider_name)
            } else {
                "/connect asks for one".to_owned()
            };
            return report(self.host, sink, &format!("{KEY_NOT_SENT}; {how}"));
        }
        match input {
            Input::Command { name, arguments } => self.command(&name, &arguments, sink, keys),
            Input::Prompt(text) => match rune_term::commands::setting(&text) {
                Some(words) => report(self.host, sink, &words),
                None => self.message(text, sink, keys),
            },
            Input::Shell(command) => self.shell_line(&command, true, sink, keys),
            Input::LocalShell(command) => self.shell_line(&command, false, sink, keys),
            Input::Memory(note) => self.note_line(&note, sink, keys),
            Input::Empty => Ok(Step::Continue),
        }
    }
}

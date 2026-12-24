//! What a run with nobody to ask says when its provider's limit is reached or
//! its key was refused.
//!
//! Going on at another provider spends the user's money there, so the run ends
//! and names the command that does it.

use std::time::Duration;

use rune_agent::limit::LimitWait;
use rune_core::config::Settings;
use rune_core::error::{Result, RuneError};
use rune_core::id::SessionId;
use rune_core::paths::Paths;

use crate::connections::{Other, elsewhere};
use crate::when;

/// Most commands named.
const NAMED: usize = 3;

/// What the run was allowed to wait.
pub struct Waits<'a> {
    pub limit: &'a LimitWait,
    /// What `--wait-for-limit` said.
    pub allowed: Option<Duration>,
}

/// Adds to a run that failed at such a limit how to go on, and to one whose key
/// was refused which connection needs another. `session` is the saved session,
/// if there is one.
pub fn explain(
    outcome: Result<rune_agent::turn::TurnOutcome>,
    settings: &Settings,
    paths: &Paths,
    session: Option<&SessionId>,
    waits: &Waits<'_>,
) -> Result<rune_agent::turn::TurnOutcome> {
    let explained = |error: RuneError| {
        if rune_net::error::is_limit(&error) {
            let error = waits.advise(error);
            advise(error, &elsewhere(settings, paths), session)
        } else {
            name_connection(error, settings.provider.as_str())
        }
    };
    match outcome {
        Ok(mut outcome) => {
            outcome.error = outcome.error.map(explained);
            Ok(outcome)
        }
        Err(error) => Err(explained(error)),
    }
}

/// Names the provider in the command that gives it another key: without a name
/// the command asks for one, and lists only the providers it comes with.
fn name_connection(error: RuneError, provider: &str) -> RuneError {
    const COMMAND: &str = "run `rune connect` and give another one";
    match (error.hint(), plain(provider)) {
        (Some(hint), Some(provider)) if hint.contains(COMMAND) => {
            let named = format!("run `rune connect {provider}` in a terminal and give another one");
            let hint = hint.replace(COMMAND, &named);
            error.with_hint(hint)
        }
        _ => error,
    }
}

impl Waits<'_> {
    /// Adds how waiting would help, or why it did not, when it is known until
    /// when.
    fn advise(&self, error: RuneError) -> RuneError {
        const HOUR: u64 = 3_600;
        let Some(until) = self.limit.resets_at(&error) else {
            return error;
        };
        let clock = when::clock(until);
        let how = if self.allowed.is_some() {
            format!("going on at {clock} is later than --wait-for-limit or --timeout allows")
        } else {
            let hours = until
                .duration_since(when::now())
                .unwrap_or_default()
                .as_secs()
                .div_ceil(HOUR);
            format!("add `--wait-for-limit {hours}h` to wait until {clock} and go on then")
        };
        with_more(error, how)
    }
}

/// Adds a sentence to what the error already says would help.
fn with_more(error: RuneError, more: String) -> RuneError {
    let hint = match error.hint() {
        Some(hint) => format!("{hint}; {more}"),
        None => more,
    };
    error.with_hint(hint)
}

fn advise(error: RuneError, others: &[Other], session: Option<&SessionId>) -> RuneError {
    if others.is_empty() {
        return error;
    }
    let commands: Vec<String> = others
        .iter()
        .take(NAMED)
        .map(|other| {
            let place = format!(
                "--provider {} --model {}",
                plain(&other.provider).unwrap_or("<name>"),
                other.model.as_deref().and_then(plain).unwrap_or("<id>")
            );
            match session {
                Some(id) => format!("`rune ask --resume {id} {place} \"go on\"`"),
                None => format!("`{place}`"),
            }
        })
        .collect();
    let commands = commands.join(" or ");
    let how = match session {
        Some(_) => format!(
            "the conversation is saved, and another connected provider can go on with it: {commands}"
        ),
        None => format!("another connected provider can do this run: add {commands}"),
    };
    with_more(error, how)
}

/// A name that can be pasted into any shell. A provider lists what it likes, and
/// this text is meant to be run.
fn plain(name: &str) -> Option<&str> {
    let safe = |ch: char| ch.is_ascii_alphanumeric() || "._:/@+-".contains(ch);
    (!name.is_empty() && !name.starts_with('-') && name.chars().all(safe)).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_holds_only_names_a_shell_reads_as_one_word() {
        let other = |provider: &str, model: Option<&str>| Other {
            provider: provider.to_owned(),
            model: model.map(str::to_owned),
        };
        let error = || RuneError::new(rune_core::error::ErrorCode::LimitExceeded, "x");
        let said = advise(
            error(),
            &[
                other("groq", Some("openai/gpt-oss-120b")),
                other("mine", Some("m; rm -rf ~")),
            ],
            None,
        );
        assert_eq!(
            said.hint(),
            Some(
                "another connected provider can do this run: add `--provider groq --model \
                 openai/gpt-oss-120b` or `--provider mine --model <id>`"
            )
        );
        assert_eq!(advise(error(), &[], None).hint(), None);
    }
}

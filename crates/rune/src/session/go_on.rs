//! Going on with the same conversation somewhere else, after a provider
//! declined a request or its limit was reached.
//!
//! The model list opens and, once a model was picked, the user is asked before
//! the request is sent there. Without both answers nothing is sent and nothing
//! is spent.

use rune_agent::turn::Host;
use rune_core::error::{Result, RuneError};

use super::model_picker::{self, Picked};
use super::pickers::confirm_choice;
use super::screen::LiveSink;
use super::turn_report::{Recovery, recovery};
use super::{SessionHost, Standing, lock_value, reconnect};

/// Where the user goes on, and whether the request goes out there now.
pub(super) struct GoOn {
    pub(super) after: Option<reconnect::After>,
    pub(super) send: bool,
}

/// Lets the user choose a model and asks whether it gets the same message.
/// With `elsewhere` the models of the other providers come first: one limit
/// usually holds for every model of a provider.
pub(super) fn offer(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    out: &LiveSink,
    config: &Standing,
    elsewhere: bool,
) -> Result<GoOn> {
    let (model, after) = match model_picker::choose(reader, host, out, config, elsewhere)? {
        Picked::Nothing => (None, None),
        Picked::Here => (Some(host.model_name()), None),
        Picked::Add => {
            host.setup.open_again();
            (None, None)
        }
        Picked::Elsewhere(after) => {
            let model = match &after {
                reconnect::After::Move(to) => Some(to.name()),
                reconnect::After::Stay(_) | reconnect::After::Card(_) => None,
            };
            (model, Some(after))
        }
    };
    let send = match model {
        Some(model) => {
            let question = format!("send the same message to {model}?");
            confirm_choice(reader, host, out, &question)?
        }
        None => false,
    };
    Ok(GoOn { after, send })
}

/// The recovery a failure offers this session.
pub(super) fn recovery_here(host: &SessionHost, err: &RuneError, provider: &str) -> Recovery {
    if rune_net::error::is_limit(err) {
        Recovery::Limit {
            provider: provider.to_owned(),
            others: host.other_providers(),
        }
    } else {
        recovery(err, provider)
    }
}

/// Says what helps once the limit of `provider` is reached.
pub(super) fn limit_row(provider: &str, others: &[String]) -> String {
    if others.is_empty() {
        format!(
            "/connect adds a provider to go on with this conversation; enter tries {provider} again"
        )
    } else {
        format!(
            "/model goes on with this conversation at {}; enter tries {provider} again",
            crate::connections::either(others)
        )
    }
}

impl SessionHost {
    /// The message that failed, to send once more: empty when the conversation
    /// holds it already and the same request can go out again.
    pub(super) fn failed_message(&self) -> Option<String> {
        if *lock_value(&self.continue_offer) == Some(crate::continue_turn::StopPoint::Refused) {
            return Some(String::new());
        }
        lock_value(&self.last_failed).clone().map(|(text, _)| text)
    }
}

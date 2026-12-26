//! Going on with the same conversation somewhere else, after a provider
//! declined a request or its limit was reached.
//!
//! The model list opens and, once a model was picked, the user is asked before
//! the request is sent there. Without both answers nothing is sent and nothing
//! is spent.

use std::time::{Duration, SystemTime};

use rune_agent::turn::Host;
use rune_core::error::{Result, RuneError};
use rune_term::footer::{self, ProviderRetry};
use rune_term::shell::InputSource;
use rune_term::transcript::{self, Entry};

use super::doing::Doing;
use super::model_picker::{self, Picked};
use super::pickers::confirm_choice;
use super::screen::LiveSink;
use super::turn_report::{Recovery, recovery};
use super::turns::set_typed_aside;
use super::{SessionHost, Standing, lock_value, reconnect};
use crate::when;

/// Where the user goes on, and whether the request goes out there now.
pub(super) struct GoOn {
    pub(super) after: Option<reconnect::After>,
    pub(super) send: bool,
}

/// Lets the user choose a model and asks whether it gets the same message.
/// With `elsewhere` the models of the other providers come first: one limit
/// usually holds for every model of a provider. When it is known that this one
/// resets, going on here at that time is a choice too.
pub(super) fn offer(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    out: &LiveSink,
    config: &Standing,
    elsewhere: bool,
    resets: Option<SystemTime>,
) -> Result<GoOn> {
    let question = resets.map(|until| wait_question(host, until));
    let here = |send: bool| GoOn { after: None, send };
    if !elsewhere && let (Some(until), Some(question)) = (resets, &question) {
        let send = confirm_choice(reader, host, out, &format!("{question}?"))?;
        if send {
            host.limit.agree(until);
        }
        return Ok(here(send));
    }
    let picked = model_picker::choose(reader, host, out, config, elsewhere, question, "")?;
    let (model, after) = match picked {
        Picked::Wait => {
            if let Some(until) = resets {
                host.limit.agree(until);
            }
            return Ok(here(true));
        }
        Picked::Nothing => (None, None),
        Picked::Here => (Some(host.model_name()), None),
        Picked::Add => {
            host.setup.open_again(true);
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

/// Asks a session that reads whole lines whether to go on once the limit resets.
pub(super) fn offer_by_line(
    host: &SessionHost,
    input: &mut dyn InputSource,
    until: SystemTime,
) -> bool {
    // What was typed before the question answers something else.
    set_typed_aside(host, input);
    host.show(&transcript::append_lines(&transcript::accessible_lines(&[
        Entry::notice(format!(
            "type y to {}, or anything else to stay here",
            wait_question(host, until)
        )),
    ])));
    let yes = matches!(input.next_answer(), Ok(Some(line))
        if matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes"));
    if yes {
        host.limit.agree(until);
    }
    yes
}

/// What waiting does, in the words of a question.
fn wait_question(host: &SessionHost, until: SystemTime) -> String {
    format!(
        "go on at {}, when the limit of {} resets",
        when::clock(until),
        host.provider_name()
    )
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
    /// Shows that the turn waits for a limit to reset.
    pub(super) fn limit_wait_begins(&self, until: SystemTime) {
        *lock_value(&self.provider_retry) = Some(ProviderRetry {
            attempt: 0,
            max_attempts: 0,
            delay: Some(until.duration_since(when::now()).unwrap_or_default()),
            retry_at: Some(until),
            kind: footer::LIMIT,
        });
        self.follow_limit(Some(until));
        self.set_doing(Doing::Limit(until));
        if self.accessible {
            self.show(&transcript::append_lines(&transcript::accessible_lines(&[
                Entry::notice(format!(
                    "waiting until {}, {} from now; /cancel stops waiting",
                    when::clock(until),
                    when::left_until(until)
                )),
            ])));
        }
        self.request_frame();
    }

    /// Shows that the turn works again, or was stopped while it waited.
    pub(super) fn limit_wait_ended(&self, waited: Duration) {
        // Another part of the turn may still wait.
        if self.limit.until().is_some() {
            return;
        }
        self.clear_provider_retry();
        self.follow_limit(None);
        self.set_doing(Doing::Working);
        // The time a turn took is the time it worked.
        let mut started = lock_value(&self.turn_started);
        *started = started.and_then(|at| at.checked_add(waited)).or(*started);
        drop(started);
        if self.cancellation.is_cancelled() {
            self.limit_wait_stopped
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.request_frame();
    }

    /// Tells the other processes that list this session.
    fn follow_limit(&self, until: Option<SystemTime>) {
        if let Some(recorder) = &self.recorder {
            lock_value(recorder)
                .activity()
                .waits_until(until.map(when::millis));
        }
    }

    /// Whether the last message failed because this provider refused its key.
    pub(super) fn wanted_key_of(&self, provider: &rune_core::config::Provider) -> bool {
        matches!(
            &*lock_value(&self.last_failed),
            Some((_, Recovery::Connect(name)))
                if rune_core::config::is_same(&rune_core::config::parse_provider(name), provider)
        )
    }

    /// The message that failed, to send once more: empty when the conversation
    /// holds it already and the same request can go out again.
    pub(super) fn failed_message(&self) -> Option<String> {
        if *lock_value(&self.continue_offer) == Some(crate::continue_turn::StopPoint::Refused) {
            return Some(String::new());
        }
        lock_value(&self.last_failed).clone().map(|(text, _)| text)
    }
}

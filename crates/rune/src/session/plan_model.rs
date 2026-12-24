//! The model of plan mode.
//!
//! With `plan_model` set, what is sent while planning goes to that model, and
//! what is sent afterwards to the one the session was on. The model changes when
//! a message is sent and not when the mode does, so the key that steps through
//! the modes can pass plan mode without costing anything. It is one
//! conversation: nothing is summarized or told again.

use std::sync::atomic::Ordering;

use rune_core::config::provider_key;
use rune_core::error::Result;

use super::line::Conversation;
use super::model_picker::{listed, way_to};
use super::reconnect::{After, Destination, move_to};
use super::screen::{LockedSink, flush_lines};
use super::{SessionHost, lock_value};
use crate::other_provider::{here, plan_model};
use crate::provider_setup::Selection;

/// What a session left when it moved to the model of plan mode.
pub(super) struct Left {
    /// The connection and model to go back to.
    back: Selection,
    /// The place it moved to. A model chosen by hand since is another one, and
    /// is kept.
    planned_on: Option<String>,
}

/// Where a change of model leads.
enum Change {
    /// The model was changed, or is the one in use.
    Here,
    /// Another provider, once the session has moved there.
    There(Box<Destination>),
    /// Nowhere, and why.
    Refused(String),
}

/// A model with its provider, as `provider::model`.
fn place(provider: &str, model: &str) -> String {
    format!("{provider}::{model}")
}

/// What `/plan` adds about the model, when one is set.
pub(super) fn note(host: &SessionHost) -> String {
    match plan_model(&host.permission_settings) {
        Some(model) if lock_value(&host.left_to_plan).is_none() => {
            format!("; the next message goes to {model}")
        }
        _ => String::new(),
    }
}

impl Conversation<'_> {
    /// Puts the session on the model its mode asks for, before a message is
    /// sent. Returns the way to another provider, where the message goes after
    /// the session has moved, which one that reads a pipe never does.
    pub(super) fn model_for_mode(
        &self,
        moves: bool,
        sink: &mut LockedSink,
    ) -> Result<Option<Box<Destination>>> {
        let host = self.host;
        if !host.can_send() {
            return Ok(None);
        }
        let planning = host.planning.load(Ordering::Relaxed);
        let here = self.here();
        let (change, line) = if planning {
            let Some(wanted) = plan_model(&host.permission_settings) else {
                return Ok(None);
            };
            if lock_value(&host.left_to_plan).is_some() {
                return Ok(None);
            }
            let back =
                crate::connect_flow::selection(&self.config.settings, Some(host.model_name()));
            let change = self.to_plan(wanted);
            let planned_on = match &change {
                Change::Here => Some(self.here()),
                Change::There(to) => Some(to.place()),
                Change::Refused(_) => None,
            };
            let moved = planned_on.as_ref() != Some(&here);
            *lock_value(&host.left_to_plan) = Some(Left { back, planned_on });
            if !moved {
                return Ok(None);
            }
            let line = match &change {
                Change::Here => format!("planning on {}", host.model_name()),
                Change::There(to) => format!("planning on {}", to.name()),
                Change::Refused(why) => format!(
                    "plan_model {wanted} cannot be used: {why}; planning on {}",
                    host.model_name()
                ),
            };
            (change, line)
        } else {
            let Some(left) = lock_value(&host.left_to_plan).take() else {
                return Ok(None);
            };
            let model = left.back.model.clone().unwrap_or_default();
            if left.planned_on.as_ref() != Some(&here) || here == place(&left.back.provider, &model)
            {
                return Ok(None);
            }
            let change = self.back(&left.back, &model);
            let line = match &change {
                Change::Here => format!("back on {model}"),
                Change::There(to) => format!("back on {}", to.name()),
                Change::Refused(why) => format!(
                    "cannot go back to {model}: {why}; staying on {}",
                    host.model_name()
                ),
            };
            (change, line)
        };
        match change {
            Change::There(mut to) if moves => {
                to.say(line);
                return Ok(Some(to));
            }
            Change::There(to) => flush_lines(
                host,
                sink,
                &[format!(
                    "{} is on another provider, which needs a terminal; staying on {}",
                    to.name(),
                    host.model_name()
                )],
            )?,
            Change::Here | Change::Refused(_) => flush_lines(host, sink, &[line])?,
        }
        Ok(None)
    }

    /// The model in use, with its provider.
    fn here(&self) -> String {
        place(
            &provider_key(&self.config.settings.provider),
            &self.host.model_name(),
        )
    }

    fn to_plan(&self, wanted: &str) -> Change {
        match way_to(self.host, self.config, wanted) {
            Some(after) => Change::from(after),
            None => self.switch(here(&self.config.settings, wanted)),
        }
    }

    fn back(&self, back: &Selection, model: &str) -> Change {
        if back.provider == provider_key(&self.config.settings.provider) {
            return self.switch(model);
        }
        let entry = listed(self.config, &back.provider, model);
        Change::from(move_to(
            self.host,
            self.config,
            back,
            entry.as_ref(),
            None,
            Vec::new(),
        ))
    }

    /// Changes to another model of the provider in use.
    fn switch(&self, model: &str) -> Change {
        let (host, config) = (self.host, self.config);
        if model != host.model_name() {
            let limits = crate::model_limits::resolve(&config.settings, &config.paths, model, None);
            host.stop_warming();
            host.set_model(model, limits.context_window, limits.max_output);
            lock_value(&host.model_vision).take();
        }
        Change::Here
    }
}

impl From<After> for Change {
    fn from(after: After) -> Self {
        match after {
            After::Move(to) => Self::There(to),
            After::Stay(lines) => Self::Refused(lines.join("; ")),
            After::Card(why) => Self::Refused(why.unwrap_or_default()),
        }
    }
}

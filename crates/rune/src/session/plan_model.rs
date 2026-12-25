//! The model of plan mode.
//!
//! With `plan_model` set, what is sent while planning goes to that model, and
//! what is sent afterwards to the one the session was on. The model changes when
//! a message is sent and not when the mode does, so the key that steps through
//! the modes can pass plan mode without costing anything. It is one
//! conversation: nothing is summarized or told again.

use std::sync::atomic::Ordering;

use rune_core::config::{Effort, Settings, provider_key};
use rune_core::error::Result;
use rune_session::event::Choice;

use super::line::Conversation;
use super::model_picker::{listed, way_to};
use super::models::no_images;
use super::reconnect::{After, Destination, move_to};
use super::screen::{LockedSink, flush_lines};
use super::{SessionHost, lock_value};
use crate::other_provider::{here, known_vision, plan_model, serving, to_plan};
use crate::provider_setup::Selection;

/// What a session left when it moved to the model of plan mode.
pub(super) struct Left {
    /// The connection and model to go back to.
    back: Selection,
    /// The place it moved to, until the user chose a model by hand, which is kept.
    planned_on: Option<String>,
    /// Why the model it left takes no image, when it takes none.
    no_images: Option<String>,
}

/// Where a change of model leads.
pub(super) enum Change {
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

impl SessionHost {
    /// The model in use, with its provider.
    fn model_place(&self) -> String {
        place(
            &provider_key(&self.permission_settings.provider),
            &self.model_name(),
        )
    }

    /// What the session runs with: of a model that plan mode borrowed, the one it goes
    /// back to.
    fn choice(&self) -> Choice {
        let here = self.model_place();
        let left = lock_value(&self.left_to_plan);
        let own = left
            .as_ref()
            .filter(|left| left.planned_on.as_ref() == Some(&here))
            .map(|left| &left.back);
        Choice {
            model: own
                .and_then(|back| back.model.clone())
                .unwrap_or_else(|| self.model_name()),
            effort: if self.effort_set.load(Ordering::Relaxed) {
                *lock_value(&self.effort)
            } else {
                Effort::Auto
            },
            provider: Some(own.map_or_else(
                || provider_key(&self.permission_settings.provider),
                |back| back.provider.clone(),
            )),
            mode: self
                .mode_set
                .load(Ordering::Relaxed)
                .then(|| self.mode().as_str().to_owned()),
            planning: self.planning.load(Ordering::Relaxed),
            spend_limit: self.costs.chosen_limit(),
        }
    }

    /// Tells the log what the session is opened with.
    pub(super) fn opens_with_choice(&self) {
        if let Some(recorder) = &self.recorder {
            lock_value(recorder).opens_with(self.choice());
        }
    }

    /// Notes in the log what the session runs with, before a message is sent or when
    /// the session is left.
    pub(super) fn note_choice(&self, sending: bool) -> Result<()> {
        let Some(recorder) = &self.recorder else {
            return Ok(());
        };
        if self.model_name().is_empty() {
            return Ok(());
        }
        lock_value(recorder).chose(self.choice(), sending)
    }

    /// Notes a changed mode at once, so that a session that is killed goes on in it.
    /// A log that takes nothing says so with the next message.
    pub(super) fn keep_choice(&self) {
        let _ = self.note_choice(false);
    }

    /// Goes on with what the session gone over to was left on, but for its provider,
    /// and returns what to say of it.
    pub(super) fn take_up(&self, left: &Choice, settings: &Settings) -> String {
        let (mode, planning, said) = crate::goes_on::mode(settings, left);
        if mode != self.mode() {
            super::permissions::set_permissions(self, Some(mode.as_str()));
        }
        let chosen = left.mode.is_some() || crate::goes_on::is_chosen(settings);
        self.mode_set.store(chosen, Ordering::Relaxed);
        self.planning.store(planning, Ordering::Relaxed);
        if left.effort != Effort::Auto {
            *lock_value(&self.effort) = left.effort;
            self.effort_set.store(true, Ordering::Relaxed);
        }
        if let Some(limit) = left.spend_limit {
            self.costs.set_limit(limit);
        }
        let on = crate::goes_on::with(&left.model, left.effort, mode, planning);
        let limit = crate::goes_on::limit_words(left.spend_limit);
        format!("it goes on with {on}{limit}{said}")
    }

    /// Notes that the user chose the model in use, whichever it is: plan mode
    /// neither replaces it nor is left for another one.
    pub(super) fn chose_model(&self) {
        let mut left = lock_value(&self.left_to_plan);
        *left = self.planning.load(Ordering::Relaxed).then(|| Left {
            back: Selection::default(),
            planned_on: None,
            no_images: None,
        });
    }

    /// What becomes of an image in the next message.
    pub(super) fn next_image(&self) -> NextImage {
        let judged = |refusal: Option<String>| refusal.map_or(NextImage::Taken, NextImage::Refused);
        let left = lock_value(&self.left_to_plan);
        if !self.planning.load(Ordering::Relaxed) {
            return left
                .as_ref()
                .filter(|left| left.planned_on.as_ref() == Some(&self.model_place()))
                .map_or(NextImage::ForTheModelInUse, |left| {
                    judged(left.no_images.clone())
                });
        }
        let settings = &self.permission_settings;
        let (None, Some(paths), Some(wanted)) = (
            left.as_ref(),
            self.usage_paths.as_ref(),
            plan_model(settings),
        ) else {
            return NextImage::ForTheModelInUse;
        };
        let (provider, model) = match serving(settings, paths, &self.model_name(), wanted) {
            Some(Ok((target, model, _))) => (provider_key(&target.provider), model),
            Some(Err(_)) => return NextImage::ForTheModelInUse,
            None => (
                provider_key(&settings.provider),
                here(settings, wanted).to_owned(),
            ),
        };
        if place(&provider, &model) == self.model_place() {
            return NextImage::ForTheModelInUse;
        }
        let connections = crate::connections::Connections::load(paths);
        let entry = connections
            .models(&provider)
            .iter()
            .find(|entry| entry.id == model);
        judged((known_vision(entry) == Some(false)).then(|| no_images(&model)))
    }
}

/// What becomes of an image in the next message.
pub(super) enum NextImage {
    /// The model in use gets it, and is asked.
    ForTheModelInUse,
    /// Another model gets it, and nothing speaks against that.
    Taken,
    /// Another model would get it and takes none, for this reason.
    Refused(String),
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
        let here = host.model_place();
        let (change, line) = if planning {
            let Some(wanted) = plan_model(&host.permission_settings) else {
                return Ok(None);
            };
            if lock_value(&host.left_to_plan).is_some() {
                return Ok(None);
            }
            let back =
                crate::connect_flow::selection(&self.config.settings, Some(host.model_name()));
            let no_images = host.image_refusal_here();
            let change = self.to_plan(wanted);
            let planned_on = match &change {
                Change::Here => Some(host.model_place()),
                Change::There(to) => Some(to.place()),
                Change::Refused(_) => None,
            };
            let moved = planned_on.as_ref() != Some(&here);
            *lock_value(&host.left_to_plan) = Some(Left {
                back,
                planned_on,
                no_images,
            });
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

    /// Leaves out the model of a command that is one of the provider the session
    /// left to plan, and says so. The message is part of the plan.
    pub(super) fn drop_model_of_command(&self, sink: &mut LockedSink) -> Result<()> {
        let host = self.host;
        let provider = provider_key(&self.config.settings.provider);
        let left = lock_value(&host.left_to_plan)
            .as_ref()
            .filter(|left| left.planned_on.is_some())
            .map(|left| left.back.provider.clone())
            .filter(|left| *left != provider);
        let Some(left) = left else {
            return Ok(());
        };
        let Some(model) = lock_value(&host.pending_model).take() else {
            return Ok(());
        };
        let line = format!(
            "{model} is a model of {left}; planning on {}",
            host.model_name()
        );
        flush_lines(host, sink, &[line])
    }

    fn to_plan(&self, wanted: &str) -> Change {
        let config = self.config;
        let there = to_plan(&config.settings, &config.paths, &self.host.model_name());
        if let Some(Err(why)) = there {
            return Change::Refused(why);
        }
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
    pub(super) fn switch(&self, model: &str) -> Change {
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

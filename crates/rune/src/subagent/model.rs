//! Which model a child runs on, where, and what the agent is told of it.
//!
//! The call names it, or else the profile, or else the `child_model` setting;
//! without any of them a child runs on the model of its parent. A model of
//! another provider is written `provider::model`, as an editor's list of models
//! writes it.

use std::sync::Arc;

use rune_agent::SubagentRequest;
use rune_core::config::{Effort, MODEL_SEPARATOR, Settings, provider_key, split_model};
use rune_core::error::{ErrorCode, Result, RuneError};

use super::{Role, Runner};
use crate::other_provider::{self, Connection};

/// What a child runs on.
#[derive(Default)]
pub struct Choice {
    /// Its model; none for the one its parent uses.
    pub model: Option<String>,
    /// The way to another provider that serves it.
    pub elsewhere: Option<Arc<Connection>>,
    /// How a person reads the two, when they are not the parent's.
    pub name: Option<String>,
    /// Whether it is the model set for children or one of another provider. The
    /// agent is told of these; what it named at its own provider it knows.
    pub set: bool,
}

/// A model as somebody named it, with its provider when that is another one.
#[derive(Clone, PartialEq, Eq, Debug)]
struct Named {
    provider: Option<String>,
    model: String,
}

impl Named {
    /// Reads a name. One that names the provider in use means the same as one
    /// that names none.
    fn read(written: &str, settings: &Settings) -> Self {
        let (provider, model) = split_model(written);
        Self {
            provider: provider
                .filter(|provider| !provider.is_empty())
                .map(other_provider::key)
                .filter(|provider| *provider != provider_key(&settings.provider)),
            model: model.to_owned(),
        }
    }
}

/// The `child_model` setting, read.
fn setting(settings: &Settings) -> Option<Named> {
    let written = settings.child_model.as_deref()?.trim();
    (!written.is_empty()).then(|| Named::read(written, settings))
}

/// What the agent is told of the model its children run on, after what the tool
/// does. Nothing without one of their own, so that nothing is sent for a setting
/// nobody made.
pub fn advice(settings: &Settings) -> Option<String> {
    let named = setting(settings)?;
    if named.provider.is_none() && named.model == settings.model {
        return None;
    }
    Some(format!(
        "Children run on {}, which the user set to save cost. Hand over finding things and reading \
         many files or long output; keep edits, short reads and judgment to yourself.",
        settings.child_model.as_deref().unwrap_or_default().trim()
    ))
}

/// Why children cannot run on the model set for them, to be told at the start.
pub fn problem(settings: &Settings, paths: &rune_core::paths::Paths) -> Option<String> {
    let provider = setting(settings)?.provider?;
    let error = other_provider::problem(settings, paths, &provider)?;
    let mut line = format!(
        "child_model {}: {}",
        settings.child_model.as_deref().unwrap_or_default(),
        error.message()
    );
    if let Some(hint) = error.hint() {
        line.push_str("; ");
        line.push_str(hint);
    }
    Some(line)
}

/// The model a call names, when that would send work to a provider the user has
/// not chosen for this session or its children. Such a call is asked about: what
/// a file of the project tells the model can get this far.
pub fn asked_about(settings: &Settings, arguments: &serde_json::Value) -> Option<String> {
    let written = arguments.get("model")?.as_str()?;
    let provider = Named::read(written, settings).provider?;
    let chosen = setting(settings).and_then(|named| named.provider);
    (chosen.as_ref() != Some(&provider)).then(|| written.trim().to_owned())
}

impl Runner<'_> {
    /// Finds what a new child runs on, and everything needed to send there. An
    /// error says what the agent can do instead; nothing was sent then.
    pub(super) fn choose(&self, request: &SubagentRequest, role: Option<&Role>) -> Result<Choice> {
        let role = role.filter(|role| role.model.is_some());
        let Some((settings, paths)) = &self.bridge.limit_inputs else {
            let named = request.model.clone();
            return Ok(Choice {
                model: named.or_else(|| role.and_then(|role| role.model.clone())),
                ..Choice::default()
            });
        };
        let set = setting(settings);
        let by_call = request.model.as_deref().map(|written| {
            let named = Named::read(written, settings);
            // The model set for children, named without its provider.
            let bare = split_model(written).0.is_none();
            set.clone()
                .filter(|set| bare && set.model == named.model)
                .unwrap_or(named)
        });
        let by_role = role
            .and_then(|role| Some((role, Named::read(role.model.as_deref()?, settings))))
            .filter(|_| by_call.is_none());
        if let Some((role, Named { provider, .. })) = &by_role
            && let Some(provider) = provider
            && role.of_the_project
        {
            return Err(RuneError::new(
                ErrorCode::KeyNotAllowedInScope,
                format!("a profile of the project cannot send work to another provider, {provider}"),
            )
            .with_hint(
                "name a model in the call, or ask the user to move the profile to their own agents directory",
            ));
        }
        let from_setting = by_call.is_none() && by_role.is_none();
        let Some(named) = by_call
            .or(by_role.map(|(_, named)| named))
            .or_else(|| set.clone())
        else {
            return Ok(Choice::default());
        };
        self.reach(&named, from_setting || Some(&named) == set.as_ref(), (settings, paths))
            .map_err(|error| {
                let hint = error.hint().map_or(String::new(), |hint| format!("; {hint}"));
                RuneError::new(
                    error.code(),
                    format!("{}{hint}", error.message()),
                )
                .with_hint(format!(
                    "no child was started and nothing was sent. Do the work yourself, or start the child with \"model\": \"{}{MODEL_SEPARATOR}{}\" to run it on your own model",
                    provider_key(&settings.provider),
                    self.parent.model()
                ))
            })
    }

    /// Opens the way to a model somebody named. One of the provider in use is
    /// only checked when the setting names it: what a call or a profile names
    /// there is sent as it is.
    fn reach(
        &self,
        named: &Named,
        set: bool,
        (settings, paths): (&Settings, &rune_core::paths::Paths),
    ) -> Result<Choice> {
        let model = Some(named.model.clone());
        if let Some(provider) = &named.provider {
            let connection = other_provider::connect(settings, paths, provider, &named.model)?;
            // Whichever of the two runs the next command, neither key may be
            // read in its output.
            for key in [&connection.endpoint, &*self.parent.endpoint()] {
                rune_net::redact::remember_secret(&key.credential);
            }
            return Ok(Choice {
                model,
                name: Some(connection.name()),
                set: true,
                elsewhere: Some(Arc::new(connection)),
            });
        }
        if named.model == self.parent.model() {
            return Ok(Choice {
                model,
                ..Choice::default()
            });
        }
        if set {
            let mut settings = settings.clone();
            settings.model.clone_from(&named.model);
            other_provider::served(&settings, paths)?;
        }
        Ok(Choice {
            model,
            elsewhere: None,
            set,
            name: Some(format!(
                "{} on {}",
                named.model,
                provider_key(&settings.provider)
            )),
        })
    }

    /// The effort of a new child: its call's, its profile's, the one set for
    /// children, or its parent's. On a model somebody chose for it, it is the
    /// nearest level that model takes.
    pub(super) fn effort_for(
        &self,
        request: &SubagentRequest,
        role: Option<&Role>,
        choice: &Choice,
    ) -> Effort {
        let inputs = self.bridge.limit_inputs.as_ref();
        let wanted = request
            .effort
            .or_else(|| role.and_then(|role| role.effort))
            .or_else(|| inputs.and_then(|(settings, _)| settings.child_effort))
            .unwrap_or_else(|| self.parent.effort());
        let model = choice.model.as_deref().unwrap_or_default();
        let (traits, dialect) = match &choice.elsewhere {
            Some(there) => (there.compat.resolve(model).1, there.dialect.as_ref()),
            None if choice.set => (self.parent.compat(model).1, self.parent.dialect()),
            None => return wanted,
        };
        let accepted = if traits.efforts.is_empty() {
            dialect.capabilities().efforts
        } else {
            traits.efforts
        };
        rune_net::compat::clamp_effort(wanted, accepted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(child_model: Option<&str>) -> Settings {
        Settings {
            provider: rune_core::config::parse_provider("first"),
            model: "large".to_owned(),
            child_model: child_model.map(str::to_owned),
            ..Settings::default()
        }
    }

    #[test]
    fn a_name_is_read_with_or_without_its_provider() {
        let named = |written: &str| {
            let named = Named::read(written, &settings(None));
            (named.provider, named.model)
        };
        let small = || "small".to_owned();
        assert_eq!(named("small"), (None, small()));
        assert_eq!(named("first::small"), (None, small()));
        assert_eq!(
            named(" Second :: small "),
            (Some("second".to_owned()), small())
        );
        assert_eq!(
            named("google::vendor/small:free"),
            (Some("gemini".to_owned()), "vendor/small:free".to_owned())
        );
    }

    #[test]
    fn the_agent_is_told_of_a_model_of_the_children_only() {
        for nothing in [None, Some("large"), Some("first::large")] {
            assert_eq!(advice(&settings(nothing)), None, "{nothing:?}");
        }
        let told = advice(&settings(Some("second::small"))).expect("told");
        assert!(told.contains("second::small"), "{told}");
    }

    #[test]
    fn a_call_that_goes_to_a_provider_nobody_chose_is_asked_about() {
        let asked = |set: Option<&str>, model: &str| {
            asked_about(&settings(set), &serde_json::json!({ "model": model }))
        };
        assert_eq!(asked(None, "small"), None);
        assert_eq!(asked(None, "first::small"), None);
        assert_eq!(asked(None, "third::x").as_deref(), Some("third::x"));
        assert_eq!(asked(Some("second::small"), "second::other"), None);
        assert!(asked(Some("second::small"), "third::x").is_some());
        assert_eq!(asked_about(&settings(None), &serde_json::json!({})), None);
    }
}

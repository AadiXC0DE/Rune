//! What a saved session goes on with: the model, the effort and the permission mode
//! it was left on. A flag of this run comes before them, and the settings after.

use rune_core::budget::LimitName;
use rune_core::config::{Effort, Layer, PermissionMode, Settings, provider_key};
use rune_core::id::SessionId;
use rune_core::paths::Paths;
use rune_session::event::Choice;

use crate::connections::Connections;

/// What there is to know of a session that goes on.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct GoesOn {
    /// Whether it is in plan mode.
    pub planning: bool,
    /// The spending limit that was set in it, in millionths of a dollar; zero for none.
    pub spend_limit: Option<u64>,
    /// What it goes on with, where that is not what the settings say.
    pub line: Option<String>,
}

/// What the session was left on; nothing for one of an earlier version.
#[must_use]
pub fn left_on(paths: &Paths, id: &SessionId) -> Option<Choice> {
    rune_session::event::last_choice(&paths.session_dir(id).join(rune_session::EVENTS_FILE))
}

/// The permission mode a session goes on in and whether it plans, and what has to be
/// said of it.
pub fn mode(settings: &Settings, left: &Choice) -> (PermissionMode, bool, &'static str) {
    let now = settings.permission_mode;
    let layer = settings.source_of("permission_mode");
    if layer == Layer::CommandLine {
        return (now, false, "");
    }
    if left.mode.is_none() {
        return (now, left.planning, "");
    }
    let (mode, withheld) = settings.permission_mode.go_on(left.mode.as_deref());
    // A variable was set for this run, or for all of them.
    let mode = if layer == Layer::Environment {
        mode.min(settings.permission_mode)
    } else {
        mode
    };
    let said = if withheld {
        "; it had full access, which has to be given again"
    } else {
        ""
    };
    (mode, left.planning, said)
}

/// Whether the mode was chosen for this session, by a flag, a variable, an agent
/// profile or in it, and is not only what the settings say for every session.
#[must_use]
pub fn is_chosen(settings: &Settings) -> bool {
    settings.source_of("permission_mode") > Layer::User
}

/// The spending limit that was set in a session, in millionths of a dollar and zero for
/// none, unless a flag or a variable gives this run another.
#[must_use]
pub fn own_limit(settings: &Settings, left: &Choice) -> Option<u64> {
    let given = settings.limits.source(LimitName::SessionSpendCents);
    left.spend_limit
        .filter(|_| given.is_none_or(|layer| layer < Layer::Environment))
}

/// Puts the settings on what the saved session was left on.
pub fn settle(settings: &mut Settings, paths: &Paths, id: &SessionId) -> GoesOn {
    let Some(left) = left_on(paths, id) else {
        return GoesOn::default();
    };
    let here = provider_key(&settings.provider);
    let there = left.provider.as_ref().filter(|there| **there != here);
    let mut differs = false;
    if there.is_none()
        && settings.source_of("model") < Layer::Environment
        && settings.model != left.model
    {
        settings.model.clone_from(&left.model);
        // It was declared for the other one.
        settings.context_window = None;
        settings.sources.sources.remove("context_window");
        settings.sources.record("model", Layer::Project);
        differs = true;
    }
    if left.effort != Effort::Auto
        && settings.source_of("effort") < Layer::Environment
        && settings.effort != left.effort
    {
        settings.effort = left.effort;
        settings.sources.record("effort", Layer::Project);
        differs = true;
    }
    let (mode, planning, said) = mode(settings, &left);
    differs |= planning || mode != settings.permission_mode || !said.is_empty();
    settings.permission_mode = mode;
    if left.mode.is_some() && !is_chosen(settings) {
        settings.sources.record("permission_mode", Layer::Project);
    }
    let spend_limit = own_limit(settings, &left);
    differs |= spend_limit.is_some();
    // Named by a flag or a variable, it is meant.
    let elsewhere = there
        .filter(|_| settings.source_of("provider") < Layer::Environment)
        .map(|there| format!("; it was on {there}::{}", left.model))
        .unwrap_or_default();
    let line = (differs || !elsewhere.is_empty()).then(|| {
        let on = with(&settings.model, settings.effort, mode, planning);
        let limit = limit_words(spend_limit);
        format!("this session goes on with {on}{limit}{said}{elsewhere}")
    });
    GoesOn {
        planning,
        spend_limit,
        line,
    }
}

/// Says which spending limit a session goes on with, when one was set in it.
#[must_use]
pub fn limit_words(limit: Option<u64>) -> String {
    match limit {
        None => String::new(),
        Some(0) => ", no spend limit".to_owned(),
        Some(limit) => format!(", spend limit {}", rune_net::cost::short_dollars(limit)),
    }
}

/// A model, an effort where one was chosen, and a mode, in a few words.
#[must_use]
pub fn with(model: &str, effort: Effort, mode: PermissionMode, planning: bool) -> String {
    let effort = if effort == Effort::Auto {
        String::new()
    } else {
        format!("effort {effort}, ")
    };
    let mode = if planning { "plan mode" } else { mode.label() };
    format!("{model}, {effort}{mode}")
}

/// Says that the model of a session is not in the list its provider gave last. One
/// the user declared may be missing there.
#[must_use]
pub fn unlisted(settings: &Settings, paths: &Paths, model: &str) -> Option<String> {
    let provider = provider_key(&settings.provider);
    let connections = Connections::load(paths);
    let listed = connections.models(&provider);
    let declared = settings
        .configured_models
        .values()
        .any(|entry| entry.id() == model);
    (!listed.is_empty() && !declared && !listed.iter().any(|known| known.id == model))
        .then(|| format!("{provider} does not list {model} any more; choose another with /model"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use PermissionMode::{Ask, Auto, FullAccess};

    #[test]
    fn a_stricter_mode_is_kept_and_full_access_is_not_taken_over() {
        let left = |mode: Option<&str>| Choice {
            provider: None,
            model: "m".to_owned(),
            effort: Effort::Auto,
            mode: mode.map(str::to_owned),
            planning: false,
            spend_limit: None,
        };
        for (now, layer, saved, expected, said) in [
            (Auto, Layer::Default, Some("ask"), Ask, false),
            (FullAccess, Layer::User, Some("ask"), Ask, false),
            (Ask, Layer::User, Some("auto"), Auto, false),
            (Auto, Layer::Default, Some("full_access"), Auto, true),
            (
                FullAccess,
                Layer::User,
                Some("full_access"),
                FullAccess,
                false,
            ),
            (FullAccess, Layer::Environment, Some("ask"), Ask, false),
            (Ask, Layer::Environment, Some("auto"), Ask, false),
            (
                FullAccess,
                Layer::CommandLine,
                Some("ask"),
                FullAccess,
                false,
            ),
            (Ask, Layer::User, None, Ask, false),
            (
                Auto,
                Layer::Default,
                Some("of a later version"),
                Auto,
                false,
            ),
        ] {
            let mut settings = Settings {
                permission_mode: now,
                ..Settings::default()
            };
            settings.sources.record("permission_mode", layer);
            let (mode, _, words) = mode(&settings, &left(saved));
            assert_eq!(
                (mode, !words.is_empty()),
                (expected, said),
                "{now} {saved:?}"
            );
        }
    }
}

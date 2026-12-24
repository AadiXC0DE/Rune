//! Which of the user's connections a session starts on when they did not say.
//!
//! A saved session goes on with the named account it was with. Nothing else
//! moves a session from one account to another.

use rune_core::config::{Layer, MODEL_SEPARATOR, Settings, is_account, provider_key};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::id::SessionId;
use rune_core::paths::Paths;
use rune_session::event::SessionEvent;

use crate::connect_flow::selection;
use crate::connections::Connections;
use crate::provider_setup::Selection;

/// Whether the user said for this run where requests go, or with which key.
fn is_told(settings: &Settings) -> bool {
    ["provider", "base_url", "api_key_env"]
        .iter()
        .any(|key| settings.source_of(key) >= Layer::Environment)
}

/// What a saved session was with last, as its provider and its model, when that
/// is not what the settings name and one of the two is a named account.
#[must_use]
pub fn left_on(paths: &Paths, id: &SessionId, current: &str) -> Option<(String, String)> {
    let (provider, model) = match crate::session_prefix::load(paths, id) {
        Some(saved) => (saved.provider, saved.model),
        // An editor keeps it in the log. That is worth reading only for
        // somebody who has accounts.
        None if is_account(current) || Connections::load(paths).has_accounts() => {
            let state = crate::session_log::inspect(paths, id).ok()?;
            state
                .events
                .into_iter()
                .rev()
                .find_map(|frame| match frame.event {
                    SessionEvent::ModelSet {
                        model,
                        provider: Some(provider),
                        ..
                    } => Some((provider, model)),
                    _ => None,
                })?
        }
        None => return None,
    };
    (provider != current && (is_account(&provider) || is_account(current)))
        .then_some((provider, model))
}

/// What to say of a session whose account is not there any more.
fn gone(provider: &str) -> String {
    format!("this session was on {provider}, which is not connected now")
}

/// What moves a session that was just opened back to the account it was with,
/// for `/model`, or why it cannot be.
pub fn back_to(
    settings: &Settings,
    paths: &Paths,
    id: &SessionId,
) -> Option<std::result::Result<String, String>> {
    let current = provider_key(&settings.provider);
    let (provider, model) = left_on(paths, id, &current)?;
    Some(if usable(settings, paths, &provider).is_some() {
        Ok(format!("{provider}{MODEL_SEPARATOR}{model}"))
    } else {
        Err(format!("{}; it goes on with {current}", gone(&provider)))
    })
}

/// The settings of a connection the user made, when it can be used now.
fn usable(settings: &Settings, paths: &Paths, name: &str) -> Option<Settings> {
    Connections::load(paths)
        .others(settings, paths)
        .into_iter()
        .find(|target| provider_key(&target.provider) == name)
}

/// Finds the connection to start on instead of the one in `settings`: that of the
/// saved `session`. What there is to say about it is added to the settings'
/// notices. `ask` says that somebody can answer.
///
/// # Errors
///
/// Fails when the account of a saved session is gone and nobody could stop a
/// message from going to another.
pub fn settle(
    settings: &mut Settings,
    paths: &Paths,
    session: Option<&SessionId>,
    ask: bool,
) -> Result<Option<Selection>> {
    if is_told(settings) {
        return Ok(None);
    }
    let current = provider_key(&settings.provider);
    let to = |settings: &Settings, target: &Settings, model: Option<String>| {
        let model = (settings.source_of("model") >= Layer::Environment)
            .then(|| settings.model.clone())
            .or(model)
            .or_else(|| {
                Connections::load(paths).model_for(settings, &provider_key(&target.provider))
            });
        selection(target, model)
    };
    if let Some((provider, model)) = session.and_then(|id| left_on(paths, id, &current)) {
        if let Some(target) = usable(settings, paths, &provider) {
            let chosen = to(settings, &target, Some(model));
            settings
                .notices
                .push(format!("this session was on {provider} and goes on there"));
            return Ok(Some(chosen));
        }
        if !ask {
            return Err(
                RuneError::new(ErrorCode::AuthenticationRequired, gone(&provider)).with_hint(
                    format!(
                        "run `rune connect {provider}`, or add `--provider {current}` to go on there"
                    ),
                ),
            );
        }
        let said = format!("{}; it goes on with {current}", gone(&provider));
        settings.notices.push(said);
        return Ok(None);
    }
    Ok(None)
}

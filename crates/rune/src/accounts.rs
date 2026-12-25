//! Which of the user's connections a session starts on when they did not say.
//!
//! A saved session goes on with the named account it was with, and a project
//! may ask for one of the user's connections by its name. A project never brings
//! more than that name: the connection has to be there already, and the user is
//! asked once. Nothing else moves a session from one account to another.

use camino::Utf8Path;
use rune_core::config::{
    Layer, MODEL_SEPARATOR, Settings, is_account, parse_provider, provider_key,
};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::id::SessionId;
use rune_core::paths::Paths;
use rune_policy::trust::{TrustStore, WorkspaceTrust, canonical_workspace};
use rune_session::event::SessionEvent;

use crate::connect_flow::{Answers, StandardInput, selection};
use crate::connections::Connections;
use crate::project_trust;
use crate::provider_setup::Selection;

/// Longest name of a connection a project can ask for.
const MAX_NAME: usize = 80;

/// What said for this run where requests go, or with which key: a flag or the
/// environment.
fn told(settings: &Settings) -> Option<&'static str> {
    [
        ("provider", "RUNE_PROVIDER"),
        ("base_url", "RUNE_BASE_URL"),
        ("api_key_env", "RUNE_API_KEY_ENV"),
    ]
    .into_iter()
    .find(|(key, _)| settings.source_of(key) >= Layer::Environment)
    .map(|(_, variable)| variable)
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
                    SessionEvent::ModelSet(choice) => Some((choice.provider?, choice.model)),
                    _ => None,
                })?
        }
        None => return None,
    };
    (provider != current && (is_account(&provider) || is_account(current)))
        .then_some((provider, model))
}

/// What a saved session was left on, when that is a model of another provider than
/// the one in the settings. Accounts are told by [`left_on`], more strictly.
fn moved(paths: &Paths, id: &SessionId, current: &str) -> Option<(String, String)> {
    let left = crate::goes_on::left_on(paths, id)?;
    let provider = left.provider.filter(|provider| provider != current)?;
    Some((provider, left.model))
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
    let (provider, model) = left_on(paths, id, &current).or_else(|| moved(paths, id, &current))?;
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
/// saved `session`, or the one the project asks for. What there is to say about
/// it is added to the settings' notices. `ask` says that somebody can answer.
///
/// # Errors
///
/// Fails when the account of a saved session is gone and nobody could stop a
/// message from going to another.
pub fn settle(
    settings: &mut Settings,
    paths: &Paths,
    workspace: &Utf8Path,
    session: Option<&SessionId>,
    ask: bool,
) -> Result<Option<Selection>> {
    let current = provider_key(&settings.provider);
    if let Some(variable) = told(settings) {
        // A provider that was named is meant. An address or a key variable is
        // often exported for good, by somebody who does not think of it here.
        if variable != "RUNE_PROVIDER"
            && let Some((provider, _)) = session.and_then(|id| left_on(paths, id, &current))
        {
            let said = format!("this session was on {provider}, and {variable} is set");
            if !ask {
                return Err(
                    RuneError::new(ErrorCode::InvalidState, said).with_hint(format!(
                        "add `--provider {provider}` to go on there, or `--provider {current}`"
                    )),
                );
            }
            settings
                .notices
                .push(format!("{said}: it goes on with {current}"));
        }
        return Ok(None);
    }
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
    // Where that one is not connected any more, the line about what the session goes
    // on with says so.
    if let Some((provider, model)) = session.and_then(|id| moved(paths, id, &current)) {
        return Ok(
            usable(settings, paths, &provider).map(|target| to(settings, &target, Some(model)))
        );
    }
    // One that stays where it is was not begun by this project's wish.
    if session.is_some_and(|id| {
        crate::session_prefix::load(paths, id).is_some_and(|saved| saved.provider == current)
    }) {
        return Ok(None);
    }
    let Some(wanted) = asked_for(settings) else {
        return Ok(None);
    };
    let wanted = match wanted {
        Ok(wanted) if wanted == current => return Ok(None),
        Ok(wanted) => wanted,
        Err(why) => {
            settings.notices.push(why);
            return Ok(None);
        }
    };
    let instead = if settings.provider.is_configured() {
        format!("; going on with {current}")
    } else {
        String::new()
    };
    let Some(target) = usable(settings, paths, &wanted) else {
        settings.notices.push(format!(
            "this project asks for {wanted}, which is not connected here{instead}"
        ));
        return Ok(None);
    };
    let agreed = match answer(paths, workspace, &wanted)? {
        None if ask => agree(paths, workspace, &wanted)?,
        known => known,
    };
    match agreed {
        Some(true) => Ok(Some(to(settings, &target, None))),
        Some(false) => Ok(None),
        None => {
            settings.notices.push(format!(
                "this project asks for {wanted}, and you have not agreed to that here{instead}; \
                 `rune projects approve` does"
            ));
            Ok(None)
        }
    }
}

/// The connection the project asks for, or why its wish is none.
#[must_use]
pub fn asked_for(settings: &Settings) -> Option<std::result::Result<String, String>> {
    let written = settings.project_account.as_deref()?.trim();
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"-_.@".contains(&byte);
    Some(
        if written.is_empty() || written.len() > MAX_NAME || !written.bytes().all(plain) {
            Err("`account` in .rune.toml is not the name of a connection".to_owned())
        } else {
            Ok(provider_key(&parse_provider(written)))
        },
    )
}

/// What the user said to a project that asks for a connection. A project they
/// refused gets nothing.
pub fn answer(paths: &Paths, workspace: &Utf8Path, wanted: &str) -> Result<Option<bool>> {
    let trust = TrustStore::load(&paths.trust_file())?;
    if trust.decision(&canonical_workspace(workspace)) == Some(WorkspaceTrust::Rejected) {
        return Ok(Some(false));
    }
    Ok(project_trust::load(paths)?.account(workspace, wanted))
}

/// Keeps what the user said, so they are not asked again.
pub fn keep(paths: &Paths, workspace: &Utf8Path, wanted: &str, agreed: bool) -> Result<()> {
    let mut approvals = project_trust::load(paths)?;
    approvals.answer_account(workspace, wanted, agreed);
    approvals.save(paths)
}

/// Asks at the terminal whether the project may use a connection, and keeps the
/// answer. `None` when the input ended.
pub fn agree(paths: &Paths, workspace: &Utf8Path, wanted: &str) -> Result<Option<bool>> {
    println!("This project asks to be worked on with {wanted}, one of your connections.");
    loop {
        let Some(said) = StandardInput.line("Use it here, now and later? [y/n] ")? else {
            return Ok(None);
        };
        let agreed = match said.to_ascii_lowercase().as_str() {
            "y" | "yes" => true,
            "n" | "no" => false,
            _ => continue,
        };
        keep(paths, workspace, wanted, agreed)?;
        return Ok(Some(agreed));
    }
}

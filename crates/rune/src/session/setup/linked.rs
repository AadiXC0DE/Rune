//! What is connected, shown first in the card, and what can be done with each: go on with
//! it, give it another key, or take it away.

use rune_core::config::{Settings, provider_key};
use rune_core::error::Result;
use rune_core::paths::Paths;
use rune_net::auth::{self, CredentialSource};
use rune_net::providers;
use rune_term::input::KeyReader;

use super::super::reconnect::{self, After, move_to};
use super::super::screen::LiveSink;
use super::super::text::error_note;
use super::super::{SessionHost, Standing, lock_value};
use super::asking::{Keys, decide};
use super::meanwhile;
use crate::connect_flow::{self, spoken};
use crate::connections::{self, Connections};

/// A provider that is connected.
#[derive(Clone, Debug)]
pub(super) struct Linked {
    /// Its settings key.
    pub(super) name: String,
    /// Where it is, when that is not where everybody finds it.
    address: Option<String>,
    /// What it is reached with.
    with: String,
    /// The variable its key is read from.
    variable: Option<String>,
    /// Whether the session is on it.
    pub(super) in_use: bool,
    /// Whether it takes a key, which can be another one.
    pub(super) takes_key: bool,
    /// The model to go on with there.
    pub(super) model: Option<String>,
}

impl Linked {
    fn of(settings: &Settings, paths: &Paths, known: &Connections, in_use: bool) -> Self {
        let name = provider_key(&settings.provider);
        let signs_in = crate::chatgpt::signs_in(&name);
        let usual = providers::base_url(&name);
        let takes_key = !settings.anonymous && !signs_in;
        let variable = auth::exported(paths, &name, settings.api_key_env.as_deref())
            .filter(|_| takes_key)
            .map(|(variable, _)| variable);
        Self {
            address: crate::provider_setup::configured_base_url(settings)
                .filter(|url| Some(url.as_str()) != usual && !signs_in),
            with: match &variable {
                Some(variable) => format!("key from {variable}"),
                None => reached_with(settings, paths, &name),
            },
            variable,
            in_use,
            takes_key,
            model: known.model_for(settings, &name),
            name,
        }
    }

    /// What the row of it says: whether it is in use, where it is and with what.
    pub(super) fn what(&self) -> String {
        let used = self.in_use.then_some("in use");
        let parts = [used, self.address.as_deref(), Some(self.with.as_str())];
        parts.into_iter().flatten().collect::<Vec<_>>().join(" · ")
    }
}

/// Says what a provider without an exported key is reached with, never the secret itself.
fn reached_with(settings: &Settings, paths: &Paths, name: &str) -> String {
    if settings.anonymous {
        "no key".to_owned()
    } else if crate::chatgpt::signs_in(name) {
        crate::chatgpt::account::described(paths, name).map_or_else(
            || "not signed in".to_owned(),
            |who| format!("signed in as {who}"),
        )
    } else {
        match auth::resolve(paths, name, None) {
            Ok(Some(key)) if connect_flow::Key::given(key.expose().to_owned()).is_none() => {
                "no key".to_owned()
            }
            Ok(Some(key)) if key.source() == CredentialSource::SystemStore => {
                "key from the secret store of this computer".to_owned()
            }
            Ok(Some(_)) => "key saved here".to_owned(),
            _ => "no key found".to_owned(),
        }
    }
}

/// Everything that is connected: what the session is on, then the one used last.
pub(super) fn all(host: &SessionHost) -> Vec<Linked> {
    let paths = host.usage_paths.clone().unwrap_or_else(Paths::from_process);
    let known = Connections::load(&paths);
    let settings = &host.permission_settings;
    let mut all: Vec<Linked> = known
        .others(settings, &paths)
        .iter()
        .map(|other| Linked::of(other, &paths, &known, false))
        .collect();
    rune_core::sort::by_key(&mut all, |linked| {
        known.last_used(&linked.name).unwrap_or(usize::MAX)
    });
    if host.setup.is_connected() {
        all.insert(0, Linked::of(settings, &paths, &known, true));
    }
    all
}

/// What is done with a provider that is connected.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Act {
    /// The session goes on with it.
    Use,
    /// It gets another key.
    Key,
    /// It is forgotten.
    Remove,
}

/// Goes on with a connected provider, on the model used there last.
pub(super) fn go_to(host: &SessionHost, config: &Standing, name: &str) -> After {
    let known = Connections::load(&config.paths);
    let settings = config.to_connect();
    let target = known.usable(settings, &config.paths, name);
    let model = known.model_for(settings, name);
    let (Some(target), Some(model)) = (target, model) else {
        return After::Card(Some(format!(
            "{} cannot be used as it is; give it another key",
            spoken(name)
        )));
    };
    let line = format!("this session goes on with {model} on {}", spoken(name));
    let chosen = connect_flow::selection(&target, Some(model.clone()));
    let listed = super::super::model_picker::listed(config, name, &model);
    let to = move_to(host, config, &chosen, listed.as_ref(), None, vec![line]);
    // New sessions start there too, once the way is known to work.
    if matches!(to, After::Move(_))
        && let Err(err) = connect_flow::select(
            &target,
            &config.paths,
            target.api_key_env.as_deref(),
            Some(model),
        )
    {
        return After::Stay(vec![error_note(&err)]);
    }
    to
}

/// Forgets a provider after a yes that says what goes. A session that is on it goes on
/// with the one used before it, or without any.
pub(super) fn remove(
    reader: &mut KeyReader,
    host: &SessionHost,
    out: &LiveSink,
    config: &Standing,
    name: &str,
) -> Result<After> {
    let all = all(host);
    let Some(linked) = all.iter().find(|linked| linked.name == name) else {
        return Ok(After::Card(None));
    };
    let called = spoken(name).to_owned();
    let signs_in = crate::chatgpt::signs_in(name);
    let saved = connect_flow::has_saved_key(&config.paths, name);
    let mut words = format!("remove {called}?");
    if signs_in {
        words.push_str(" Rune is signed out of ChatGPT on this computer.");
    } else if saved && linked.takes_key {
        words.push_str(" its key is deleted from this computer.");
    }
    if let Some(variable) = &linked.variable {
        words.push_str(&format!(" {variable} stays as it is."));
    }
    let next = all
        .iter()
        .find(|other| !other.in_use && other.model.is_some());
    if linked.in_use {
        words.push_str(&match next {
            Some(Linked {
                name,
                model: Some(model),
                ..
            }) => {
                format!(" this session goes on with {model} on {}.", spoken(name))
            }
            _ => " this session has no model then.".to_owned(),
        });
    }
    words.push_str(" saved sessions stay.");
    if !decide(host, reader, out, &words, true, &Keys::YesNo("no, keep it"))? {
        return Ok(After::Card(None));
    }

    // The way on is built first, so that a failure leaves everything as it was.
    let after = if !linked.in_use {
        None
    } else if let Some(next) = next {
        match go_to(host, config, &next.name) {
            After::Move(to) => Some(to),
            other => return Ok(other),
        }
    } else {
        Some(Box::new(reconnect::nowhere(host, config)?))
    };
    let mut said = format!("removed {called}");
    if signs_in {
        let (paths, name, offline) = (
            config.paths.clone(),
            name.to_owned(),
            config.settings.offline,
        );
        let doing = ["signing out of ChatGPT...".to_owned()];
        let ended = meanwhile(host, reader, out, &doing, move || {
            crate::chatgpt::account::sign_out(&paths, &name, offline)
        })?;
        match ended {
            None => return Ok(After::Card(None)),
            Some(Err(err)) => return Ok(After::Stay(vec![error_note(&err)])),
            Some(Ok(crate::chatgpt::account::SignedOut::HereOnly)) => {
                said = format!("{said}. {}", crate::chatgpt::UNCONFIRMED);
            }
            Some(Ok(_)) => {}
        }
    }
    connections::forget(&config.paths, name)?;
    // What the session kept for reading its own beginning again has the key as well.
    let mut earlier = lock_value(&host.earlier);
    if earlier
        .as_ref()
        .is_some_and(|earlier| earlier.provider.as_deref() == Some(name))
    {
        *earlier = None;
    }
    drop(earlier);
    Ok(match after {
        Some(mut to) => {
            to.leaves_nothing();
            to.say(said);
            After::Move(to)
        }
        None => After::Stay(vec![said]),
    })
}

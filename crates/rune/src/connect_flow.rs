//! The interactive provider connection.
//!
//! Connecting is a conversation rather than an argument list, because a user who
//! has just installed the harness does not know which providers exist or what
//! each one needs. The command lists them, takes a choice, and takes any
//! required credential, so nothing has to be read from documentation first.
//!
//! Every prompt reads standard input, so the whole flow can be driven by a pipe
//! or a test. Nothing here decides whether to be interactive: the caller does,
//! because a machine caller supplies its answer through the environment and must
//! never block on a terminal that will not answer.

use std::io::Write as _;
use std::time::Duration;

use rune_core::config::Settings;
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::paths::Paths;
use rune_net::providers::{self, CredentialKind, KnownProvider};

use crate::provider_setup::{self, Answer, Ready};

/// Reads one line from standard input, trimmed.
///
/// Returns an empty string at end of input rather than failing, so a caller can
/// treat a closed stream as no answer and say so in its own words.
fn read_line(prompt: &str) -> Result<String> {
    Ok(read_answer(prompt)?.unwrap_or_default())
}

/// Reads one line from standard input, trimmed, or `None` when there is none:
/// pressing Enter is an answer, and a closed stream is not.
fn read_answer(prompt: &str) -> Result<Option<String>> {
    let mut out = std::io::stdout();
    let _ = write!(out, "{prompt}");
    let _ = out.flush();

    let mut line = String::new();
    let read =
        std::io::BufRead::read_line(&mut std::io::stdin().lock(), &mut line).map_err(|err| {
            RuneError::new(ErrorCode::Internal, format!("could not read input: {err}"))
        })?;
    Ok((read > 0).then(|| line.trim().to_owned()))
}

/// Asks which provider to connect, and returns the one chosen.
///
/// An empty answer is an error rather than a default, because connecting a
/// provider the user did not choose would send their credential somewhere they
/// never named.
pub fn choose_provider() -> Result<&'static KnownProvider> {
    choose_among(&[])
}

/// Asks which provider to connect first, offering the ones this machine is
/// already set up for: Enter alone takes the first of them, whose key or server
/// is named above the question.
pub fn choose_first_provider() -> Result<&'static KnownProvider> {
    choose_among(&provider_setup::ready_connections())
}

fn choose_among(ready: &[Ready]) -> Result<&'static KnownProvider> {
    println!("Which provider would you like to connect?");
    println!();
    if let Some(first) = ready.first() {
        println!("Ready to use");
        for found in ready {
            println!("     {}: {}", found.entry.name, found.because);
        }
        println!("     Press Enter for {}.", first.entry.name);
        println!();
    }
    println!("{}", providers::render_choices());
    println!();

    let answer = read_answer("provider: ")?;
    match (answer.as_deref(), ready.first()) {
        (Some(""), Some(first)) => Ok(first.entry),
        (None | Some(""), _) => Err(RuneError::new(
            ErrorCode::InvalidConfiguration,
            "no provider was chosen",
        )
        .with_hint("name a provider, as in `rune connect anthropic`")),
        (Some(answer), _) => resolve_choice(answer).ok_or_else(|| unknown_provider(answer)),
    }
}

/// The error for a name that is neither a preset nor a configured provider.
pub fn unknown_provider(name: &str) -> RuneError {
    let similar: Vec<String> = providers::similar(name)
        .iter()
        .map(|name| format!("`{name}`"))
        .collect();
    let hint = if similar.is_empty() {
        "run `rune connect` to see the list, or `rune connect chat_completions` for any other \
         OpenAI-compatible service"
            .to_owned()
    } else {
        format!("did you mean {}?", similar.join(" or "))
    };
    RuneError::new(
        ErrorCode::InvalidConfiguration,
        format!("`{name}` is not a provider this build knows"),
    )
    .with_hint(hint)
}

/// Returns the entry an answer names, by its printed number or by a name it
/// answers to.
///
/// A number is accepted as well as a name, because the list is printed with an
/// order and reaching for the number is natural.
#[must_use]
pub fn resolve_choice(answer: &str) -> Option<&'static KnownProvider> {
    let answer = answer.trim();
    if let Ok(index) = answer.parse::<usize>() {
        return index
            .checked_sub(1)
            .and_then(|position| providers::KNOWN_PROVIDERS.get(position));
    }
    providers::lookup(answer)
}

/// Returns the provider name a connection named on the command line writes.
///
/// A number or an alias of a preset becomes the preset's own name, so
/// `rune connect kimi` stores `moonshot`. A name that selects a dialect keeps
/// its spelling, because rewriting `responses` to the entry it is listed under
/// would select a different dialect, and a name the table does not know is
/// kept as typed.
#[must_use]
pub fn connection_name(named: &str) -> String {
    let named = named.trim();
    match resolve_choice(named) {
        Some(entry)
            if named.parse::<usize>().is_ok()
                || matches!(
                    rune_core::config::parse_provider(named),
                    rune_core::config::Provider::Named(_)
                ) =>
        {
            entry.name.to_owned()
        }
        _ => named.to_owned(),
    }
}

/// Asks for the credential of a provider, explaining where it comes from.
///
/// Only asked when the environment holds no credential, so the variable is
/// named as the other way to connect rather than as something to fall back on.
/// A provider the table does not describe is asked for an API key.
pub fn ask_credential(name: &str) -> Result<String> {
    let entry = providers::lookup(name);
    let label = entry.map_or("API key", |entry| entry.credential_label());
    let variable = entry.and_then(|entry| entry.key_variable);

    println!();
    println!("Paste your {label} for {name}.");
    println!("It is stored privately and never printed again.");
    if let Some(variable) = variable {
        println!("To read it from ${variable} instead, export it and run this again.");
    }
    println!();

    let value = read_credential(&format!("{label}: "))?;
    if value.is_empty() {
        // An empty answer is only an answer when a variable can supply the
        // credential; otherwise there is nothing to store and the caller is
        // told rather than left with a connection that fails later.
        if let Some(variable) = variable {
            return Err(RuneError::new(
                ErrorCode::AuthenticationRequired,
                format!("no credential was given, and ${variable} is not set in this shell"),
            )
            .with_hint(format!(
                "export {variable}, or run this again and paste the key"
            )));
        }
        return Err(
            RuneError::new(ErrorCode::AuthenticationRequired, "no credential was given")
                .with_hint("run this again and paste the key"),
        );
    }
    Ok(value)
}

/// Reads a credential after a prompt, without echo when a terminal is attached.
///
/// An echoed key stays on screen and in the terminal's scrollback. Piped input
/// is read as one line, as every other answer in the flow is.
pub fn read_credential(prompt: &str) -> Result<String> {
    use std::io::IsTerminal as _;

    if !std::io::stdin().is_terminal() {
        return read_line(prompt);
    }
    let read = rune_term::input::read_secret(prompt);
    // Enter was not echoed either, so the line the prompt is on is ended here.
    println!();
    match read {
        Ok(value) => Ok(value.unwrap_or_default().trim().to_owned()),
        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => Err(RuneError::new(
            ErrorCode::Cancelled,
            "the connection was cancelled",
        )),
        Err(err) => Err(RuneError::new(
            ErrorCode::Internal,
            format!("could not read input: {err}"),
        )),
    }
}

/// Asks for the endpoint a provider needs when it has no default.
///
/// Takes the name rather than a table entry, because a provider the user named
/// themselves has no entry and still needs an endpoint.
pub fn ask_endpoint(name: &str) -> Result<String> {
    println!();
    println!("{name} is served by many hosts, so give the endpoint to use.");
    println!("Include the version path, as in `https://host/v1`.");
    println!();

    let value = read_line("endpoint: ")?;
    if value.is_empty() {
        return Err(
            RuneError::new(ErrorCode::InvalidConfiguration, "no endpoint was given")
                .with_hint("give the base URL of the endpoint, or set `base_url` in the config"),
        );
    }
    // Validated before anything is stored, so a typo is refused while the user
    // is still looking at the prompt rather than at the first request.
    rune_net::transport::validate_url(&value)?;
    Ok(value)
}

/// How long an endpoint has to list its models before the way in goes on
/// without the list.
const LISTING_WAIT: Duration = Duration::from_secs(5);

/// A connection that was saved.
#[derive(Debug)]
pub struct Connected {
    /// Provider name, as written to the configuration.
    pub provider: String,
    /// Model it starts on. `None` only for a server saved offline before it
    /// could say what it serves.
    pub model: Option<String>,
    /// Endpoint requests go to.
    pub base_url: String,
    /// What the user should know about how the model was chosen.
    pub note: Option<String>,
    /// Whether the endpoint answered. An offline connection was not checked.
    pub checked: bool,
}

/// Connects a provider in one flow and reports what was written.
///
/// Returns the provider name that was connected, so the caller can report it
/// without deciding again which one that was.
pub fn run(paths: &Paths, settings: &Settings, entry: &KnownProvider) -> Result<String> {
    let name = entry.name.to_owned();
    let endpoint = match entry.base_url {
        // Connecting the provider in use again, to replace its key, keeps an
        // address the user set for it.
        Some(url) => provider_setup::inherited_endpoint(
            &settings.provider,
            settings.base_url.as_deref(),
            &name,
        )
        .unwrap_or_else(|| url.to_owned()),
        None => ask_endpoint(&name)?,
    };
    let connected = establish(paths, settings, &name, endpoint, None, true)?;
    println!();
    report(&connected);
    Ok(name)
}

/// Says what was connected and which model it starts on.
pub fn report(connected: &Connected) {
    let provider = &connected.provider;
    if connected.checked {
        println!("connected {provider}");
    } else {
        println!("saved {provider} without checking it (offline)");
    }
    println!("endpoint  {}", connected.base_url);
    if let Some(model) = &connected.model {
        println!("model     {model}");
    }
    if let Some(note) = &connected.note {
        println!("{note}");
    }
    if connected.model.is_some() {
        println!(
            "Change the model with /model in a session, or `rune connect {provider} --model <id>`."
        );
    } else {
        println!("{}", model_next_step(provider));
    }
}

/// Says how to get a model for a server that was saved while it was not
/// running.
pub fn model_next_step(provider: &str) -> String {
    format!(
        "No model is selected. Start the server, then run `rune connect {provider}` to choose one of its models."
    )
}

/// Connects a provider at an endpoint and saves it with a model.
///
/// Nothing is saved until the endpoint has answered, so a mistyped address or a
/// server that is not running leaves the configuration as it was. An endpoint
/// that answers without a list still connects: some keys may not list models.
/// `explicit` is a model the user named; `interactive` says whether there is
/// someone to ask.
///
/// # Errors
///
/// Fails when no credential can be found, when nothing answers, and when no
/// model can be named for the endpoint.
pub fn establish(
    paths: &Paths,
    settings: &Settings,
    name: &str,
    base_url: String,
    explicit: Option<&str>,
    interactive: bool,
) -> Result<Connected> {
    let target = target_settings(settings, name, &base_url);
    let credential = if target.anonymous {
        rune_net::transport::Endpoint::anonymous(&base_url)?;
        None
    } else {
        let variable = target.api_key_env.as_deref();
        match provider_setup::environment_credential(name, variable) {
            Some(value) => Some(value),
            None if interactive => Some(ask_credential(name)?),
            // A machine caller supplies the variable rather than blocking on a
            // terminal that will not answer. Without it, a credential this
            // provider already has is kept; with neither, the connection is
            // refused rather than reported as made when no request could
            // succeed.
            None => Some(
                rune_net::auth::resolve(paths, name, variable)?
                    .ok_or_else(|| rune_net::auth::missing_credential_error(name, variable))?
                    .expose()
                    .to_owned(),
            ),
        }
    };

    let answer = if target.offline && !rune_net::transport::is_loopback_url(&base_url) {
        None
    } else {
        Some(provider_setup::ask_for_models(
            &target,
            credential.as_deref(),
            LISTING_WAIT,
        )?)
    };
    if let Some(Answer::Silent(err)) = &answer
        && !target.offline
    {
        return Err(no_answer(&base_url, err));
    }
    let checked = matches!(answer, Some(Answer::Listed(_) | Answer::Unlisted(_)));
    let wanted = explicit
        .map(str::to_owned)
        .or_else(|| chosen_before(settings, name));
    let (model, note) = match choose_model(paths, &target, wanted, answer.as_ref()) {
        Choice::Model { id, note } => (Some(id), note),
        Choice::Ask(ids) if interactive => (Some(ask_model(&ids)?), None),
        Choice::Ask(ids) => (ids.into_iter().next(), None),
        Choice::Unknown(_) if !checked => (None, None),
        Choice::Unknown(why) if interactive && matches!(answer, Some(Answer::Unlisted(_))) => {
            println!("{why}");
            let id = read_line("model id: ")?;
            if id.is_empty() {
                return Err(no_model(name, &why));
            }
            (Some(id), None)
        }
        Choice::Unknown(why) => return Err(no_model(name, &why)),
    };
    save(paths, name, &base_url, credential.as_deref(), model.clone())?;
    Ok(Connected {
        provider: name.to_owned(),
        model,
        base_url,
        note,
        checked,
    })
}

/// Stores a connection: its credential, then its selection.
fn save(
    paths: &Paths,
    name: &str,
    base_url: &str,
    credential: Option<&str>,
    model: Option<String>,
) -> Result<()> {
    if let Some(credential) = credential {
        provider_setup::connect(paths, name, credential)?;
    }
    provider_setup::save_selection(
        paths,
        &provider_setup::Selection {
            provider: name.to_owned(),
            model,
            base_url: Some(base_url.to_owned()),
        },
    )
}

/// Returns the settings a connection is tried with: the endpoint's own, and
/// nothing that belongs to the provider configured until now.
fn target_settings(settings: &Settings, name: &str, base_url: &str) -> Settings {
    let same = settings.provider.as_str() == name;
    let mut target = settings.clone();
    target.provider = rune_core::config::parse_provider(name);
    target.base_url = Some(base_url.to_owned());
    target.anonymous = (same && settings.anonymous)
        || providers::lookup(name)
            .is_some_and(|entry| entry.credential == CredentialKind::AnonymousLoopback);
    if !same && settings.provider.is_configured() {
        target.api_key_env = None;
    }
    target
}

/// The error for an endpoint nothing answered at.
fn no_answer(base_url: &str, err: &RuneError) -> RuneError {
    let hint = if rune_net::transport::is_loopback_url(base_url) {
        "nothing was saved; start the server and run this again, or add --offline to save the \
         connection without checking it"
    } else {
        "nothing was saved; check the address and the network and run this again, or add \
         --offline to save the connection without checking it"
    };
    RuneError::new(
        err.code(),
        format!("{base_url} did not answer: {}", err.message()),
    )
    .with_hint(hint)
}

/// The error for an endpoint whose models cannot be named.
fn no_model(name: &str, why: &str) -> RuneError {
    RuneError::new(ErrorCode::InvalidConfiguration, why).with_hint(format!(
        "nothing was saved; name a model, as in `rune connect {name} --model <id>`"
    ))
}

/// Returns the model the user already has for a provider.
///
/// Another provider's model is never an answer: the endpoint does not serve it.
fn chosen_before(settings: &Settings, name: &str) -> Option<String> {
    let provider = rune_core::config::parse_provider(name);
    if settings.provider == provider && !settings.model.trim().is_empty() {
        return Some(settings.model.clone());
    }
    settings
        .configured_models
        .get(&rune_core::config::provider_key(&provider))
        .map(|model| model.id().to_owned())
        .filter(|model| !model.trim().is_empty())
}

/// How the model of a connection was settled.
#[derive(PartialEq, Eq, Debug)]
enum Choice {
    /// This one, with what is worth saying about it.
    Model { id: String, note: Option<String> },
    /// The endpoint serves several and nothing favours one, so the user picks.
    /// The first is the one to take when there is nobody to ask.
    Ask(Vec<String>),
    /// None can be named, for this reason.
    Unknown(String),
}

/// Settles which model a connection starts on.
///
/// In order: the one the user already has, the provider's default when the
/// account lists it, and the first listed model that takes tools. Without a
/// list it is the provider's default, and the note says so. `answer` is `None`
/// when the endpoint was not asked.
fn choose_model(
    paths: &Paths,
    target: &Settings,
    wanted: Option<String>,
    answer: Option<&Answer>,
) -> Choice {
    let name = target.provider.as_str();
    let default = provider_setup::default_model(name).map(str::to_owned);
    // `models.default` is the user's own choice for whatever has none of its
    // own, but only an endpoint that lists it can serve it.
    let any = target
        .configured_models
        .get("default")
        .map(|model| model.id().to_owned());
    let catalog = match answer {
        Some(Answer::Listed(catalog)) => catalog,
        Some(Answer::Unlisted(err) | Answer::Silent(err)) => {
            let why = format!("{name} did not list its models: {}.", err.message());
            return match (wanted, default.or(any)) {
                (Some(id), _) => Choice::Model {
                    id,
                    note: Some(why),
                },
                (None, Some(id)) => Choice::Model {
                    note: Some(format!("{why} Starting on {id}, the built-in default.")),
                    id,
                },
                (None, None) => Choice::Unknown(why),
            };
        }
        None => {
            return match wanted.or(default).or(any) {
                Some(id) => Choice::Model { id, note: None },
                None => Choice::Unknown(format!("{name} was not asked for its models.")),
            };
        }
    };

    // Gemini accepts a model under its resource name as well.
    let listed = |id: &String| {
        catalog
            .get(id.strip_prefix("models/").unwrap_or(id))
            .is_some()
    };
    if let Some(id) = wanted {
        let note = (!listed(&id)).then(|| format!("{name} does not list {id} for this account."));
        return Choice::Model { id, note };
    }
    if let Some(id) = any
        .filter(&listed)
        .or_else(|| default.clone().filter(&listed))
    {
        return Choice::Model { id, note: None };
    }
    let Some(first) = catalog.models.first() else {
        return match default {
            Some(id) => Choice::Model {
                note: Some(format!(
                    "{name} listed no models. Starting on {id}, the built-in default."
                )),
                id,
            },
            None => Choice::Unknown(format!("{name} answered but has no models yet.")),
        };
    };
    if let Some(default) = default {
        let id = provider_setup::first_with_tools(target, paths, catalog, LISTING_WAIT)
            .unwrap_or_else(|| first.id.clone());
        return Choice::Model {
            note: Some(format!(
                "{name} does not list {default} for this account, so {id} was chosen."
            )),
            id,
        };
    }
    // Nothing is known about a server of the user's own beyond what it says.
    let (able, rest): (Vec<_>, Vec<_>) = catalog
        .models
        .iter()
        .partition(|model| model.capabilities.tools);
    let ids: Vec<String> = able
        .into_iter()
        .chain(rest)
        .map(|model| model.id.clone())
        .collect();
    match ids.as_slice() {
        [only] => Choice::Model {
            id: only.clone(),
            note: None,
        },
        _ => Choice::Ask(ids),
    }
}

/// Asks which of an endpoint's models to start on. Enter takes the first.
fn ask_model(ids: &[String]) -> Result<String> {
    let first = ids.first().cloned().unwrap_or_default();
    println!("Choose a model (press Enter for {first}):");
    for (index, id) in ids.iter().enumerate() {
        println!("  {}  {id}", index.saturating_add(1));
    }
    let answer = read_line("model: ")?;
    if answer.is_empty() {
        return Ok(first);
    }
    answer
        .parse::<usize>()
        .ok()
        .and_then(|index| index.checked_sub(1))
        .and_then(|index| ids.get(index))
        .or_else(|| ids.iter().find(|id| **id == answer))
        .cloned()
        .ok_or_else(|| {
            RuneError::invalid_field("model", "choose a listed model by number or identifier")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_listed_order_matches_the_numbering_offered() {
        // A number is accepted as a choice, so the position in the printed list
        // has to be the position in the table.
        let rendered = providers::render_choices();
        for (position, entry) in providers::KNOWN_PROVIDERS.iter().enumerate() {
            assert!(
                rendered.contains(entry.name),
                "{} is not in the list",
                entry.name
            );
            assert!(
                providers::KNOWN_PROVIDERS
                    .get(position)
                    .is_some_and(|found| found.name == entry.name),
                "position {position} does not hold {}",
                entry.name
            );
        }
    }

    #[test]
    fn a_number_selects_the_entry_printed_with_it() {
        let rendered = providers::render_choices();
        assert!(rendered.contains("\n  4. deepseek "), "{rendered}");
        assert_eq!(
            resolve_choice("4").map(|entry| entry.name),
            Some("deepseek")
        );
        assert_eq!(
            resolve_choice(" 18 ").map(|entry| entry.name),
            Some("llamacpp")
        );
        assert!(resolve_choice("0").is_none());
        assert!(resolve_choice("19").is_none());
        assert_eq!(connection_name("4"), "deepseek");
    }

    #[test]
    fn an_alias_connects_under_the_preset_name() {
        assert_eq!(connection_name("kimi"), "moonshot");
        assert_eq!(connection_name("llama.cpp"), "llamacpp");
        assert_eq!(connection_name("deepseek"), "deepseek");
        // A dialect name selects that dialect, so it is not rewritten to the
        // entry it is listed under.
        assert_eq!(connection_name("responses"), "responses");
        assert_eq!(connection_name("my-self-hosted"), "my-self-hosted");
    }

    #[test]
    fn a_provider_without_a_default_asks_for_an_endpoint() {
        let entry = providers::lookup("chat_completions").expect("known");
        assert!(entry.base_url.is_none());
        assert!(entry.key_variable.is_some());
    }

    #[test]
    fn a_provider_with_a_default_does_not_need_one() {
        let entry = providers::lookup("anthropic").expect("known");
        assert_eq!(entry.base_url, Some("https://api.anthropic.com"));
    }
}

/// The rows a first start shows before anything is asked.
#[must_use]
pub const fn welcome(ready: bool) -> [&'static str; 3] {
    [
        "rune is a coding agent that works in this directory, in this terminal.",
        if ready {
            "it needs a model provider: press enter for the first one, or choose another."
        } else {
            "it needs a model provider: choose the one you have, then paste its key."
        },
        "esc leaves without changing anything.",
    ]
}

/// The provider picker's entries, each with its row: what this machine is
/// already set up for, then the rest of the table in order under its groups.
#[must_use]
pub fn first_run_choices(ready: &[Ready]) -> Vec<(&'static KnownProvider, String)> {
    let found = ready.iter().map(|found| {
        let model = found
            .entry
            .default_model
            .map(|model| format!(", starts on {model}"))
            .unwrap_or_default();
        let row = format!(
            "{:<10}  {}  {}{model}",
            "ready", found.entry.name, found.because
        );
        (found.entry, row)
    });
    let rest = providers::KNOWN_PROVIDERS
        .iter()
        .filter(|entry| entry.implemented)
        .filter(|entry| !ready.iter().any(|found| found.entry.name == entry.name))
        .map(|entry| {
            let group = match entry.group {
                providers::ProviderGroup::Direct => "direct",
                providers::ProviderGroup::Gateway => "gateway",
                providers::ProviderGroup::Compatible => "compatible",
                providers::ProviderGroup::Local => "local",
            };
            let row = format!("{group:<10}  {}  {}", entry.name, entry.summary);
            (entry, row)
        });
    found.chain(rest).collect()
}

/// One step of the first-run screen: the frame to draw and the caret.
type Draw<'a> = dyn FnMut(&[String], (u16, u16)) -> Result<()> + 'a;

/// What a picker or field step ended with.
enum Step<T> {
    Chosen(T),
    Left,
}

/// Runs a filtered picker until Enter chooses an entry or Escape leaves.
fn pick_one(
    reader: &mut rune_term::input::KeyReader,
    draw: &mut Draw<'_>,
    title: &str,
    items: Vec<String>,
    above: &[String],
) -> Result<Step<usize>> {
    use rune_term::input::KeyAction;
    let (_, height) = rune_term::shell::terminal_size().unwrap_or((80, 24));
    let window = usize::from(height)
        .saturating_sub(above.len().saturating_add(4))
        .clamp(3, 12);
    let mut picker = rune_term::picker::Picker::new(title, items, window).with_fuzzy();
    let theme = rune_term::theme::Theme::no_color();
    let depth = rune_term::theme::ColorDepth::Ansi16;
    reader.clear();
    loop {
        let mut frame: Vec<String> = above.to_vec();
        frame.push(picker.title().to_owned());
        frame.push(format!("> {}", reader.line()));
        frame.extend(picker.rows(&theme, depth));
        let row = u16::try_from(above.len().saturating_add(1)).unwrap_or(u16::MAX);
        let column = u16::try_from(reader.column().saturating_add(2)).unwrap_or(u16::MAX);
        draw(&frame, (row, column))?;
        match reader.read_key() {
            KeyAction::Submit => {
                if picker.selected().is_some() {
                    return Ok(Step::Chosen(picker.cursor()));
                }
            }
            KeyAction::Interrupt | KeyAction::Cancel | KeyAction::Escape => return Ok(Step::Left),
            KeyAction::Up => {
                picker.up();
            }
            KeyAction::Down => {
                picker.down();
            }
            KeyAction::Suspend => rune_term::modes::suspend(),
            _ => picker.set_query(reader.line()),
        }
    }
}

/// Runs a one-line field until Enter gives a value `check` accepts or Escape
/// leaves; a refused value shows `check`'s message under the field.
fn field(
    reader: &mut rune_term::input::KeyReader,
    draw: &mut Draw<'_>,
    title: &str,
    above: &[String],
    check: &dyn Fn(&str) -> std::result::Result<String, String>,
) -> Result<Step<String>> {
    use rune_term::input::KeyAction;
    reader.clear();
    let mut problem: Option<String> = None;
    loop {
        let mut frame: Vec<String> = above.to_vec();
        frame.push(title.to_owned());
        frame.push(format!("> {}", reader.line()));
        frame.extend(problem.clone());
        let row = u16::try_from(above.len().saturating_add(1)).unwrap_or(u16::MAX);
        let column = u16::try_from(reader.column().saturating_add(2)).unwrap_or(u16::MAX);
        draw(&frame, (row, column))?;
        match reader.read_key() {
            KeyAction::Submit => match check(reader.line().trim()) {
                Ok(value) => return Ok(Step::Chosen(value)),
                Err(message) => problem = Some(message),
            },
            KeyAction::Interrupt | KeyAction::Cancel | KeyAction::Escape => return Ok(Step::Left),
            KeyAction::Suspend => rune_term::modes::suspend(),
            _ => {}
        }
    }
}

/// The terminal below what is already there, where the first-run steps are
/// drawn.
struct Stage {
    inline: rune_term::inline::Inline,
    out: rune_term::inline::TerminalOutput,
}

impl Stage {
    fn new() -> Self {
        let (cols, rows) = rune_term::shell::terminal_size().unwrap_or((80, 24));
        let mut inline = rune_term::inline::Inline::new(cols);
        inline.set_max_rows(rows);
        Self {
            inline,
            out: rune_term::inline::TerminalOutput,
        }
    }

    fn draw(&mut self, lines: &[String], caret: (u16, u16)) -> Result<()> {
        if let Some((cols, rows)) = rune_term::shell::terminal_size() {
            self.inline.set_width(cols);
            self.inline.set_max_rows(rows);
        }
        let bytes = self.inline.frame(&rune_term::inline::Frame {
            prompt: lines,
            caret,
            ..rune_term::inline::Frame::default()
        });
        self.out.write_all(&bytes)?;
        self.out.flush()?;
        Ok(())
    }

    /// Takes the drawn step off the screen, so ordinary lines can follow.
    fn clear(&mut self) {
        let cleared = self.inline.clear();
        let _ = self.out.write_all(&cleared);
        let _ = self.out.flush();
    }
}

/// Runs one drawn step on a stage of its own, then clears it.
fn on_stage<T>(
    step: impl FnOnce(&mut rune_term::input::KeyReader, &mut Draw<'_>) -> Result<Step<T>>,
) -> Result<Step<T>> {
    let mut stage = Stage::new();
    let mut reader = rune_term::input::KeyReader::new();
    let result = step(&mut reader, &mut |lines, caret| stage.draw(lines, caret));
    stage.clear();
    result
}

/// Connects a provider on the first start, by choosing in pickers: provider,
/// endpoint when the preset has none, then the key (hidden) unless it is
/// exported. The model is the provider's default, or picked from the live list
/// of a server nothing is known about. Finishes with a check of the connection.
/// Returns `None` when the user left with Escape before anything was saved.
///
/// Nothing is sent to a provider before it is picked, and one that cannot be
/// reached leads back to the list unless its default model is known.
///
/// # Errors
///
/// Fails when the terminal cannot be drawn on or the key cannot be stored.
pub fn run_interactive_first(paths: &Paths, settings: &Settings) -> Result<Option<String>> {
    let ready = provider_setup::ready_connections();
    for line in welcome(!ready.is_empty()) {
        println!("{line}");
    }
    println!();
    let choices = first_run_choices(&ready);
    let mut above: Vec<String> = Vec::new();
    loop {
        let rows = choices.iter().map(|(_, row)| row.clone()).collect();
        let picked =
            on_stage(|reader, draw| pick_one(reader, draw, "choose a provider", rows, &above))?;
        let Step::Chosen(index) = picked else {
            return Ok(None);
        };
        let Some((entry, _)) = choices.get(index) else {
            return Ok(None);
        };
        match connect_first(paths, settings, entry)? {
            First::Connected => return Ok(Some(entry.name.to_owned())),
            First::Left => return Ok(None),
            First::Again(problem) => above = vec![problem],
        }
    }
}

/// What trying one provider on the first start came to.
enum First {
    Connected,
    Left,
    /// Nothing was saved, for this reason, so the list is shown again.
    Again(String),
}

/// Connects the provider picked on the first start.
fn connect_first(paths: &Paths, settings: &Settings, entry: &KnownProvider) -> Result<First> {
    let name = entry.name;
    let endpoint = if let Some(url) = entry.base_url {
        url.to_owned()
    } else {
        let check = |value: &str| {
            rune_net::transport::validate_url(value)
                .map(|()| value.trim_end_matches('/').to_owned())
                .map_err(|err| err.message().to_owned())
        };
        let above = [format!("provider  {name}")];
        let title = "endpoint (as in https://host/v1)";
        match on_stage(|reader, draw| field(reader, draw, title, &above, &check))? {
            Step::Chosen(url) => url,
            Step::Left => return Ok(First::Left),
        }
    };
    println!("provider  {name}");
    println!("endpoint  {endpoint}");

    let mut target = target_settings(settings, name, &endpoint);
    let credential = if target.anonymous {
        None
    } else if let Some(value) =
        provider_setup::environment_credential(name, target.api_key_env.as_deref())
    {
        println!("using the key exported in this shell");
        Some(value)
    } else {
        // The key is read outside the drawn frame, with echo off.
        let value = read_credential(&format!(
            "paste your {} for {name} (hidden): ",
            entry.credential_label()
        ))?;
        if value.is_empty() {
            return Err(RuneError::new(
                ErrorCode::AuthenticationRequired,
                "no credential was given",
            )
            .with_hint("run rune again and paste the key"));
        }
        Some(value)
    };

    let answer = if target.offline && !rune_net::transport::is_loopback_url(&endpoint) {
        None
    } else {
        println!("checking {name} by listing its models...");
        Some(provider_setup::ask_for_models(
            &target,
            credential.as_deref(),
            LISTING_WAIT,
        )?)
    };
    let wanted = chosen_before(settings, name);
    let (model, note) = match choose_model(paths, &target, wanted, answer.as_ref()) {
        Choice::Model { id, note } => (id, note),
        Choice::Ask(ids) => {
            let title = format!("choose a model from {name}");
            let first = ids.first().cloned().unwrap_or_default();
            let rows = ids.clone();
            let picked = on_stage(|reader, draw| pick_one(reader, draw, &title, rows, &[]))?;
            // Leaving the list takes the model Enter would have.
            let id = match picked {
                Step::Chosen(index) => ids.get(index).cloned().unwrap_or(first),
                Step::Left => first,
            };
            (id, None)
        }
        Choice::Unknown(why) if matches!(answer, Some(Answer::Unlisted(_))) => {
            let above = [why.clone()];
            let check = |value: &str| {
                if value.is_empty() {
                    Err("type a model id".to_owned())
                } else {
                    Ok(value.to_owned())
                }
            };
            match on_stage(|reader, draw| field(reader, draw, "model id", &above, &check))? {
                Step::Chosen(id) => (id, None),
                Step::Left => return Ok(First::Again(why)),
            }
        }
        Choice::Unknown(why) => return Ok(First::Again(why)),
    };
    save(
        paths,
        name,
        &endpoint,
        credential.as_deref(),
        Some(model.clone()),
    )?;
    println!("model     {model}");
    if let Some(note) = note {
        println!("{note}");
    }
    // A provider that could not be reached a moment ago is not waited for
    // again: the first message says whether it is back.
    if matches!(answer, Some(Answer::Listed(_) | Answer::Unlisted(_))) {
        println!("checking {name} with one short tool call...");
        target.model.clone_from(&model);
        println!("{}", round_trip_row(&target, paths, name, &model));
    }
    Ok(First::Connected)
}

/// What the session says when the endpoint refused the pasted key.
const REFUSED_KEY: &str = "the key was refused; run /connect in the session to paste another";

/// One short tool round trip with the new connection, as one row and a hint.
fn round_trip_row(settings: &Settings, paths: &Paths, name: &str, model: &str) -> String {
    let workspace = std::env::current_dir()
        .ok()
        .and_then(|dir| camino::Utf8PathBuf::from_path_buf(dir).ok())
        .unwrap_or_else(|| camino::Utf8PathBuf::from("."));
    match crate::diagnostics::provider_check(settings, paths, &workspace) {
        Ok(report) => match report.first_failure() {
            None => format!("ok: {model} answered and called a tool"),
            Some(check) => {
                let hint = if check.name == "authenticated" {
                    REFUSED_KEY.to_owned()
                } else {
                    format!("rune doctor --provider {name} shows every check")
                };
                format!("failed: {}: {}\n{hint}", check.name, check.detail)
            }
        },
        Err(err) => format!("failed: {}", err.message()),
    }
}

#[cfg(test)]
mod first_run_tests {
    use super::*;

    #[test]
    fn the_first_list_carries_group_labels() {
        let items: Vec<String> = first_run_choices(&[])
            .into_iter()
            .map(|(_, row)| row)
            .collect();
        assert!(
            items
                .iter()
                .any(|item| item.starts_with("direct      anthropic  ")),
            "{items:?}"
        );
        assert!(
            items
                .iter()
                .any(|item| item.starts_with("compatible  chat_completions  ")),
            "{items:?}"
        );
        let implemented = providers::KNOWN_PROVIDERS
            .iter()
            .filter(|entry| entry.implemented)
            .count();
        assert_eq!(items.len(), implemented);
    }

    #[test]
    fn what_is_ready_comes_first_and_the_rest_stays_reachable() {
        let entry = providers::lookup("deepseek").expect("known");
        let choices = first_run_choices(&[Ready {
            entry,
            because: "DEEPSEEK_API_KEY is set".to_owned(),
        }]);
        assert_eq!(
            choices
                .first()
                .map(|(entry, row)| (entry.name, row.as_str())),
            Some((
                "deepseek",
                "ready       deepseek  DEEPSEEK_API_KEY is set, starts on deepseek-flash"
            ))
        );
        assert_eq!(choices.len(), providers::KNOWN_PROVIDERS.len());
        let named = |name: &str| {
            choices
                .iter()
                .filter(|(entry, _)| entry.name == name)
                .count()
        };
        assert_eq!((named("deepseek"), named("anthropic")), (1, 1));
    }
}

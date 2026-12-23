//! The interactive provider connection.
//!
//! Connecting is a conversation rather than an argument list, because a user who
//! has just installed the harness does not know which providers exist or what
//! each one needs. The command lists them, takes a choice, and takes any
//! required credential, so nothing has to be read from documentation first.
//!
//! Questions are asked through [`Answers`], so the same flow is driven by a
//! terminal, a pipe, a test, or a session that already owns the input. Nothing
//! here decides whether to be interactive: the caller does, because a machine
//! caller supplies its answer through the environment and must never block on a
//! terminal that will not answer.

use std::io::Write as _;
use std::time::Duration;

use rune_core::config::{Layer, Settings};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::paths::Paths;
use rune_net::chatgpt::USAGE_PAGE;
use rune_net::providers::{self, CredentialKind, KnownProvider};

use crate::config_lines::Edit;
use crate::provider_setup::{self, Answer, Ready};

/// Where the numbered questions are answered from.
pub trait Answers {
    /// Shows `prompt` and reads one line, trimmed, or `None` when there is
    /// none: pressing Enter is an answer, and a closed stream is not.
    fn line(&mut self, prompt: &str) -> Result<Option<String>>;

    /// Reads a key after `prompt`, without echo where a terminal can hide it.
    /// Empty when none was given.
    fn secret(&mut self, prompt: &str) -> Result<String>;
}

/// Shows a question's prompt, which the answer is typed after.
fn show_prompt(prompt: &str) {
    let mut out = std::io::stdout();
    let _ = write!(out, "{prompt}");
    let _ = out.flush();
}

/// Answers from standard input, for a command that owns it.
#[derive(Debug)]
pub struct StandardInput;

impl Answers for StandardInput {
    fn line(&mut self, prompt: &str) -> Result<Option<String>> {
        show_prompt(prompt);
        let mut line = String::new();
        let read = std::io::BufRead::read_line(&mut std::io::stdin().lock(), &mut line).map_err(
            |err| RuneError::new(ErrorCode::Internal, format!("could not read input: {err}")),
        )?;
        Ok((read > 0).then(|| line.trim().to_owned()))
    }

    fn secret(&mut self, prompt: &str) -> Result<String> {
        use std::io::IsTerminal as _;

        if std::io::stdin().is_terminal() {
            read_hidden(prompt)
        } else {
            Ok(self.line(prompt)?.unwrap_or_default())
        }
    }
}

/// Answers from the lines a session reads, so a question asked inside it does
/// not compete with the session for the same input.
pub struct SessionLines<'a>(pub &'a mut dyn rune_term::shell::InputSource);

impl std::fmt::Debug for SessionLines<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("SessionLines").finish_non_exhaustive()
    }
}

impl Answers for SessionLines<'_> {
    fn line(&mut self, prompt: &str) -> Result<Option<String>> {
        show_prompt(prompt);
        Ok(self.0.next_line()?.map(|line| line.trim().to_owned()))
    }

    fn secret(&mut self, prompt: &str) -> Result<String> {
        use std::io::IsTerminal as _;

        // No line is being waited for between two questions, so the key can be
        // read with echo off.
        if std::io::stdin().is_terminal() {
            read_hidden(prompt)
        } else {
            Ok(self.line(prompt)?.unwrap_or_default())
        }
    }
}

/// Reads a key at the terminal without echo.
///
/// An echoed key stays on screen and in the terminal's scrollback.
fn read_hidden(prompt: &str) -> Result<String> {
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

/// What the question for a provider was answered with.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Picked {
    /// This provider.
    Provider(&'static KnownProvider),
    /// Several words, which no provider is called: a message typed early.
    Message(String),
    /// Nothing, or the end of the input.
    Nothing,
}

/// The answer that shows every provider.
const MORE: &str = "more";

/// Asks which provider to connect, and returns the one chosen.
///
/// An empty answer is an error rather than a default, because connecting a
/// provider the user did not choose would send their credential somewhere they
/// never named.
pub fn choose_provider(answers: &mut dyn Answers) -> Result<&'static KnownProvider> {
    choose_among(&[], answers)
}

/// Asks which provider to connect first, offering the ones this machine is
/// already set up for: Enter alone takes the first of them, whose key or server
/// is named above the question.
pub fn choose_first_provider(answers: &mut dyn Answers) -> Result<&'static KnownProvider> {
    choose_among(&provider_setup::ready_connections(), answers)
}

fn choose_among(ready: &[Ready], answers: &mut dyn Answers) -> Result<&'static KnownProvider> {
    match pick(ready, answers)? {
        Picked::Provider(entry) => Ok(entry),
        Picked::Message(text) => Err(unknown_provider(&text)),
        Picked::Nothing => Err(RuneError::new(
            ErrorCode::InvalidConfiguration,
            "no provider was chosen",
        )
        .with_hint("name a provider, as in `rune connect anthropic`")),
    }
}

/// Shows the short list and asks for one of it, or for the whole list first.
///
/// # Errors
///
/// Fails when the answer is one word that names no provider, and when the input
/// cannot be read.
pub fn pick(ready: &[Ready], answers: &mut dyn Answers) -> Result<Picked> {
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
    println!("{}", providers::render_common());
    println!("     {MORE:<10}  every other provider");
    println!();

    loop {
        let answer = answers.line("provider: ")?;
        return match (answer.as_deref(), ready.first()) {
            (Some(""), Some(first)) => Ok(Picked::Provider(first.entry)),
            (None | Some(""), _) => Ok(Picked::Nothing),
            (Some(answer), _) if answer.eq_ignore_ascii_case(MORE) => {
                println!();
                println!("{}", providers::render_choices());
                println!();
                continue;
            }
            (Some(answer), _) => match resolve_choice(answer) {
                Some(entry) => Ok(Picked::Provider(entry)),
                None if answer.contains(char::is_whitespace) => {
                    Ok(Picked::Message(answer.to_owned()))
                }
                None => Err(unknown_provider(answer)),
            },
        };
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
pub fn ask_credential(name: &str, answers: &mut dyn Answers) -> Result<String> {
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

    let value = answers.secret(&format!("{label}: "))?;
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

/// Asks for the endpoint a provider needs when it has no default.
///
/// Takes the name rather than a table entry, because a provider the user named
/// themselves has no entry and still needs an endpoint.
pub fn ask_endpoint(name: &str, answers: &mut dyn Answers) -> Result<String> {
    println!();
    println!("{name} is served by many hosts, so give the endpoint to use.");
    println!("Include the version path, as in `https://host/v1`.");
    println!();

    let value = answers.line("endpoint: ")?.unwrap_or_default();
    if value.is_empty() {
        return Err(
            RuneError::new(ErrorCode::InvalidConfiguration, "no endpoint was given")
                .with_hint("give the base URL of the endpoint, or set `base_url` in the config"),
        );
    }
    // Validated before anything is stored, so a typo is refused while the user
    // is still looking at the prompt rather than at the first request. Whether
    // plain HTTP to a private address is agreed to is asked next.
    let private = rune_net::transport::private_http_host(&value);
    rune_net::transport::validate_url_agreed(&value, private.as_deref())?;
    Ok(value)
}

/// Settles whether a connection may use plain HTTP to a private address, and
/// returns the settings to connect with.
///
/// The user is asked every time such an address is connected, unless they said
/// so with `--plain-http`. Without anyone to ask it is refused, as every other
/// plain address is.
///
/// # Errors
///
/// Fails when the address is one that needs agreement and there is none.
pub fn agree_to_plain_http(
    settings: &Settings,
    name: &str,
    base_url: &str,
    accepted: bool,
    answers: Option<&mut dyn Answers>,
) -> Result<Settings> {
    let mut settings = settings.clone();
    let Some(host) = rune_net::transport::private_http_host(base_url) else {
        return Ok(settings);
    };
    let warning = provider_setup::plain_http_warning(&host);
    if accepted {
        eprintln!("rune: warning: {warning}");
    } else {
        let Some(answers) = answers else {
            return rune_net::transport::validate_url(base_url).map(|()| settings);
        };
        println!();
        println!("Warning: {warning}.");
        let answer = answers
            .line("Use this address anyway? [y/N] ")?
            .unwrap_or_default();
        if !matches!(answer.to_ascii_lowercase().as_str(), "y" | "yes") {
            return Err(RuneError::new(
                ErrorCode::Cancelled,
                "nothing was saved: the address was not accepted",
            )
            .with_hint(
                "put the server behind HTTPS, or reach it through a tunnel to this machine",
            ));
        }
    }
    settings
        .providers
        .entry(name.to_owned())
        .or_default()
        .plain_http = Some(host);
    Ok(settings)
}

/// How long an endpoint has to list its models before the way in goes on
/// without the list.
pub const LISTING_WAIT: Duration = Duration::from_secs(5);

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
    /// Whether requests carry no key.
    pub anonymous: bool,
    /// What the user should know about how the model was chosen.
    pub note: Option<String>,
    /// Whether the endpoint answered. An offline connection was not checked.
    pub checked: bool,
}

/// Connects a provider in one flow and reports what was written.
///
/// Returns what was connected, so the caller can act on it without deciding
/// again which provider that was.
pub fn run(
    paths: &Paths,
    settings: &Settings,
    entry: &KnownProvider,
    answers: &mut dyn Answers,
) -> Result<Connected> {
    let name = entry.name.to_owned();
    let endpoint = match entry.base_url {
        Some(_) if crate::chatgpt::signs_in(&name) => crate::chatgpt::api_url(),
        // Connecting the provider in use again, to replace its key, keeps an
        // address the user set for it.
        Some(url) => provider_setup::inherited_endpoint(
            &settings.provider,
            settings.base_url.as_deref(),
            &name,
        )
        .unwrap_or_else(|| url.to_owned()),
        None => ask_endpoint(&name, answers)?,
    };
    let settings = &agree_to_plain_http(settings, &name, &endpoint, false, Some(&mut *answers))?;
    let connected = establish(paths, settings, &name, endpoint, None, Some(answers))?;
    println!();
    report(&connected);
    Ok(connected)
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
    if crate::chatgpt::signs_in(provider) {
        println!("requests now use your ChatGPT plan; manage usage at {USAGE_PAGE}");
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
/// `explicit` is a model the user named; `answers` is there when someone can be
/// asked.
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
    mut answers: Option<&mut dyn Answers>,
) -> Result<Connected> {
    let target = target_settings(settings, name, &base_url);
    let agreed = provider_setup::agreed_plain_http(&target, &base_url);
    let signs_in = crate::chatgpt::signs_in(name);
    let credential = if target.anonymous {
        rune_net::transport::Endpoint::anonymous_agreed(&base_url, agreed.as_deref())?;
        None
    } else if signs_in {
        None
    } else {
        let variable = target.api_key_env.as_deref();
        match (
            provider_setup::environment_credential(name, variable),
            answers.as_deref_mut(),
        ) {
            (Some(value), _) => Some(value),
            (None, Some(answers)) => Some(ask_credential(name, answers)?),
            // A machine caller supplies the variable rather than blocking on a
            // terminal that will not answer. Without it, a credential this
            // provider already has is kept; with neither, the connection is
            // refused rather than reported as made when no request could
            // succeed.
            (None, None) => Some(
                rune_net::auth::resolve(paths, name, variable)?
                    .ok_or_else(|| rune_net::auth::missing_credential_error(name, variable))?
                    .expose()
                    .to_owned(),
            ),
        }
    };

    let answer = if signs_in {
        crate::chatgpt::models(paths, &target, answers.is_some())?
    } else if target.offline && !rune_net::transport::is_loopback_url(&base_url) {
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
    let choice = choose_model(paths, &target, wanted, answer.as_ref());
    let (model, note) = match (choice, answers) {
        (Choice::Model { id, note }, _) => (Some(id), note),
        (Choice::Ask(ids), Some(answers)) => (Some(ask_model(&ids, answers)?), None),
        (Choice::Ask(ids), None) => (ids.into_iter().next(), None),
        (Choice::Unknown(_), _) if !checked => (None, None),
        (Choice::Unknown(why), Some(answers)) if matches!(answer, Some(Answer::Unlisted(_))) => {
            println!("{why}");
            let id = answers.line("model id: ")?.unwrap_or_default();
            if id.is_empty() {
                return Err(no_model(name, &why));
            }
            (Some(id), None)
        }
        (Choice::Unknown(why), _) => return Err(no_model(name, &why)),
    };
    save(&target, paths, credential.as_deref(), model.clone())?;
    save_plain_http(paths, name, agreed.as_deref())?;
    if let Some(Answer::Listed(catalog)) = &answer {
        crate::connections::remember_models(paths, &target, &catalog.models);
    }
    Ok(Connected {
        provider: name.to_owned(),
        model,
        base_url,
        anonymous: target.anonymous,
        note,
        checked,
    })
}

/// Stores a connection that was tried with `target`: its credential, then its
/// selection.
pub fn save(
    target: &Settings,
    paths: &Paths,
    credential: Option<&str>,
    model: Option<String>,
) -> Result<()> {
    let name = target.provider.as_str();
    if let Some(credential) = credential {
        provider_setup::connect(paths, name, credential)?;
    }
    // A variable or an anonymous connection the user set stays as they set it,
    // wherever that was, so neither is written down here.
    provider_setup::save_selection(
        paths,
        &provider_setup::Selection {
            api_key_env: None,
            anonymous: false,
            ..selection(target, model.clone())
        },
    )?;
    let mut saved = target.clone();
    saved.model = model.unwrap_or_default();
    crate::connections::remember(paths, &saved);
    Ok(())
}

/// What selecting the connection `target` describes writes, with a model.
#[must_use]
pub fn selection(target: &Settings, model: Option<String>) -> provider_setup::Selection {
    provider_setup::Selection {
        provider: rune_core::config::provider_key(&target.provider),
        model,
        base_url: provider_setup::configured_base_url(target),
        api_key_env: target.api_key_env.clone(),
        anonymous: target.anonymous,
    }
}

/// Stores which address a connection may reach over plain HTTP, and takes back
/// what an earlier connection of this name was allowed.
fn save_plain_http(paths: &Paths, name: &str, agreed: Option<&str>) -> Result<()> {
    let key = ["providers", name, "plain_http"];
    crate::config_edit::change(&crate::config_edit::user_file(paths), |document| {
        let held = document
            .get("providers")
            .and_then(|providers| providers.get(name)?.get("plain_http"))
            .is_some();
        match agreed {
            Some(host) => vec![Edit::set(&key, toml::Value::String(host.to_owned()))],
            None if held => vec![Edit::remove(&key)],
            None => Vec::new(),
        }
    })
}

/// Returns the settings a connection is tried with: the endpoint's own, and
/// nothing that belongs to the provider configured until now.
#[must_use]
pub fn target_settings(settings: &Settings, name: &str, base_url: &str) -> Settings {
    let same = settings.provider.as_str() == name;
    let mut target = settings.clone();
    target.provider = rune_core::config::parse_provider(name);
    target.base_url = Some(base_url.to_owned());
    if target.base_url != settings.base_url {
        // Chosen now, whatever the environment said for the one before.
        target.sources.record("base_url", Layer::User);
    }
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
pub fn chosen_before(settings: &Settings, name: &str) -> Option<String> {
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
pub enum Choice {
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
pub fn choose_model(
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
fn ask_model(ids: &[String], answers: &mut dyn Answers) -> Result<String> {
    let first = ids.first().cloned().unwrap_or_default();
    println!("Choose a model (press Enter for {first}):");
    for (index, id) in ids.iter().enumerate() {
        println!("  {}  {id}", index.saturating_add(1));
    }
    let answer = answers.line("model: ")?.unwrap_or_default();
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
        assert!(rendered.contains("\n  5. deepseek "), "{rendered}");
        assert_eq!(
            resolve_choice("5").map(|entry| entry.name),
            Some("deepseek")
        );
        assert_eq!(
            resolve_choice(" 19 ").map(|entry| entry.name),
            Some("llamacpp")
        );
        assert!(resolve_choice("0").is_none());
        assert!(resolve_choice("20").is_none());
        assert_eq!(connection_name("5"), "deepseek");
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

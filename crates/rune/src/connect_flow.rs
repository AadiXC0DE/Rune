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

use rune_core::config::{ACCOUNT_SEPARATOR, Layer, Settings, is_account};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::paths::Paths;
use rune_core::secrets::{holds_key, key_among, token_kind, unwrapped};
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

    /// Whether a person is there to answer once more. What a script wrote was
    /// written before the answer went wrong, so its next line is not another try.
    fn can_try_again(&self) -> bool {
        use std::io::IsTerminal as _;

        std::io::stdin().is_terminal()
    }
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

/// Said to a key given where a provider is asked for.
pub const KEY_TOO_EARLY: &str = "That looks like an API key, so it was not kept or sent. Choose its provider first; the key is asked for after that.";

/// Said to a key that was typed as a part of a command.
pub const KEY_IN_HISTORY: &str = "if you typed it as a command, it is in the history of your shell now: \
                              delete it there, or make a new one";

/// The longest name of a provider that an error repeats.
const LONGEST_NAME: usize = 40;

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
pub fn choose_first_provider(
    paths: &Paths,
    answers: &mut dyn Answers,
) -> Result<&'static KnownProvider> {
    choose_among(&provider_setup::ready_connections(paths), answers)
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
    println!("     {MORE:<10}  every other provider, and the address of your own");
    println!();
    println!("Nothing yet? Ollama (ollama.com) runs models on this computer, and OpenRouter");
    println!("(openrouter.ai) has some that cost nothing; their names end in :free.");
    println!();

    // A number is one of the list that was shown last.
    let mut short = true;
    loop {
        let answer = answers.line("provider: ")?;
        return match (answer.as_deref(), ready.first()) {
            (Some(""), Some(first)) => Ok(Picked::Provider(first.entry)),
            (None | Some(""), _) => Ok(Picked::Nothing),
            (Some(answer), _) if answer.eq_ignore_ascii_case(MORE) => {
                println!();
                println!("{}", providers::render_choices());
                println!();
                short = false;
                continue;
            }
            (Some(answer), _) if short && answer.parse::<usize>().is_ok() => {
                let at = answer.parse::<usize>().unwrap_or_default();
                match at.checked_sub(1).and_then(|at| providers::common().nth(at)) {
                    Some(entry) => Ok(Picked::Provider(entry)),
                    None => Err(unknown_provider(answer)),
                }
            }
            (Some(answer), _) if holds_key(answer) && resolve_choice(answer).is_none() => {
                println!();
                println!("{KEY_TOO_EARLY}");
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

/// How a provider is called in a sentence. The one for any other service has the name
/// of a protocol, which nobody chose.
#[must_use]
pub fn spoken(name: &str) -> &str {
    if name == OWN_SERVER {
        "your own server"
    } else {
        name
    }
}

/// The provider for a service that has no entry of its own.
pub const OWN_SERVER: &str = "chat_completions";

/// What stands for the key of a server that needs none and is not on this machine: it
/// is sent, and nobody looks at it.
const NO_KEY: &str = "none";

/// Whether a server may need no key, so that an empty answer is one.
#[must_use]
pub fn may_need_no_key(name: &str) -> bool {
    providers::lookup(name).is_none_or(|entry| entry.base_url.is_none())
}

/// Proposes a name for a server from its address: `corp` for `llm.corp.example`, the
/// number for one that has no name, `local` for this machine. `taken` says that another
/// server has it.
#[must_use]
pub fn propose_name(base_url: &str, taken: &dyn Fn(&str) -> bool) -> String {
    let place = rune_net::transport::authority(base_url);
    let host = place.rsplit_once(':').map_or(place, |(host, _)| host);
    let host = host.trim_matches(['[', ']']).to_ascii_lowercase();
    let labels: Vec<&str> = host.split('.').collect();
    let name = if rune_net::transport::is_loopback_url(base_url) {
        "local"
    } else if host.parse::<std::net::IpAddr>().is_ok() {
        &host
    } else {
        // The name before the ending, which can have two parts, as in `corp.co.uk`.
        let mut before = labels.iter().rev().skip(1);
        let name = before.next().copied().unwrap_or(&host);
        match before.next() {
            Some(longer) if name.len() <= 3 && labels.last().is_some_and(|end| end.len() == 2) => {
                longer
            }
            _ => name,
        }
    };
    let name: String = name
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .take(24)
        .collect();
    let mut proposed = name.clone();
    for at in 2..100 {
        if own_name(&proposed).is_ok() && !taken(&proposed) {
            break;
        }
        proposed = format!("{name}-{at}");
    }
    proposed
}

/// The name of a server of the user's own, or why it cannot be one: a provider of the
/// table is found by its name, and an account has an `@`.
pub fn own_name(typed: &str) -> std::result::Result<String, String> {
    let name = typed.trim().to_ascii_lowercase();
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"-_".contains(&byte);
    if name.is_empty() || name.len() > providers::MAX_ACCOUNT_NAME || !name.bytes().all(plain) {
        return Err("use letters, digits, - and _, at most 32 of them".to_owned());
    }
    if let Some(why) = meant_otherwise(typed.trim()) {
        return Err(why);
    }
    if providers::lookup(&name).is_some() {
        return Err(format!("{name} is the name of a provider; choose another"));
    }
    Ok(name)
}

/// Why a name cannot be that of a server of the user's own, beside the names of providers.
/// The key of a search service is found by its name, and what is chosen for `default`
/// holds for every provider.
fn meant_otherwise(name: &str) -> Option<String> {
    if holds_key(name) {
        Some("that looks like an API key, not a name".to_owned())
    } else if let Some(service) = crate::search_service::Service::named(name) {
        Some(format!(
            "{} is the name of a search service; choose another",
            service.name()
        ))
    } else if name.eq_ignore_ascii_case("default") {
        Some("default means every provider; choose another".to_owned())
    } else {
        None
    }
}

/// Whether another server than the one at this address has a name already.
#[must_use]
pub fn is_taken(paths: &Paths, settings: &Settings, name: &str, base_url: &str) -> bool {
    let known = crate::connections::Connections::load(paths);
    (known.has(name) || settings.provider.as_str() == name)
        && !is_known(paths, settings, name, base_url)
}

/// The error for a name that is neither a preset nor a configured provider.
pub fn unknown_provider(name: &str) -> RuneError {
    if holds_key(name) {
        return RuneError::new(ErrorCode::InvalidConfiguration, KEY_TOO_EARLY)
            .with_hint(KEY_IN_HISTORY);
    }
    // Nobody calls a provider so, and it may be a secret of a kind Rune does not know.
    if name.chars().count() > LONGEST_NAME {
        return RuneError::new(
            ErrorCode::InvalidConfiguration,
            "that is not a provider this build knows",
        )
        .with_hint("run `rune connect` to see the list");
    }
    let hint = match name.trim().to_ascii_lowercase().as_str() {
        "aws" | "bedrock" | "azure" | "foundry" | "vertex" => {
            "clouds have no entry of their own; an address there that speaks the protocol of \
             OpenAI connects as `rune connect <name> --url <address>`"
                .to_owned()
        }
        "copilot" => {
            "Rune cannot use a Copilot plan; `rune connect` shows what it can use".to_owned()
        }
        name => {
            let similar: Vec<String> = providers::similar(name)
                .iter()
                .map(|name| format!("`{name}`"))
                .collect();
            if similar.is_empty() {
                "run `rune connect` to see the list, or `rune connect chat_completions` for any \
                 other OpenAI-compatible service"
                    .to_owned()
            } else {
                format!("did you mean {}?", similar.join(" or "))
            }
        }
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
/// order and reaching for the number is natural. An account is named as
/// `anthropic@work`, or as on the command line, `anthropic --as work`.
#[must_use]
pub fn resolve_choice(answer: &str) -> Option<&'static KnownProvider> {
    let answer = answer.trim();
    if let Some((provider, account)) = answer.split_once(" --as ") {
        return named_account(resolve_choice(provider)?.name, account).ok();
    }
    if is_account(answer) {
        return providers::account(answer);
    }
    if let Ok(index) = answer.parse::<usize>() {
        return index
            .checked_sub(1)
            .and_then(|position| providers::KNOWN_PROVIDERS.get(position));
    }
    providers::lookup(answer).or_else(|| providers::lookup(nickname(answer)?))
}

/// The provider people mean by a name that is none of its own in the settings.
fn nickname(name: &str) -> Option<&'static str> {
    match name.trim().to_ascii_lowercase().as_str() {
        "claude" => Some("anthropic"),
        "gpt" => Some("openai"),
        _ => None,
    }
}

/// Returns the entry of a provider named inside a session: one of the table, one of
/// its accounts, or a server the user gave a name of its own.
#[must_use]
pub fn known_entry(
    paths: &Paths,
    settings: &Settings,
    name: &str,
) -> Option<&'static KnownProvider> {
    let name = name.trim();
    // A server the user called so comes first.
    let own = || {
        let own = matches!(
            rune_core::config::parse_provider(name),
            rune_core::config::Provider::Named(_)
        ) && !is_account(name);
        let known = settings.provider.as_str() == name
            || crate::connections::Connections::load(paths)
                .address(name)
                .is_some();
        (own && known && providers::lookup(name).is_none()).then(|| providers::own_server(name))
    };
    own().or_else(|| resolve_choice(name))
}

/// Where a server the user gave a name of its own is, when it was connected before.
#[must_use]
pub fn known_address(paths: &Paths, settings: &Settings, name: &str) -> Option<String> {
    if providers::lookup(name).is_some() {
        return None;
    }
    provider_setup::inherited_endpoint(&settings.provider, settings.base_url.as_deref(), name)
        .or_else(|| {
            let known = crate::connections::Connections::load(paths);
            known.address(name).map(str::to_owned)
        })
}

/// Where a provider would be reached: where it is, or else where everybody finds it.
#[must_use]
pub fn address_of(paths: &Paths, settings: &Settings, entry: &KnownProvider) -> Option<String> {
    let known = crate::connections::Connections::load(paths);
    provider_setup::inherited_endpoint(&settings.provider, settings.base_url.as_deref(), entry.name)
        .or_else(|| known.address(entry.name).map(str::to_owned))
        .or_else(|| Some(provider_setup::own_address(entry.name, entry.base_url?)))
}

/// Returns the entry the account the user calls `account` at a provider is
/// connected with.
///
/// # Errors
///
/// Fails for a provider people have no accounts at that Rune knows, and for a
/// name that is not one word.
pub fn named_account(provider: &str, account: &str) -> Result<&'static KnownProvider> {
    let invalid = |why: String| RuneError::invalid_field("--as", why);
    let known = providers::lookup(provider)
        .filter(|_| !is_account(provider))
        .ok_or_else(|| invalid(format!("`{provider}` is not a provider this build knows")))?;
    let name = format!("{}{ACCOUNT_SEPARATOR}{}", known.name, account.trim());
    if let Some(entry) = providers::account(&name).filter(|_| !holds_key(account)) {
        return Ok(entry);
    }
    Err(
        if providers::account(&format!("{}@x", known.name)).is_none() {
            invalid(format!("{} has no accounts to tell apart", known.name)).with_hint(
                "give another server a name of its own: `rune connect <name> --url <address>`",
            )
        } else if holds_key(account) {
            invalid("that looks like an API key, not the name of an account".to_owned())
                .with_hint(KEY_IN_HISTORY)
        } else {
            invalid(format!("`{account}` cannot be the name of an account")).with_hint(format!(
            "use letters, digits, `-`, `_` and `.`, at most {} of them, as in `rune connect {} --as work`",
            providers::MAX_ACCOUNT_NAME,
            known.name
        ))
        },
    )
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
                || is_account(entry.name)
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

/// The provider name a connection at an address given with it writes. Whoever gives an
/// address and calls it `claude` names a server of their own and not the vendor, whose key
/// must not go there.
///
/// # Errors
///
/// Fails for a name that means something else already.
pub fn name_at_address(named: &str) -> Result<String> {
    if let Some(why) = meant_otherwise(named.trim()) {
        return Err(RuneError::invalid_field("name", why));
    }
    if nickname(named).is_some() {
        return Ok(named.trim().to_ascii_lowercase());
    }
    Ok(connection_name(named))
}

/// Asks for the credential of a provider, explaining where it comes from.
///
/// `variable` is one that could supply it and is not set, so it is named as the
/// other way to connect rather than as something to fall back on. A provider
/// the table does not describe is asked for an API key.
fn ask_credential(name: &str, variable: Option<&str>, answers: &mut dyn Answers) -> Result<Key> {
    let label = credential_label(name);

    println!();
    println!("Paste your {label} for {name}.");
    if let Some(page) = key_page(name) {
        println!("Make one at {page}");
    }
    println!("It is kept in {KEPT_IN} and never printed again.");
    if let Some(why) = rune_net::auth::exported_for_another(name) {
        println!("{why}.");
    }
    if let Some(variable) = variable {
        println!("To read it from ${variable} instead, export it and run this again.");
    }
    if may_need_no_key(name) {
        println!("Press Enter alone if the server needs none.");
    }
    println!();

    let value = answers.secret(&format!("{label}: "))?;
    if value.is_empty() && may_need_no_key(name) {
        return Ok(Key::none());
    }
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
    Ok(Key::typed(&value))
}

/// Where a key that was given is kept. The file has the rights of its folder on Windows,
/// and others may have a part in those.
pub const KEPT_IN: &str = if cfg!(windows) {
    "a file on this computer"
} else {
    "a file on this computer that only you can read"
};

/// Where a key of a provider is made.
fn key_page(name: &str) -> Option<&'static str> {
    providers::lookup(name)?.key_page
}

/// How the credential of a provider is called when it is asked for.
fn credential_label(name: &str) -> &'static str {
    providers::lookup(name).map_or("API key", |entry| entry.credential_label())
}

/// A key a connection is tried with.
#[derive(Clone)]
pub struct Key {
    pub value: String,
    pub from: KeyFrom,
    /// What it was pasted with, when that was more than the key.
    pub around: Option<String>,
}

/// Where a key was found.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum KeyFrom {
    /// In this variable.
    Variable(String),
    /// Where an earlier connection stored it.
    Stored,
    /// The user gave it just now.
    Given,
}

impl Key {
    /// What a server that needs no key is tried with.
    #[must_use]
    pub fn none() -> Self {
        Self::given(NO_KEY.to_owned())
    }

    /// A key the user gave just now.
    #[must_use]
    pub const fn given(value: String) -> Self {
        Self {
            value,
            from: KeyFrom::Given,
            around: None,
        }
    }

    /// The key in what the user typed or pasted where one is asked for: a line of a
    /// shell or of a file has more around it, and nobody sees that in a hidden field.
    #[must_use]
    pub fn typed(text: &str) -> Self {
        let text = text.trim();
        let value = Some(text)
            .filter(|text| text.contains(char::is_whitespace))
            .and_then(key_among)
            .unwrap_or_else(|| unwrapped(text));
        // Only what is known to be no secret of its own is shown.
        let around = (value != text && !value.is_empty()).then(|| {
            if unwrapped(text) == value {
                format!("`{}`", text.replace(value, "..."))
            } else {
                "the text it was in".to_owned()
            }
        });
        Self {
            around,
            ..Self::given(value.to_owned())
        }
    }

    /// Whether it stands for no key at all.
    #[must_use]
    pub fn is_none(&self) -> bool {
        self.value == NO_KEY
    }

    /// Says what the key was taken out of.
    fn taken_out(&self) -> Option<String> {
        self.around
            .as_ref()
            .map(|around| format!("took the key out of {around}"))
    }

    /// The variable the key was read from.
    #[must_use]
    pub fn variable(&self) -> Option<&str> {
        match &self.from {
            KeyFrom::Variable(name) => Some(name),
            KeyFrom::Stored | KeyFrom::Given => None,
        }
    }
}

/// Why a key was not sent.
#[derive(Debug)]
pub struct NotSent {
    pub why: String,
    /// The provider it is a key of.
    pub issuer: Option<&'static KnownProvider>,
}

/// Looks at a key before it goes anywhere: one that can only be another provider's is
/// not sent, and one that no request can carry is not either. A server or a gateway of
/// the user's own takes any key.
#[must_use]
pub fn not_sent(target: &Settings, key: &Key) -> Option<NotSent> {
    let source = key
        .variable()
        .map_or_else(|| "that".to_owned(), |name| format!("the key in {name}"));
    if !key.value.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Some(NotSent {
            why: format!(
                "{source} is no key: a key is one word of letters, digits and signs. It was not sent"
            ),
            issuer: None,
        });
    }
    let name = target.provider.as_str();
    let kind = token_kind(&key.value)?;
    let entry = providers::lookup(name)?;
    let hosted =
        provider_setup::configured_base_url(target).is_some_and(|url| providers::is_hosted(&url));
    if !hosted || kind == providers::PLAIN_KEY || providers::may_issue(entry, kind) {
        return None;
    }
    let issuer = providers::issuer(kind);
    let what = issuer.map_or_else(
        || format!("a secret of another kind ({kind})"),
        |issuer| format!("a key of {}", issuer.name),
    );
    Some(NotSent {
        why: format!("{source} is {what}, not of {name}, so it was not sent"),
        issuer,
    })
}

/// OpenAI's own variable. Services that speak the same dialect are set up with
/// it as well, and whoever has it exported may mean either.
pub const OPENAI_KEY: &str = "OPENAI_API_KEY";

/// What is known of the address a connection goes to. A key belongs to the address it
/// was given for, so it goes to a new one only after a yes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Address {
    /// The provider is there already, or the address comes from the configuration.
    Known,
    /// It was given now, and this provider was nowhere before.
    First,
    /// It was given now, and this provider was somewhere else until then.
    Moved,
}

impl Address {
    /// What an address is to a provider when it is given for it now.
    #[must_use]
    pub fn given(paths: &Paths, settings: &Settings, name: &str, base_url: &str) -> Self {
        let before = settings.base_url.is_some() && settings.provider.as_str() == name
            || crate::connections::Connections::load(paths)
                .address(name)
                .is_some();
        if is_known(paths, settings, name, base_url) {
            Self::Known
        } else if before {
            Self::Moved
        } else {
            Self::First
        }
    }
}

/// Whether an address is that of the vendor a provider stands for.
fn is_the_vendors(name: &str, place: &str) -> bool {
    let host = |place: &str| {
        let host = place.split(':').next().unwrap_or(place);
        host.to_ascii_lowercase()
    };
    let there = host(place);
    if rune_net::auth::default_variables(name).contains(&OPENAI_KEY) {
        return there == "openai.com" || there.ends_with(".openai.com");
    }
    providers::lookup(name)
        .and_then(|entry| entry.base_url)
        .is_some_and(|url| host(rune_net::transport::authority(url)) == there)
}

/// The host of `target` when the user has not said that the key in `variable` is for it.
/// The vendor may have its own.
fn stranger<'a>(paths: &Paths, target: &'a Settings, variable: &str) -> Option<&'a str> {
    let place = rune_net::transport::authority(target.base_url.as_deref()?);
    let known = is_the_vendors(target.provider.as_str(), place)
        || crate::connections::Connections::load(paths).may_have_key(variable, place);
    (!known).then_some(place)
}

/// [`stranger`] for the key that is exported for the vendor of a provider, unless the
/// user named its variable for this connection.
fn stranger_to_vendor_key<'a>(paths: &Paths, target: &'a Settings) -> Option<&'a str> {
    let variables = rune_net::auth::default_variables(target.provider.as_str());
    let first = variables.first()?;
    if (variables.iter()).any(|name| target.api_key_env.as_deref() == Some(name)) {
        return None;
    }
    stranger(paths, target, first)
}

/// The exported key a connection would be tried with, and the host that needs
/// the user's yes before it gets that key: one they gave now that is not the vendor's.
///
/// An address from the configuration or the environment was set up with what is
/// exported there, so nobody is asked about it. Nor is a variable that was named for a
/// provider without an address yet a question; one that was named for another address is.
#[must_use]
pub fn exported_key(
    paths: &Paths,
    target: &Settings,
    address: Address,
) -> Option<(Key, Option<String>)> {
    let provider = target.provider.as_str();
    let named = target.api_key_env.as_deref();
    let host = |variable: &str| {
        let asks = match address {
            Address::Known => false,
            Address::First => named != Some(variable),
            Address::Moved => true,
        };
        stranger(paths, target, variable).filter(|_| asks)
    };
    let (name, found) = rune_net::auth::exported(paths, provider, named).or_else(|| {
        // Another address is another question, whatever was answered before.
        let own = rune_net::auth::default_variables(provider);
        own.iter()
            .filter(|name| host(name).is_some())
            .find_map(|name| Some(((*name).to_owned(), rune_net::auth::from_env(name)?)))
    })?;
    let host = host(&name).map(str::to_owned);
    let key = Key {
        from: KeyFrom::Variable(name),
        ..Key::given(found.expose().to_owned())
    };
    Some((key, host))
}

/// The variable a provider's key could come from as well, when it is not set
/// and what it holds is meant for `target`.
#[must_use]
pub fn unset_variable(paths: &Paths, target: &Settings) -> Option<&'static str> {
    providers::key_variable(target.provider.as_str())
        .filter(|name| rune_net::auth::from_env(name).is_none())
        .filter(|_| stranger_to_vendor_key(paths, target).is_none())
}

/// Asks whether a host may have the key in a variable.
#[must_use]
pub fn may_have_key_question(key: &Key, host: &str) -> String {
    format!(
        "send the key in {} to {host}?",
        key.variable().unwrap_or(OPENAI_KEY)
    )
}

/// The command that connects a provider at an address.
fn connect_command(name: &str, base_url: &str) -> String {
    if providers::base_url(name) == Some(base_url) {
        format!("rune connect {name}")
    } else {
        format!("rune connect {name} --url {base_url}")
    }
}

/// The key a connection is tried with first: an exported one, or else one the
/// user is asked for. A machine caller supplies the variable rather than
/// blocking on a terminal that will not answer. Without it, a credential this
/// provider already has is kept; with neither, the connection is refused rather
/// than reported as made when no request could succeed.
fn first_key(
    paths: &Paths,
    target: &Settings,
    address: Address,
    answers: Option<&mut (dyn Answers + '_)>,
) -> Result<Key> {
    let name = target.provider.as_str();
    let base_url = target.base_url.as_deref().unwrap_or_default();
    let variable = target.api_key_env.as_deref();
    let Some(answers) = answers else {
        return match exported_key(paths, target, address) {
            Some((key, None)) => Ok(key),
            Some((key, Some(host))) => {
                let variable = key.variable().unwrap_or(OPENAI_KEY);
                Err(no_yes(name, base_url, variable, &host))
            }
            None => match rune_net::auth::resolve(paths, name, variable)? {
                // What stands for no key is none of anybody.
                Some(found)
                    if address != Address::Known
                        && found.expose() != NO_KEY
                        && stranger(paths, target, "").is_some() =>
                {
                    Err(saved_for_another(name, base_url))
                }
                Some(found) => Ok(Key {
                    from: KeyFrom::Stored,
                    ..Key::given(found.expose().to_owned())
                }),
                // The server says itself whether it needs one.
                None if variable.is_none() && may_need_no_key(name) => Ok(Key::none()),
                None => Err(rune_net::auth::missing_credential_error(name, variable)),
            },
        };
    };
    if let Some((key, host)) = exported_key(paths, target, address) {
        let (Some(host), Some(variable)) = (host, key.variable()) else {
            return Ok(key);
        };
        println!();
        let question = format!("{} [y/N] ", may_have_key_question(&key, &host));
        match answers.line(&question)? {
            None => return Err(no_yes(name, base_url, variable, &host)),
            Some(answer) if is_yes(&answer) => {
                crate::connections::allow_key(paths, variable, &host);
                return Ok(key);
            }
            Some(_) => {}
        }
    } else if let Some(used) = set_and_overruled(paths, name) {
        println!();
        println!(
            "{used} is set and not used: Rune has a key for {name} in its place. \
             `rune auth logout {name}` goes back to it."
        );
    }
    ask_credential(name, unset_variable(paths, target), answers)
}

/// The exported variable that the stored key of a provider is used in place of.
#[must_use]
pub fn set_and_overruled(paths: &Paths, name: &str) -> Option<String> {
    rune_net::auth::overruled(paths, name)
        .into_iter()
        .find(|name| rune_net::auth::from_env(name).is_some())
}

fn is_yes(answer: &str) -> bool {
    matches!(answer.to_ascii_lowercase().as_str(), "y" | "yes")
}

/// The error where nobody could be asked whether a host may have the key.
fn no_yes(name: &str, base_url: &str, variable: &str, host: &str) -> RuneError {
    let command = connect_command(name, base_url);
    RuneError::new(
        ErrorCode::AuthenticationRequired,
        format!("nothing was saved: the key in {variable} may not be meant for {host}"),
    )
    .with_hint(format!(
        "`{command} --key-env {variable}` sends it there; for a key of its own, export that one \
         and name its variable instead"
    ))
}

/// The error for a key that was saved for another address than the one given now.
fn saved_for_another(name: &str, base_url: &str) -> RuneError {
    let host = rune_net::transport::authority(base_url);
    let command = connect_command(name, base_url);
    RuneError::new(
        ErrorCode::AuthenticationRequired,
        format!("nothing was saved: the key saved for {name} was not given for {host}"),
    )
    .with_hint(format!(
        "run `{command}` in a terminal and give its key, or export one and add --key-env \
         <VARIABLE>; another name keeps both servers"
    ))
}

/// What the vendor said, without the status before it: that is said in words.
#[must_use]
pub fn vendor_words(err: &RuneError) -> &str {
    err.message()
        .strip_prefix("the endpoint returned HTTP ")
        .and_then(|said| said.split_once(": "))
        .map_or(err.message(), |(_, said)| said)
}

/// Says that a provider refused a key, and which.
#[must_use]
pub fn refused_words(name: &str, key: Option<&Key>, err: &RuneError) -> String {
    let why = vendor_words(err);
    let said = match key.and_then(Key::variable) {
        Some(variable) => format!("{name} refused the key in {variable}: {why}"),
        None if key.is_none() => format!("{name} asked for a key: {why}"),
        None => format!("{name} refused the key: {why}"),
    };
    match key.and_then(Key::taken_out) {
        Some(out) => format!("{said} (Rune {out})"),
        None => said,
    }
}

/// Asks for a key in place of one that was refused, or not even sent.
fn ask_again(name: &str, key: &Key, why: &str, answers: &mut dyn Answers) -> Result<Option<Key>> {
    println!();
    println!("{why}");
    match key.variable() {
        Some(variable) => println!(
            "Paste another key and Rune uses it for {name} instead of {variable}. Enter alone stops."
        ),
        None => println!("Paste another key. Enter alone stops."),
    }
    if let Some(page) = key_page(name) {
        println!("Make one at {page}");
    }
    let value = answers.secret(&format!("{}: ", credential_label(name)))?;
    Ok((!value.is_empty()).then(|| Key::typed(&value)))
}

/// The error for a key that was refused, where nobody gives another.
fn refused(name: &str, base_url: &str, key: Option<&Key>, err: &RuneError) -> RuneError {
    let command = connect_command(name, base_url);
    let hint = match key.map(|key| &key.from) {
        None => format!(
            "nothing was saved; connect it as a service with a key: `rune connect chat_completions --url {base_url}`"
        ),
        Some(KeyFrom::Variable(variable)) => format!(
            "nothing was saved; correct {variable}, or run `{command}` in a terminal and paste another key"
        ),
        Some(_) => {
            format!("nothing was saved; run `{command}` in a terminal and paste a key that works")
        }
    };
    RuneError::new(err.code(), refused_words(name, key, err)).with_hint(hint)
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

    let typed = answers.line("endpoint: ")?.unwrap_or_default();
    refuse_key_in_address(&typed)?;
    let value = provider_setup::typed_address(&typed);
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

/// Refuses an address with a key in it: an address is written down and shown.
///
/// # Errors
///
/// Fails when there is one, without repeating it.
pub fn refuse_key_in_address(typed: &str) -> Result<()> {
    if holds_key(typed) {
        return Err(RuneError::invalid_field(
            "url",
            "there is an API key in that address, so nothing was sent or saved",
        )
        .with_hint("give the address alone; the key is asked for, or read with --key-env"));
    }
    Ok(())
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
        if !is_yes(&answer) {
            return Err(RuneError::new(
                ErrorCode::Cancelled,
                "nothing was saved: the address was not accepted",
            )
            .with_hint(
                "put the server behind HTTPS, or reach it through a tunnel to this machine",
            ));
        }
    }
    settings.provider = rune_core::config::parse_provider(name);
    allow_plain_http(&mut settings, host);
    Ok(settings)
}

/// Lets the provider of these settings be reached at this host without encryption, which
/// the user said yes to.
pub fn allow_plain_http(settings: &mut Settings, host: String) {
    let name = settings.provider.to_string();
    settings.providers.entry(name).or_default().plain_http = Some(host);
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
    /// Whether it was only added beside the one in use.
    pub added: bool,
}

/// Connects a provider in one flow and reports what was written.
///
/// Returns what was connected, so the caller can act on it without deciding
/// again which provider that was. Beside the provider that is `in_use` another one is only
/// added, and new sessions go on starting where they did.
pub fn run(
    paths: &Paths,
    settings: &Settings,
    entry: &KnownProvider,
    in_use: Option<&rune_core::config::Provider>,
    answers: &mut dyn Answers,
) -> Result<Connected> {
    let mut name = entry.name.to_owned();
    let base_url = match entry.base_url {
        Some(_) if crate::chatgpt::signs_in(&name) => crate::chatgpt::api_url(),
        // Connecting the provider in use again, to replace its key, keeps an
        // address the user set for it.
        Some(url) => provider_setup::inherited_endpoint(
            &settings.provider,
            settings.base_url.as_deref(),
            &name,
        )
        .unwrap_or_else(|| provider_setup::own_address(&name, url)),
        None => match known_address(paths, settings, &name) {
            Some(url) => url,
            None => ask_endpoint(&name, answers)?,
        },
    };
    // The first one keeps its address and its key.
    if name == OWN_SERVER && is_taken(paths, settings, &name, &base_url) {
        name = match crate::connections::Connections::load(paths).server_at(&base_url) {
            Some(known) => known.to_owned(),
            None => ask_name(paths, settings, &base_url, answers)?,
        };
    }
    let settings = &agree_to_plain_http(settings, &name, &base_url, false, Some(&mut *answers))?;
    let adds = in_use.is_some_and(|in_use| {
        !rune_core::config::is_same(in_use, &rune_core::config::parse_provider(&name))
    });
    let place = Place {
        adds,
        address: if entry.base_url.is_none() {
            Address::given(paths, settings, &name, &base_url)
        } else {
            Address::Known
        },
        base_url,
        key_env: None,
    };
    let connected = establish(paths, settings, &name, place, None, Some(answers))?;
    println!();
    report(&connected);
    Ok(connected)
}

/// Asks for the name of a second server. Enter takes the one that is proposed.
fn ask_name(
    paths: &Paths,
    settings: &Settings,
    base_url: &str,
    answers: &mut dyn Answers,
) -> Result<String> {
    let taken = |name: &str| is_taken(paths, settings, name, base_url);
    let proposed = propose_name(base_url, &taken);
    println!();
    println!("Another server is connected already, so this one needs a name.");
    let typed = answers
        .line(&format!("name (press Enter for {proposed}): "))?
        .unwrap_or_default();
    if typed.is_empty() {
        return Ok(proposed);
    }
    let name = own_name(&typed).map_err(|why| RuneError::invalid_field("name", why))?;
    if taken(&name) {
        return Err(RuneError::invalid_field(
            "name",
            format!("{name} is another server; choose another name"),
        ));
    }
    Ok(name)
}

/// Says what was connected and which model it starts on.
pub fn report(connected: &Connected) {
    let provider = &connected.provider;
    if connected.checked {
        let done = if connected.added {
            "added"
        } else {
            "connected"
        };
        println!("{done} {provider}");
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
    if crate::chatgpt::signs_in(provider) && !connected.added {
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

/// Where a new connection goes.
#[derive(Debug)]
pub struct Place<'a> {
    pub base_url: String,
    /// What is known of that address.
    pub address: Address,
    /// The variable they named for its key.
    pub key_env: Option<&'a str>,
    /// Whether it is only added, and the one that is selected stays.
    pub adds: bool,
}

/// Whether a provider is or was connected at an address already.
#[must_use]
pub fn is_known(paths: &Paths, settings: &Settings, name: &str, base_url: &str) -> bool {
    let connections = crate::connections::Connections::load(paths);
    let configured = settings
        .base_url
        .as_deref()
        .filter(|_| settings.provider.as_str() == name);
    [configured, connections.address(name)]
        .into_iter()
        .flatten()
        .any(|known| known.trim_end_matches('/') == base_url.trim_end_matches('/'))
}

/// Connects a provider at an endpoint and saves it with a model.
///
/// Nothing is saved until the endpoint has answered, so a mistyped address or a
/// server that is not running leaves the configuration as it was. A key it
/// refuses is asked for again where a person can answer and is an error
/// elsewhere. An endpoint that answers without a list for any other reason still
/// connects: some keys may not list models.
/// `explicit` is a model the user named; `answers` is there when someone can be
/// asked.
///
/// # Errors
///
/// Fails when no credential can be found or it is refused, when nothing
/// answers, and when no model can be named for the endpoint.
pub fn establish(
    paths: &Paths,
    settings: &Settings,
    name: &str,
    place: Place<'_>,
    explicit: Option<&str>,
    mut answers: Option<&mut dyn Answers>,
) -> Result<Connected> {
    let Place {
        mut base_url,
        address,
        key_env,
        adds,
    } = place;
    let mut target = target_settings(settings, name, &base_url);
    if explicit.is_some_and(holds_key) {
        return Err(RuneError::invalid_field("--model", KEY_AS_MODEL).with_hint(KEY_IN_HISTORY));
    }
    if let Some(variable) = key_env {
        if holds_key(variable) {
            return Err(RuneError::invalid_field(
                "--key-env",
                "that looks like an API key, and the name of the variable with it is wanted",
            )
            .with_hint(KEY_IN_HISTORY));
        }
        if rune_net::auth::from_env(variable).is_none() {
            return Err(
                RuneError::invalid_field("--key-env", format!("{variable} is not set"))
                    .with_hint("export the key under that name and run this again"),
            );
        }
        target.api_key_env = Some(variable.to_owned());
    }
    let agreed = provider_setup::agreed_plain_http(&target, &base_url);
    let signs_in = crate::chatgpt::signs_in(name);
    let mut key = if target.anonymous {
        rune_net::transport::Endpoint::anonymous_agreed(&base_url, agreed.as_deref())?;
        None
    } else if signs_in {
        None
    } else if let Some(variable) = key_env
        && let Some(found) = rune_net::auth::from_env(variable)
    {
        Some(Key {
            from: KeyFrom::Variable(variable.to_owned()),
            ..Key::given(found.expose().to_owned())
        })
    } else {
        Some(first_key(paths, &target, address, answers.as_deref_mut())?)
    };

    let answer = loop {
        // Told before it goes anywhere.
        if let Some(found) = &key
            && let Some(not) = not_sent(&target, found)
        {
            let another = match answers.as_deref_mut() {
                Some(answers) if answers.can_try_again() => {
                    ask_again(name, found, &not.why, answers)?
                }
                _ => None,
            };
            if another.is_none() {
                let hint = match (not.issuer, found.variable()) {
                    (Some(issuer), _) => {
                        format!("nothing was saved; `rune connect {}` takes it", issuer.name)
                    }
                    (None, Some(variable)) => format!("nothing was saved; correct {variable}"),
                    (None, None) => "nothing was saved; paste the key alone".to_owned(),
                };
                return Err(
                    RuneError::new(ErrorCode::AuthenticationRequired, not.why).with_hint(hint)
                );
            }
            key = another;
            continue;
        }
        let answer = if signs_in {
            crate::chatgpt::models(paths, &target, answers.is_some())?
        } else if target.offline && !rune_net::transport::is_loopback_url(&base_url) {
            None
        } else {
            Some(provider_setup::find_models(
                &mut target,
                key.as_ref().map(|key| key.value.as_str()),
                LISTING_WAIT,
            )?)
        };
        if let Some(answered) = &target.base_url {
            base_url.clone_from(answered);
        }
        let Some(Answer::Refused(err)) = &answer else {
            break answer;
        };
        let another = match (&key, answers.as_deref_mut()) {
            (Some(key), Some(answers)) if answers.can_try_again() => {
                ask_again(name, key, &refused_words(name, Some(key), err), answers)?
            }
            _ => None,
        };
        if another.is_none() {
            return Err(refused(name, &base_url, key.as_ref(), err));
        }
        key = another;
    };
    if let Some(Answer::Silent(err)) = &answer
        && !target.offline
    {
        return Err(no_answer(name, &base_url, err));
    }
    let checked = matches!(answer, Some(Answer::Listed(_) | Answer::Unlisted(_)));
    let wanted = explicit
        .map(str::to_owned)
        .or_else(|| chosen_before(paths, settings, name, &base_url));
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
            if holds_key(&id) {
                return Err(no_model(name, KEY_AS_MODEL));
            }
            (Some(id), None)
        }
        (Choice::Unknown(why), _) => return Err(no_model(name, &why)),
    };
    let replaced = replaced(paths, settings, name, &base_url);
    let used = if adds {
        add(&target, paths, key.as_ref(), model.clone())?
    } else {
        save(&target, paths, key.as_ref(), key_env, model.clone())?
    };
    let note = note
        .into_iter()
        .chain(used)
        .chain(replaced)
        .reduce(|note, used| format!("{note}\n{used}"));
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
        added: adds,
    })
}

/// Said to a key given where a model is asked for.
pub const KEY_AS_MODEL: &str = "that looks like an API key, not the id of a model";

/// Whether a key of a provider is stored, and not only that it needs none.
#[must_use]
pub fn has_saved_key(paths: &Paths, name: &str) -> bool {
    let stored = rune_net::auth::stored_providers(paths).unwrap_or_default();
    stored.iter().any(|stored| stored == name)
        && rune_net::auth::resolve(paths, name, None)
            .ok()
            .flatten()
            .is_none_or(|key| key.expose() != NO_KEY)
}

/// The variables a key that was given is stored in place of.
///
/// One given while a variable is set was given because of what that one holds. And a
/// service that the key of a vendor is not meant for does not get it later either, when it
/// is exported for something else.
fn in_place_of<'a>(paths: &Paths, target: &'a Settings) -> Vec<&'a str> {
    let own = rune_net::auth::default_variables(target.provider.as_str());
    let names = target.api_key_env.as_deref().into_iter();
    let all: Vec<&str> = names.chain(own.iter().copied()).collect();
    let set = |name: &&str| rune_net::auth::from_env(name).is_some();
    if all.iter().any(set) {
        all
    } else if stranger_to_vendor_key(paths, target).is_some() {
        own.to_vec()
    } else {
        Vec::new()
    }
}

/// Makes a provider read its key from a variable, and says so. The key is not written
/// down: whoever exports it keeps it somewhere else, and may change it there.
fn read_from(paths: &Paths, name: &str, variable: &str) -> Result<String> {
    // A key that was given in place of the variable would be used before it.
    if rune_net::auth::overruled(paths, name)
        .iter()
        .any(|other| other == variable)
    {
        provider_setup::disconnect(paths, name)?;
    }
    let copy = rune_net::auth::stored_providers(paths)?
        .iter()
        .any(|stored| stored == name)
        .then(|| {
            format!("; one saved earlier is still here, and `rune auth logout {name}` removes it")
        });
    Ok(format!(
        "the key is read from {variable} each time and is not saved{}",
        copy.unwrap_or_default()
    ))
}

/// Says that the key of a provider is missing: first the variable it would be read from,
/// since that was set where it was connected.
#[must_use]
pub fn missing_key_words(settings: &Settings, err: &RuneError) -> String {
    let name = settings.provider.as_str();
    settings
        .api_key_env
        .as_deref()
        .or_else(|| providers::key_variable(name))
        .filter(|variable| {
            err.code() == ErrorCode::AuthenticationRequired
                && rune_net::auth::from_env(variable).is_none()
        })
        .map_or_else(
            || err.message().to_owned(),
            |variable| format!("{variable} is not set here, and no key for {name} is saved"),
        )
}

/// Says that a server takes the place of another one of the same name.
fn replaced(paths: &Paths, settings: &Settings, name: &str, base_url: &str) -> Option<String> {
    let own = providers::lookup(name).is_none_or(|entry| entry.base_url.is_none());
    let known = crate::connections::Connections::load(paths);
    let before = known.address(name).filter(|_| own)?;
    (!is_known(paths, settings, name, base_url)).then(|| {
        format!(
            "it takes the place of {before}. To keep both, give one a name of its own: \
             `rune connect <name> --url <address>`"
        )
    })
}

/// Stores a connection that was tried with `target`: its key, then its
/// selection. `key_env` is a variable the user named for this connection.
///
/// Returns what to say about where the key comes from from now on.
pub fn save(
    target: &Settings,
    paths: &Paths,
    key: Option<&Key>,
    key_env: Option<&str>,
    model: Option<String>,
) -> Result<Vec<String>> {
    let said = store(target, paths, key)?;
    select(target, paths, key_env, model)?;
    Ok(said)
}

/// Stores a connection beside the one that is selected: it can be chosen from now on, and
/// nothing goes to it before that.
pub fn add(
    target: &Settings,
    paths: &Paths,
    key: Option<&Key>,
    model: Option<String>,
) -> Result<Vec<String>> {
    let said = store(target, paths, key)?;
    provider_setup::save_model(paths, &selection(target, model))?;
    let mut place = target.clone();
    place.model.clear();
    crate::connections::remember(paths, &place);
    Ok(said)
}

/// Stores the key of a connection and what was agreed about its address.
fn store(target: &Settings, paths: &Paths, key: Option<&Key>) -> Result<Vec<String>> {
    let name = target.provider.as_str();
    let mut said: Vec<String> = key.and_then(Key::taken_out).into_iter().collect();
    if let Some(variable) = key.and_then(Key::variable) {
        said.push(read_from(paths, name, variable)?);
    } else if let Some(key) = key.filter(|key| key.from == KeyFrom::Given) {
        let variables = in_place_of(paths, target);
        let before = has_saved_key(paths, name)
            && rune_net::auth::resolve(paths, name, None)?
                .is_some_and(|before| before.expose() != key.value);
        provider_setup::connect_instead_of(paths, name, &key.value, &variables)?;
        if before {
            said.push(format!(
                "the key saved for {} before is deleted",
                spoken(name)
            ));
        }
        let instead = variables
            .iter()
            .find(|name| rune_net::auth::from_env(name).is_some())
            .map(|variable| {
                let back = if stranger_to_vendor_key(paths, target).is_none() {
                    format!("; `rune auth logout {name}` in a shell goes back to it")
                } else {
                    String::new()
                };
                format!("{name} uses this key from now on, not {variable}{back}")
            });
        said.extend(instead);
        if key.is_none() {
            said.push(format!("{name} is used without a key"));
        }
    }
    let agreed = target
        .base_url
        .as_deref()
        .and_then(|url| provider_setup::agreed_plain_http(target, url));
    save_plain_http(paths, name, agreed.as_deref())?;
    Ok(said)
}

/// Makes a stored connection the one new sessions start on.
pub fn select(
    target: &Settings,
    paths: &Paths,
    key_env: Option<&str>,
    model: Option<String>,
) -> Result<()> {
    // A variable or an anonymous connection the user set stays as they set it,
    // wherever that was, so neither is written down here.
    provider_setup::save_selection(
        paths,
        &provider_setup::Selection {
            api_key_env: key_env.map(str::to_owned),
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
fn no_answer(name: &str, base_url: &str, err: &RuneError) -> RuneError {
    let known = err
        .hint()
        .filter(|hint| *hint != rune_net::transport::UNREACHED_HINT);
    let first = known.unwrap_or(if rune_net::transport::is_loopback_url(base_url) {
        how_to_start(name).unwrap_or("start the server")
    } else {
        "check the address and the network"
    });
    let and = if known.is_some() { ". Then" } else { " and" };
    let hint = format!(
        "nothing was saved; {first}{and} run this again, or add --offline to save the \
         connection without checking it"
    );
    RuneError::new(
        err.code(),
        format!("{base_url} did not answer: {}", err.message()),
    )
    .with_hint(hint)
}

/// The error for an endpoint whose models cannot be named.
fn no_model(name: &str, why: &str) -> RuneError {
    let hint = if why == no_models_yet(name) {
        format!("nothing was saved; run `rune connect {name}` again after that")
    } else {
        format!("nothing was saved; name a model, as in `rune connect {name} --model <id>`")
    };
    RuneError::new(ErrorCode::InvalidConfiguration, why).with_hint(hint)
}

/// Returns the model the user already has for a provider.
///
/// Another provider's model is never an answer: the endpoint does not serve it. Nor is the
/// one that was chosen for another server of the same name.
pub fn chosen_before(
    paths: &Paths,
    settings: &Settings,
    name: &str,
    base_url: &str,
) -> Option<String> {
    let own = providers::lookup(name).is_none_or(|entry| entry.base_url.is_none());
    if own && is_taken(paths, settings, name, base_url) {
        return None;
    }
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
    // A server of the user's own has no accounts.
    let own = providers::lookup(name).is_none_or(|entry| entry.base_url.is_none());
    let account = if own { "" } else { " for this account" };
    let name = spoken(name);
    // `models.default` is the user's own choice for whatever has none of its
    // own, but only an endpoint that lists it can serve it.
    let any = target
        .configured_models
        .get("default")
        .map(|model| model.id().to_owned());
    let catalog = match answer {
        Some(Answer::Listed(catalog)) => catalog,
        Some(Answer::Refused(err) | Answer::Unlisted(err) | Answer::Silent(err)) => {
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
        let note = (!listed(&id)).then(|| format!("{name} does not list {id}{account}."));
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
            None => Choice::Unknown(no_models_yet(name)),
        };
    };
    if let Some(default) = default {
        let id = provider_setup::first_with_tools(target, paths, catalog, LISTING_WAIT)
            .unwrap_or_else(|| first.id.clone());
        return Choice::Model {
            note: Some(format!(
                "{name} does not list {default}{account}, so {id} was chosen."
            )),
            id,
        };
    }
    // Nothing is known about a server of the user's own beyond what it says.
    // What Rune can work with comes first, then what has too little room, then what calls
    // no tools.
    let mut models: Vec<_> = catalog.models.iter().collect();
    rune_core::sort::by_key(&mut models, |model| {
        let tight = crate::served_window::is_tight(target, model);
        (!model.capabilities.tools, tight)
    });
    let ids: Vec<String> = models.iter().map(|model| model.id.clone()).collect();
    match ids.as_slice() {
        [only] => Choice::Model {
            id: only.clone(),
            note: None,
        },
        _ => Choice::Ask(ids),
    }
}

/// Says that a server has no models, and how it gets one.
fn no_models_yet(name: &str) -> String {
    let how = match name {
        "ollama" => {
            ". In another terminal: `ollama pull NAME`, with a name from ollama.com/library"
        }
        "lmstudio" => ". Download one in its app",
        _ => ". It answered with an empty list",
    };
    format!("{name} has no models yet{how}")
}

/// How the server of a preset on this computer is started.
#[must_use]
pub fn how_to_start(name: &str) -> Option<&'static str> {
    Some(match name {
        "ollama" => "start its app, or in another terminal: `ollama serve`",
        "lmstudio" => "start the server in its app, or in another terminal: `lms server start`",
        "llamacpp" => "in another terminal: `llama-server -m MODEL.gguf`",
        _ => return None,
    })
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
        assert!(resolve_choice("23").is_none());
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
    fn a_server_is_named_after_its_address() {
        for (url, name) in [
            ("https://llm.corp.example/v1", "corp"),
            ("https://corp.example", "corp"),
            ("https://ai.corp.co.uk/v1", "corp"),
            ("https://gateway.big-corp.de", "big-corp"),
            ("http://192.168.77.20:8000/v1", "192-168-77-20"),
            ("http://127.0.0.1:1234/v1", "local"),
            // The names of the table find what is in it.
            ("https://proxy.openai.example", "openai-2"),
            ("https://llm.brave.example/v1", "brave-2"),
        ] {
            assert_eq!(propose_name(url, &|_| false), name, "{url}");
        }
        assert_eq!(
            propose_name("https://corp.example", &|name| name == "corp"),
            "corp-2"
        );
        assert_eq!(own_name(" Lab_2 ").as_deref(), Ok("lab_2"));
        for wrong in ["", "a b", "me@work", "ollama", "x/y", "Tavily", "default"] {
            assert!(own_name(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn a_provider_with_a_default_does_not_need_one() {
        let entry = providers::lookup("anthropic").expect("known");
        assert_eq!(entry.base_url, Some("https://api.anthropic.com"));
    }
}

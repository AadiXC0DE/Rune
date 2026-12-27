//! Secrets replaced by a mark before text goes to a model or into a log.
//!
//! What is replaced: tokens of the shapes services give their keys, the body of a
//! private key, and the values that the project's `.env` files and this process's
//! environment hold under a name that says they are secret. A mark names what
//! stood there: `[hidden by rune: value of DB_PASSWORD]`.
//!
//! Two things keep this from damaging the work. A shape is matched whole, prefix,
//! length and alphabet, and a body no service would issue (`EXAMPLE`, a counted
//! run, one letter repeated) is left alone, so hashes, ids and the keys of a
//! test read as they are. And a model that saw a mark writes the mark, so the
//! file tools put the value back: [`restore`] replaces a mark in an edit only
//! where the file being changed holds that very value, and refuses the edit when
//! it cannot tell which value was meant.
//!
//! Text is masked once, where it enters the conversation, and never again: what
//! was sent stays as it was sent, and the provider's cache with it.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use camino::{Utf8Path, Utf8PathBuf};

use crate::error::{ErrorCode, Result, RuneError};

/// How every mark begins. It ends at the next `]`.
pub const MARK: &str = "[hidden by rune: ";

/// The mark of a credential this process itself uses, as it was before there
/// were others.
pub const CREDENTIAL_MARK: &str = "[redacted credential]";

/// Most values remembered. A project with more has no use for the rest.
const MAX_REMEMBERED: usize = 1_024;

/// Largest file read to learn secret values from.
const MAX_LEARNED_BYTES: u64 = 256 * 1024;

/// A token shape: what it starts with, what it is, and how many more characters
/// it has at least and at most.
struct Shape {
    prefix: &'static str,
    label: &'static str,
    least: usize,
    most: usize,
}

const fn shape(prefix: &'static str, label: &'static str, least: usize, most: usize) -> Shape {
    Shape {
        prefix,
        label,
        least,
        most,
    }
}

/// Longer prefixes come before the ones they begin with.
const SHAPES: &[Shape] = &[
    shape("sk-ant-", "Anthropic key", 32, 256),
    shape("sk-or-v1-", "OpenRouter key", 40, 128),
    shape("sk-proj-", "OpenAI key", 32, 256),
    shape("sk-svcacct-", "OpenAI key", 32, 256),
    shape("sk-admin-", "OpenAI key", 32, 256),
    shape("sk-", "API key", 32, 128),
    shape("sk_live_", "Stripe key", 20, 256),
    shape("sk_test_", "Stripe key", 20, 256),
    shape("rk_live_", "Stripe key", 20, 256),
    shape("whsec_", "webhook secret", 24, 128),
    shape("ghp_", "GitHub token", 36, 255),
    shape("gho_", "GitHub token", 36, 255),
    shape("ghu_", "GitHub token", 36, 255),
    shape("ghs_", "GitHub token", 36, 255),
    shape("ghr_", "GitHub token", 36, 255),
    shape("github_pat_", "GitHub token", 50, 255),
    shape("glpat-", "GitLab token", 20, 128),
    shape("xoxb-", "Slack token", 24, 255),
    shape("xoxp-", "Slack token", 24, 255),
    shape("xoxa-", "Slack token", 24, 255),
    shape("xoxs-", "Slack token", 24, 255),
    shape("xapp-", "Slack token", 24, 255),
    shape("AIza", "Google API key", 35, 35),
    shape("AKIA", "AWS access key", 16, 16),
    shape("ASIA", "AWS access key", 16, 16),
    shape("npm_", "npm token", 36, 36),
    shape("pypi-", "PyPI token", 60, 512),
    shape("hf_", "Hugging Face token", 34, 34),
    shape("gsk_", "Groq key", 40, 128),
    shape("xai-", "xAI key", 60, 128),
    shape("tvly-", "Tavily key", 24, 128),
    shape("dop_v1_", "DigitalOcean token", 64, 64),
    shape("shpat_", "Shopify token", 32, 32),
    shape("lin_api_", "Linear key", 40, 40),
    shape("dckr_pat_", "Docker token", 27, 27),
    shape("AGE-SECRET-KEY-1", "age key", 58, 58),
];

/// Words in the body of a token that was made up for a test or a manual.
const MADE_UP: &[&str] = &[
    "example",
    "fixture",
    "test",
    "fake",
    "dummy",
    "sample",
    "secret",
    "placeholder",
    "redacted",
    "your",
    "xxxx",
    "abcdef",
    "012345",
    "123456",
];

/// Where a remembered value is replaced.
#[derive(Clone, PartialEq, Eq, Debug)]
enum Place {
    /// Wherever it stands on its own.
    Anywhere,
    /// Only as the value of this name: the value is an ordinary word too.
    ValueOf(String),
    /// Only as the password of an address, `://user:password@`.
    InAddress,
    /// Nowhere: it is kept only to be put back.
    Nowhere,
}

/// A value and the mark that stands for it.
#[derive(Clone, PartialEq, Eq, Debug)]
struct Known {
    mark: String,
    value: String,
    place: Place,
    /// The user typed it, so it may be written where it was not before.
    typed: bool,
}

/// What this process has learned. It holds secrets, so it is never printed.
static KNOWN: Mutex<Vec<Known>> = Mutex::new(Vec::new());

/// Whether the user turned masking off.
static OFF: AtomicBool = AtomicBool::new(false);

/// Turns masking on or off, as `mask_secrets` says. The credentials of this
/// process are replaced either way.
pub fn set_enabled(enabled: bool) {
    OFF.store(!enabled, Ordering::Relaxed);
}

fn known() -> MutexGuard<'static, Vec<Known>> {
    KNOWN.lock().unwrap_or_else(PoisonError::into_inner)
}

fn mark(what: &str) -> String {
    format!("{MARK}{what}]")
}

fn remember(entry: Known) {
    let mut known = known();
    let old = known
        .iter_mut()
        .find(|old| old.mark == entry.mark && old.value == entry.value);
    if let Some(old) = old {
        old.typed |= entry.typed;
        if old.place == Place::Nowhere {
            old.place = entry.place;
        }
    } else if known.len() < MAX_REMEMBERED {
        // The longest first, so a value inside another does not cut it up.
        let at = known.partition_point(|old| old.value.len() >= entry.value.len());
        known.insert(at, entry);
    }
}

/// Remembers the credentials this process uses, so that an edit can put one
/// back. They are replaced where tool output is, with [`CREDENTIAL_MARK`].
pub fn remember_credentials(values: &[String]) {
    for value in values {
        remember(Known {
            mark: CREDENTIAL_MARK.to_owned(),
            value: value.clone(),
            place: Place::Nowhere,
            typed: false,
        });
    }
}

/// Learns the secret values of a project: those of the `.env` files at its root,
/// and those of this process's environment, which its commands may be passed.
pub fn learn_project(workspace: &Utf8Path) {
    if OFF.load(Ordering::Relaxed) {
        return;
    }
    learn_env_files_in(workspace);
    for (name, value) in std::env::vars_os() {
        if let (Some(name), Some(value)) = (name.to_str(), value.to_str())
            && is_distinctive(value)
        {
            learn_value(name, value);
        }
    }
}

/// Whether a character ends a word of a command line or a listing.
fn ends_a_word(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '"' | '\'' | '`' | ';' | '|' | '&' | '<' | '>' | '(' | ')' | '=' | ':' | ','
        )
}

/// Learns from the files a call names, before its output is masked: any `.env`
/// file among the words of `text`, a path, a command line or a listing whose
/// paths start in `directory`, or in a folder the line goes to before.
pub fn learn_named(directory: &Utf8Path, text: &str) {
    /// Most files one text may have read, and folders they are looked for in.
    const MOST: usize = 32;
    if OFF.load(Ordering::Relaxed) || !text.contains(".env") {
        return;
    }
    let mut folders = vec![directory.to_owned()];
    let mut seen: Vec<Utf8PathBuf> = Vec::new();
    let mut before = "";
    for word in text.split(ends_a_word).filter(|word| !word.is_empty()) {
        if matches!(before, "cd" | "pushd" | "-C")
            && folders.len() < MOST
            && let Some(from) = folders.last()
        {
            folders.push(from.join(word));
        }
        before = word;
        if !word.contains(".env") {
            continue;
        }
        for folder in &folders {
            let path = folder.join(word);
            if seen.contains(&path) {
                continue;
            }
            if seen.len() >= MOST {
                return;
            }
            let name = path.file_name().unwrap_or_default();
            if name.contains(['*', '?']) {
                learn_env_files_in(path.parent().unwrap_or(folder));
            } else if is_env_file(name) {
                learn_env_file(path.as_std_path());
            }
            seen.push(path);
        }
    }
}

/// Whether a command line or an output names a `.env` file, and not only the
/// environment, as `process.env` and a method called `env` do.
#[must_use]
pub fn names_env_file(text: &str) -> bool {
    text.match_indices(".env").any(|(at, _)| {
        let (head, tail) = text.split_at(at);
        let head = head.rsplit(ends_a_word).next().unwrap_or_default();
        let end = tail.find(ends_a_word).unwrap_or(tail.len());
        let (tail, after) = tail.split_at(end);
        let word = format!("{head}{tail}");
        let name = word.rsplit(['/', '\\']).next().unwrap_or_default();
        is_env_file(name.trim_end_matches(['*', '?']))
            && !after.starts_with('(')
            && !matches!(name, "process.env" | "import.meta.env")
    })
}

/// Learns the values an output shows beside their names, for one that
/// [`names_env_file`] or whose command does: wherever the file is and however it
/// was reached, its lines are here.
///
/// A line is `NAME=value` as such files have it, by itself or behind what a
/// diff, a search or a numbered listing puts before it. Code that calls for a
/// value is not one.
pub fn learn_shown(text: &str) {
    if OFF.load(Ordering::Relaxed) {
        return;
    }
    for line in text.lines() {
        let Some((left, value)) = line.split_once('=') else {
            continue;
        };
        let part = |ch: char| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_';
        let before = left.trim_end_matches(part);
        let name = &left[before.len()..];
        let before = before.trim();
        let before = before.strip_suffix("export").unwrap_or(before).trim_end();
        let alone = before.bytes().all(|byte| byte.is_ascii_digit())
            || (before.ends_with(['+', '-', ':', '|', '<', '>'])
                && !before.contains(char::is_whitespace));
        let value = plain_value(value);
        let calls = value.ends_with([')', ']'])
            && value.find(['(', '[']).is_some_and(|at| {
                at > 0
                    && value[..at]
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.'))
            });
        if alone && !name.is_empty() && !calls && !value.starts_with('`') {
            learn_value(name, value);
        }
    }
}

fn learn_env_files_in(folder: &Utf8Path) {
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        if entry.file_name().to_str().is_some_and(is_env_file) {
            learn_env_file(&entry.path());
        }
    }
}

/// Learns the lines of a private key from the whole file, for a call that shows
/// only a part of it.
pub fn learn_key_file(path: &Utf8Path) {
    if let Some(text) = read_small(path.as_std_path())
        && text.contains("PRIVATE KEY")
    {
        let _ = mask(&text);
    }
}

fn read_small(path: &std::path::Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    (meta.is_file() && meta.len() <= MAX_LEARNED_BYTES)
        .then(|| std::fs::read_to_string(path).ok())
        .flatten()
}

fn learn_env_file(path: &std::path::Path) {
    learn_settings(&read_small(path).unwrap_or_default());
}

/// Characters a password has at least to be hidden. In a `.env` file its name says
/// what it is, so a short one is hidden there too, where it stands behind its name.
const LEAST: usize = 8;
const LEAST_IN_ENV_FILE: usize = 4;

/// Learns from the text of a `.env` file.
fn learn_settings(text: &str) {
    for line in text.lines() {
        let line = line.trim_start();
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        learn_value_of(name.trim(), plain_value(value), LEAST_IN_ENV_FILE);
    }
}

/// What the right side of a line of a `.env` file stands for, without its quotes
/// or the comment behind it.
fn plain_value(value: &str) -> &str {
    let value = value.trim();
    match value.chars().next() {
        Some(quote @ ('"' | '\'')) => {
            let inner = value.get(1..).unwrap_or_default();
            inner.split(quote).next().unwrap_or(inner)
        }
        _ => value.split(" #").next().unwrap_or(value).trim_end(),
    }
}

/// Remembers what `name` holds, when it is a secret or a URL with a password.
fn learn_value(name: &str, value: &str) {
    learn_value_of(name, value, LEAST);
}

fn learn_value_of(name: &str, value: &str, least: usize) {
    let well_formed = |ch: char| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.');
    if name.starts_with('#')
        || !name.chars().all(well_formed)
        || is_made_up(value)
        || value.contains(MARK)
    {
        return;
    }
    if let Some(password) = password_in_url(value) {
        let anywhere = is_distinctive(password);
        // `postgres:postgres@` is what a server starts with, and says nothing.
        let given = value.contains(&format!("://{password}:"));
        if !is_made_up(password) && (anywhere || least < LEAST && !given) {
            remember(Known {
                mark: mark(&format!("password in {name}")),
                value: password.to_owned(),
                place: if anywhere {
                    Place::Anywhere
                } else {
                    Place::InAddress
                },
                typed: false,
            });
        }
        return;
    }
    if value.len() < least
        || !names_a_secret(name)
        || is_address(value)
        || value.len() < LEAST && is_plain_setting(name, value)
    {
        return;
    }
    remember(Known {
        mark: mark(&format!("value of {name}")),
        value: value.to_owned(),
        place: if is_distinctive(value) {
            Place::Anywhere
        } else {
            Place::ValueOf(name.to_owned())
        },
        typed: false,
    });
}

/// Whether a file holds the project's settings for this machine, and is not the
/// template that is handed around.
fn is_env_file(name: &str) -> bool {
    const TEMPLATES: &[&str] = &[
        "example", "sample", "template", "dist", "defaults", "schema",
    ];
    let named =
        name == ".envrc" || name.starts_with(".env.") || name.strip_suffix(".env").is_some();
    named
        && !name
            .split(['.', '-', '_'])
            .any(|part| TEMPLATES.contains(&part))
}

/// Whether a variable's name says that its value is a secret.
fn names_a_secret(name: &str) -> bool {
    const ANYWHERE: &[&str] = &[
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "PASSPHRASE",
        "CREDENTIAL",
    ];
    const WORDS: &[&str] = &["KEY", "APIKEY", "PASS", "PWD"];
    /// Last words of a name that is about a secret and does not hold it.
    const ABOUT: &[&str] = &[
        "ID",
        "URL",
        "URI",
        "ENDPOINT",
        "HOST",
        "PORT",
        "FILE",
        "PATH",
        "DIR",
        "NAME",
        "USER",
        "TTL",
        "LENGTH",
        "SIZE",
        "EXPIRY",
        "EXPIRES",
        "ALGORITHM",
        "TYPE",
        "HEADER",
        "ISSUER",
        "VERSION",
        "LIMIT",
        "ENABLED",
        "REGION",
        "PARALLELISM",
        "SOCK",
    ];
    let upper = name.to_ascii_uppercase();
    let words: Vec<&str> = upper
        .split(['_', '-', '.'])
        .filter(|word| !word.is_empty())
        .collect();
    if matches!(upper.as_str(), "PWD" | "OLDPWD")
        || upper.contains("PUBLIC")
        || upper.contains("PUBLISHABLE")
        || words.last().is_some_and(|last| ABOUT.contains(last))
    {
        return false;
    }
    ANYWHERE.iter().any(|part| upper.contains(part))
        || words.iter().any(|word| WORDS.contains(word))
}

/// Whether a short value of a name such as `MAX_TOKENS` or `USE_KEY` says how much or
/// whether, and is no secret.
fn is_plain_setting(name: &str, value: &str) -> bool {
    let number = value
        .bytes()
        .all(|byte| byte.is_ascii_digit() || matches!(byte, b'.' | b'_'));
    let upper = name.to_ascii_uppercase();
    let password = upper.contains("PASS") || upper.contains("PWD");
    matches!(
        value.to_ascii_lowercase().as_str(),
        "true" | "false" | "none" | "null"
    ) || number && !password
}

/// Whether a value stands out enough to be replaced wherever it appears.
/// `postgres` as a password does not: it is a word of the project too.
fn is_distinctive(value: &str) -> bool {
    let has = |wanted: fn(&u8) -> bool| value.as_bytes().iter().any(wanted);
    value.len() >= 20
        || (value.len() >= 8 && has(u8::is_ascii_digit) && has(u8::is_ascii_alphabetic))
}

/// Whether a value is a placeholder: a word that says so, a reference to
/// something else, or a few characters repeated.
fn is_made_up(value: &str) -> bool {
    const SAYS_SO: &[&str] = &[
        "example",
        "changeme",
        "change_me",
        "change-me",
        "placeholder",
        "your",
        "xxxx",
        "dummy",
        "redacted",
        "replace",
    ];
    let lower = value.to_ascii_lowercase();
    lower.starts_with(['<', '$', '{', '%'])
        || SAYS_SO.iter().any(|word| lower.contains(word))
        || variety(value) < 4
}

/// A path or a URL is where something is, not a secret.
fn is_address(value: &str) -> bool {
    let bytes = value.as_bytes();
    value.contains("://")
        || value.starts_with(['~', '.'])
        || value.contains(":\\")
        || (bytes.first() == Some(&b'/')
            && value.matches('/').count() > 1
            && !value.contains(['+', '=']))
}

/// The password of a URL like `postgres://user:password@host/db`.
fn password_in_url(value: &str) -> Option<&str> {
    let (_, rest) = value.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let (user, _) = authority.rsplit_once('@')?;
    let (_, password) = user.split_once(':')?;
    (!password.is_empty()).then_some(password)
}

/// How many different characters a text has.
fn variety(text: &str) -> usize {
    let mut seen = [false; 256];
    for byte in text.bytes() {
        seen[usize::from(byte)] = true;
    }
    seen.iter().filter(|seen| **seen).count()
}

const fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')
}

/// Whether the letter at `at` is the end of a written out line break or tab, as
/// JSON has them, and not part of the word after it.
fn is_escape(bytes: &[u8], at: usize) -> bool {
    matches!(bytes.get(at), Some(b'n' | b'r' | b't'))
        && at.checked_sub(1).and_then(|before| bytes.get(before)) == Some(&b'\\')
}

/// A part of a text to replace.
struct Found {
    start: usize,
    end: usize,
    mark: String,
}

/// Finds the tokens whose shape is that of a service's key, in one pass: only
/// where a word begins, since a prefix inside one is chance.
fn find_tokens(text: &str, found: &mut Vec<Found>) {
    let bytes = text.as_bytes();
    let mut in_word = false;
    for (start, byte) in bytes.iter().enumerate() {
        let begins = !in_word && byte.is_ascii_alphabetic();
        in_word = is_token_byte(*byte) && !is_escape(bytes, start);
        if !begins {
            continue;
        }
        let rest = &bytes[start..];
        let known = SHAPES
            .iter()
            .find(|shape| rest.starts_with(shape.prefix.as_bytes()));
        let hit = if let Some(shape) = known {
            shape
                .length(&text[start..])
                .map(|length| (length, shape.label))
        } else if rest.starts_with(b"eyJ") {
            web_token(&text[start..]).map(|length| (length, "web token"))
        } else {
            None
        };
        if let Some((length, label)) = hit {
            found.push(Found {
                start,
                end: start.saturating_add(length),
                mark: mark(label),
            });
        }
    }
}

impl Shape {
    /// The length of the token `text` begins with, when it is one.
    fn length(&self, text: &str) -> Option<usize> {
        let body = text.get(self.prefix.len()..)?;
        let length = body.bytes().take_while(|byte| is_token_byte(*byte)).count();
        let body = &body[..length];
        // The plain `sk-` keys are one run: words joined by hyphens are a name,
        // such as that of a style or a package.
        let whole = self.prefix != "sk-" || !body.contains(['-', '_']);
        ((self.least..=self.most).contains(&length) && whole && is_issued(body))
            .then(|| self.prefix.len().saturating_add(length))
    }
}

/// What a text is when the whole of it is one token of a shape that services
/// give their keys, such as `Anthropic key`.
#[must_use]
pub fn token_kind(text: &str) -> Option<&'static str> {
    let shape = SHAPES
        .iter()
        .find(|shape| text.starts_with(shape.prefix))
        .filter(|shape| shape.length(text) == Some(text.len()));
    if let Some(shape) = shape {
        return Some(shape.label);
    }
    // Some services put hyphens in their keys. A name has words between its own.
    let body = text.strip_prefix("sk-")?;
    let random = |part: &str| part.len() >= 16 && is_issued(part);
    (body.len() >= 32 && body.bytes().all(is_token_byte) && body.split(['-', '_']).any(random))
        .then_some("API key")
}

/// What is left of a pasted key without what it was copied with: quotes, the
/// variable a shell or a file gives it to, the name of a header, `Bearer`.
#[must_use]
pub fn unwrapped(text: &str) -> &str {
    const AROUND: [char; 6] = ['"', '\'', '`', ';', ',', ' '];
    let named = |name: &str| {
        let name = name.trim_matches(AROUND).to_ascii_lowercase();
        name.bytes().all(is_token_byte)
            && ["key", "token", "auth", "secret"]
                .iter()
                .any(|word| name.contains(word))
    };
    let mut rest = text.trim();
    loop {
        let before = rest;
        for word in ["export ", "set ", "$env:", "bearer "] {
            rest = match rest.split_at_checked(word.len()) {
                Some((start, value)) if start.eq_ignore_ascii_case(word) => value.trim_start(),
                _ => rest,
            };
        }
        // A colon alone can be part of a key.
        if let Some((name, value)) = rest.split_once('=').or_else(|| {
            rest.split_once(':')
                .filter(|(_, value)| value.starts_with([' ', '"']))
        }) && named(name)
            && !value.trim_matches(['=', ' ']).is_empty()
        {
            rest = value;
        }
        rest = rest.trim().trim_matches(AROUND);
        if rest == before {
            return rest;
        }
    }
}

/// The token a text is, and what it is, when there is nothing else in it but
/// what [`unwrapped`] takes off.
#[must_use]
pub fn key_in(text: &str) -> Option<(&'static str, &str)> {
    let key = unwrapped(text);
    Some((token_kind(key)?, key))
}

/// Refuses a prompt that is a key and nothing else: it was pasted in the wrong place, and
/// a model has no use for it. A key among other words is masked where it is sent.
pub fn refuse_as_prompt(prompt: &str) -> Result<()> {
    let Some((kind, _)) = key_in(prompt) else {
        return Ok(());
    };
    Err(RuneError::invalid_field(
        "prompt",
        format!("the whole prompt is a secret ({kind}), so it was not sent or kept"),
    )
    .with_hint("to connect a provider with a key, run `rune connect`"))
}

/// The one token that stands somewhere in a text. `None` when there are several.
#[must_use]
pub fn key_among(text: &str) -> Option<&str> {
    let mut keys = text
        .split(|ch: char| !(ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-')))
        .filter(|word| token_kind(word).is_some());
    let key = keys.next()?;
    keys.all(|other| other == key).then_some(key)
}

/// Whether the whole of a text may be a key of a service that gives its keys no shape
/// of their own: letters and digits that nobody typed, in one part or in two with a dot
/// between them.
#[must_use]
pub fn may_be_key(text: &str) -> bool {
    let mixed = |wanted: fn(&u8) -> bool| text.as_bytes().iter().any(wanted);
    let parts: Vec<&str> = text.split('.').collect();
    text.len() >= 24
        && parts.len() <= 2
        && parts
            .iter()
            .all(|part| part.len() >= 16 && part.bytes().all(|byte| byte.is_ascii_alphanumeric()))
        && mixed(u8::is_ascii_digit)
        && mixed(u8::is_ascii_alphabetic)
        && variety(text) >= 10
}

/// The most of a key that is drawn before it can be told from a word.
const KEY_BEGINS: usize = 12;

/// What is drawn of a text while it is typed, when that is a key or the start of one: how
/// long it is. It would stay in the scrollback otherwise.
#[must_use]
pub fn hidden_while_typed(text: &str) -> Option<String> {
    let text = text.trim();
    (key_in(text).is_some() || text.len() > KEY_BEGINS && begins_like_token(text))
        .then(|| hidden_count(text.chars().count()))
}

/// How long a secret is, in place of it.
#[must_use]
pub fn hidden_count(count: usize) -> String {
    match count {
        0 => String::new(),
        1 => "(hidden, 1 character)".to_owned(),
        count => format!("(hidden, {count} characters)"),
    }
}

/// Whether there is a key in what was typed where a name is expected: one with a shape,
/// also among other words, or a single word that looks like one.
#[must_use]
pub fn holds_key(text: &str) -> bool {
    key_in(text).is_some() || key_among(text).is_some() || may_be_key(unwrapped(text))
}

/// Whether a text begins as such a token does, and may still become one.
#[must_use]
pub fn begins_like_token(text: &str) -> bool {
    let text = unwrapped(text);
    SHAPES.iter().any(|shape| text.starts_with(shape.prefix)) && text.bytes().all(is_token_byte)
}

/// The length of the JSON web token `text` begins with: two encoded objects and
/// a signature.
fn web_token(text: &str) -> Option<usize> {
    let length = text
        .bytes()
        .take_while(|byte| is_token_byte(*byte) || *byte == b'.')
        .count();
    let parts: Vec<&str> = text[..length].split('.').collect();
    let [head, claims, signature] = parts.as_slice() else {
        return None;
    };
    (head.len() >= 16
        && claims.starts_with("eyJ")
        && signature.len() >= 20
        && variety(signature) >= 10)
        .then_some(length)
}

/// Whether the body of a token could have been issued: mixed enough, and
/// without a word or a counted run that somebody typed.
fn is_issued(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    let digits = body.bytes().any(|byte| byte.is_ascii_digit());
    let mixed = digits
        || (body.bytes().any(|byte| byte.is_ascii_lowercase())
            && body.bytes().any(|byte| byte.is_ascii_uppercase()));
    mixed && variety(body) >= 8 && !MADE_UP.iter().any(|word| lower.contains(word))
}

/// Finds the body of each private key, line by line so that the lines around it
/// keep their numbers.
fn find_private_keys(text: &str, found: &mut Vec<Found>) {
    const BEGIN: &str = "-----BEGIN ";
    let mut from = 0;
    while let Some(at) = text.get(from..).and_then(|rest| rest.find(BEGIN)) {
        let begin = from.saturating_add(at).saturating_add(BEGIN.len());
        from = begin;
        let line = text[begin..].lines().next().unwrap_or_default();
        let Some(header) = line.find("PRIVATE KEY") else {
            continue;
        };
        let Some(close) = text[begin.saturating_add(header)..].find("-----") else {
            continue;
        };
        let start = begin
            .saturating_add(header)
            .saturating_add(close)
            .saturating_add(5);
        let end = text[start..]
            .find("-----END")
            .map_or(text.len(), |at| start.saturating_add(at));
        from = end;
        // On one line, as a string holds a key with its line breaks written out.
        if !text[start..end].contains('\n') {
            let part = |byte: &u8| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=' | b'\\' | b' ')
            };
            let length = text.as_bytes()[start..end]
                .iter()
                .take_while(|byte| part(byte))
                .count();
            let end = start.saturating_add(length);
            from = end;
            if length >= 64 {
                found.push(Found {
                    start,
                    end,
                    mark: mark("private key"),
                });
            }
            continue;
        }
        let mut number = 0_usize;
        let mut line_start = start;
        for line in text[start..end].split_inclusive('\n') {
            if let Some((run, length)) = longest_run(line) {
                number = number.saturating_add(1);
                let run = line_start.saturating_add(run);
                found.push(Found {
                    start: run,
                    end: run.saturating_add(length),
                    mark: mark(&format!("private key, line {number}")),
                });
            } else if end == text.len() && !line.trim().is_empty() && !line.contains(':') {
                // Cut off before its end: what follows is something else.
                break;
            }
            line_start = line_start.saturating_add(line.len());
        }
    }
}

/// The longest base64 run of a line, when it is long enough to be key material.
fn longest_run(line: &str) -> Option<(usize, usize)> {
    const LEAST: usize = 16;
    let encoded = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=');
    let mut best: Option<(usize, usize)> = None;
    let mut start = 0;
    for part in line.as_bytes().split(|byte| !encoded(*byte)) {
        if part.len() >= LEAST && best.is_none_or(|(_, length)| part.len() > length) {
            best = Some((start, part.len()));
        }
        start = start.saturating_add(part.len()).saturating_add(1);
    }
    best
}

/// Finds the values learned from the project and the environment, in one pass
/// however many there are.
fn find_known(text: &str, known: &[Known], found: &mut Vec<Found>) {
    let bytes = text.as_bytes();
    let pair = |bytes: &[u8]| match bytes {
        [one, two, ..] => Some(usize::from(*one) << 8 | usize::from(*two)),
        _ => None,
    };
    let known: Vec<&Known> = known
        .iter()
        .filter(|entry| entry.place != Place::Nowhere)
        .collect();
    if known.is_empty() {
        return;
    }
    let mut begins = vec![false; 1 << 16];
    for at in known
        .iter()
        .filter_map(|entry| pair(entry.value.as_bytes()))
    {
        begins[at] = true;
    }
    let alphanumeric = |at: Option<usize>| {
        at.filter(|at| !is_escape(bytes, *at))
            .and_then(|at| bytes.get(at))
            .is_some_and(u8::is_ascii_alphanumeric)
    };
    for start in 0..bytes.len() {
        let rest = &bytes[start..];
        if !pair(rest).is_some_and(|at| begins[at]) {
            continue;
        }
        for entry in &known {
            if !rest.starts_with(entry.value.as_bytes()) {
                continue;
            }
            let end = start.saturating_add(entry.value.len());
            // A long value is not there by chance, whatever it touches.
            let alone = entry.value.len() >= 20
                || !(alphanumeric(start.checked_sub(1)) || alphanumeric(Some(end)));
            let placed = match &entry.place {
                Place::ValueOf(name) => is_value_of(name, &text[..start]),
                Place::InAddress => text[..start].ends_with(':') && text[end..].starts_with('@'),
                _ => true,
            };
            if alone && placed {
                found.push(Found {
                    start,
                    end,
                    mark: entry.mark.clone(),
                });
                break;
            }
        }
    }
}

/// Whether what follows `before` is what `name` is set to.
fn is_value_of(name: &str, before: &str) -> bool {
    before
        .trim_end_matches(['"', '\''])
        .trim_end_matches([' ', '\t'])
        .strip_suffix(['=', ':'])
        .is_some_and(|before| {
            before
                .trim_end_matches([' ', '\t', '"', '\''])
                .ends_with(name)
        })
}

/// Replaces every secret in `text` by a mark that names it.
///
/// For text that enters the conversation once, such as a tool's output.
#[must_use]
pub fn mask(text: &str) -> Cow<'_, str> {
    if OFF.load(Ordering::Relaxed) {
        return Cow::Borrowed(text);
    }
    let mut found = Vec::new();
    find_known(text, &known(), &mut found);
    find_private_keys(text, &mut found);
    find_tokens(text, &mut found);
    replace(text, found, false)
}

/// Replaces the secrets that show by their shape alone, for text the user wrote.
///
/// The result does not depend on what this process has learned, so the same
/// message is the same in the conversation, in the log and after a resume.
#[must_use]
pub fn mask_typed(text: &str) -> Cow<'_, str> {
    if OFF.load(Ordering::Relaxed) {
        return Cow::Borrowed(text);
    }
    let mut found = Vec::new();
    find_private_keys(text, &mut found);
    find_tokens(text, &mut found);
    replace(text, found, true)
}

/// Masks a message before it is sent and recorded: what the user typed, a file
/// piped in or the output of a command of theirs.
#[must_use]
pub fn mask_message(workspace: &Utf8Path, text: &str) -> String {
    // First by shape, which notes that the user gave it.
    let text = mask_typed(text);
    learn_project(workspace);
    learn_named(workspace, &text);
    mask(&text).into_owned()
}

/// [`mask_message`] for a file that goes with a message, called `name`. What it
/// holds is learned from what was sent: an editor may not have saved it yet.
#[must_use]
pub fn mask_attached(workspace: &Utf8Path, name: &str, text: &str) -> String {
    let text = mask_typed(text);
    let name = name.split(['#', '?']).next().unwrap_or(name);
    if name.rsplit(['/', '\\']).next().is_some_and(is_env_file) {
        learn_settings(&text);
    }
    mask_message(workspace, &text)
}

/// [`mask_typed`] in place, for a field of a message or a record.
pub fn mask_typed_in(text: &mut String) {
    if let Cow::Owned(masked) = mask_typed(text) {
        *text = masked;
    }
}

fn replace(text: &str, mut found: Vec<Found>, typed: bool) -> Cow<'_, str> {
    if found.is_empty() {
        return Cow::Borrowed(text);
    }
    // At one place the first finder wins, which knows the more telling name.
    crate::sort::by_key(&mut found, |part| part.start);
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    for part in found {
        if part.start < copied {
            continue;
        }
        out.push_str(&text[copied..part.start]);
        out.push_str(&part.mark);
        copied = part.end;
        remember(Known {
            mark: part.mark,
            value: text[part.start..part.end].to_owned(),
            place: Place::Anywhere,
            typed,
        });
    }
    out.push_str(&text[copied..]);
    Cow::Owned(out)
}

/// The marks in a text, each once.
fn marks_in(text: &str) -> Vec<&str> {
    /// Longer than any mark, so a stray opening does not swallow a page.
    const LONGEST: usize = 160;
    let mut marks: Vec<&str> = Vec::new();
    for (start, _) in text.match_indices(MARK) {
        let end = text[start..]
            .find([']', '\n'])
            .map(|at| start.saturating_add(at));
        if let Some(end) = end.filter(|end| end.saturating_sub(start) <= LONGEST)
            && text.as_bytes().get(end) == Some(&b']')
        {
            marks.push(&text[start..=end]);
        }
    }
    if text.contains(CREDENTIAL_MARK) {
        marks.push(CREDENTIAL_MARK);
    }
    marks.sort_unstable();
    marks.dedup();
    marks
}

/// The first mark in the strings of a call's arguments, for a call that could
/// only pass it on as text.
#[must_use]
pub fn mark_in(arguments: &serde_json::Value) -> Option<String> {
    match arguments {
        serde_json::Value::String(text) => marks_in(text).first().map(|mark| (*mark).to_owned()),
        serde_json::Value::Array(items) => items.iter().find_map(mark_in),
        serde_json::Value::Object(fields) => fields.values().find_map(mark_in),
        _ => None,
    }
}

/// Puts the values back that marks in `text` stand for, for a change to the file
/// at `path` that holds `current`.
///
/// A mark becomes a value only when the file holds that value already, or the
/// user typed it in this conversation, so nothing secret can be written where it
/// was not. A mark the file itself holds as text stays.
///
/// # Errors
///
/// When a mark stands for nothing in the file, or for more than one value.
pub fn restore<'a>(path: &Utf8Path, current: &str, text: &'a str) -> Result<Cow<'a, str>> {
    let marks = marks_in(text);
    if marks.is_empty() {
        return Ok(Cow::Borrowed(text));
    }
    // A file this process has not shown, as after a resume, is learned from first.
    if path.file_name().is_some_and(is_env_file) {
        learn_settings(current);
    }
    let _ = mask(current);
    let mut out = Cow::Borrowed(text);
    for mark in marks {
        let mut values: Vec<String> = Vec::new();
        let mut typed: Vec<String> = Vec::new();
        for entry in known().iter().filter(|entry| entry.mark == mark) {
            let list = if current.contains(entry.value.as_str()) {
                &mut values
            } else if entry.typed {
                &mut typed
            } else {
                continue;
            };
            if !list.contains(&entry.value) {
                list.push(entry.value.clone());
            }
        }
        if values.is_empty() {
            if current.contains(mark) {
                continue;
            }
            values = typed;
        }
        match values.as_slice() {
            [value] => out = Cow::Owned(out.replace(mark, value)),
            [] => {
                return Err(refused(
                    mark,
                    "and this file does not hold that value",
                    "leave the text with the mark out of the change; to use the value \
                     elsewhere, refer to its variable by name, or ask the user to put it there",
                ));
            }
            _ => {
                return Err(refused(
                    mark,
                    "and it could be more than one value",
                    "leave the lines with the mark out of old_string and new_string, and edit \
                     the lines around them",
                ));
            }
        }
    }
    Ok(out)
}

/// The refusal of a call that would pass a mark on as if it were the value.
#[must_use]
pub fn refusal(mark: &str) -> RuneError {
    refused(
        mark,
        "and only write_file, edit_file and apply_patch put the value back",
        "use the value through its variable or its file, or leave the mark out",
    )
}

fn refused(mark: &str, why: &str, hint: &str) -> RuneError {
    let mut message = String::new();
    let _ = write!(
        message,
        "`{mark}` stands for a value you were not shown, {why}"
    );
    RuneError::new(ErrorCode::InvalidField, message).with_hint(hint)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A body of `length` characters from `alphabet` that nobody typed. Built
    /// here so that no string of a key's shape stands in this file.
    fn body(alphabet: &str, length: usize) -> String {
        let letters: Vec<char> = alphabet.chars().collect();
        let mut state = 0x9E37_79B9_u64;
        (0..length)
            .map(|_| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1);
                let at = usize::try_from(state >> 40)
                    .unwrap_or(0)
                    .checked_rem(letters.len());
                letters[at.expect("letters")]
            })
            .collect()
    }

    const ALNUM: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    const UPPER: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    const HEX: &str = "0123456789abcdef";

    #[test]
    fn a_text_that_is_one_key_and_nothing_else_is_told_apart() {
        for (text, kind) in [
            (
                format!("sk-ant-api03-{}", body(ALNUM, 93)),
                Some("Anthropic key"),
            ),
            (format!("AIza{}", body(ALNUM, 35)), Some("Google API key")),
            (format!("sk-{}", body(HEX, 32)), Some("API key")),
            // One service puts hyphens in its keys.
            (
                format!("sk-api-{}-{}", body(ALNUM, 20), body(ALNUM, 30)),
                Some("API key"),
            ),
            (format!("is sk-{} mine?", body(HEX, 32)), None),
            (format!("sk-{} works", body(HEX, 32)), None),
            ("sk-loading-indicator-with-a-long-name-v2".to_owned(), None),
            (
                "what-does-this-do-and-why-does-it-do-that-1".to_owned(),
                None,
            ),
            ("sk-".to_owned(), None),
        ] {
            assert_eq!(token_kind(&text), kind, "{text}");
        }
        for (text, may) in [
            (body(ALNUM, 32), true),
            (format!("{}.{}", body(HEX, 32), body(ALNUM, 16)), true),
            (format!("what is {}", body(ALNUM, 32)), false),
            (body(ALNUM, 20), false),
            ("test_session_restore_2024.py".to_owned(), false),
            ("internationalizationandlocalization".to_owned(), false),
            ("https://example.com/a1b2c3d4e5f6a7b8".to_owned(), false),
        ] {
            assert_eq!(may_be_key(&text), may, "{text}");
        }
        assert!(begins_like_token("sk-an") && begins_like_token("gsk_1"));
        for text in ["", "s", "sk", "sketch", "sk-learn is slow"] {
            assert!(!begins_like_token(text), "{text}");
        }
    }

    #[test]
    fn a_key_is_taken_out_of_what_it_was_copied_with() {
        let key = format!("sk-ant-api03-{}", body(ALNUM, 93));
        for around in [
            "~",
            "\"~\"",
            "  '~' ",
            "ANTHROPIC_API_KEY=~",
            "export ANTHROPIC_API_KEY=\"~\"",
            "$env:ANTHROPIC_API_KEY = \"~\"",
            "set ANTHROPIC_API_KEY=~",
            "\"apiKey\": \"~\",",
            "Authorization: Bearer ~",
            "x-api-key: ~",
        ] {
            let text = around.replace('~', &key);
            assert_eq!(
                key_in(&text),
                Some(("Anthropic key", key.as_str())),
                "{text}"
            );
            // While it is still arriving.
            assert!(
                begins_like_token(&around.replace('~', "sk-ant-api03-k3V")),
                "{text}"
            );
        }
        // One without a shape, and one that ends as base64 does.
        assert_eq!(unwrapped("MY_TOKEN=abc123"), "abc123");
        assert_eq!(unwrapped("aGtleQ=="), "aGtleQ==");
        assert_eq!(unwrapped("my-token:abc123"), "my-token:abc123");
        for around in ["what is ~?", "~\nand more"] {
            let text = around.replace('~', &key);
            assert_eq!(key_in(&text), None, "{text}");
            assert_eq!(key_among(&text), Some(key.as_str()), "{text}");
        }
        let other = format!("gsk_{}", body(ALNUM, 52));
        assert_eq!(key_among(&format!("{key} {other}")), None);
    }

    #[test]
    fn a_short_password_in_an_env_file_is_hidden_where_it_is_said_to_be_one() {
        learn_settings(
            "SHORTDB_PASSWORD=hunter2\nSHORT_C_TOKEN=abc123\nSHORT_PIN_PASS=4812\n\
             SHORT_URL=postgres://shop:geheim7@localhost/db\n\
             SHORT_DEV_URL=postgres://postgres:postgres@localhost/db\n\
             SHORT_MAX_TOKENS=4096\nSHORT_USE_KEY=true\n",
        );
        for (line, shown) in [
            (
                "SHORTDB_PASSWORD=hunter2",
                "SHORTDB_PASSWORD=[hidden by rune: value of SHORTDB_PASSWORD]",
            ),
            (
                "SHORT_C_TOKEN=abc123",
                "SHORT_C_TOKEN=[hidden by rune: value of SHORT_C_TOKEN]",
            ),
            (
                "SHORT_PIN_PASS=4812",
                "SHORT_PIN_PASS=[hidden by rune: value of SHORT_PIN_PASS]",
            ),
            (
                "postgres://shop:geheim7@localhost/db",
                "postgres://shop:[hidden by rune: password in SHORT_URL]@localhost/db",
            ),
            // Elsewhere these are words and numbers like any other.
            ("abc123 hunter2 geheim7", "abc123 hunter2 geheim7"),
            ("SHORT_MAX_TOKENS=4096", "SHORT_MAX_TOKENS=4096"),
            ("SHORT_USE_KEY=true", "SHORT_USE_KEY=true"),
            (
                "postgres://postgres:postgres@localhost/db",
                "postgres://postgres:postgres@localhost/db",
            ),
        ] {
            assert_eq!(mask(line), shown);
        }
    }

    #[test]
    fn the_shapes_of_real_keys_are_replaced_by_what_they_are() {
        let web_token = format!(
            "eyJ{}.eyJ{}.{}",
            body(ALNUM, 33),
            body(ALNUM, 60),
            body(ALNUM, 43)
        );
        for (secret, label) in [
            (format!("sk-ant-api03-{}", body(ALNUM, 93)), "Anthropic key"),
            (format!("sk-proj-{}", body(ALNUM, 120)), "OpenAI key"),
            (format!("sk-{}", body(ALNUM, 48)), "API key"),
            (format!("sk-or-v1-{}", body(HEX, 64)), "OpenRouter key"),
            (format!("ghp_{}", body(ALNUM, 36)), "GitHub token"),
            (format!("github_pat_{}", body(ALNUM, 82)), "GitHub token"),
            (format!("glpat-{}", body(ALNUM, 20)), "GitLab token"),
            (format!("xoxb-{}", body(ALNUM, 40)), "Slack token"),
            (format!("AIza{}", body(ALNUM, 35)), "Google API key"),
            (format!("AKIA{}", body(UPPER, 16)), "AWS access key"),
            (format!("sk_live_{}", body(ALNUM, 24)), "Stripe key"),
            (format!("npm_{}", body(ALNUM, 36)), "npm token"),
            (web_token, "web token"),
        ] {
            for (before, after) in [("", ""), ("key = \"", "\""), ("a:", ", b"), ("\\n", "\\n")] {
                assert_eq!(
                    mask_typed(&format!("{before}{secret}{after}")),
                    format!("{before}[hidden by rune: {label}]{after}"),
                    "{secret}"
                );
            }
        }
    }

    #[test]
    fn hashes_ids_and_keys_made_up_for_a_test_are_left_alone() {
        for kept in [
            format!("commit {}", body(HEX, 40)),
            format!("sha256:{}", body(HEX, 64)),
            format!("integrity sha512-{}==", body(ALNUM, 86)),
            "id 123e4567-e89b-12d3-a456-426614174000".to_owned(),
            "AKIAIOSFODNN7EXAMPLE".to_owned(),
            "sk-fixture-credential-0123456789".to_owned(),
            "sk-abcdefghijklmnopqrstuvwxyz0123456789".to_owned(),
            "ghp_xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx".to_owned(),
            // Parts of ordinary words and names.
            format!("disk-{}", body(ALNUM, 40)),
            "sk-toggleable__control--with-a-long-class-name-2".to_owned(),
            format!("x{}AKIA{}", body(UPPER, 4), body(UPPER, 16)),
            // One character short, and one too many.
            format!("AIza{}", body(ALNUM, 34)),
            format!("AKIA{}", body(UPPER, 17)),
            "-----BEGIN CERTIFICATE-----\nMIIDdzCCAl+gAwIBAgIEAgAAuTANBgkq\n-----END CERTIFICATE-----"
                .to_owned(),
            "-----BEGIN PRIVATE KEY-----\nfixture\n-----END PRIVATE KEY-----".to_owned(),
        ] {
            assert_eq!(mask_typed(&kept), kept);
        }
    }

    #[test]
    fn a_private_key_keeps_its_lines() {
        let lines = [
            body(ALNUM, 64),
            body(ALNUM, 63) + "+",
            body(ALNUM, 30) + "==",
        ];
        let key = format!(
            "-----BEGIN RSA PRIVATE KEY-----\n{}\n-----END RSA PRIVATE KEY-----\nafter\n",
            lines.join("\n")
        );
        assert_eq!(
            mask_typed(&key),
            "-----BEGIN RSA PRIVATE KEY-----\n\
             [hidden by rune: private key, line 1]\n\
             [hidden by rune: private key, line 2]\n\
             [hidden by rune: private key, line 3]\n\
             -----END RSA PRIVATE KEY-----\nafter\n"
        );
        // Numbered, as a file is read, and written out in a string.
        let numbered = format!(
            "     1\t-----BEGIN PRIVATE KEY-----\n     2\t{}\n",
            lines[0]
        );
        assert!(mask_typed(&numbered).contains("     2\t[hidden by rune: private key, line 1]\n"));
        let escaped = format!(
            "KEY=\"-----BEGIN PRIVATE KEY-----\\n{}\\n-----END PRIVATE KEY-----\"",
            lines.join("\\n")
        );
        assert_eq!(
            mask_typed(&escaped),
            "KEY=\"-----BEGIN PRIVATE KEY-----[hidden by rune: private key]-----END PRIVATE KEY-----\""
        );
    }

    #[test]
    fn the_values_an_env_file_calls_secret_are_known_wherever_they_appear() {
        let dir = tempfile::tempdir().expect("directory");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let (token, password) = (body(ALNUM, 24), format!("{}7", body(ALNUM, 11)));
        std::fs::write(
            root.join(".env"),
            format!(
                "# comment\nSTORE_TOKEN={token}\nexport PLAIN_PASSWORD='postgres'\n\
                 DATABASE_URL=postgres://app:{password}@db/main\nPORT=30001234\n\
                 NODE_ENV=development1\nTOKEN_URL=https://auth.example.com/token\n\
                 NEXT_PUBLIC_KEY=pk{token}\nEMPTY_KEY=\nOTHER_KEY=your-key-here-123\n"
            ),
        )
        .expect("file");
        std::fs::write(root.join(".env.example"), "SAMPLE_TOKEN=abc123def456\n").expect("file");
        learn_project(root);
        assert_eq!(
            mask(&format!("curl -H 'X-Token: {token}' db:{password}@db")),
            "curl -H 'X-Token: [hidden by rune: value of STORE_TOKEN]' \
             db:[hidden by rune: password in DATABASE_URL]@db"
        );
        // An ordinary word is hidden only as the value of its name.
        assert_eq!(
            mask("PLAIN_PASSWORD='postgres' for postgres"),
            "PLAIN_PASSWORD='[hidden by rune: value of PLAIN_PASSWORD]' for postgres"
        );
        let kept =
            "30001234 development1 https://auth.example.com/token your-key-here-123 abc123def456";
        assert_eq!(mask(kept), kept);
        // What the user wrote does not depend on what is known.
        assert_eq!(mask_typed(&token), token);
    }

    #[test]
    fn a_mark_is_put_back_only_where_the_value_was() {
        let (one, two) = (body(ALNUM, 36), body(HEX, 36));
        let at = Utf8Path::new("settings.toml");
        let file = format!("first = \"ghp_{one}\"\nname = \"a\"\n");
        let shown = mask(&file).into_owned();
        assert!(!shown.contains(&one));
        // The whole file written back as it was shown is the file.
        assert_eq!(restore(at, &file, &shown).expect("restored"), file);
        // Elsewhere it is refused, and so is a mark that could be two values.
        assert!(restore(at, "something else", &shown).is_err());
        let both = format!("{file}second = \"ghp_{two}\"\n");
        let shown = mask(&both).into_owned();
        let error = restore(at, &both, &shown).expect_err("ambiguous");
        assert!(error.message().contains("more than one"), "{error}");
        assert!(restore(at, &both, "name = \"b\"").is_ok());
        // Text that is a mark in the file itself stays what it is.
        let source = "const MARK: &str = \"[hidden by rune: GitHub token]\";";
        assert_eq!(restore(at, source, source).expect("literal"), source);
        // A `.env` file nobody has read in this process, as after a resume.
        let settings = format!("SOME_SECRET={}\n", body(UPPER, 30));
        let marked = "SOME_SECRET=[hidden by rune: value of SOME_SECRET]\n";
        assert_eq!(
            restore(Utf8Path::new("api/.env"), &settings, marked).expect("learned"),
            settings
        );
        // What the user typed may be written where it was not.
        let typed = format!("shpat_{}", body(HEX, 32));
        let said = mask_typed(&typed).into_owned();
        assert_eq!(restore(at, "", &said).expect("typed"), typed);
    }

    #[test]
    fn little_in_this_repository_is_taken_for_a_secret() {
        let root = Utf8Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut folders = vec![root.clone()];
        let (mut files, mut lines, mut marked) = (0_usize, 0_usize, Vec::new());
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(&folder).expect("folder").flatten() {
                let path = folder.join(entry.file_name().to_str().expect("utf8"));
                let name = path.file_name().unwrap_or_default();
                if path.is_dir() {
                    if !matches!(name, "target" | "node_modules" | ".git" | "docs") {
                        folders.push(path);
                    }
                } else if let Some(text) =
                    read_small(path.as_std_path()).or_else(|| std::fs::read_to_string(&path).ok())
                {
                    files = files.saturating_add(1);
                    lines = lines.saturating_add(text.lines().count());
                    let count = mask_typed(&text).matches(MARK).count();
                    let there = text.matches(MARK).count();
                    if count > there {
                        marked.push((path, count.saturating_sub(there)));
                    }
                }
            }
        }
        println!("{files} files, {lines} lines, marked: {marked:?}");
        assert!(files > 200, "the repository was not found: {files}");
        let total: usize = marked.iter().map(|(_, count)| count).sum();
        assert!(total <= 5, "{total} in {marked:?}");
    }
}

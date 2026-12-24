//! The sign-in that is kept: which account, under which registration, and the
//! tokens that stand for it.
//!
//! The access token lasts an hour. The refresh token that gets the next one is
//! replaced each time it is used, and using an old one again ends the session.
//! So every renewal happens under one lock for all of the user's processes, and
//! whoever waited for it reads what the other one stored instead of asking too.

use std::time::Duration;

use camino::Utf8PathBuf;
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::paths::{self, Paths};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Said, get, issuer, now, post};

/// What requests are allowed to do with the plan. Without it a sign-in only
/// says who the user is.
pub const PERMISSION: &str = "chatgpt.tokens.use.direct";

/// The service that tokens are asked for.
pub const RESOURCE: &str = "https://api.openai.com/v1";

const VERSION: u32 = 1;

/// Largest file read back.
const MAX_BYTES: u64 = 128 * 1024;

/// How long before it runs out a token is renewed.
const RENEW_BEFORE_SECONDS: u64 = 300;

/// How long a token has to last to be used when it could not be renewed.
const LAST_SECONDS: u64 = 30;

/// What the service says of a refresh token that will never work again.
const SPENT: &[&str] = &[
    "invalid_grant",
    "invalid_refresh_token",
    "token_expired",
    "refresh_token_expired",
    "refresh_token_invalidated",
    "refresh_token_reused",
];

/// One account, as it is stored. The registration outlives its tokens: signing
/// in again under it keeps what the user set for Rune in ChatGPT's settings.
#[derive(Clone, Serialize, Deserialize)]
pub struct Account {
    version: u32,
    /// The registration this account was given at its first sign-in.
    pub client_id: String,
    /// The account's own identifier.
    pub subject: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    /// Absent after signing out, and once they no longer work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<Tokens>,
}

/// What stands for the user. Never printed, so it has no `Debug`.
#[derive(Clone, Serialize, Deserialize)]
pub struct Tokens {
    access_token: String,
    refresh_token: String,
    /// Seconds since 1970, by this computer's clock.
    saved_at: u64,
    expires_at: u64,
}

impl Account {
    pub fn new(client_id: String, subject: String, email: Option<String>, tokens: Tokens) -> Self {
        Self {
            version: VERSION,
            client_id,
            subject,
            email,
            tokens: Some(tokens),
        }
    }

    /// How the account is named to its user.
    #[must_use]
    pub fn name(&self) -> &str {
        self.email.as_deref().unwrap_or("an account without email")
    }
}

impl Tokens {
    /// Reads the answer of the token endpoint, or says what is wrong with it.
    pub fn read(answer: &Value) -> std::result::Result<Self, &'static str> {
        #[derive(Deserialize)]
        struct Raw {
            access_token: String,
            refresh_token: String,
            token_type: String,
            expires_in: u64,
            scope: String,
        }
        let Ok(raw) = Raw::deserialize(answer) else {
            return Err("its answer was incomplete");
        };
        let plain =
            |token: &str| !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_graphic());
        if !raw.token_type.eq_ignore_ascii_case("bearer")
            || !plain(&raw.access_token)
            || !plain(&raw.refresh_token)
        {
            return Err("its answer was not usable");
        }
        if !raw.scope.split_whitespace().any(|one| one == PERMISSION) {
            return Err(NOT_PERMITTED);
        }
        let saved_at = now();
        let tokens = Self {
            access_token: raw.access_token,
            refresh_token: raw.refresh_token,
            saved_at,
            expires_at: saved_at.saturating_add(raw.expires_in),
        };
        tokens.guard();
        Ok(tokens)
    }

    /// Makes sure that neither token is ever shown or sent on.
    fn guard(&self) {
        rune_net::redact::remember_secret(&self.access_token);
        rune_net::redact::remember_secret(&self.refresh_token);
    }

    /// Whether the access token lasts for `more` seconds. A clock that was set
    /// back says nothing about it.
    fn lasts(&self, more: u64) -> bool {
        let now = now();
        now.saturating_add(more) < self.expires_at && now.saturating_add(60) >= self.saved_at
    }
}

/// Why a sign-in is of no use here.
pub const NOT_PERMITTED: &str = "Rune was not allowed to use the plan";

/// What the file of a provider or of a named account there holds, or nothing
/// when there is none.
pub fn load(paths: &Paths, name: &str) -> Result<Option<Account>> {
    let path = paths.plan_sign_in_file(name);
    let Some(text) = paths::read_private(&path, MAX_BYTES)? else {
        return Ok(None);
    };
    let account = serde_json::from_str::<Account>(&text)
        .ok()
        .filter(|account| account.version == VERSION)
        .ok_or_else(|| {
            RuneError::new(
                ErrorCode::CorruptRecord,
                format!("the ChatGPT sign-in in {path} cannot be read"),
            )
            .with_hint(format!(
                "remove {path} and run `rune connect {name}` to sign in again"
            ))
        })?;
    if let Some(tokens) = &account.tokens {
        tokens.guard();
    }
    Ok(Some(account))
}

/// How the account signed in under a name is named to its user, with another
/// name it is signed in under too: a browser that remembers one account signs
/// that one in, whichever was meant.
#[must_use]
pub fn described(paths: &Paths, name: &str) -> Option<String> {
    let account = load(paths, name).ok()??;
    account.tokens.as_ref()?;
    let accounts = std::fs::read_dir(paths.plan_accounts_dir()).ok();
    let others = accounts.into_iter().flatten().filter_map(|entry| {
        let file = entry.ok()?.file_name().into_string().ok()?;
        file.strip_suffix(".json").map(str::to_owned)
    });
    let same = std::iter::once(super::NAME.to_owned())
        .chain(others)
        .filter(|other| other != name)
        .find(|other| {
            load(paths, other)
                .ok()
                .flatten()
                .is_some_and(|other| other.tokens.is_some() && other.subject == account.subject)
        });
    Some(match same {
        Some(other) => format!("{}, as {other} is", account.name()),
        None => account.name().to_owned(),
    })
}

/// Holds off every other process that would change the sign-in.
pub fn lock(paths: &Paths, name: &str) -> Result<std::fs::File> {
    paths::create_dir_private(&paths.state_root)?;
    if rune_core::config::is_account(name) {
        paths::create_dir_private(&paths.plan_accounts_dir())?;
    }
    paths::lock_private(&paths.plan_sign_in_file(name).with_extension("lock"))
}

/// Stores the account whole. A refresh token cannot be asked for twice, so a
/// file that another program holds for a moment is tried again.
pub fn save(paths: &Paths, name: &str, account: &Account) -> Result<()> {
    let text = serde_json::to_string(account)?;
    let mut tries = 0_u32;
    loop {
        match paths::write_private_atomic(&paths.plan_sign_in_file(name), &text) {
            Err(_) if tries < 10 => {
                tries = tries.saturating_add(1);
                std::thread::sleep(Duration::from_millis(100));
            }
            done => return done,
        }
    }
}

/// The identifier of this installation, random and made once. It outlives
/// every sign-in and is stored beside them, so copying a sign-in to another
/// machine does not make the two one.
pub fn host_id(paths: &Paths) -> Result<String> {
    let path: Utf8PathBuf = paths.state_root.join("chatgpt-host");
    let _lock = lock(paths, super::NAME)?;
    let known = paths::read_private(&path, 1_024)?
        .map(|text| text.trim().to_owned())
        .filter(|id| id.starts_with("urn:uuid:") && id.len() == 45);
    if let Some(id) = known {
        return Ok(id);
    }
    let id = format!(
        "urn:uuid:{}",
        random_uuid(&rune_context::mcp::oauth::random_secret()?)
    );
    paths::write_private_atomic(&path, &id)?;
    Ok(id)
}

/// A version 4 UUID from a random text.
fn random_uuid(random: &str) -> String {
    use sha2::{Digest as _, Sha256};
    let digest = format!("{:x}", Sha256::digest(random.as_bytes()));
    let part = |from: usize, to: usize| digest.get(from..to).unwrap_or_default();
    // The variant is one of 8, 9, a and b.
    let variant = match digest.as_bytes().get(16) {
        Some(b'0'..=b'3') => '8',
        Some(b'4'..=b'7') => '9',
        Some(b'8'..=b'9' | b'a' | b'b') => 'a',
        _ => 'b',
    };
    format!(
        "{}-{}-4{}-{variant}{}-{}",
        part(0, 8),
        part(8, 12),
        part(13, 16),
        part(17, 20),
        part(20, 32)
    )
}

/// Whether there is a sign-in to use, without asking anyone.
#[must_use]
pub fn is_signed_in(paths: &Paths, name: &str) -> bool {
    load(paths, name).is_ok_and(|account| account.is_some_and(|account| account.tokens.is_some()))
}

fn signed_out(name: &str) -> RuneError {
    RuneError::new(
        ErrorCode::AuthenticationRequired,
        "you are not signed in to ChatGPT",
    )
    .with_hint(format!("run `rune connect {name}` to sign in"))
}

/// Makes sure that somebody is signed in, without asking the service.
pub fn check(paths: &Paths, name: &str) -> Result<()> {
    match load(paths, name)? {
        Some(account) if account.tokens.is_some() => Ok(()),
        _ => Err(signed_out(name)),
    }
}

/// Returns a token that works now, renewing it when it is about to run out.
///
/// # Errors
///
/// Fails when nobody is signed in, when the sign-in no longer works, and when
/// the service cannot be reached and the token at hand has run out.
pub fn token(paths: &Paths, name: &str) -> Result<String> {
    let usable = |account: &Account| {
        let tokens = account.tokens.as_ref()?;
        tokens
            .lasts(RENEW_BEFORE_SECONDS)
            .then(|| tokens.access_token.clone())
    };
    let account = load(paths, name)?.ok_or_else(|| signed_out(name))?;
    if let Some(token) = usable(&account) {
        return Ok(token);
    }
    if account.tokens.is_none() {
        return Err(signed_out(name));
    }
    let _lock = lock(paths, name)?;
    // Another process may have done it while this one waited.
    let account = load(paths, name)?.ok_or_else(|| signed_out(name))?;
    if let Some(token) = usable(&account) {
        return Ok(token);
    }
    renew(paths, name, account)
}

/// Gets new tokens for the old ones. The caller holds the lock.
fn renew(paths: &Paths, name: &str, mut account: Account) -> Result<String> {
    let old = account.tokens.take().ok_or_else(|| signed_out(name))?;
    let answer = post(
        &token_url(),
        &[
            ("grant_type", "refresh_token"),
            ("client_id", &account.client_id),
            ("refresh_token", &old.refresh_token),
            ("resource", RESOURCE),
        ],
    );
    let failed = match answer {
        Ok(answer) if answer.status == 200 => match Tokens::read(&answer.body) {
            Ok(tokens) => {
                let token = tokens.access_token.clone();
                account.tokens = Some(tokens);
                save(paths, name, &account)?;
                return Ok(token);
            }
            Err(why) if why == NOT_PERMITTED => return end(paths, name, &account, why),
            Err(why) => unclear(why),
        },
        Ok(answer) if SPENT.contains(&answer.error_code()) => {
            return end(paths, name, &account, "OpenAI ended the sign-in");
        }
        Ok(answer) if answer.error_code() == "invalid_client" => {
            return Err(RuneError::new(
                ErrorCode::AuthenticationRequired,
                "OpenAI does not know this installation of Rune any more",
            )
            .with_hint(format!(
                "run `rune connect {name} --new-account` to register it again"
            )));
        }
        Ok(answer) => unclear(&answer.words()),
        Err(err) => unclear(err.message()),
    };
    if old.lasts(LAST_SECONDS) {
        return Ok(old.access_token);
    }
    Err(failed)
}

/// Forgets tokens that will not work again, and keeps the registration.
fn end(paths: &Paths, name: &str, account: &Account, why: &str) -> Result<String> {
    save(paths, name, account)?;
    Err(RuneError::new(
        ErrorCode::AuthenticationRequired,
        format!("you are no longer signed in to ChatGPT: {why}"),
    )
    .with_hint(format!("run `rune connect {name}` to sign in again")))
}

fn unclear(why: &str) -> RuneError {
    RuneError::new(
        ErrorCode::TransportFailure,
        format!("the ChatGPT sign-in could not be renewed: {why}"),
    )
    .with_hint("try again in a moment; you are not signed out")
}

pub fn token_url() -> String {
    format!("{}/api/accounts/oauth/token", issuer())
}

/// What signing out came to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SignedOut {
    /// Nobody was signed in.
    Already,
    /// The tokens are gone here and no longer work anywhere.
    Everywhere,
    /// The tokens are gone here, and the service could not be told.
    HereOnly,
}

/// Ends the sign-in at the service and removes its tokens from this machine.
/// The registration stays, for the next sign-in to the same account.
pub fn sign_out(paths: &Paths, name: &str, offline: bool) -> Result<SignedOut> {
    if !is_signed_in(paths, name) {
        return Ok(SignedOut::Already);
    }
    let _lock = lock(paths, name)?;
    let Some(mut account) = load(paths, name)? else {
        return Ok(SignedOut::Already);
    };
    let Some(tokens) = account.tokens.take() else {
        return Ok(SignedOut::Already);
    };
    let told = !offline && revoke(&account.client_id, &tokens);
    save(paths, name, &account)?;
    Ok(if told {
        SignedOut::Everywhere
    } else {
        SignedOut::HereOnly
    })
}

/// Tells the service that tokens are not to work any more, trying again when
/// it could not be reached.
pub fn revoke(client_id: &str, tokens: &Tokens) -> bool {
    let issuer = issuer();
    let once = || -> Option<Said> {
        let known = get(&format!("{issuer}/.well-known/openid-configuration")).ok()?;
        let url = known.body.get("revocation_endpoint")?.as_str()?;
        // The token goes to its issuer or nowhere.
        if !url.starts_with(&format!("{issuer}/")) {
            return None;
        }
        post(
            url,
            &[
                ("token", &tokens.refresh_token),
                ("token_type_hint", "refresh_token"),
                ("client_id", client_id),
            ],
        )
        .ok()
    };
    for wait in [500, 1_500, 0] {
        match once() {
            Some(answer) if answer.status == 200 => return true,
            Some(answer) if answer.status < 500 => return false,
            _ => std::thread::sleep(Duration::from_millis(wait)),
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_installation_is_a_random_uuid() {
        let id = random_uuid("one");
        assert_ne!(id, random_uuid("two"));
        assert!(rune_net::redact::redact(&id) != id, "not a UUID: {id}");
        assert_eq!(id.as_bytes()[14], b'4');
        assert!(b"89ab".contains(&id.as_bytes()[19]), "{id}");
    }
}

//! Asking the user in the browser.
//!
//! The browser is sent to the vendor, the user allows it there, and the vendor
//! sends the browser back to a listener on this machine with a one-time code.
//! The listener takes one answer, on the loopback address only, and for a
//! limited time. Nothing is stored before everything about the answer was
//! checked.

use std::io::Write as _;
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rune_context::mcp::oauth::{challenge, encode, random_secret, read_request};
use rune_core::config::Settings;
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::paths::Paths;

use super::account::{self, Account, NOT_PERMITTED, PERMISSION, RESOURCE, Tokens};
use super::{get, id_token, is_code, issuer, now, post, stand_in};

/// How long the user has. A first sign-in can mean finding a password and a
/// second factor, or setting up a way in from another machine.
const PATIENCE: Duration = Duration::from_secs(600);

/// How long one connection may take to say what it wants. A browser opens some
/// that never do.
const REQUEST_TIME: Duration = Duration::from_secs(2);

/// Largest request taken. A browser sends the cookies of every server that ever
/// ran on this address along, whatever its port.
const MAX_REQUEST_BYTES: usize = 128 * 1024;

/// How often a waiting sign-in looks whether it is still wanted.
const POLL: Duration = Duration::from_millis(20);

/// Where the browser comes back to. The vendor allows any port and nothing
/// else to differ between two sign-ins.
const CALLBACK_PATH: &str = "/auth/callback";

/// What stands for a registration until there is one.
const UNREGISTERED: &str = "dynamic_agent_client";

/// A sign-in that waits for the browser.
pub struct SignIn {
    listener: TcpListener,
    port: u16,
    /// The path that sends a browser on to the vendor. It is random, because
    /// whoever knows it could answer in the user's place.
    start: String,
    authorize_url: String,
    redirect_uri: String,
    state: String,
    nonce: String,
    verifier: String,
    deadline: Instant,
    /// The provider it is for, or the user's name for an account there.
    name: String,
    /// The account that signs in again.
    known: Option<Account>,
    opened: bool,
}

/// Starts a sign-in for the provider of `settings` and opens the browser on it.
/// The account that was used before under that name signs in again, unless it is
/// to be a `new_account`.
///
/// # Errors
///
/// Fails offline and when no port can be listened on.
pub fn begin(paths: &Paths, settings: &Settings, new_account: bool) -> Result<SignIn> {
    if settings.offline && stand_in().is_none() {
        return Err(RuneError::new(
            ErrorCode::PermissionDenied,
            "signing in to ChatGPT needs the network, and Rune is offline",
        )
        .with_hint("remove the offline setting and try again"));
    }
    let host_id = account::host_id(paths)?;
    // A file that cannot be read is no reason to refuse: this replaces it.
    let name = settings.provider.to_string();
    let known = account::load(paths, &name)
        .ok()
        .flatten()
        .filter(|_| !new_account);
    let io = |_| {
        RuneError::new(
            ErrorCode::IoFailure,
            "no port could be opened on 127.0.0.1 for the browser to come back to",
        )
    };
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(io)?;
    listener.set_nonblocking(true).map_err(io)?;
    let port = listener.local_addr().map_err(io)?.port();
    let redirect_uri = format!("http://127.0.0.1:{port}{CALLBACK_PATH}");
    let (state, nonce, verifier) = (random_secret()?, random_secret()?, random_secret()?);
    let challenge = challenge(&verifier);
    let scope = format!("openid profile email offline_access resource.invoke {PERMISSION}");
    let mut parameters = vec![
        (
            "client_id",
            known
                .as_ref()
                .map_or(UNREGISTERED, |account| account.client_id.as_str()),
        ),
        ("ext_agent_host_id", host_id.as_str()),
        ("response_type", "code"),
        ("redirect_uri", redirect_uri.as_str()),
        ("scope", scope.as_str()),
        ("resource", RESOURCE),
        ("state", state.as_str()),
        ("nonce", nonce.as_str()),
        ("code_challenge_method", "S256"),
        ("code_challenge", challenge.as_str()),
    ];
    // Named once, when the registration is made. The user can change it there.
    if known.is_none() {
        parameters.push(("agent_name_hint", "Rune"));
    }
    let query: Vec<String> = parameters
        .iter()
        .map(|(name, value)| format!("{name}={}", encode(value)))
        .collect();
    let mut waiting = SignIn {
        listener,
        port,
        start: format!("/{}", random_secret()?.get(..22).unwrap_or_default()),
        authorize_url: format!("{}/api/accounts/authorize?{}", issuer(), query.join("&")),
        redirect_uri,
        state,
        nonce,
        verifier,
        deadline: Instant::now()
            .checked_add(PATIENCE)
            .unwrap_or_else(Instant::now),
        name,
        known,
        opened: false,
    };
    // From another machine the browser here is not the one the user sees.
    if remote().is_none() && stand_in().is_none() {
        waiting.opened = crate::mcp_oauth::open_in_browser(&waiting.address());
    }
    Ok(waiting)
}

impl SignIn {
    /// The address to open. It is on this machine, short enough to copy, and
    /// sends the browser on to the vendor.
    #[must_use]
    pub fn address(&self) -> String {
        format!("http://127.0.0.1:{}{}", self.port, self.start)
    }

    /// Tells the user what to do now, the address last and on its own line.
    #[must_use]
    pub fn what_to_do(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if let Some(account) = &self.known {
            lines.push(format!(
                "Sign in as {}, the account used before.",
                account.name()
            ));
        }
        if let Some(login) = remote() {
            let port = self.port;
            lines.push(
                "You are on another machine over SSH. On your own computer, first run".to_owned(),
            );
            lines.push(format!("  ssh -N -L {port}:127.0.0.1:{port} {login}"));
            lines.push("and leave it running. Then open this address there:".to_owned());
        } else if self.opened {
            lines.push(
                "Your browser opens on ChatGPT. If it does not, open this address:".to_owned(),
            );
        } else {
            lines.push("Open this address in a browser on this computer:".to_owned());
        }
        lines.push(self.address());
        lines
    }

    /// Waits for the browser to come back, and stores the account that signed
    /// in. Returns how it is named.
    ///
    /// # Errors
    ///
    /// Fails when the user declined, when it took too long or `stopped` was
    /// set, and when anything about the answer is not as it must be. Nothing is
    /// stored then, and what was stored before stays.
    pub fn finish(self, paths: &Paths, stopped: &AtomicBool) -> Result<String> {
        let host = format!("127.0.0.1:{}", self.port);
        loop {
            still_wanted(stopped)?;
            if Instant::now() >= self.deadline {
                return Err(RuneError::new(
                    ErrorCode::Timeout,
                    "nobody signed in to ChatGPT within 10 minutes",
                )
                .with_hint(format!("run `rune connect {}` to try again", self.name)));
            }
            let Ok((mut stream, _)) = self.listener.accept() else {
                std::thread::sleep(POLL);
                continue;
            };
            // On macOS an accepted socket is as nonblocking as its listener.
            if stream.set_nonblocking(false).is_err() {
                continue;
            }
            let soon = Instant::now()
                .checked_add(REQUEST_TIME)
                .unwrap_or(self.deadline);
            let asked = read_request(&mut stream, &host, MAX_REQUEST_BYTES, soon);
            match asked {
                Ok((path, answer)) if path == CALLBACK_PATH => {
                    let signed_in = self.settle(paths, &answer, stopped).map_err(|err| {
                        let hint = err.hint().unwrap_or_default();
                        let named = format!("`rune connect {}`", self.name);
                        let hint = hint.replace("`rune connect chatgpt`", &named);
                        err.with_hint(hint)
                    });
                    reply(
                        &mut stream,
                        "200 OK",
                        "",
                        if signed_in.is_ok() {
                            "You are signed in. Close this page and go back to Rune."
                        } else {
                            "The sign-in did not work. Go back to Rune, which says why."
                        },
                    );
                    return signed_in;
                }
                Ok((path, _)) if path == self.start => {
                    let to = format!("Location: {}\r\n", self.authorize_url);
                    reply(&mut stream, "302 Found", &to, "");
                }
                // A request for an icon, or from something else on this machine.
                _ => reply(&mut stream, "404 Not Found", "", "There is nothing here."),
            }
        }
    }

    /// Checks the answer, exchanges its code, checks what came back, and
    /// stores it.
    fn settle(
        &self,
        paths: &Paths,
        answer: &rune_core::SortedMap<String, String>,
        stopped: &AtomicBool,
    ) -> Result<String> {
        let part = |name: &str| {
            answer
                .get(name)
                .map(String::as_str)
                .filter(|value| !value.is_empty())
        };
        if part("state") != Some(&self.state) {
            return Err(refused("the browser came back from another sign-in"));
        }
        match part("error") {
            Some("access_denied") => {
                return Err(RuneError::new(
                    ErrorCode::Cancelled,
                    "you did not allow Rune to use your ChatGPT plan",
                )
                .with_hint(
                    "nothing was stored; run `rune connect chatgpt` to try again, or connect a provider with an API key",
                ));
            }
            Some(code) => {
                let code = if is_code(code) { code } else { "error" };
                return Err(refused(&format!("OpenAI answered `{code}`")));
            }
            None => {}
        }
        let given = part("client_id");
        let client_id = match (&self.known, given) {
            (Some(known), None) => known.client_id.as_str(),
            (Some(known), Some(given)) if known.client_id == given => given,
            (Some(_), Some(_)) => {
                return Err(refused("the answer was for another registration of Rune"));
            }
            (None, Some(given)) if is_registration(given) => given,
            (None, _) => return Err(refused("OpenAI did not register Rune")),
        };
        let code = part("code").ok_or_else(|| refused("the answer had no code"))?;

        let answer = post(
            &account::token_url(),
            &[
                ("grant_type", "authorization_code"),
                ("client_id", client_id),
                ("code", code),
                ("code_verifier", &self.verifier),
                ("redirect_uri", &self.redirect_uri),
                ("resource", RESOURCE),
            ],
        )?;
        if answer.status != 200 {
            return Err(refused(&format!(
                "OpenAI did not accept the code ({})",
                answer.words()
            )));
        }
        let tokens = Tokens::read(&answer.body).map_err(|why| {
            let hint = if why == NOT_PERMITTED {
                "nothing was stored; sign in again and allow Rune to use your ChatGPT plan, or connect a provider with an API key"
            } else {
                "nothing was stored; try again"
            };
            refused(why).with_hint(hint)
        })?;
        let proof = answer
            .body
            .get("id_token")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| refused("OpenAI did not say who signed in"))?;
        let issuer = issuer();
        let keys = get(&format!("{issuer}/.well-known/jwks.json"))?;
        let who = id_token::verify(
            proof,
            &keys.body,
            &id_token::Expected {
                issuer: &issuer,
                client_id,
                nonce: &self.nonce,
                now: now(),
            },
        )?;
        let email = who.email.filter(|email| {
            email.len() <= 254 && email.contains('@') && email.chars().all(|ch| !ch.is_control())
        });
        if let Some(known) = &self.known
            && known.subject != who.sub
        {
            return Err(RuneError::new(
                ErrorCode::ProtocolViolation,
                format!(
                    "you signed in as {}, and Rune was used with {} before",
                    email.as_deref().unwrap_or("another account"),
                    known.name()
                ),
            )
            .with_hint(format!(
                "nothing was changed; sign in as {} again, or run `rune connect {} --new-account` to use the other account instead",
                known.name(),
                self.name
            )));
        }

        still_wanted(stopped)?;
        let account = Account::new(client_id.to_owned(), who.sub, email, tokens);
        let lock = account::lock(paths, &self.name)?;
        let before = account::load(paths, &self.name).ok().flatten();
        account::save(paths, &self.name, &account)?;
        drop(lock);
        // One account under each name: the tokens of another are not left working.
        if let Some(before) = before
            && before.client_id != account.client_id
            && let Some(tokens) = &before.tokens
        {
            account::revoke(&before.client_id, tokens);
        }
        Ok(account::described(paths, &self.name).unwrap_or_default())
    }
}

/// Whether a text can be the registration the vendor gave this installation.
fn is_registration(id: &str) -> bool {
    id != UNREGISTERED
        && id.len() <= 256
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

fn still_wanted(stopped: &AtomicBool) -> Result<()> {
    if stopped.load(Ordering::Relaxed) {
        return Err(RuneError::new(
            ErrorCode::Cancelled,
            "the sign-in was stopped",
        ));
    }
    Ok(())
}

fn refused(why: &str) -> RuneError {
    RuneError::new(
        ErrorCode::ProtocolViolation,
        format!("signing in to ChatGPT did not work: {why}"),
    )
    .with_hint("nothing was stored; run `rune connect chatgpt` to try again")
}

/// Answers the browser with a page of one line.
fn reply(stream: &mut TcpStream, status: &str, headers: &str, line: &str) {
    let page = if line.is_empty() {
        String::new()
    } else {
        format!(
            "<!doctype html><meta charset=\"utf-8\"><title>Rune</title><p style=\"font:1.2em sans-serif;margin:3em\">{line}</p>"
        )
    };
    let _ = stream.set_write_timeout(Some(REQUEST_TIME));
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\n{headers}Content-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n{page}",
        page.len()
    );
}

/// Whether the user is on this machine over SSH, where no browser of theirs is.
#[must_use]
pub fn is_remote() -> bool {
    remote().is_some()
}

/// How to reach this machine, when the user is on it over SSH.
fn remote() -> Option<String> {
    let set = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    let connection = set("SSH_CONNECTION").or_else(|| set("SSH_TTY"))?;
    Some(ssh_target(&connection, set("USER").as_deref()))
}

/// The arguments of the `ssh` that came here, as far as they are known from
/// `client-address client-port server-address server-port`.
fn ssh_target(connection: &str, user: Option<&str>) -> String {
    let plain = |text: &str| {
        text.bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".:%_-".contains(&byte))
    };
    let mut fields = connection.split_whitespace().skip(2);
    let (Some(address), Some(port)) = (fields.next(), fields.next()) else {
        return "<this machine>".to_owned();
    };
    if !plain(address) || !plain(port) {
        return "<this machine>".to_owned();
    }
    let user = user
        .filter(|user| plain(user))
        .map_or_else(String::new, |user| format!("{user}@"));
    let port = if port == "22" {
        String::new()
    } else {
        format!("-p {port} ")
    };
    format!("{port}{user}{address}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_way_in_over_ssh_is_the_one_that_was_used() {
        assert_eq!(
            ssh_target("10.0.0.2 50100 10.0.0.9 22", Some("ada")),
            "ada@10.0.0.9"
        );
        assert_eq!(
            ssh_target("10.0.0.2 50100 fe80::1 2222", None),
            "-p 2222 fe80::1"
        );
        assert_eq!(ssh_target("/dev/pts/3", Some("ada")), "<this machine>");
        assert_eq!(
            ssh_target("a 1 $(reboot) 22", Some("ada")),
            "<this machine>"
        );
    }

    #[test]
    fn a_registration_is_never_the_name_it_was_asked_for_with() {
        assert!(is_registration("oaiapp_abc-DEF.1"));
        assert!(!is_registration("dynamic_agent_client"));
        assert!(!is_registration("a b"));
    }
}

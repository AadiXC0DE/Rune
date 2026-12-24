//! Tells the terminal how to bring this session back after the terminal itself
//! was restarted: the Program Resume Protocol, OSC 7577, revision 0.6 at
//! <https://www.superlogical.com/rex/docs/build/program-resume>.
//!
//! A terminal that knows it puts a token in the environment. A report carries
//! a hash made with it, so text shown in the terminal cannot forge one, and
//! never the token. Whether to resume is up to the terminal.

use std::path::Path;
use std::sync::{Mutex, OnceLock, PoisonError};

use sha2::{Digest as _, Sha256};

/// The variable a terminal announces support with.
const TOKEN: &str = "OSC7577_TOKEN";
/// The longest sequence and the most arguments every terminal takes.
const MAX_BYTES: usize = 2048;
const MAX_ARGUMENTS: usize = 64;

/// What each report of this process has in common.
struct Reporter {
    token: String,
    /// The command up to the session's id.
    command: Vec<String>,
    directory: String,
    /// The session last reported.
    reported: Mutex<Option<String>>,
}

static REPORTER: OnceLock<Option<Reporter>> = OnceLock::new();

/// How this process is started again, up to the session's id. None when it could
/// not be, so that nothing says it can.
static COMMAND: OnceLock<Option<Vec<String>>> = OnceLock::new();

/// Decides whether this process reports. `globals` are the options it was
/// started with, which a resumed session has to have as well.
pub fn prepare(globals: &[String]) {
    COMMAND.get_or_init(|| resuming(globals));
    REPORTER.get_or_init(Reporter::new);
}

/// The command that brings session `id` back, for a program that is not told
/// through the terminal.
pub fn command(id: &str) -> Option<Vec<String>> {
    let mut command = COMMAND.get()?.clone()?;
    command.push(id.to_owned());
    Some(command)
}

fn resuming(globals: &[String]) -> Option<Vec<String>> {
    // The shell that runs the command does not have what was set for this
    // run alone, and without it the session could reach another provider
    // or be allowed more than was asked for.
    let set_here = |(name, _): (std::ffi::OsString, _)| name.to_string_lossy().starts_with("RUNE_");
    if std::env::vars_os().any(set_here) {
        return None;
    }
    let mut command = vec![program()?];
    command.extend_from_slice(globals);
    command.push("--resume".to_owned());
    Some(command)
}

/// The report for session `id`, unless it is the one already made.
pub fn report(id: &str) -> Option<String> {
    let reporter = REPORTER.get()?.as_ref()?;
    let mut reported = reporter.reported();
    if reported.as_deref() == Some(id) {
        return None;
    }
    let sequence = reporter.sequence(&resume_keys(&reporter.command, id, &reporter.directory)?)?;
    *reported = Some(id.to_owned());
    Some(sequence)
}

/// Has the next report made again, because another program had the terminal.
pub fn repeat() {
    if let Some(Some(reporter)) = REPORTER.get() {
        reporter.reported().take();
    }
}

/// Takes the report back, for a session the user ends. Never sent when the
/// terminal goes away, which is when the report is needed.
pub fn clear() -> Option<String> {
    REPORTER.get()?.as_ref()?.sequence("clear=1")
}

impl Reporter {
    fn new() -> Option<Self> {
        let token = std::env::var(TOKEN).ok()?;
        let known = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-');
        if !(22..=64).contains(&token.len()) || !token.bytes().all(known) {
            return None;
        }
        Some(Self {
            token,
            command: COMMAND.get()?.clone()?,
            directory: std::env::current_dir().ok()?.to_str()?.to_owned(),
            reported: Mutex::new(None),
        })
    }

    fn reported(&self) -> std::sync::MutexGuard<'_, Option<String>> {
        self.reported.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn sequence(&self, keys: &str) -> Option<String> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?;
        sequence(&self.token, std::process::id(), now.as_secs(), keys)
    }
}

/// How to start this program: by name where that finds this very file, so an
/// upgrade that moves it is followed, else by its path.
fn program() -> Option<String> {
    let this = std::env::current_exe().ok()?;
    let name = format!("rune{}", std::env::consts::EXE_SUFFIX);
    let found = std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|directory| directory.join(&name))
        .find(|candidate| candidate.is_file());
    let same = |other: &Path| matches!((other.canonicalize(), this.canonicalize()), (Ok(a), Ok(b)) if a == b);
    if found.as_deref().is_some_and(same) {
        return Some("rune".to_owned());
    }
    this.to_str().map(str::to_owned)
}

/// The keys that ask for `command` with `id` in `directory`, or `None` when the
/// protocol cannot carry them.
fn resume_keys(command: &[String], id: &str, directory: &str) -> Option<String> {
    let words: Vec<&str> = command.iter().map(String::as_str).chain([id]).collect();
    let plain = |text: &str| !text.chars().any(char::is_control);
    if words.len() > MAX_ARGUMENTS || !words.iter().all(|word| plain(word)) || !plain(directory) {
        return None;
    }
    let encode = |text: &str| crate::session::base64_encode(text.as_bytes());
    let argv: Vec<String> = words.into_iter().map(encode).collect();
    Some(format!("argv={}:cwd={}", argv.join(","), encode(directory)))
}

fn sequence(token: &str, pid: u32, time: u64, keys: &str) -> Option<String> {
    let body = format!("pid={pid}:time={time}:{keys}");
    let mac = Sha256::digest(format!("{body}:{token}"));
    let mac = crate::context_watch::hex(mac.into());
    let sequence = format!("\u{1b}]7577;{body}:mac={mac}\u{1b}\\");
    (sequence.len() <= MAX_BYTES).then_some(sequence)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The token and time of the examples in the specification.
    const EXAMPLE: (&str, u32, u64) = ("dummy-token-replace-me", 74877, 1_795_543_200);

    #[test]
    fn reports_match_the_examples_of_the_specification() {
        let (token, pid, time) = EXAMPLE;
        assert_eq!(
            sequence(token, pid, time, "clear=1").as_deref(),
            Some(
                "\u{1b}]7577;pid=74877:time=1795543200:clear=1:mac=c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93\u{1b}\\"
            )
        );
        let keys = format!(
            "argv={}",
            [
                "nvim",
                "-S",
                "/home/user/.local/state/nvim/sessions/8f2c1d.vim"
            ]
            .map(|word| crate::session::base64_encode(word.as_bytes()))
            .join(",")
        );
        assert!(
            sequence(token, pid, time, &keys).is_some_and(|sequence| sequence
                .contains(":mac=9dbb99bfb856749a87563839d7ce9062818d78cf25909db93f309e0cd3b1909b"))
        );
    }

    #[test]
    fn what_the_protocol_cannot_carry_is_not_reported() {
        let command = |word: &str| vec!["rune".to_owned(), word.to_owned()];
        assert!(resume_keys(&command("--offline"), "id", "/work").is_some());
        assert!(resume_keys(&command("a\nb"), "id", "/work").is_none());
        assert!(resume_keys(&command("a"), "id", "/wo\u{7f}rk").is_none());
        assert!(resume_keys(&vec!["a".to_owned(); 64], "id", "/work").is_none());
        let (token, pid, time) = EXAMPLE;
        let long = resume_keys(&command(&"a".repeat(1600)), "id", "/work").expect("keys");
        assert_eq!(sequence(token, pid, time, &long), None);
    }
}

//! Tells Herdr what the session in its pane is doing and how to bring it back,
//! as <https://herdr.dev/tui/docs/add-herdr-support/> asks of an agent.
//!
//! Herdr names itself in the environment of its panes, and nothing is done
//! anywhere else. Each report is one short call of the program it names there,
//! made on a thread of its own: a turn never waits for it, a call that hangs is
//! ended, and only the latest state is told.

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock, PoisonError, TryLockError};
use std::time::{Duration, Instant};

/// How long one call may take.
const PATIENCE: Duration = Duration::from_secs(2);
/// How often a call under way is looked at.
const POLL: Duration = Duration::from_millis(10);
/// The most words and bytes of a resume command.
const MAX_WORDS: usize = 64;
const MAX_BYTES: usize = 8 * 1024;
/// Starts a console program without the console of this one.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// Who reports, and the name shown.
const NAME: &str = "rune";

/// What Herdr can be told an agent is doing.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    Idle,
    Working,
    /// It cannot go on without the user.
    Blocked,
}

/// One state of one session.
#[derive(Clone, PartialEq, Eq, Debug)]
struct Report {
    state: State,
    /// Why it is so, in words that never hold a prompt or an answer.
    message: Option<String>,
    session: String,
}

#[derive(Default)]
struct Slot {
    /// The state last asked to be told.
    latest: Option<Report>,
    /// The state still to be told; a newer one takes its place.
    next: Option<Report>,
    /// The call under way.
    call: Option<Child>,
    /// The number of the last report.
    number: u64,
}

struct Reporter {
    program: PathBuf,
    pane: String,
    slot: Mutex<Slot>,
    changed: Condvar,
}

static REPORTER: OnceLock<Option<Reporter>> = OnceLock::new();

/// The program and the pane Herdr names, when this process runs in one.
#[must_use]
pub fn announced() -> Option<(PathBuf, String)> {
    let value = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    if value("HERDR_ENV")? != "1" || value("HERDR_SOCKET_PATH").is_none() {
        return None;
    }
    let pane = value("HERDR_PANE_ID")?.into_string().ok()?;
    Some((value("HERDR_BIN_PATH")?.into(), pane))
}

/// Starts telling Herdr, when this process runs in one of its panes.
pub fn start() {
    let mut fresh = false;
    REPORTER.get_or_init(|| {
        let (program, pane) = announced()?;
        fresh = true;
        Some(Reporter {
            program,
            pane,
            slot: Mutex::default(),
            changed: Condvar::new(),
        })
    });
    if fresh {
        let _ = std::thread::Builder::new()
            .name("rune-herdr".to_owned())
            .spawn(|| {
                if let Some(Some(reporter)) = REPORTER.get() {
                    reporter.run();
                }
            });
    }
}

/// Says that session `session` is in this state.
pub fn report(state: State, message: Option<String>, session: &str) {
    let Some(Some(reporter)) = REPORTER.get() else {
        return;
    };
    let report = Report {
        state,
        message,
        session: session.to_owned(),
    };
    let mut slot = reporter.slot();
    if slot.latest.as_ref() == Some(&report) {
        return;
    }
    slot.latest = Some(report.clone());
    slot.next = Some(report);
    drop(slot);
    reporter.changed.notify_one();
}

/// Says that the same goes for another session now, when it is another.
pub fn session(id: &str) {
    let latest = match REPORTER.get() {
        Some(Some(reporter)) => reporter.slot().latest.clone(),
        _ => None,
    };
    if let Some(latest) = latest {
        report(latest.state, latest.message, id);
    }
}

/// Has the state told again, because the shell had the terminal in between and
/// Herdr took the pane for its.
pub fn repeat() {
    if let Some(Some(reporter)) = REPORTER.get() {
        let mut slot = reporter.slot();
        let latest = slot.latest.clone();
        slot.next = latest;
        drop(slot);
        reporter.changed.notify_one();
    }
}

/// Gives the pane back, for a session that ends. The call outlives this process
/// and is not waited for.
pub fn release() {
    let Some(Some(reporter)) = REPORTER.get() else {
        return;
    };
    // A thread that panicked with the lock would never give it back.
    let asked = Instant::now();
    let mut slot = loop {
        match reporter.slot.try_lock() {
            Ok(slot) => break slot,
            Err(TryLockError::Poisoned(slot)) => break slot.into_inner(),
            Err(TryLockError::WouldBlock) if asked.elapsed() < PATIENCE => {
                std::thread::sleep(POLL);
            }
            Err(TryLockError::WouldBlock) => return,
        }
    };
    if slot.latest.take().is_none() {
        return;
    }
    slot.next = None;
    if let Some(mut call) = slot.call.take() {
        let _ = call.kill();
    }
    let number = slot.next_number().to_string();
    let _ = reporter
        .call("release-agent")
        .args(["--seq", &number])
        .spawn();
}

impl Slot {
    /// A number above that of every report before, also those of the processes
    /// before this one: Herdr leaves out what comes late.
    fn next_number(&mut self) -> u64 {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| {
                u64::try_from(since.as_micros()).unwrap_or(u64::MAX)
            });
        self.number = now.max(self.number.saturating_add(1));
        self.number
    }
}

impl Reporter {
    fn slot(&self) -> MutexGuard<'_, Slot> {
        self.slot.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A call that says who reports about which pane.
    fn call(&self, what: &str) -> Command {
        let mut command = Command::new(&self.program);
        command
            .args(["pane", what, &self.pane, "--source", NAME, "--agent", NAME])
            .env_remove("OSC7577_TOKEN")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // What ends the programs of the terminal, such as its closing, is not
        // meant for the call that says so.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(&mut command, CREATE_NO_WINDOW);
        command
    }

    fn run(&self) {
        loop {
            let mut slot = self.slot();
            let report = loop {
                match slot.next.take() {
                    Some(report) => break report,
                    None => {
                        slot = self
                            .changed
                            .wait(slot)
                            .unwrap_or_else(PoisonError::into_inner);
                    }
                }
            };
            let number = slot.next_number();
            // Started without the lock, so that whoever reports is not held up.
            drop(slot);
            let mut call = self.describe(&report, number).spawn().ok();
            let begun = Instant::now();
            let mut slot = self.slot();
            if slot.latest.is_none() {
                // The pane was given back meanwhile.
                if let Some(call) = &mut call {
                    let _ = call.kill();
                }
            } else {
                slot.call = call;
            }
            drop(slot);
            // Gone from the slot once it ended, or was ended for a release.
            loop {
                std::thread::sleep(POLL);
                let mut slot = self.slot();
                let Some(call) = slot.call.as_mut() else {
                    break;
                };
                if matches!(call.try_wait(), Ok(None)) {
                    if begun.elapsed() < PATIENCE {
                        continue;
                    }
                    let _ = call.kill();
                    let _ = call.wait();
                }
                slot.call = None;
                break;
            }
        }
    }

    fn describe(&self, report: &Report, number: u64) -> Command {
        let state = match report.state {
            State::Idle => "idle",
            State::Working => "working",
            State::Blocked => "blocked",
        };
        let mut command = self.call("report-agent");
        command
            .args(["--state", state, "--seq", &number.to_string()])
            .args(["--agent-session-id", &report.session]);
        if let Some(message) = &report.message {
            command.args(["--message", message]);
        }
        if let Some(words) = crate::program_resume::command(&report.session)
            && can_carry(&words)
        {
            command.arg("--").args(words);
        }
        command
    }
}

/// Whether Herdr takes these words as a resume command. It refuses the whole
/// report over one it does not.
fn can_carry(words: &[String]) -> bool {
    let plain = |word: &String| !word.chars().any(|ch| ch == '\'' || ch.is_control());
    words.first().is_some_and(|first| first == NAME)
        && words.len() <= MAX_WORDS
        && words.iter().map(String::len).sum::<usize>() <= MAX_BYTES
        && words.iter().all(plain)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_herdr_would_refuse_is_left_out() {
        let words = |line: &str| -> Vec<String> { line.split(' ').map(str::to_owned).collect() };
        assert!(can_carry(&words("rune --resume 1")));
        assert!(!can_carry(&words("/opt/rune --resume 1")));
        assert!(!can_carry(&words("rune --add-dir it's --resume 1")));
        assert!(!can_carry(&words("rune --add-dir a\nb --resume 1")));
        assert!(!can_carry(&words(&format!("rune{}", " x".repeat(64)))));
        assert!(!can_carry(&words(&format!("rune {}", "x".repeat(8192)))));
    }

    #[test]
    fn numbers_rise_even_when_the_clock_does_not() {
        let mut slot = Slot {
            number: u64::MAX - 2,
            ..Slot::default()
        };
        assert_eq!(slot.next_number(), u64::MAX - 1);
        let mut slot = Slot::default();
        let first = slot.next_number();
        assert!(first > 1_700_000_000_000_000);
        assert!(slot.next_number() > first);
    }
}

//! Runs that go on without a terminal, and stopping them.
//!
//! `rune ask --background` starts the same command again as a process of its
//! own and returns once that process has begun its turn. Nothing watches over
//! it: it is an ordinary run whose session every list shows, with the settings,
//! permissions and limits the same command has in the foreground.
//!
//! A run is stopped by asking it. The request is a small file in its session's
//! folder, which the run looks for and answers as it does a signal: it ends
//! every command it started and records how far it came. No process is
//! signalled by number, so none can be the wrong one.

use std::io::Write as _;
use std::process::{Command, ExitCode, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use camino::{Utf8Path, Utf8PathBuf};
use rune_core::channel::{Receiver, RecvTimeoutError, Sender, unbounded};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::id::SessionId;
use rune_core::paths::{self, Paths};
use rune_session::event::SessionEvent;
use rune_session::live::{Glance, State};

use crate::overview::{log_size, note_of_status};
use crate::session_log::{Summary, inspect};

/// First argument of the process that is the run; the session's id follows.
pub const STEP: &str = "--background-run";

/// What the run prints beside its answer, such as warnings.
const OUTPUT_FILE: &str = "background.log";

/// Names the process that is asked to stop.
const STOP_FILE: &str = "session.stop";

/// How often a run looks for a request to stop.
const LISTEN: Duration = Duration::from_millis(250);

/// How often a command waiting for another process looks again.
const POLL: Duration = Duration::from_millis(20);

/// Longest `sessions stop` waits for a run to end.
const STOP_WAIT: Duration = Duration::from_secs(20);

/// Starts this command again as a process of its own, running as session `id`.
///
/// Returns once its turn has begun. A run that ends before that, for want of a
/// key or a model, is reported here as its own command would report it.
pub fn start(paths: &Paths, id: &SessionId, json: bool) -> Result<ExitCode> {
    use std::io::IsTerminal as _;

    let dir = paths.session_dir(id);
    let fresh = !dir.exists();
    paths.ensure_roots()?;
    paths::create_dir_private(&paths.sessions_dir())?;
    paths::create_dir_private(&dir)?;
    let printed = dir.join(OUTPUT_FILE);
    paths::write_private(&printed, "")?;
    let said_before = log_size(&dir);

    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg(STEP)
        .arg(id.as_str())
        .args(std::env::args_os().skip(1))
        // What is piped in goes with the prompt; a terminal stays here.
        .stdin(if std::io::stdin().is_terminal() {
            Stdio::null()
        } else {
            Stdio::inherit()
        })
        .stdout(Stdio::null())
        .stderr(std::fs::OpenOptions::new().append(true).open(&printed)?);
    let mut child = rune_exec::detach::spawn(command)?;
    let ended = loop {
        let glance = Glance::at(&dir);
        if glance.pid() == Some(child.id()) && glance.live().is_some() {
            break None;
        }
        if let Some(status) = child.try_wait()? {
            // It may have begun and ended between two looks.
            break (log_size(&dir) <= said_before).then_some(status);
        }
        std::thread::sleep(POLL);
    };
    if let Some(status) = ended {
        let reason = std::fs::read_to_string(&printed).unwrap_or_default();
        if fresh {
            let _ = std::fs::remove_dir_all(&dir);
        }
        if json {
            let value = serde_json::json!({ "session_id": null, "error": reason.trim() });
            println!("{value}");
        }
        let _ = write!(std::io::stderr(), "{reason}");
        let code = status.code().and_then(|code| u8::try_from(code).ok());
        return Ok(ExitCode::from(code.filter(|code| *code != 0).unwrap_or(1)));
    }
    if json {
        println!("{}", serde_json::json!({ "session_id": id.as_str() }));
    } else {
        println!("started session {id}");
        println!("`rune sessions` shows how it goes; `rune sessions stop {id}` stops it");
    }
    Ok(ExitCode::SUCCESS)
}

/// Looks for a request to stop while a run is under way.
pub struct Listener {
    /// The request it looks for.
    path: Utf8PathBuf,
    end: Sender<()>,
    thread: Option<JoinHandle<bool>>,
}

impl Listener {
    /// Starts looking in the session folder `dir`. `stop` runs once, on
    /// another thread, when this process is asked to stop.
    pub fn start(dir: &Utf8Path, stop: impl FnOnce() + Send + 'static) -> Self {
        let path = dir.join(STOP_FILE);
        let me = std::process::id().to_string();
        // One meant for an earlier run that ended by itself. This run shows as
        // running before it gets here, so one can be waiting for it already.
        if std::fs::read_to_string(&path).is_ok_and(|asked| asked != me) {
            let _ = std::fs::remove_file(&path);
        }
        let (end, ended): (Sender<()>, Receiver<()>) = unbounded();
        let request = path.clone();
        let thread = std::thread::Builder::new()
            .name("rune-stop".to_owned())
            .spawn(move || {
                while ended.recv_timeout(LISTEN) == Err(RecvTimeoutError::Timeout) {
                    if std::fs::read_to_string(&request).is_ok_and(|asked| asked == me) {
                        stop();
                        return true;
                    }
                }
                false
            })
            .ok();
        Self { path, end, thread }
    }

    /// Stops looking and returns the error of a run that was asked to stop.
    pub fn finish(mut self) -> Option<RuneError> {
        let _ = self.end.send(());
        let stopped = self
            .thread
            .take()
            .is_some_and(|thread| thread.join().unwrap_or(false));
        // A later run can get the number of this process.
        let _ = std::fs::remove_file(&self.path);
        stopped.then(|| RuneError::new(ErrorCode::Cancelled, "the run was stopped by the user"))
    }
}

/// Whether a session is a run that listens for a request to stop.
#[must_use]
pub fn can_stop(glance: &Glance) -> bool {
    is_run(glance) && glance.live().is_some()
}

/// Whether the process that has a session open is a run without a terminal.
fn is_run(glance: &Glance) -> bool {
    matches!(glance.place(), Some("ask" | "review"))
}

/// Asks the run that has the session open to stop.
pub fn request_stop(summary: &Summary) -> Result<()> {
    let pid = Glance::at(&summary.dir).pid().unwrap_or_default();
    paths::write_private(&summary.dir.join(STOP_FILE), &pid.to_string())
}

/// Runs `sessions stop`: asks a run to stop and waits until it has.
pub fn stop(paths: &Paths, raw: &str, json: bool) -> Result<ExitCode> {
    let id: SessionId = raw.parse()?;
    inspect(paths, &id)?;
    let dir = paths.session_dir(&id);
    let summary = Summary::read(&dir)
        .ok_or_else(|| RuneError::new(ErrorCode::NotFound, format!("there is no session {id}")))?;
    let report = |line: &str, stopped: bool| {
        if json {
            let value = serde_json::json!({ "session_id": id.as_str(), "stopped": stopped });
            println!("{value}");
        } else {
            println!("{line}");
        }
        Ok(ExitCode::SUCCESS)
    };
    let pid = summary.glance.pid();
    if pid.is_some() && !is_run(&summary.glance) {
        let place = crate::overview::open_elsewhere(&summary).unwrap_or_default();
        return Err(
            RuneError::new(ErrorCode::InvalidState, format!("session {id} is {place}"))
                .with_hint("only runs of `rune ask` and `rune review` are stopped from here"),
        );
    }
    if !can_stop(&summary.glance) {
        return report(&format!("session {id} is not running"), false);
    }
    request_stop(&summary)?;
    let asked = Instant::now();
    while Glance::at(&dir).pid() == pid {
        if asked.elapsed() > STOP_WAIT {
            return Err(RuneError::new(
                ErrorCode::InvalidState,
                format!("session {id} was asked to stop and has not ended yet"),
            )
            .with_hint("`rune sessions` shows when it has"));
        }
        std::thread::sleep(POLL);
    }
    report(&format!("stopped session {id}"), true)
}

/// Runs `session output`: prints what the last turn said so far.
pub fn output(paths: &Paths, id: &SessionId, json: bool) -> Result<ExitCode> {
    let state = inspect(paths, id)?;
    let status = Summary::read(&paths.session_dir(id)).map(|summary| summary.status);
    let begun = state
        .events
        .iter()
        .rposition(|frame| matches!(frame.event, SessionEvent::TurnStarted { .. }))
        .unwrap_or(0);
    let said: Vec<String> = rune_session::replay::replay_events(&state.events[begun..])
        .filter_map(|frame| match &frame.event {
            SessionEvent::AssistantMessage { text, .. } if !text.trim().is_empty() => {
                Some(rune_term::transcript::sanitize(text.trim_end()))
            }
            _ => None,
        })
        .collect();
    let said = said.join("\n\n");
    if json {
        let value = serde_json::json!({
            "session_id": id.as_str(),
            "state": status.as_ref().map(|status| status.state),
            "output": said,
        });
        println!("{value}");
        return Ok(ExitCode::SUCCESS);
    }
    if !said.is_empty() {
        println!("{said}");
    }
    // Beside the output, so a program that reads it gets nothing else.
    let mut beside = std::io::stderr();
    let _ = match status {
        Some(status) if status.until_ms.is_some() => {
            let note = note_of_status(&status).unwrap_or_default();
            writeln!(beside, "rune: {note}")
        }
        Some(status) if status.state != State::Done => match status.note {
            Some(note) => writeln!(beside, "rune: {}: {note}", status.state.label()),
            None => writeln!(beside, "rune: {}", status.state.label()),
        },
        _ => Ok(()),
    };
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;

    /// Starts a listener where `asked` was written before and returns whether it
    /// stopped the run.
    fn stopped(asked: &str) -> bool {
        let folder = tempfile::tempdir().expect("folder");
        let dir = Utf8Path::from_path(folder.path()).expect("text");
        std::fs::write(dir.join(STOP_FILE), asked).expect("request");
        let (sender, stops) = unbounded();
        let listener = Listener::start(dir, move || {
            let _ = sender.send(());
        });
        let there = dir.join(STOP_FILE).exists();
        // One for this process is found soon; the other is gone at once.
        let stopped = there && stops.recv_timeout(Duration::from_secs(30)).is_ok();
        assert_eq!(listener.finish().is_some(), stopped);
        assert!(!dir.join(STOP_FILE).exists());
        stopped
    }

    #[test]
    fn a_request_from_before_the_run_listened_stops_it() {
        assert!(stopped(&std::process::id().to_string()));
        assert!(!stopped("1"));
    }
}

//! Starts children from one thread that lives as long as the process.
//!
//! On Linux a parent-death signal belongs to the thread that created the
//! child, not to the process. The sandbox asks for one, so that a killed
//! command leaves no namespace behind, and the interactive session runs each
//! turn on a thread of its own. A command a turn left running, such as a dev
//! server, was therefore killed the moment that turn's thread ended. Starting
//! every long-lived child here ties the signal to a thread that ends only with
//! the process, which is what the flag was meant to say.

use std::io;
use std::process::{Child, Command};
use std::sync::OnceLock;

use rune_core::channel;

/// One spawn, run on the keeper thread.
type Job = Box<dyn FnOnce() + Send>;

/// The keeper's queue, or `None` when its thread could not be started.
static KEEPER: OnceLock<Option<channel::Sender<Job>>> = OnceLock::new();

/// Starts the keeper thread and returns its queue.
fn start() -> Option<channel::Sender<Job>> {
    let (sender, receiver) = channel::unbounded::<Job>();
    std::thread::Builder::new()
        .name("rune-exec-keeper".to_owned())
        .spawn(move || {
            for job in receiver {
                job();
            }
        })
        .ok()?;
    Some(sender)
}

/// Spawns `command` from the keeper thread and returns the child.
///
/// The command is consumed and dropped on the keeper after the spawn, so the
/// descriptors it held for the child close there. When the keeper could not
/// be started, the command is spawned on the calling thread instead, which is
/// the behaviour without this module.
///
/// # Errors
///
/// Returns the spawn error, or an error when the keeper has stopped.
pub fn spawn(mut command: Command) -> io::Result<Child> {
    let Some(sender) = KEEPER.get_or_init(start).as_ref() else {
        return command.spawn();
    };
    let (reply, answer) = channel::bounded(1);
    let job: Job = Box::new(move || {
        let spawned = command.spawn();
        drop(command);
        // The caller waits on the answer; if it has gone there is nobody to
        // hand the child to, and dropping it leaves it running as before.
        let _ = reply.send(spawned);
    });
    sender
        .send(job)
        .map_err(|_| io::Error::other("the process keeper thread has stopped"))?;
    answer
        .recv()
        .map_err(|_| io::Error::other("the process keeper thread has stopped"))?
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;
    use std::time::Duration;

    /// Starts `sleep` with a parent-death signal from a thread that then
    /// ends, and reports whether the child was still running afterwards.
    fn survives_thread_exit(through_keeper: bool) -> Option<bool> {
        let probe = Command::new("setpriv").arg("--help").output().ok()?;
        if !probe.status.success() {
            return None;
        }
        let mut child = std::thread::spawn(move || {
            let mut command = Command::new("setpriv");
            command.args(["--pdeathsig", "KILL", "sleep", "30"]);
            let child = if through_keeper {
                spawn(command).expect("spawn through the keeper")
            } else {
                command.spawn().expect("spawn on this thread")
            };
            // The signal is armed by the child after it starts; a thread that
            // ended before then would never be watched at all.
            std::thread::sleep(Duration::from_millis(300));
            child
        })
        .join()
        .expect("spawning thread");
        std::thread::sleep(Duration::from_millis(300));
        let alive = child.try_wait().expect("try_wait").is_none();
        let _ = child.kill();
        let _ = child.wait();
        Some(alive)
    }

    #[test]
    fn a_child_outlives_the_thread_that_asked_for_it() {
        let Some(alive) = survives_thread_exit(true) else {
            return;
        };
        assert!(alive, "the child died with the thread that requested it");
    }

    #[test]
    fn a_child_spawned_on_a_short_thread_dies_with_it() {
        // The control: without the keeper the signal fires when the spawning
        // thread ends, which is the failure the keeper exists to prevent.
        let Some(alive) = survives_thread_exit(false) else {
            return;
        };
        assert!(!alive, "the parent-death signal did not follow the thread");
    }
}

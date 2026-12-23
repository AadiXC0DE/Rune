//! Passing bytes between two connections, and the step inside the Linux
//! sandbox that does nothing else.

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

/// The hidden first argument that makes this program the step inside.
pub const VERB: &str = "__relay";

/// The port the step listens on. The command has a network to itself, so no
/// other program can hold it.
#[cfg(target_os = "linux")]
pub const INSIDE_PORT: u16 = 18_471;

/// Room for a thread that copies, or looks up one name.
const STACK_BYTES: usize = 256 * 1024;

/// Starts a small thread.
pub fn start(work: impl FnOnce() + Send + 'static) -> io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("rune-gate".to_owned())
        .stack_size(STACK_BYTES)
        .spawn(work)
}

/// A connection of either kind.
///
/// It is shared and never duplicated: on Windows the end of one direction,
/// said on one of two handles while the other is read, can get lost.
pub trait Stream: Send + Sync + 'static
where
    for<'a> &'a Self: Read + Write,
{
    /// Ends one direction or both.
    fn end(&self, how: Shutdown);
    /// Bounds how long a read waits.
    fn limit(&self, limit: Option<Duration>);
}

macro_rules! stream {
    ($kind:ty) => {
        impl Stream for $kind {
            fn end(&self, how: Shutdown) {
                let _ = self.shutdown(how);
            }

            fn limit(&self, limit: Option<Duration>) {
                let _ = self.set_read_timeout(limit);
            }
        }
    };
}

stream!(TcpStream);
#[cfg(target_os = "linux")]
stream!(std::os::unix::net::UnixStream);

/// Passes bytes both ways until both sides are done.
pub fn pass<A: Stream, B: Stream>(near: &Arc<A>, far: &Arc<B>)
where
    for<'a> &'a A: Read + Write,
    for<'a> &'a B: Read + Write,
{
    let (from, to) = (Arc::clone(near), Arc::clone(far));
    if let Ok(there) = start(move || copy(&*from, &*to)) {
        copy(&**far, &**near);
        let _ = there.join();
    }
}

fn copy<A: Stream, B: Stream>(mut from: &A, mut to: &B)
where
    for<'a> &'a A: Read + Write,
    for<'a> &'a B: Read + Write,
{
    if io::copy(&mut from, &mut to).is_ok() {
        // The other direction may go on.
        to.end(Shutdown::Write);
    } else {
        to.end(Shutdown::Both);
        from.end(Shutdown::Both);
    }
}

/// Runs this process as the step inside the Linux sandbox when its arguments
/// say so, and ends it; returns otherwise.
///
/// The step listens, starts what passes connections on, and then becomes the
/// command, so the command keeps its process and its terminal.
#[cfg(target_os = "linux")]
pub fn run_step() {
    let mut arguments = std::env::args_os().skip(1);
    if arguments.next().is_none_or(|verb| verb != VERB) {
        return;
    }
    let Err(error) = step(arguments);
    let _ = writeln!(io::stderr(), "rune: the command was not run: {error}");
    std::process::exit(126);
}

#[cfg(target_os = "linux")]
fn step(
    mut arguments: impl Iterator<Item = std::ffi::OsString>,
) -> io::Result<std::convert::Infallible> {
    use std::os::fd::{AsFd as _, OwnedFd};
    use std::os::unix::process::CommandExt as _;
    use std::process::{Command, Stdio};

    let incomplete = || io::Error::other("the network step has no command");
    let role = arguments.next().ok_or_else(incomplete)?;
    let socket = arguments.next().ok_or_else(incomplete)?;
    let own = std::env::current_exe()?;
    let again = |role: &str, listener: OwnedFd| {
        Command::new(&own)
            .args([VERB.as_ref(), role.as_ref(), socket.as_os_str()])
            .stdin(listener)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // An interrupt typed at the command's terminal is for the command.
            .process_group(0)
            .spawn()
    };
    if role == "run" {
        let listener = std::net::TcpListener::bind(("127.0.0.1", INSIDE_PORT))?;
        // By way of a process that ends at once, so that the command has no
        // child it did not start.
        let status = again("start", listener.into())?.wait()?;
        if !status.success() {
            return Err(io::Error::other("the network step did not start"));
        }
        let program = arguments.next().ok_or_else(incomplete)?;
        return Err(Command::new(program).args(arguments).exec());
    }
    let listener = io::stdin().as_fd().try_clone_to_owned()?;
    if role == "start" {
        again("serve", listener)?;
        std::process::exit(0);
    }
    for client in std::net::TcpListener::from(listener).incoming() {
        let Ok(client) = client else {
            std::thread::sleep(Duration::from_millis(20));
            continue;
        };
        if let Ok(gate) = std::os::unix::net::UnixStream::connect(&socket) {
            let _ = start(move || pass(&Arc::new(client), &Arc::new(gate)));
        }
    }
    std::process::exit(0)
}

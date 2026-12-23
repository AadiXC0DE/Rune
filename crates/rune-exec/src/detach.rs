//! Starting a process that goes on when the terminal it came from is closed.

use std::io;
use std::process::{Child, Command};

/// Starts `command` apart from this process's terminal.
///
/// On Unix it leads a session of its own, so closing the terminal sends it no
/// signal. On Windows it gets a console nobody sees, which it shares with what
/// it starts, and leaves the job a terminal may have put this process in,
/// where that job lets it.
///
/// The caller chooses the three standard streams; one left on the terminal
/// would tie the process to it.
///
/// # Errors
/// Returns the operating system's error when the process cannot be started.
#[cfg(unix)]
#[allow(
    unsafe_code,
    reason = "pre_exec is the only point at which a child can start a session, \
              and it is unsafe by its own contract"
)]
pub fn spawn(mut command: Command) -> io::Result<Child> {
    use std::os::unix::process::CommandExt as _;

    // SAFETY: the closure makes one syscall, which allocates and locks nothing.
    unsafe {
        command.pre_exec(|| {
            rustix::process::setsid()?;
            Ok(())
        });
    }
    command.spawn()
}

/// Starts `command` apart from this process's terminal; see the Unix form.
///
/// # Errors
/// Returns the operating system's error when the process cannot be started.
#[cfg(windows)]
pub fn spawn(mut command: Command) -> io::Result<Child> {
    use std::os::windows::process::CommandExt as _;
    use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;
    use windows_sys::Win32::System::Threading::{
        CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW,
    };

    keep_own_streams();
    let flags = CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP;
    match command
        .creation_flags(flags | CREATE_BREAKAWAY_FROM_JOB)
        .spawn()
    {
        // The job this process is in keeps what it starts.
        Err(error) if error.raw_os_error() == i32::try_from(ERROR_ACCESS_DENIED).ok() => {
            command.creation_flags(flags).spawn()
        }
        started => started,
    }
}

/// Stops processes started from now on from inheriting this process's own
/// output by accident.
///
/// Windows passes on every handle marked inheritable, whatever the child's
/// streams are. A program reading this process's output to its end would then
/// wait for the detached one as well.
#[cfg(windows)]
#[allow(
    unsafe_code,
    reason = "std has no safe way to change a handle's inheritance"
)]
fn keep_own_streams() {
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};

    for handle in [
        io::stdout().as_raw_handle(),
        io::stderr().as_raw_handle(),
        io::stdin().as_raw_handle(),
    ] {
        // SAFETY: the handle is this process's own standard stream. An absent
        // or closed one makes the call fail, which changes nothing.
        unsafe {
            SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
        }
    }
}

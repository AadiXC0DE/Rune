//! Command execution, process supervision, and platform sandboxing.
//!
//! A command is prepared before it runs, so the string that was authorized and
//! the argv that executes can be compared and any drift refused. A prepared
//! command runs in a process group of its own, which is what makes ending it
//! end everything it started.

// Unsafe code is denied rather than forbidden, so that the one call that needs
// it can say so where it is written. Child limits and a controlling tty are set
// between fork and exec, which is `CommandExt::pre_exec`, and that is
// unsafe by its own contract. Windows file moves, job objects and detached
// starts have separate documented FFI boundaries in rename.rs, job.rs,
// detach.rs and container/system.rs, local_time.rs asks Windows for the time
// zone, and interrupt.rs is told of Ctrl-C. Everywhere else the denial applies.
#![deny(unsafe_code)]
// Tests assert by panicking. The guards that forbid panicking apply to the
// shipped build, where a panic on user input is a defect.
#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used, clippy::panic))]

#[cfg(target_os = "linux")]
mod keeper;
#[cfg(target_os = "linux")]
mod pty;

#[cfg(windows)]
mod container;
#[cfg(windows)]
pub mod interrupt;
#[cfg(windows)]
mod job;
#[cfg(windows)]
mod rename;
#[cfg(windows)]
pub use rename::rename_no_replace;

/// Runs this process as a step of a sandbox and ends it, when its arguments
/// say it is one. The program passed to
/// [`sandbox::choose_windows_container`] or [`network::Hosts::new`] calls this
/// before anything else.
pub fn run_container_step() {
    #[cfg(windows)]
    container::run_step();
    #[cfg(target_os = "linux")]
    network::run_step();
}

pub mod command;
pub mod detach;
pub mod disk;
pub mod local_time;
pub mod network;
pub mod reader;
pub mod sandbox;
pub mod session;

/// Ties a started process tree to this process, so the tree ends when the
/// guard is dropped or when this process ends in any way, a crash included.
///
/// On Windows the child goes into a job that ends its processes when its last
/// handle closes, and the guard holds that handle; a process the child starts
/// later joins the job. On Unix the child already leads its own process group
/// ([`own_group`]) and is ended through it, so the guard holds nothing.
#[derive(Debug)]
pub struct TreeGuard {
    #[cfg(windows)]
    _job: job::Job,
}

impl TreeGuard {
    /// Ties `child`'s tree to this process.
    ///
    /// # Errors
    /// Returns the operating system's error when the job cannot be created
    /// or the child cannot be placed in it, for example because it already
    /// exited.
    pub fn tie(child: &std::process::Child) -> std::io::Result<Self> {
        #[cfg(windows)]
        {
            let job = job::Job::new()?;
            job.assign(child)?;
            Ok(Self { _job: job })
        }
        #[cfg(not(windows))]
        {
            let _ = child;
            Ok(Self {})
        }
    }
}

pub use command::{
    CommandOutcome, DEFAULT_ADDRESS_SPACE_BYTES, DEFAULT_CPU_SECONDS, DEFAULT_FILE_BYTES,
    DEFAULT_PROCESSES, DEFAULT_SHELL, EnvironmentPolicy, Exit, PreparedCommand, QUIET_DEFAULTS,
    ResourceLimits, ShellKind, TRUNCATION_MARKER, command_environment, command_flags,
    minimal_environment, own_group, prepare, prepare_shell, requires_shell, resource_limits, run,
    run_with_limits, shell, shell_argv, shell_reason, verify_unchanged,
};
pub use sandbox::{
    CACHE_ROOT_VARIABLES, CacheRoot, DEFAULT_CACHE_ROOTS, LinuxSandbox, MacSandbox,
    NAMESPACE_HELPER, NullSandbox, SEATBELT_TOOL, Sandbox, SandboxPolicy, Support,
    UNSANDBOXED_OVERRIDE, cache_roots, detect, guidance, in_container,
};
pub use session::{Buffer, Process, Reading};

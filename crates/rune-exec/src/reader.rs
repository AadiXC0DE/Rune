//! Whether anybody still reads what this program writes.

/// Whether standard output is a pipe whose reader has left, as after `| head`. Nothing is
/// written to find out.
#[must_use]
pub fn has_left() -> bool {
    use std::io::IsTerminal as _;
    !std::io::stdout().is_terminal() && gone()
}

#[cfg(unix)]
fn gone() -> bool {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    // macOS says nothing of a pipe it was asked nothing about, and calls it a hang-up.
    let (about, left) = if cfg!(target_os = "macos") {
        (PollFlags::OUT, PollFlags::ERR | PollFlags::HUP)
    } else {
        (PollFlags::empty(), PollFlags::ERR)
    };
    let stdout = std::io::stdout();
    let mut asked = [PollFd::new(&stdout, about)];
    let now = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    poll(&mut asked, Some(&now)).is_ok() && asked[0].revents().intersects(left)
}

/// Windows says so of a write of nothing.
#[cfg(windows)]
fn gone() -> bool {
    use std::io::Write as _;
    use std::os::windows::io::AsHandle as _;
    let Ok(stdout) = std::io::stdout().as_handle().try_clone_to_owned() else {
        return false;
    };
    let written = std::fs::File::from(stdout).write(&[]);
    written.is_err_and(|error| error.kind() == std::io::ErrorKind::BrokenPipe)
}

#[cfg(not(any(unix, windows)))]
const fn gone() -> bool {
    false
}

//! What a session is doing, told to the terminal and to the program around it.
//!
//! The window title and the progress sign say it to a person. A terminal that
//! answered that it understands the Program Status Protocol (OSC 7501) is told in
//! its words, and so is Herdr when the session runs in one of its panes. None of
//! them is given anything the user or the model wrote.

use super::{SessionHost, lock_value};
use crate::herdr;

/// What a session is doing.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Doing {
    /// It waits for the next message, and nothing is to be looked at. Also after
    /// a turn the user interrupted.
    Idle,
    Working,
    /// A call needs a yes or no.
    Approval,
    /// The model asked the user something.
    Question,
    /// A turn finished.
    Done,
    /// A turn ended on an error.
    Failed,
}

impl Doing {
    /// The keys of the report to the terminal.
    const fn keys(self) -> &'static str {
        match self {
            Self::Idle => "state=idle",
            Self::Working => "state=working",
            Self::Approval => "state=blocked:kind=permission",
            Self::Question => "state=blocked:kind=question",
            Self::Done => "state=done",
            Self::Failed => "state=error",
        }
    }
}

impl SessionHost {
    /// Tells everyone who shows it that the session does this now.
    pub(super) fn set_doing(&self, doing: Doing) {
        self.set_title_state(match doing {
            Doing::Idle | Doing::Done | Doing::Failed => "idle",
            Doing::Working => "working",
            Doing::Approval | Doing::Question => "waiting for you",
        });
        match doing {
            Doing::Idle => {}
            Doing::Working => self.set_progress(3),
            Doing::Approval | Doing::Question => self.set_progress(4),
            Doing::Done => self.set_progress(0),
            Doing::Failed => self.set_progress(2),
        }
        self.set_program_status(&format!("\u{1b}]7501;{}:app=rune\u{1b}\\", doing.keys()));
        let (state, message) = match doing {
            Doing::Idle | Doing::Done | Doing::Failed => (herdr::State::Idle, None),
            Doing::Working => (herdr::State::Working, None),
            Doing::Approval => (herdr::State::Blocked, Some("waiting for your approval")),
            Doing::Question => (herdr::State::Blocked, Some("waiting for your answer")),
        };
        herdr::report(state, message.map(str::to_owned), &self.session_id_name());
    }

    /// Sends a report with the next frame, when the terminal understands it and
    /// it says something new.
    fn set_program_status(&self, report: &str) {
        let mut last = lock_value(&self.screen.program_status_sent);
        if !self.screen.program_status || *last == report {
            return;
        }
        lock_value(&self.screen.pending_escapes).extend_from_slice(report.as_bytes());
        rune_term::modes::mark_program_status(report);
        report.clone_into(&mut last);
    }
}

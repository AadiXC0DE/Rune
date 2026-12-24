//! What a session is doing, told to the terminal and to the program around it.
//!
//! The window title and the progress sign say it to a person. A terminal that
//! answered that it understands the Program Status Protocol (OSC 7501) is told in
//! its words, and so is Herdr when the session runs in one of its panes. None of
//! them is given anything the user or the model wrote.

use std::time::SystemTime;

use super::{SessionHost, lock_value};
use crate::{herdr, when};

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
    /// It waits until then for a limit to reset, and goes on by itself.
    Limit(SystemTime),
    /// A turn finished.
    Done,
    /// A turn ended on an error.
    Failed,
}

impl Doing {
    /// The keys of the report to the terminal.
    fn keys(self) -> String {
        match self {
            Self::Idle => "state=idle",
            Self::Working => "state=working",
            Self::Approval => "state=blocked:kind=permission",
            Self::Question => "state=blocked:kind=question",
            // Nobody has to do anything, which `blocked` would say.
            Self::Limit(until) => {
                let message = super::base64_encode(limit_message(until).as_bytes());
                return format!("state=working:msg={message}");
            }
            Self::Done => "state=done",
            Self::Failed => "state=error",
        }
        .to_owned()
    }
}

fn limit_message(until: SystemTime) -> String {
    format!("waiting for a limit until {}", when::clock(until))
}

impl SessionHost {
    /// Tells everyone who shows it that the session does this now.
    pub(super) fn set_doing(&self, doing: Doing) {
        let waits;
        self.set_title_state(match doing {
            Doing::Idle | Doing::Done | Doing::Failed => "idle",
            Doing::Working => "working",
            Doing::Approval | Doing::Question => "waiting for you",
            Doing::Limit(until) => {
                waits = format!("waiting until {}", when::clock(until));
                &waits
            }
        });
        match doing {
            Doing::Idle => {}
            Doing::Working => self.set_progress(3),
            Doing::Approval | Doing::Question | Doing::Limit(_) => self.set_progress(4),
            Doing::Done => self.set_progress(0),
            Doing::Failed => self.set_progress(2),
        }
        self.set_program_status(&format!("\u{1b}]7501;{}:app=rune\u{1b}\\", doing.keys()));
        let (state, message) = match doing {
            Doing::Idle | Doing::Done | Doing::Failed => (herdr::State::Idle, None),
            Doing::Working => (herdr::State::Working, None),
            Doing::Limit(until) => (herdr::State::Working, Some(limit_message(until))),
            Doing::Approval => (
                herdr::State::Blocked,
                Some("waiting for your approval".to_owned()),
            ),
            Doing::Question => (
                herdr::State::Blocked,
                Some("waiting for your answer".to_owned()),
            ),
        };
        herdr::report(state, message, &self.session_id_name());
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

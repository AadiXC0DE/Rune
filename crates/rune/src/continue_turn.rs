//! Continuing a turn that a killed run left unfinished.
//!
//! A run can die mid-turn: a crash, a closed terminal, a machine that slept.
//! Its log then holds every response and every step's results written so far,
//! but no outcome for the turn. Resuming reads where it stopped, gives any call
//! with no saved result one saying it was interrupted (the rebuilt history
//! already does this), appends one note naming the stop point and runs the
//! turn loop again. Nothing is rewritten and no call is run again by the
//! harness: the conversation only grows, so the provider's cached prefix still
//! applies.

use rune_agent::history::History;
use rune_agent::turn::Host;
use rune_net::message::{ContentPart, Role};
use rune_session::event::SessionEvent;
use rune_session::store::SessionState;

/// Where an unfinished turn stopped.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StopPoint {
    /// While a response was streaming: part of its text was saved.
    MidStream,
    /// Between steps: every call had its result saved, and no answer followed.
    BetweenSteps,
    /// While tool calls ran: at least one call has no saved result.
    MidTool,
    /// At a request the provider declined, which can be sent again as it was.
    Refused,
}

impl StopPoint {
    /// Says where the turn stopped, for a person.
    #[must_use]
    pub const fn describe(self) -> &'static str {
        match self {
            Self::MidStream => "while an answer was streaming",
            Self::BetweenSteps => "between steps",
            Self::MidTool => "while a tool call was running",
            Self::Refused => "at a request the provider refused",
        }
    }

    /// The harness note the continued turn starts with, if it needs one.
    #[must_use]
    pub const fn note(self) -> Option<&'static str> {
        match self {
            Self::MidStream => Some(MID_STREAM_NOTE),
            Self::BetweenSteps => Some(BETWEEN_STEPS_NOTE),
            Self::MidTool => Some(MID_TOOL_NOTE),
            Self::Refused => None,
        }
    }
}

/// Note for a turn that stopped while its response streamed.
const MID_STREAM_NOTE: &str = "<harness_check>The run stopped while the response above was \
streaming, and the session was resumed. Continue from where it stopped without repeating what \
is already there.</harness_check>";

/// Note for a turn that stopped between steps.
const BETWEEN_STEPS_NOTE: &str = "<harness_check>The run stopped before its next response was \
saved, and the session was resumed. Tool calls above that have results finished; do not run \
them again. Continue the task from where it stopped.</harness_check>";

/// Note for a turn that stopped while tool calls ran.
const MID_TOOL_NOTE: &str = "<harness_check>The run stopped while tool calls were running, and \
the session was resumed. A call whose result says it was interrupted may not have finished: \
check its effects before running it again. Calls with other results finished; do not run them \
again. Continue the task from where it stopped.</harness_check>";

/// Whether a note is the one a continued turn starts with.
#[must_use]
pub fn is_note(text: &str) -> bool {
    [MID_STREAM_NOTE, BETWEEN_STEPS_NOTE, MID_TOOL_NOTE].contains(&text)
}

/// Kind the resumed note is counted under.
pub const NOTE_KIND: &str = "resumed";

/// Said on resume when the last turn can be continued.
#[must_use]
pub fn offer(stop: StopPoint) -> String {
    format!(
        "the last turn stopped before it finished ({}); press Enter to continue it, or type a new message",
        stop.describe()
    )
}

/// A turn that can be continued.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Unfinished {
    /// Number of the turn that stopped.
    pub turn: u64,
    /// Where it stopped.
    pub stop: StopPoint,
    /// Calls the rebuilt history answers as interrupted.
    pub interrupted_calls: usize,
}

/// Why a session's last turn cannot be continued.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Settled {
    /// The session has no turn.
    NoTurn,
    /// The last turn finished.
    Finished,
    /// The last turn was cancelled.
    Cancelled,
    /// The last turn failed, with the failure's message.
    Failed(String),
}

impl Settled {
    /// Says why there is nothing to continue.
    #[must_use]
    pub fn reason(&self) -> String {
        match self {
            Self::NoTurn => "it has no turn yet".to_owned(),
            Self::Finished => "its last turn finished".to_owned(),
            Self::Cancelled => "its last turn was cancelled".to_owned(),
            Self::Failed(message) => format!("its last turn failed: {message}"),
        }
    }
}

/// Reads whether the session's last turn stopped before it finished, and where.
///
/// A turn is unfinished when it was started and no outcome was saved for it,
/// and the rebuilt conversation does not end with a complete answer. A log
/// that has no outcome but ends with an answer is read as finished: older
/// headless runs saved no outcome when they succeeded.
///
/// # Errors
///
/// Returns why the turn cannot be continued.
pub fn classify(state: &SessionState, history: &History) -> Result<Unfinished, Settled> {
    let mut started = None;
    let mut outcome = None;
    for frame in &state.events {
        match &frame.event {
            SessionEvent::TurnStarted { turn } => {
                started = Some(*turn);
                outcome = None;
            }
            SessionEvent::TurnFinished { turn } if Some(*turn) == started => {
                outcome = Some(Settled::Finished);
            }
            SessionEvent::TurnCancelled { turn } if Some(*turn) == started => {
                outcome = Some(Settled::Cancelled);
            }
            SessionEvent::TurnFailed { turn, message, .. } if Some(*turn) == started => {
                outcome = Some(Settled::Failed(message.clone()));
            }
            _ => {}
        }
    }
    let turn = started.ok_or(Settled::NoTurn)?;
    if let Some(outcome) = outcome {
        return Err(outcome);
    }
    let streamed = rune_session::replay::replay_events(&state.events).any(
        |frame| matches!(frame.event, SessionEvent::TurnInterrupted { turn: cut } if cut == turn),
    );
    let last = history.last().ok_or(Settled::NoTurn)?;
    let stop = match last.role {
        Role::Tool => {
            let interrupted = last
                .parts
                .iter()
                .filter(|part| {
                    matches!(part, ContentPart::ToolResult { content, .. }
                        if content == crate::session_log::INTERRUPTED_CALL)
                })
                .count();
            return Ok(Unfinished {
                turn,
                stop: if interrupted > 0 {
                    StopPoint::MidTool
                } else {
                    StopPoint::BetweenSteps
                },
                interrupted_calls: interrupted,
            });
        }
        Role::User => StopPoint::BetweenSteps,
        Role::Assistant if streamed && last.tool_calls().is_empty() => StopPoint::MidStream,
        Role::Assistant | Role::System => return Err(Settled::Finished),
    };
    Ok(Unfinished {
        turn,
        stop,
        interrupted_calls: 0,
    })
}

/// Appends the note that starts the continued turn. The caller then runs the
/// turn loop on the same history.
pub fn begin(history: &mut History, host: &dyn Host, stop: StopPoint) {
    if let Some(note) = stop.note() {
        rune_agent::turn::push_user_note(history, host, NOTE_KIND, note);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_log::{Recorder, history_from};
    use camino::Utf8Path;
    use rune_core::id::SessionId;
    use rune_core::paths::Paths;
    use rune_session::store::load_read_only;

    fn paths(root: &Utf8Path) -> Paths {
        Paths {
            config_root: root.join("config"),
            state_root: root.join("state"),
            data_root: root.join("data"),
        }
    }

    /// Writes `events` to a fresh session and reads it back.
    fn session(events: Vec<SessionEvent>) -> (SessionState, History) {
        let temp = tempfile::tempdir().expect("temp");
        let paths = paths(Utf8Path::from_path(temp.path()).expect("utf8"));
        let id = SessionId::generate();
        let recorder = Recorder::create(&paths, &id).expect("create");
        drop(recorder);
        let dir = paths.session_dir(&id);
        let store = rune_session::store::SessionStore::open(&dir).expect("open");
        for event in events {
            store.append(event).expect("append");
        }
        drop(store);
        let state = load_read_only(&dir).expect("read");
        let history = history_from(&state);
        (state, history)
    }

    fn user(text: &str) -> SessionEvent {
        SessionEvent::UserMessage {
            text: text.to_owned(),
        }
    }

    fn call(id: &str) -> SessionEvent {
        SessionEvent::ToolCall {
            call_id: id.to_owned(),
            name: "shell".to_owned(),
            arguments: "{}".to_owned(),
        }
    }

    fn result(id: &str) -> SessionEvent {
        SessionEvent::ToolResult {
            call_id: id.to_owned(),
            ok: true,
            output: "ok".to_owned(),
        }
    }

    #[test]
    fn a_turn_with_no_outcome_after_complete_results_stopped_between_steps() {
        let (state, history) = session(vec![
            user("go"),
            SessionEvent::TurnStarted { turn: 1 },
            call("c1"),
            result("c1"),
        ]);
        let unfinished = classify(&state, &history).expect("unfinished");
        assert_eq!(unfinished.stop, StopPoint::BetweenSteps);
        assert_eq!(unfinished.turn, 1);
        assert_eq!(unfinished.interrupted_calls, 0);
    }

    #[test]
    fn a_call_with_no_result_stopped_mid_tool() {
        let (state, history) = session(vec![
            user("go"),
            SessionEvent::TurnStarted { turn: 1 },
            call("c1"),
            call("c2"),
            result("c1"),
        ]);
        let unfinished = classify(&state, &history).expect("unfinished");
        assert_eq!(unfinished.stop, StopPoint::MidTool);
        assert_eq!(unfinished.interrupted_calls, 1);
    }

    #[test]
    fn a_partial_answer_stopped_mid_stream() {
        let (state, history) = session(vec![
            user("go"),
            SessionEvent::TurnStarted { turn: 1 },
            SessionEvent::AssistantDelta {
                turn: 1,
                text: "half an ans".to_owned(),
            },
        ]);
        let unfinished = classify(&state, &history).expect("unfinished");
        assert_eq!(unfinished.stop, StopPoint::MidStream);
    }

    #[test]
    fn a_prompt_with_no_answer_stopped_between_steps() {
        let (state, history) = session(vec![user("go"), SessionEvent::TurnStarted { turn: 1 }]);
        assert_eq!(
            classify(&state, &history).expect("unfinished").stop,
            StopPoint::BetweenSteps
        );
    }

    #[test]
    fn settled_turns_say_why_they_cannot_be_continued() {
        let finished = session(vec![
            user("go"),
            SessionEvent::TurnStarted { turn: 1 },
            SessionEvent::AssistantMessage {
                turn: 1,
                text: "done".to_owned(),
            },
            SessionEvent::TurnFinished { turn: 1 },
        ]);
        assert_eq!(classify(&finished.0, &finished.1), Err(Settled::Finished));
        let cancelled = session(vec![
            user("go"),
            SessionEvent::TurnStarted { turn: 1 },
            SessionEvent::TurnCancelled { turn: 1 },
        ]);
        assert_eq!(
            classify(&cancelled.0, &cancelled.1),
            Err(Settled::Cancelled)
        );
        let empty = session(Vec::new());
        assert_eq!(classify(&empty.0, &empty.1), Err(Settled::NoTurn));
        assert_eq!(Settled::Finished.reason(), "its last turn finished");
    }

    #[test]
    fn an_answer_with_no_saved_outcome_reads_as_finished() {
        let (state, history) = session(vec![
            user("go"),
            SessionEvent::TurnStarted { turn: 1 },
            SessionEvent::AssistantMessage {
                turn: 1,
                text: "done".to_owned(),
            },
        ]);
        assert_eq!(classify(&state, &history), Err(Settled::Finished));
    }

    #[test]
    fn a_later_turn_decides_and_an_earlier_unfinished_one_does_not() {
        let (state, history) = session(vec![
            user("go"),
            SessionEvent::TurnStarted { turn: 1 },
            call("c1"),
            user("again"),
            SessionEvent::TurnStarted { turn: 2 },
            SessionEvent::AssistantMessage {
                turn: 2,
                text: "done".to_owned(),
            },
            SessionEvent::TurnFinished { turn: 2 },
        ]);
        assert_eq!(classify(&state, &history), Err(Settled::Finished));
    }

    #[test]
    fn every_stop_point_has_its_own_note_and_offer() {
        for stop in [
            StopPoint::MidStream,
            StopPoint::BetweenSteps,
            StopPoint::MidTool,
        ] {
            assert!(
                stop.note()
                    .is_some_and(|note| note.starts_with("<harness_check>"))
            );
            assert!(offer(stop).contains("press Enter to continue it"));
            assert!(offer(stop).contains(stop.describe()));
        }
    }
}

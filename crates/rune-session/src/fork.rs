//! Independent saved branches made from an explicit inclusive event boundary.

use std::collections::BTreeSet;

use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::id::{EventSeq, SessionId};
use rune_core::paths::{self, Paths};

use crate::event::SessionEvent;
use crate::origin::{MAX_PREFIX_BYTES, PREFIX_FILE};
use crate::store::{SessionStore, load_read_only, write_log_atomic};

/// The folder of a session that holds the tool results its conversation shows
/// only a part of.
pub const RESULTS_DIR: &str = "results";

/// Copies the source journal through `at` into a new, independently writable
/// session and records its origin. Frames keep their positions and timestamps.
/// The source is opened only for reading, including when it has a live writer.
/// Tool calls must all have results at the chosen boundary, or have been left
/// without one for good by a run that was killed: the copy counts those as
/// interrupted, as every conversation read from a log does. Child sessions are
/// refused because their authority belongs to their parent.
///
/// Only journal history is inherited, with what its requests open with: the same
/// conversation can then go on from the provider's cache, and with the outputs it was only
/// shown a part of. Workspace files, mutation journals,
/// manual compaction archives, and the global usage ledger are not copied.
pub fn fork(
    paths: &Paths,
    source: &SessionId,
    destination: &SessionId,
    at: EventSeq,
) -> Result<()> {
    copy(paths, source, destination, at, false)
}

/// As [`fork`], for the process that has the session open and runs no turn in
/// it. Calls without a result at the end of its log will never get one, which
/// another process cannot tell from calls that still run.
pub fn fork_at_rest(
    paths: &Paths,
    source: &SessionId,
    destination: &SessionId,
    at: EventSeq,
) -> Result<()> {
    copy(paths, source, destination, at, true)
}

/// Whether `event` ends the wait for the results of earlier calls.
fn is_boundary(event: &SessionEvent) -> bool {
    matches!(
        event,
        SessionEvent::UserMessage { .. }
            | SessionEvent::AssistantMessage { .. }
            | SessionEvent::AssistantContent { .. }
            | SessionEvent::TurnStarted { .. }
            | SessionEvent::TurnFinished { .. }
            | SessionEvent::TurnCancelled { .. }
            | SessionEvent::TurnFailed { .. }
            | SessionEvent::TurnInterrupted { .. }
    )
}

fn copy(
    paths: &Paths,
    source: &SessionId,
    destination: &SessionId,
    at: EventSeq,
    at_rest: bool,
) -> Result<()> {
    let state = load_read_only(&paths.session_dir(source))?;
    if state.parent.is_some() {
        return Err(RuneError::new(
            ErrorCode::Unsupported,
            "a child session cannot be forked independently of its parent",
        ));
    }
    let end = state
        .events
        .iter()
        .position(|frame| frame.seq == at)
        .ok_or_else(|| {
            RuneError::invalid_field("at", format!("no saved event at sequence {at}"))
        })?;
    let prefix = &state.events[..=end];
    let mut pending = BTreeSet::new();
    let mut content_calls = BTreeSet::new();
    let mut partial_results = false;
    for frame in prefix {
        // The text of a response stands between its content and its calls.
        if is_boundary(&frame.event)
            && !(pending.is_empty() && matches!(frame.event, SessionEvent::AssistantMessage { .. }))
        {
            pending.clear();
            content_calls.clear();
            partial_results = false;
        }
        match &frame.event {
            SessionEvent::AssistantContent { message } => {
                let message: serde_json::Value = serde_json::from_str(message)?;
                if let Some(parts) = message["parts"].as_array() {
                    for part in parts.iter().filter(|part| part["type"] == "tool_call") {
                        if let Some(id) = part["id"].as_str() {
                            content_calls.insert(id.to_owned());
                        }
                    }
                }
            }
            SessionEvent::ToolCall { call_id, .. } => {
                rune_core::id::ToolCallId::new(call_id.clone())?;
                content_calls.remove(call_id);
                if partial_results {
                    return Err(RuneError::invalid_field(
                        "at",
                        "a new tool call interrupts an incomplete result group",
                    ));
                }
                if !pending.insert(call_id.as_str()) {
                    return Err(RuneError::invalid_field(
                        "at",
                        "duplicate unanswered tool call",
                    ));
                }
            }
            SessionEvent::ToolResult { call_id, .. } => {
                if !pending.remove(call_id.as_str()) {
                    return Err(RuneError::invalid_field(
                        "at",
                        "tool result has no matching call",
                    ));
                }
                partial_results = !pending.is_empty();
            }
            _ => {}
        }
    }
    // Whether what comes next in the log says that they were given up.
    let given_up = state
        .events
        .iter()
        .skip(end.saturating_add(1))
        .find_map(|frame| match &frame.event {
            SessionEvent::ToolCall { .. } | SessionEvent::ToolResult { .. } => Some(false),
            // The text that belongs to the calls.
            SessionEvent::AssistantMessage { .. } if pending.is_empty() => None,
            event => is_boundary(event).then_some(true),
        })
        .unwrap_or(at_rest);
    if !given_up && (!pending.is_empty() || !content_calls.is_empty()) {
        return Err(
            RuneError::invalid_field("at", "fork boundary leaves unanswered tool calls")
                .with_hint("choose an event after all results in the tool group are saved"),
        );
    }

    // Reserve the destination exclusively. Never replace an existing session,
    // even if two callers chose the same identifier or the directory is empty.
    paths.ensure_roots()?;
    paths::create_dir_private(&paths.sessions_dir())?;
    let dir = paths.session_dir(destination);
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(paths::DIR_MODE);
    }
    builder.create(&dir).map_err(|error| {
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            RuneError::new(
                ErrorCode::AlreadyExists,
                format!("session `{destination}` already exists"),
            )
        } else {
            error.into()
        }
    })?;
    let result = (|| {
        write_log_atomic(&dir, prefix)?;
        let opening = paths.session_dir(source).join(PREFIX_FILE);
        if let Ok(Some(opening)) = paths::read_private(&opening, MAX_PREFIX_BYTES) {
            paths::write_private_atomic(&dir.join(PREFIX_FILE), &opening)?;
        }
        // The copy can go on without them, by running a command again.
        let _ = rune_agent::history::History::share_result_directory(
            &paths.session_dir(source).join(RESULTS_DIR),
            &dir.join(RESULTS_DIR),
        );
        let store = SessionStore::open(&dir)?;
        let report = store.append(SessionEvent::ForkedFrom {
            session: source.to_string(),
            through: at.0,
        })?;
        if let Some(warning) = report.metadata_warning {
            return Err(warning);
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&dir);
    }
    result
}

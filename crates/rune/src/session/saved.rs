//! Sessions on disk: opening one, going over to another, and what its log shows
//! of the turns before.

use std::sync::{Arc, Mutex};

use camino::Utf8Path;
use rune_agent::history::History;
use rune_agent::turn::Event;
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::id::SessionId;
use rune_core::paths::Paths;
use rune_term::footer::UiState;
use rune_term::theme::Slot;
use rune_term::transcript::{self, Display, Entry};

use super::line::{Conversation, Keys};
use super::past::{self, Past};
use super::screen::{LockedSink, flush_rows};
use super::text::{error_note, styled};
use super::turn_report::Recovery;
use super::undo::load_preimages;
use super::{SessionHost, lock_value};
use crate::left_running::Left;
use crate::session_folder::Other;
use crate::session_log::{self, Recorder};

impl SessionHost {
    /// Goes on under the id of another session, with its checkpoints.
    pub(super) fn follow_session(&self, paths: &Paths, id: &SessionId, same_files: bool) {
        self.set_session_id(id.as_str());
        self.review.begin_conversation();
        self.plan_block
            .finished
            .store(false, std::sync::atomic::Ordering::Relaxed);
        // What the session left behind changed is not this one's.
        lock_value(&self.undo.before).clear();
        lock_value(&self.undo.theirs).clear();
        lock_value(&self.undo.left).clear();
        lock_value(&self.undo.unread).clear();
        lock_value(&self.undo.closed).clear();
        if let Some(checkpoints) = &self.undo.checkpoints {
            if let Some(said) = checkpoints.follow_log(paths, id, same_files) {
                self.checkpoint_notice(said.to_owned());
            }
            // Its turns are counted anew, so the next one is waited for again.
            self.undo
                .waited
                .store(0, std::sync::atomic::Ordering::SeqCst);
            return;
        }
        let loaded = lock_value(&self.undo.preimage_dir)
            .as_mut()
            .map(|dir| {
                *dir = paths.session_dir(id).join("preimages");
                let mut loaded = load_preimages(dir);
                loaded.keep_those_of(paths, id);
                loaded
            })
            .unwrap_or_default();
        for notice in loaded.notices {
            self.checkpoint_notice(notice);
        }
        *lock_value(&self.undo.before) = loaded.undo;
        *lock_value(&self.undo.theirs) = loaded.theirs;
        *lock_value(&self.undo.left) = loaded.left;
        self.undo
            .preimage_count
            .store(loaded.count, std::sync::atomic::Ordering::SeqCst);
    }

    /// Captures new turns before compaction can remove them from model context.
    pub(super) fn capture_history(&self, history: &History) {
        let start = self
            .transcript_history_len
            .load(std::sync::atomic::Ordering::Relaxed)
            .min(history.len());
        self.transcript
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(history_entries(&history.turns()[start..]));
        self.transcript_history_len
            .store(history.len(), std::sync::atomic::Ordering::Relaxed);
        *lock_value(&self.results) = Some(history.result_store().clone());
    }

    pub(super) fn session_id_name(&self) -> String {
        self.session_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Points the status line at a new session.
    fn set_session_id(&self, id: &str) {
        self.had_turn
            .store(false, std::sync::atomic::Ordering::Relaxed);
        // Children belong to the conversation that started them.
        if let Some(bridge) = &self.subagent {
            bridge.forget();
        }
        let mut slot = self
            .session_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        id.clone_into(&mut slot);
    }
}

impl Conversation<'_> {
    /// `/new`: starts another conversation in a session of its own.
    pub(super) fn start_new(&mut self, note: &mut dyn FnMut(String)) -> Result<()> {
        let (host, config, recorder) = (self.host, self.config, self.recorder);
        host.note_choice(false)?;
        // Starting a fresh conversation means replacing the recorder and
        // the history together.
        let id = SessionId::generate();
        let fresh = Recorder::create(&config.paths, &id)?;
        fresh.set_workspace(&config.workspace)?;
        host.settle_checkpoints();
        host.absorb_helper_usage();
        lock_value(&host.costs.spending).begin(
            &host.session_id_name(),
            lock_value(recorder).turn_number(),
            &std::mem::take(&mut *lock_value(&host.costs.totals)),
        );
        *recorder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = fresh;
        *self.history = History::new();
        if let Some(notice) = attach_results(self.history, &config.paths, &id) {
            note(notice);
        }
        host.transcript_history_len
            .store(0, std::sync::atomic::Ordering::Relaxed);
        host.transcript
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        *lock_value(&host.results) = None;
        host.follow_session(&config.paths, &id, true);
        lock_value(&host.continue_offer).take();
        lock_value(&host.last_failed).take();
        // It opens with the project and the goal as they are
        // now; the same bytes when nothing changed.
        host.leave_conversation(false);
        host.rebuild_prefix();
        // Approvals were given for the conversation that ended.
        if let Ok(mut grants) = host.approvals.grants.lock() {
            grants.clear();
        }
        // The context reading belongs to the conversation that
        // just ended, so it is cleared rather than carried into
        // a session that has sent nothing.
        host.forget_context();
        host.estimate_context(self.history)?;
        *self.is_first_prompt = config.settings.session_titles;
        note(format!("started session {id}"));
        Ok(())
    }

    /// `/fork`: goes on in a copy of this session.
    pub(super) fn fork(&mut self, note: &mut dyn FnMut(String)) {
        let (host, config, recorder) = (self.host, self.config, self.recorder);
        // The copy has the same history, so only the recorder
        // changes: the turns that follow are saved to the copy,
        // and the earlier session stays as it was.
        host.settle_checkpoints();
        let mut current = recorder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let source = current.id();
        let forked = current.fork(&config.paths).and_then(|id| {
            let opened = Recorder::open(&config.paths, &id)?;
            opened.set_workspace(&config.workspace)?;
            Ok((id, opened))
        });
        match forked {
            Ok((id, opened)) => {
                let turns = opened.turn_number();
                *current = opened;
                drop(current);
                lock_value(&host.costs.spending).open(
                    (source.as_str(), turns),
                    &lock_value(&host.costs.totals),
                    (id.as_str(), turns),
                    true,
                );
                host.follow_session(&config.paths, &id, true);
                if let Some(notice) = attach_results(self.history, &config.paths, &id) {
                    note(notice);
                }
                *lock_value(&host.results) = Some(self.history.result_store().clone());
                note(format!(
                    "forked into session {id}; session {source} is unchanged"
                ));
            }
            Err(err) => {
                drop(current);
                note(format!("could not fork: {err}"));
            }
        }
    }

    /// `/resume`: goes over to another session, picked from a list when none is
    /// named. Returns what [`crate::accounts::back_to`] says of the account that
    /// one was with.
    pub(super) fn resume(
        &mut self,
        requested: Option<String>,
        sink: &mut LockedSink,
        keys: &mut Keys<'_>,
        note: &mut dyn FnMut(String),
    ) -> Result<Option<std::result::Result<String, String>>> {
        let (host, config, recorder) = (self.host, self.config, self.recorder);
        let mut back = None;
        let is_session = |text: &str| {
            text.parse::<SessionId>()
                .is_ok_and(|id| config.paths.session_dir(&id).exists())
        };
        let chosen = match requested {
            // Words are looked for in the list where one can be shown.
            Some(id) if is_session(&id) || !keys.reader.is_active() => Some(id),
            None if !keys.reader.is_active() => {
                let mut rows = session_log::list_scoped(&config.paths, Some(&config.workspace));
                crate::overview::waiting_first(&mut rows);
                let now = crate::overview::now_ms();
                note(crate::overview::render(&rows, false, None, now));
                note(RESUME_USAGE.to_owned());
                None
            }
            query => {
                let stream = Arc::clone(&sink.stream);
                let mut draw = |rows: &[String], caret: (u16, u16)| -> Result<()> {
                    let painted = host.paint_in(
                        Some(UiState::Card),
                        &[],
                        None,
                        rows,
                        &[],
                        &[],
                        caret,
                        false,
                    )?;
                    if !painted.is_empty() {
                        let mut out = stream.lock().map_err(|_| {
                            RuneError::new(ErrorCode::Internal, "the output lock was poisoned")
                        })?;
                        out.write_all(&painted)?;
                        out.flush()?;
                    }
                    Ok(())
                };
                match crate::resume_picker::pick_styled(
                    keys.reader,
                    &mut draw,
                    &config.paths,
                    &config.workspace,
                    query.as_deref().unwrap_or_default(),
                    (&host.theme(), host.depth, host.ascii),
                ) {
                    Ok(chosen) => chosen,
                    Err(err) => {
                        note(error_note(&err));
                        None
                    }
                }
            }
        };
        let previous = host.session_id_name();
        match chosen {
            None => {}
            Some(id) if id == previous => note(format!("already in session {id}")),
            Some(id) => match open_saved(&config.paths, &id, &config.workspace) {
                Err(err) => note(err),
                Ok((key, loaded, resumed, state)) => {
                    host.note_choice(false)?;
                    let moved = Other::than(&config.workspace, state.workspace.as_deref());
                    if moved.is_some() {
                        loaded.set_workspace(&config.workspace)?;
                    }
                    // Before it is saved as one of the connection in use.
                    back = crate::accounts::back_to(
                        &host.permission_settings,
                        &config.paths,
                        &state.id,
                    );
                    let taken_up = crate::goes_on::left_on(&config.paths, &state.id).map(|left| {
                        let on = host.take_up(&left, &config.settings);
                        if back.is_none() {
                            self.switch(&left.model);
                        }
                        // Nothing of this conversation has to fit another model.
                        lock_value(&host.earlier).take();
                        lock_value(&host.left_to_plan).take();
                        on
                    });
                    let (past, results) = adopt_session(
                        host,
                        recorder,
                        self.history,
                        &config.paths,
                        &key,
                        loaded,
                        resumed,
                        &state,
                        false,
                    )?;
                    if let Some(other) = &moved {
                        host.queue_update(other.update(&config.workspace));
                        note(other.moved_line());
                    }
                    // A resumed session keeps the title it was given.
                    *self.is_first_prompt = false;
                    // Replayed only where the opening of a resumed
                    // session would replay it.
                    if keys.reader.is_active() || host.accessible {
                        let rows = host.past_rows(&past);
                        if host.accessible {
                            // Each line names its speaker already.
                            host.commit_lines(&rows);
                        } else {
                            flush_rows(host, sink, &rows)?;
                        }
                    }
                    if let Some(notice) = results {
                        note(notice);
                    }
                    let named = state
                        .title
                        .as_deref()
                        .map_or_else(|| format!("session {key}"), |title| format!("\"{title}\""));
                    let with = taken_up.map_or_else(String::new, |on| format!(" with {on}"));
                    note(format!("resumed {named}{with}"));
                    note(styled(
                        &host.theme().sgr(Slot::Dim, host.depth),
                        &format!("/resume {previous} goes back"),
                    ));
                }
            },
        }
        Ok(back)
    }
}

/// Keeps a session's retained tool results in its directory, so a resumed
/// session can still read them. Returns the notice to show when that fails.
pub(crate) fn attach_results(
    history: &mut History,
    paths: &Paths,
    id: &SessionId,
) -> Option<String> {
    history
        .attach_result_directory(paths.session_dir(id).join(rune_session::fork::RESULTS_DIR))
        .err()
        .map(|err| format!("stored tool results will not survive a restart: {err}"))
}

/// What a resumed session is shown with: what happened in it, the commands that ended
/// with it, then what can be done about a last turn that never finished.
pub(super) fn replayed(
    history: &History,
    state: &rune_session::store::SessionState,
    left: &[Left],
) -> Vec<Past> {
    let mut past = past::read(state);
    past.extend(left.iter().map(|left| {
        Past::Said(Entry::notice(format!(
            "ended when this session was closed: {}",
            named(&left.command)
        )))
    }));
    let offer = if let Some(stop) = unfinished_stop(state, history) {
        crate::continue_turn::offer(stop)
    } else if interrupted_prompt(state).is_some() {
        INTERRUPTED_LAST_TURN.to_owned()
    } else {
        return past;
    };
    past.push(Past::Said(Entry::notice(offer)));
    past
}

/// A command as a line about it names it.
pub(super) fn named(command: &str) -> String {
    /// The most columns of it.
    const COMMAND: usize = 60;
    let line = command.split_whitespace().collect::<Vec<_>>().join(" ");
    super::text::shorten(&line, COMMAND, true)
}

/// Where the session's last turn stopped, when it can be continued.
pub(super) fn unfinished_stop(
    state: &rune_session::store::SessionState,
    history: &History,
) -> Option<crate::continue_turn::StopPoint> {
    crate::continue_turn::classify(state, history)
        .ok()
        .map(|unfinished| unfinished.stop)
}

/// Said when Enter continues a resumed turn that stopped part way.
pub(super) const CONTINUING_TURN: &str = "continuing the turn that stopped";

/// Said on resume when the session's last turn never finished.
const INTERRUPTED_LAST_TURN: &str =
    "the last turn was interrupted before it finished; /retry runs it again";

/// The prompt of the session's last turn when that turn was interrupted
/// rather than finished, cancelled or failed: what `/retry` sends again.
pub(super) fn interrupted_prompt(state: &rune_session::store::SessionState) -> Option<String> {
    use rune_session::event::SessionEvent;
    let mut prompt = None;
    let mut interrupted = false;
    for frame in rune_session::replay::replay_events(&state.events) {
        match &frame.event {
            SessionEvent::UserMessage { text } => prompt = Some(text.clone()),
            SessionEvent::TurnInterrupted { .. } => interrupted = true,
            SessionEvent::TurnFinished { .. }
            | SessionEvent::TurnCancelled { .. }
            | SessionEvent::TurnFailed { .. }
            | SessionEvent::TurnStarted { .. } => interrupted = false,
            _ => {}
        }
    }
    prompt.filter(|_| interrupted)
}

/// Stands in the transcript for a note to the model that was sent in silence.
const NOTED: &str = "Rune told the model how to go on";

/// Projects recorded messages in order, keeping tool arguments and result bodies.
pub(super) fn history_entries(turns: &[rune_agent::history::Turn]) -> Vec<Entry> {
    use rune_net::message::{ContentPart, Role};
    turns
        .iter()
        .flat_map(|turn| {
            turn.parts.iter().map(|part| match part {
                ContentPart::Text { text } => match turn.role {
                    // Not the user's words, whatever the model takes them for.
                    Role::User if rune_agent::turn::is_harness_note(text) => {
                        Entry::notice(rune_agent::turn::note_shown(text).unwrap_or(NOTED))
                    }
                    Role::User => Entry::user(without_marks(text)),
                    Role::Assistant => Entry::assistant(text.clone()),
                    Role::Tool => Entry::tool(text.clone()),
                    Role::System => Entry::notice(text.clone()),
                },
                ContentPart::Reasoning { text } => Entry::reasoning(text.clone()),
                ContentPart::ToolCall {
                    name, arguments, ..
                } => Entry::tool(format!("{name} {arguments}")),
                ContentPart::ToolResult {
                    name,
                    content,
                    is_error,
                    ..
                } => Entry::tool(format!(
                    "{name}{}:\n{content}",
                    if *is_error { " (error)" } else { "" }
                )),
                ContentPart::Image { image } => {
                    Entry::notice(format!("image {} ({})", image.id, image.media_type))
                }
            })
        })
        .collect()
}

/// Shown when `/resume` has no terminal to draw a picker on.
const RESUME_USAGE: &str =
    "use /resume <id> to open one; `rune sessions --all` lists those of every folder";

/// Reads a saved session for `/resume`, naming an unknown id plainly.
pub(super) fn open_saved(
    paths: &Paths,
    raw: &str,
    workspace: &Utf8Path,
) -> std::result::Result<
    (
        SessionId,
        Recorder,
        History,
        rune_session::store::SessionState,
    ),
    String,
> {
    let unknown = || format!("no session `{raw}`");
    let id: SessionId = raw.parse().map_err(|_| unknown())?;
    if !paths.session_dir(&id).exists() {
        return Err(unknown());
    }
    // Another project's files are not the ones it is about.
    let folder = session_log::folder_of(paths, &id);
    if let Some(other) = Other::than(workspace, folder.as_deref()).filter(|other| !other.gone) {
        return Err(format!(
            "session {id} belongs to {}; run rune --resume {id} in that folder",
            other.folder
        ));
    }
    let (recorder, history, state) = session_log::load(paths, &id)
        .map_err(|err| format!("could not resume: {}", error_note(&err)))?;
    Ok((id, recorder, history, state))
}

/// Makes a saved session the live one: the recorder, history, transcript,
/// totals, id and context reading all come from it, and approvals given for
/// the conversation left behind are dropped. `same_files` says that it goes on
/// from the files as they are. Returns what happened in it
/// and the notice about stored results that could not be attached.
#[allow(clippy::too_many_arguments)]
pub(super) fn adopt_session(
    host: &SessionHost,
    recorder: &Mutex<Recorder>,
    history: &mut History,
    paths: &Paths,
    key: &SessionId,
    loaded: Recorder,
    mut resumed: History,
    state: &rune_session::store::SessionState,
    same_files: bool,
) -> Result<(Vec<Past>, Option<String>)> {
    host.settle_checkpoints();
    host.absorb_helper_usage();
    let next = (key.as_str(), loaded.turn_number());
    let left = std::mem::replace(&mut *lock_value(recorder), loaded).turn_number();
    let known = lock_value(&host.costs.spending).open(
        (&host.session_id_name(), left),
        &lock_value(&host.costs.totals),
        next,
        same_files,
    );
    let known = known.unwrap_or_else(|| host.recall_spending(state));
    resumed.freeze_pins();
    let results = attach_results(&mut resumed, paths, key);
    *history = resumed;
    // What this process still runs has not ended.
    let running = host.background_tasks();
    let left: Vec<Left> = crate::left_running::of(&state.events)
        .into_iter()
        .filter(|left| !running.iter().any(|task| task.id == left.id))
        .collect();
    let past = replayed(history, state, &left);
    *lock_value(&host.last_failed) = interrupted_prompt(state).map(|text| (text, Recovery::None));
    *lock_value(&host.continue_offer) = unfinished_stop(state, history);
    *lock_value(&host.results) = Some(history.result_store().clone());
    host.transcript_history_len
        .store(history.len(), std::sync::atomic::Ordering::Relaxed);
    *lock_value(&host.transcript) = past::entries(&past);
    *lock_value(&host.costs.totals) = known;
    host.follow_session(paths, key, same_files);
    host.leave_conversation(same_files);
    host.reopen_prefix(paths, key);
    host.opens_with_choice();
    if let Ok(mut grants) = host.approvals.grants.lock() {
        grants.clear();
    }
    let (used, source) = lock_value(recorder).resumed_context();
    host.forget_context();
    if source.is_some() {
        host.meter
            .used
            .store(used, std::sync::atomic::Ordering::Relaxed);
        *lock_value(&host.meter.source) = source;
    } else {
        host.estimate_context(history)?;
    }
    for left in left {
        host.queue_update(left.update());
    }
    Ok((past, results))
}

/// What the user said to the running turn and it has taken in, for the viewer:
/// everything else of a turn joins the transcript when it ends.
pub(super) fn event_entries(host: &SessionHost) -> Vec<Entry> {
    lock_value(&host.events)
        .iter()
        .filter_map(|event| match event {
            Event::SteeringApplied { text, .. } => Some(Entry::user(without_marks(text))),
            _ => None,
        })
        .collect()
}

/// The words of a correction, without the marks that tell the model what it is.
fn without_marks(text: &str) -> String {
    if !text.starts_with(
        "<user_steering>
",
    ) {
        return text.to_owned();
    }
    text.replace(
        "<user_steering>
",
        "",
    )
    .replace(
        "
</user_steering>",
        "",
    )
    .trim_end()
    .to_owned()
}

/// Renders transcript entries into terminal lines.
pub(super) fn render_entries(entries: &[Entry], host: &SessionHost) -> Vec<String> {
    if host.accessible {
        return transcript::accessible_lines(entries);
    }
    // Measured against the terminal rather than a fixed width, so a line is
    // wrapped where the reader's own window wraps it instead of mid-word at a
    // column that has nothing to do with this terminal.
    let display = Display {
        width: usize::from(host.width()),
        ascii: host.ascii,
        ..Display::default()
    };
    let theme = host.theme();
    let lanes = transcript::Lanes {
        reasoning: host.reasoning_style(),
        reset: rune_term::engine::Style::RESET.to_owned(),
        markdown: host.markdown_style(),
        user_rail: theme.sgr(Slot::UserRail, host.depth),
        dim: theme.sgr(Slot::Dim, host.depth),
        warning: theme.sgr(Slot::Warning, host.depth),
        error: theme.sgr(Slot::Error, host.depth),
    };
    let rendered = transcript::render_lanes(entries, display, &lanes);
    let rows: Vec<String> = rendered.lines().map(str::to_owned).collect();
    debug_assert!(
        rows.iter().all(|row| !row.ends_with(' ')),
        "a rendered row ends with a space: {rows:?}"
    );
    rows
}

#[cfg(test)]
mod tests {
    use camino::Utf8Path;

    use super::*;
    use crate::session::commands::{Handled, handle_command};
    use crate::session::test_support::{empty_commands, test_host, test_info};

    #[test]
    fn a_bare_rename_asks_for_a_title() {
        // A rename with no title would set the session title to nothing, which
        // is not something the user can undo from the interface.
        let mut output = Vec::new();
        let action = handle_command(
            "rename",
            "  ",
            &empty_commands(),
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut output,
        )
        .expect("handled");
        assert_eq!(action, Handled::Continue);
        let text = String::from_utf8_lossy(&output);
        assert!(text.contains("/rename <title>"), "{text}");
    }

    #[test]
    fn resuming_takes_an_optional_session_id() {
        for (arguments, expected) in [
            ("", Handled::Resume(None)),
            ("  ", Handled::Resume(None)),
            (
                " AbCdEf123456 ",
                Handled::Resume(Some("AbCdEf123456".to_owned())),
            ),
        ] {
            let mut output = Vec::new();
            let action = handle_command(
                "resume",
                arguments,
                &empty_commands(),
                None,
                Utf8Path::new("/w"),
                &test_info(),
                &mut output,
            )
            .expect("handled");
            assert_eq!(action, expected, "{arguments:?}");
            assert!(output.is_empty());
        }
    }

    #[test]
    fn an_unknown_session_is_named_and_not_opened() {
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let paths = Paths {
            state_root: root.join("state"),
            config_root: root.join("config"),
            data_root: root.join("data"),
        };
        for raw in ["AbCdEf123456", "not an id"] {
            let Err(message) = open_saved(&paths, raw, Utf8Path::new("/tmp")) else {
                panic!("{raw} opened");
            };
            assert_eq!(message, format!("no session `{raw}`"));
        }
    }

    #[test]
    fn renaming_a_session_asks_for_a_new_title() {
        let mut output = Vec::new();
        let action = handle_command(
            "rename",
            "fix the parser",
            &empty_commands(),
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut output,
        )
        .expect("handled");
        assert_eq!(action, Handled::Rename("fix the parser".to_owned()));
    }

    #[test]
    fn starting_a_new_session_repoints_the_status_line() {
        let host = test_host();
        assert_eq!(host.session_id_name(), "sessiontest1");
        host.set_session_id("another0session");
        assert_eq!(host.session_id_name(), "another0session");
        let info = host.info("p", "e");
        assert_eq!(info.session_id, "another0session");
    }

    #[test]
    fn starting_a_new_session_forgets_the_old_context_reading() {
        let host = test_host();
        host.record_context_size(4_000);
        let info = host.info("p", "e");
        assert_eq!(info.context_used, 4_000);
        host.forget_context();
        let info = host.info("p", "e");
        assert_eq!(info.context_used, 0);
    }
}

//! Running a turn while the keyboard stays alive.
//!
//! The turn has a thread of its own. This one goes on reading keys: a message
//! typed meanwhile steers the turn or waits for its end, and an approval or a
//! question the turn has is answered here.

use std::io::Write as _;
use std::sync::Mutex;

use rune_agent::history::History;
use rune_agent::turn;
use rune_core::channel;
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_policy::approval::ApprovalOutcome;
use rune_term::input::KeyAction;
use rune_term::shell::{Input, InputSource};
use rune_term::theme::Slot;
use rune_term::transcript::{self, Entry};
use rune_tools::ask_user::Answer;
use rune_tools::contract::ExecutionContext;

use super::approval::{ApprovalRequest, approval_lines, collect_approval};
use super::background::choose_agent;
use super::commands::{
    TurnCommandKind, TurnCommands, turn_command, turn_command_kind, turn_command_later,
    turn_command_mistyped, turn_quit_queued,
};
use super::composer::{edit_draft, names_lines, prompt_marker, put_in_draft};
use super::questions::{collect_accessible_questions, collect_questions, questions_line};
use super::screen::{LockedSink, sync_layout};
use super::setup::draft_rows;
use super::text::output_lines;
use super::viewer::view_transcript;
use super::{SessionHost, lock_value, setup};

/// Messages typed while a turn runs, not yet part of it.
#[derive(Default)]
pub(super) struct Lanes {
    /// Since when something runs that is no turn and takes no corrections, and what it
    /// is, where no row of its own says so.
    pub(super) other: Mutex<Option<(&'static str, std::time::Instant)>>,
    /// Messages to run as turns after the running one, oldest first.
    pub(super) queued: Mutex<std::collections::VecDeque<Queued>>,
    /// Steering submitted and not yet taken in by the turn, oldest first.
    pub(super) steered: Mutex<Vec<String>>,
}

/// Whether a message is the wish to leave, however it is written.
pub(super) fn leaves(message: &Queued) -> bool {
    matches!(
        super::line::typed_line(message.text.trim()),
        Input::Command { name, .. } if matches!(name.as_str(), "quit" | "exit")
    )
}

impl SessionHost {
    /// Says why the line stays in the prompt. The next frame of a running turn would take
    /// a notice above the prompt away before anybody has read it.
    fn keep_notice(&self, said: &str, reader: &rune_term::input::KeyReader) {
        self.commit_lines(&self.entry_rows(&[Entry::notice(said)]));
        self.draw_stream_with(reader.line(), reader.column());
    }

    /// Has what is in the prompt sent after what is going on.
    pub(super) fn queue_typed(&self, reader: &mut rune_term::input::KeyReader) {
        let text = lane_text(reader);
        if text.is_empty() {
            return;
        }
        lock_value(&self.lanes.queued).push_back(Queued::of(reader, text));
        reader.clear();
    }

    /// Brings the newest message that waits for its turn back into the prompt. Returns
    /// false when none does.
    pub(super) fn pull_queued(&self, reader: &mut rune_term::input::KeyReader) -> bool {
        let Some(message) = lock_value(&self.lanes.queued).pop_back() else {
            return false;
        };
        pull(reader, message);
        true
    }

    /// Whether a message waits for somewhere to go.
    pub(super) fn is_holding(&self) -> bool {
        self.setup.is_holding() || !lock_value(&self.lanes.queued).is_empty()
    }

    /// Whether the next message in line has nowhere to go: no provider, or no model.
    pub(super) fn is_stuck(&self) -> bool {
        !self.can_send()
            && lock_value(&self.lanes.queued)
                .front()
                .is_some_and(|next| setup::needs_connection(&Input::parse(&next.text)))
    }

    /// Whether the session is to end once the turn has, however that goes.
    pub(super) fn is_leaving(&self) -> bool {
        lock_value(&self.lanes.queued).iter().any(leaves)
    }

    /// Records and prints the corrections the turn has just taken in, oldest
    /// first, where they entered the conversation.
    pub(super) fn steering_applied(&self, count: usize) {
        // The drain takes every pending message, oldest first.
        // Each correction is written where it entered the conversation,
        // so a resumed session sees it before the steps that followed it.
        let mut pending = lock_value(&self.lanes.steered);
        let taken = (count).min(pending.len());
        let applied: Vec<String> = pending.drain(..taken).collect();
        drop(pending);
        for text in &applied {
            self.review.add_message(text);
        }
        if let Some(recorder) = &self.recorder {
            let mut recorder = recorder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for text in &applied {
                if let Err(error) = recorder.correction(text) {
                    recorder.journal_failed(error);
                    self.interrupt();
                }
            }
        }
        let mut rows = self.narration_rows();
        rows.extend(applied.iter().flat_map(|text| self.echo_rows(text)));
        self.commit_lines(&rows);
    }

    /// Runs one turn with the children it starts.
    pub(super) fn run_turn(&self, history: &mut History) -> Result<turn::TurnOutcome> {
        let ran = crate::subagent::run_turn(
            history,
            self,
            self,
            &self.registry,
            self.subagent.as_deref(),
        );
        // Also of one that was stopped, which is an error for whoever waits for it.
        let checkpoints = self.undo.checkpoints.as_ref();
        let own = ran
            .as_ref()
            .ok()
            .filter(|_| checkpoints.is_some())
            .map(|ran| {
                crate::checkpoint::own_changes(checkpoints, &self.context, &self.hooks, ran)
            });
        *lock_value(&self.undo.own) = own;
        ran
    }

    /// A context for one tool call of the current turn.
    pub(super) fn turn_context(&self) -> ExecutionContext {
        lock_value(&self.turn_context).fork()
    }

    /// Gives the next turn's tools a flag of their own, so an interrupt of
    /// the last turn does not cancel them.
    pub(super) fn fresh_turn_context(&self) {
        *lock_value(&self.turn_context) = self.context.with_fresh_cancellation();
    }

    /// Cancels the tools of the current turn.
    fn turn_context_cancel(&self) {
        lock_value(&self.turn_context).cancellation().cancel();
    }

    /// Stops the current turn and the tool it is running.
    pub(super) fn interrupt(&self) {
        self.cancellation.cancel();
        self.turn_context_cancel();
    }

    /// How long the turn now running has run.
    pub(super) fn turn_elapsed(&self) -> std::time::Duration {
        self.turn_started
            .lock()
            .ok()
            .and_then(|started| *started)
            .map(|started| started.elapsed())
            .unwrap_or_default()
    }

    pub(super) fn turn_number(&self) -> u64 {
        self.recorder.as_ref().map_or(0, |recorder| {
            recorder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .turn_number()
        })
    }

    /// Returns true when a steering or queued message can be taken back.
    pub(super) fn lanes_pending(&self) -> bool {
        !lock_value(&self.lanes.steered).is_empty() || !lock_value(&self.lanes.queued).is_empty()
    }

    /// Returns one dim row per pending steering message, then one per queued
    /// message, at most three in all, then how many more remain.
    pub(super) fn lane_rows(&self, width: usize) -> Vec<String> {
        const SHOWN: usize = 3;
        const CUT: usize = 60;
        let steering = lock_value(&self.lanes.steered).clone();
        let queued: Vec<String> = lock_value(&self.lanes.queued)
            .iter()
            .map(|message| message.text.clone())
            .collect();
        let ellipsis = if self.ascii { "..." } else { "\u{2026}" };
        let preview = |text: &str| {
            let flat: String = transcript::sanitize(text)
                .chars()
                .map(|ch| if ch.is_whitespace() { ' ' } else { ch })
                .collect();
            if flat.chars().count() > CUT {
                let mut cut: String = flat.chars().take(CUT).collect();
                cut.push_str(ellipsis);
                cut
            } else {
                flat
            }
        };
        let mut texts: Vec<String> = steering
            .iter()
            .map(|text| format!("steering: {}", preview(text)))
            .chain(queued.iter().enumerate().map(|(index, text)| {
                format!("queued {}: {}", index.saturating_add(1), preview(text))
            }))
            .collect();
        if texts.len() > SHOWN {
            let more = texts.len().saturating_sub(SHOWN);
            texts.truncate(SHOWN);
            texts.push(format!("and {more} more"));
        }
        let theme = self.theme();
        let dim = theme.sgr(Slot::Dim, self.depth);
        let reset = rune_term::engine::Style::RESET;
        texts
            .iter()
            .map(|text| {
                let (fitted, _) = rune_term::width::truncate_to_width(text, width);
                format!("{dim}{fitted}{reset}")
            })
            .collect()
    }
}

/// Runs with canonical line input, reading only explicit approval and question
/// responses during a turn. Completed replies are settled once by the caller.
pub(super) fn run_turn_accessible(
    history: &mut History,
    host: &SessionHost,
    input: &mut dyn InputSource,
) -> Steered<turn::TurnOutcome> {
    run_accessible(history, host, input, |taken| {
        host.run_turn(taken)
            .and_then(turn::TurnOutcome::into_strict)
    })
}

/// Runs `work` on its own thread, answering approvals and questions from
/// canonical line input meanwhile.
pub(super) fn run_accessible<T: Send>(
    history: &mut History,
    host: &SessionHost,
    input: &mut dyn InputSource,
    work: impl FnOnce(&mut History) -> Result<T> + Send,
) -> Steered<T> {
    host.cancellation.reset();
    host.fresh_turn_context();
    host.clear_finished_agents();
    let (requests, pending) = channel::unbounded();
    *host
        .approvals
        .requests
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(requests);
    let (questions, pending_questions) = channel::unbounded();
    *host
        .questions
        .requests
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(questions);
    let (outcome, diagnostic) = run_on_worker(history, work, || {
        if let Ok(request) = pending.try_recv() {
            if !set_typed_aside(host, input) {
                let _ = request.answer.send(ApprovalOutcome::Deny.into());
                return;
            }
            let _asking = host.asking(&rune_session::live::approval_question(
                &request.tool,
                &request.target,
            ));
            let mut lines = approval_lines(&request);
            lines.push(if request.rememberable {
                "type y to run once, a to allow for this session, or anything else to deny"
                    .to_owned()
            } else {
                "type y to run once, or anything else to deny".to_owned()
            });
            host.show(&transcript::append_lines(&transcript::accessible_lines(&[
                Entry::notice(lines.join("\n")),
            ])));
            let answer = match input.next_answer() {
                Ok(Some(line))
                    if matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") =>
                {
                    ApprovalOutcome::RunOnce
                }
                Ok(Some(line))
                    if request.rememberable
                        && matches!(line.trim().to_ascii_lowercase().as_str(), "a" | "always") =>
                {
                    ApprovalOutcome::RememberForSession
                }
                _ => ApprovalOutcome::Deny,
            };
            let _ = request.answer.send(answer.into());
        } else if let Ok(request) = pending_questions.try_recv() {
            let answer = if set_typed_aside(host, input) {
                let _asking = host.asking(&questions_line(&request.questions));
                collect_accessible_questions(&request.questions, host, input)
            } else {
                Ok(Answer::Cancelled)
            };
            let _ = request.answer.send(answer);
        } else {
            take_typed(host, input, rune_term::shell::POLL_INTERVAL);
        }
    });
    *host
        .approvals
        .requests
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    *host
        .questions
        .requests
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    Steered::alone(outcome, diagnostic)
}

/// Takes in a line typed while a turn runs, if one arrives within `wait`.
///
/// Anything but `/cancel` waits for the turn to end: a prompt typed ahead stays
/// the next prompt.
fn take_typed(host: &SessionHost, input: &mut dyn InputSource, wait: std::time::Duration) -> bool {
    let line = match input.poll_line(wait) {
        Ok(rune_term::shell::Polled::Line(line)) => line,
        Ok(rune_term::shell::Polled::Nothing) => return false,
        // An input that has ended says so at once, however often it is asked.
        Ok(rune_term::shell::Polled::End) | Err(_) => {
            std::thread::sleep(wait);
            return false;
        }
    };
    if line.trim() == "/cancel" {
        host.interrupt();
        host.show(&transcript::append_lines(&transcript::accessible_lines(&[
            Entry::notice("cancelling the turn"),
        ])));
    } else {
        input.put_back(line);
    }
    true
}

/// Sets aside what was typed before a question is shown, so that none of it
/// answers the question. Returns false when that included `/cancel`.
pub(super) fn set_typed_aside(host: &SessionHost, input: &mut dyn InputSource) -> bool {
    /// How long a line that was typed can take to be read.
    const READ_WAIT: std::time::Duration = std::time::Duration::from_millis(100);
    while take_typed(host, input, READ_WAIT) {}
    !host.cancellation.is_cancelled()
}

/// Runs one turn while keeping the keyboard live.
///
/// The turn runs on its own thread because a turn that ran here would block
/// every keystroke until the model finished. What the user types meanwhile is
/// submitted to the steering queue, which the turn drains at the boundaries it
/// already computes; Escape and Control-C reach the cancellation flag the turn
/// already checks.
///
/// Returns the turn's outcome. Cancellation is reported by the turn itself
/// rather than by abandoning it, so the conversation keeps whatever the turn
/// had already recorded.
pub(super) fn run_turn_steerable(
    history: &mut History,
    host: &SessionHost,
    reader: &mut rune_term::input::KeyReader,
    gesture: &mut rune_term::shell::EscapeGesture,
    commands: &TurnCommands<'_>,
) -> Steered<turn::TurnOutcome> {
    run_steerable(
        history,
        host,
        reader,
        gesture,
        &Runs::Turn(commands),
        |taken| {
            host.run_turn(taken)
                .and_then(turn::TurnOutcome::into_strict)
        },
    )
}

/// Tool calls in one turn after which the transcript hint appears.
pub(super) const TRANSCRIPT_HINT_CALLS: usize = 3;

/// What runs while the keyboard stays live.
pub(super) enum Runs<'a> {
    /// A turn of the model, with what its commands need.
    Turn(&'a TurnCommands<'a>),
    /// Something of the user's own, with what the row says of it.
    Other(&'static str),
}

/// Runs `work` on its own thread while the keyboard stays live, with the
/// same steering, cancellation and approval handling as a turn.
pub(super) fn run_steerable<T: Send>(
    history: &mut History,
    host: &SessionHost,
    reader: &mut rune_term::input::KeyReader,
    gesture: &mut rune_term::shell::EscapeGesture,
    runs: &Runs<'_>,
    work: impl FnOnce(&mut History) -> Result<T> + Send,
) -> Steered<T> {
    let commands = match runs {
        Runs::Turn(commands) => Some(*commands),
        Runs::Other(_) => None,
    };
    host.clear_finished_agents();
    if !reader.is_active() {
        // Without a terminal there are no keys to read, so the work runs here
        // and the steering path is simply unused.
        return Steered::alone(work(history), None);
    }

    // Cleared before the turn rather than after, so a cancel that arrived as
    // the previous turn ended cannot stop this one before it starts.
    host.cancellation.reset();
    host.drop_notice();
    host.fresh_turn_context();
    // The host's copy of the typed line is what every streamed frame draws, so
    // it starts from the reader's line rather than whatever the last turn left.
    if let Ok(mut typed) = host.typed.lock() {
        *typed = (reader.line().to_owned(), reader.column());
    }
    if let Runs::Other(what) = runs {
        *lock_value(&host.lanes.other) = Some((what, std::time::Instant::now()));
        host.draw_stream_with(reader.line(), reader.column());
    }
    let mut submitted: Vec<String> = Vec::new();
    let mut lanes: Vec<Lane> = Vec::new();

    let (requests, pending) = channel::unbounded();
    if let Ok(mut slot) = host.approvals.requests.lock() {
        *slot = Some(requests);
    }
    let (questions, pending_questions) = channel::unbounded();
    if let Ok(mut slot) = host.questions.requests.lock() {
        *slot = Some(questions);
    }

    host.arm_escape_hint(false);
    // Set when the work returns, however it returns, so a menu opened over
    // the turn closes with it.
    let finished = std::sync::atomic::AtomicBool::new(false);
    let tracked = |taken: &mut History| {
        let _finished = SetOnDrop(&finished);
        work(taken)
    };
    // An approval that arrived while the subagent menu was open, answered as
    // soon as the menu closes.
    let mut stashed: Option<ApprovalRequest> = None;
    let (result, diagnostic) = run_on_worker(history, tracked, || {
        // A cancellation raised elsewhere, such as by a signal, reaches the
        // running tool within one poll.
        if host.cancellation.is_cancelled() {
            host.turn_context_cancel();
        }
        if !gesture.is_armed() {
            host.arm_escape_hint(false);
        }
        host.keep_typed(&reader.expanded_line());
        if let Some(request) = stashed.take().or_else(|| pending.try_recv().ok()) {
            host.keep_typed_now(&reader.expanded_line());
            gesture.disarm();
            host.arm_escape_hint(false);
            let answer = collect_approval(&request, host, reader);
            let rows = host.after_answer(&request, &answer);
            if !rows.is_empty() {
                host.commit_lines(&rows);
            }
            let _ = request.answer.send(answer);
            host.draw_stream_with(reader.line(), reader.column());
            return;
        }
        if let Ok(request) = pending_questions.try_recv() {
            host.keep_typed_now(&reader.expanded_line());
            gesture.disarm();
            host.arm_escape_hint(false);
            let _asking = host.asking(&questions_line(&request.questions));
            let answer = collect_questions(&request.questions, host, reader);
            let _ = request.answer.send(answer);
            host.draw_stream_with(reader.line(), reader.column());
            return;
        }
        sync_layout(reader, host, &prompt_marker(host));
        reader.set_context(rune_term::keys::Context::Turn);
        let polled = reader.poll_key(rune_term::shell::POLL_INTERVAL);
        reader.set_context(rune_term::keys::Context::Menu);
        let polled = polled.map(|key| setup::whole_key(reader, key));
        let Some(key) = polled else {
            if host.show_asides() {
                host.draw_stream_with(reader.line(), reader.column());
            }
            host.flush_frame();
            host.tick();
            return;
        };
        host.note_line_break(reader.took_enter_for_paste());

        // A key is no correction either. What to do with it is asked after the turn.
        let sent = matches!(key, KeyAction::Submit | KeyAction::Queue);
        if let Some(words) = setup::take_pasted_key(host, reader, sent) {
            gesture.disarm();
            host.draw_notice_with(&words, "", 0);
            return;
        }
        host.keep_typed_at(key, reader);
        match key {
            KeyAction::ExternalEditor => {
                gesture.disarm();
                edit_draft(reader, host);
                host.draw_stream_with(reader.line(), reader.column());
            }
            KeyAction::Transcript => {
                gesture.disarm();
                let _ = view_transcript(reader, host);
                host.draw_stream_with(reader.line(), reader.column());
            }
            // Enter submits what has been typed as steering rather than as
            // a new turn, so a correction reaches the running turn instead
            // of queueing behind it.
            KeyAction::Submit => {
                let text = lane_text(reader);
                gesture.disarm();
                // Leaving waits for the turn, or for a command of the user's, and
                // then happens by itself: a /quit typed as an answer finishes would
                // otherwise sit in the draft until a second Enter.
                if leaves(&text.clone().into()) {
                    lock_value(&host.lanes.queued).push_back("/quit".to_owned().into());
                    lanes.push(Lane::Queue);
                    reader.clear();
                    host.draw_notice_with(&turn_quit_queued(), "", 0);
                    return;
                }
                // Nothing is there to correct where no turn runs, and a command or a
                // note of the user's own is never a correction.
                let own = matches!(
                    Input::parse(&text),
                    Input::Shell(_) | Input::LocalShell(_) | Input::Memory(_)
                );
                if own || commands.is_none() && !text.is_empty() {
                    lock_value(&host.lanes.queued).push_back(Queued::of(reader, text));
                    lanes.push(Lane::Queue);
                    reader.clear();
                    let words = match (own, commands.is_some()) {
                        (true, true) => OWN_WAITS_FOR_TURN,
                        (true, false) => OWN_WAITS,
                        (false, _) => MESSAGE_WAITS,
                    };
                    host.draw_notice_with(words, "", 0);
                    return;
                }
                // A command name runs now or waits for the turn; anything
                // else, such as a path written with a leading slash, steers.
                if let Some(context) = commands
                    && let Input::Command { name, arguments } = super::line::typed_line(text.trim())
                {
                    let custom = context
                        .commands
                        .commands
                        .iter()
                        .any(|command| command.name == name);
                    match turn_command_kind(&name, custom) {
                        TurnCommandKind::Run if name == "diff" => {
                            reader.clear();
                            let path = (!arguments.trim().is_empty()).then(|| arguments.trim());
                            match super::review::review(reader, host, path, true) {
                                Ok(()) => host.draw_stream_with(reader.line(), reader.column()),
                                Err(line) => host.draw_notice_with(&line, "", 0),
                            }
                            return;
                        }
                        TurnCommandKind::Run => {
                            reader.clear();
                            if name == "help" && !host.accessible {
                                let shown = super::commands::show_help(
                                    reader,
                                    host,
                                    context.commands,
                                    false,
                                );
                                match shown {
                                    Ok(()) => host.draw_stream_with("", 0),
                                    Err(err) => host.draw_notice_with(err.message(), "", 0),
                                }
                                return;
                            }
                            let lines = turn_command(host, context, &name, &arguments);
                            host.answers(Some(super::line::typed_command(&name, &arguments)));
                            let rows = if host.accessible {
                                lines
                            } else {
                                host.told_rows(&lines)
                            };
                            host.answers(None);
                            host.commit_lines(&rows);
                            host.draw_stream_with("", 0);
                            return;
                        }
                        TurnCommandKind::Later => {
                            host.keep_notice(&turn_command_later(&name), reader);
                            return;
                        }
                        TurnCommandKind::Steer => {}
                    }
                    if let Some(said) = turn_command_mistyped(&text, context) {
                        host.keep_notice(&said, reader);
                        return;
                    }
                }
                if let Some(words) = rune_term::commands::setting(&text) {
                    reader.clear();
                    host.commit_lines(&output_lines(words.as_bytes()));
                    host.draw_stream_with("", 0);
                    return;
                }
                let message = Queued::of(reader, text.clone());
                reader.clear();
                if text.is_empty() {
                    host.draw_stream_with("", 0);
                    return;
                }
                // A correction is words alone, so this waits for its own turn.
                let more = if message.images.is_empty() {
                    names_lines(host, &message.text).then_some(LINES_WAIT)
                } else {
                    Some(IMAGE_WAITS)
                };
                if let Some(why) = more {
                    lock_value(&host.lanes.queued).push_back(message);
                    lanes.push(Lane::Queue);
                    host.draw_notice_with(why, "", 0);
                    return;
                }
                // Held over both, so a turn that takes the message in at once
                // finds the text to print and record.
                let mut steered = lock_value(&host.lanes.steered);
                let notice = match host.steering.submit(text.clone()) {
                    Ok(()) => {
                        steered.push(text.clone());
                        lanes.push(Lane::Steer);
                        submitted.push(text);
                        String::from("it hears this with its next step")
                    }
                    Err(err) => err.message().to_owned(),
                };
                drop(steered);
                // Drawn with the emptied line, so the submitted text does
                // not stay on screen as though it were still being typed.
                host.draw_notice_with(&notice, "", 0);
            }
            // Escape over an empty draft interrupts at once. Over a typed
            // correction it keeps the text and waits for a second press, so a
            // stray Escape does not stop the work being steered.
            KeyAction::Escape => {
                if reader.line().is_empty() || gesture.record() {
                    gesture.disarm();
                    host.arm_escape_hint(false);
                    host.interrupt();
                    host.draw_notice_with("interrupting", reader.line(), reader.column());
                } else {
                    host.arm_escape_hint(true);
                    host.draw_stream_with(reader.line(), reader.column());
                }
            }
            // Control-C clears a typed correction first, keeping it for Up,
            // then interrupts. The session is left from the prompt the
            // interrupted turn returns to, so a press here never abandons a
            // turn still writing.
            KeyAction::Cancel => {
                gesture.disarm();
                if reader.line().is_empty() {
                    host.interrupt();
                    host.draw_notice("interrupting");
                } else {
                    host.save_cleared(&reader.expanded_line());
                    reader.clear();
                    host.draw_stream_with("", 0);
                }
            }
            KeyAction::Suspend => {
                gesture.disarm();
                rune_term::modes::suspend();
            }
            KeyAction::CycleReasoning => {
                gesture.disarm();
                host.cycle_reasoning();
            }
            // Tab holds the draft as a new turn that starts once this one
            // ends.
            KeyAction::Queue => {
                gesture.disarm();
                host.hint_used(crate::hints::Hint::Queue);
                let text = lane_text(reader);
                if text.is_empty() {
                    return;
                }
                lock_value(&host.lanes.queued).push_back(Queued::of(reader, text));
                lanes.push(Lane::Queue);
                reader.clear();
                host.draw_stream_with("", 0);
            }
            // The newest message still waiting comes back for editing; a
            // steering message the turn already took in is skipped.
            KeyAction::PullQueued => {
                gesture.disarm();
                // Without one of this turn it is one that waited for an earlier turn.
                while lanes.pop() == Some(Lane::Steer) {
                    if let Some(text) = host.steering.take_newest() {
                        lock_value(&host.lanes.steered).pop();
                        submitted.pop();
                        pull(reader, text.into());
                        host.draw_stream_with(reader.line(), reader.column());
                        return;
                    }
                }
                if host.pull_queued(reader) {
                    host.draw_stream_with(reader.line(), reader.column());
                }
            }
            KeyAction::TogglePlan => {
                host.toggle_plan();
                host.draw_stream_with(reader.line(), reader.column());
            }
            // The menu gives way to an approval, which is answered first,
            // and to the end of the turn.
            KeyAction::Agents => {
                gesture.disarm();
                host.arm_escape_hint(false);
                if host.footer_agents() == 0 {
                    host.draw_notice_with("no subagent is working", reader.line(), reader.column());
                    return;
                }
                choose_agent(host, reader, &mut || {
                    if stashed.is_none() {
                        stashed = pending.try_recv().ok();
                    }
                    stashed.is_some() || finished.load(std::sync::atomic::Ordering::Relaxed)
                });
                host.draw_stream_with(reader.line(), reader.column());
            }
            // The mode, effort and model change only at the idle prompt.
            KeyAction::ModeCycle | KeyAction::EffortCycle | KeyAction::ModelCycle => {}
            // Anything else is an edit, so a half-finished cancel gesture
            // is abandoned rather than left armed, and the line is redrawn
            // with the text that has been typed so far.
            _ => {
                gesture.disarm();
                // The reader's line is passed rather than read back from
                // the host, so the keystroke that just landed is drawn and
                // not the state before it.
                host.draw_stream_with(reader.line(), reader.column());
            }
        }
    });
    host.arm_escape_hint(false);
    lock_value(&host.lanes.other).take();
    if let Ok(mut slot) = host.approvals.requests.lock() {
        *slot = None;
    }
    if let Ok(mut slot) = host.questions.requests.lock() {
        *slot = None;
    }
    // Anything still queued was typed after the turn's last boundary, so the
    // turn never saw it. The queue is drained in one piece, which makes what is
    // left the newest submissions and everything before them what was applied.
    let unsent: Vec<String> = host
        .steering
        .drain(rune_agent::Boundary::Finalizing)
        .into_iter()
        .map(|message| message.text)
        .collect();
    lock_value(&host.lanes.steered).clear();
    let applied_count = submitted.len().saturating_sub(unsent.len());
    submitted.truncate(applied_count);
    let mut steered = Steered::alone(result, diagnostic);
    steered.interrupted |= host.cancellation.is_cancelled();
    steered.failed &= !steered.interrupted;
    steered.applied = submitted;
    steered.unsent = unsent;
    steered
}

/// Sets a flag when dropped.
struct SetOnDrop<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for SetOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Runs a turn on its own thread, calling `between` until it finishes.
///
/// The conversation is moved in and handed back: a turn pushes what it learned
/// into the history, and the next turn must see it. Moving it is what lets the
/// worker own it outright rather than sharing it behind a lock the loop would
/// then have to hold.
///
/// A worker that panics hands back the conversation as it stood before the
/// turn. The panic ends that exchange; losing every earlier one with it would
/// turn one defect into the loss of the session. What the worker held is not
/// used, because a turn stopped partway can hold a tool call with no result,
/// and every later request would then be refused.
/// The panic is an internal failure, with its diagnostic returned separately
/// for the closing frame.
fn run_on_worker<R, T, B>(
    history: &mut History,
    turn: T,
    mut between: B,
) -> (Result<R>, Option<String>)
where
    R: Send,
    T: FnOnce(&mut History) -> Result<R> + Send,
    B: FnMut(),
{
    let before = history.clone();
    let mut taken = std::mem::take(history);
    let (returned, result, diagnostic) = std::thread::scope(|scope| {
        let worker = scope.spawn(move || {
            rune_term::input::catch_worker_panic(|| {
                let result = turn(&mut taken);
                (taken, result)
            })
        });
        while !worker.is_finished() {
            between();
        }
        match worker.join().and_then(std::convert::identity) {
            Ok((returned, result)) => (returned, result, None),
            Err(payload) => {
                let message = payload
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| payload.downcast_ref::<&str>().copied())
                    .unwrap_or("non-text panic payload");
                (
                    before,
                    Err(RuneError::new(
                        ErrorCode::Internal,
                        "internal worker failure",
                    )),
                    Some(format!("worker panicked: {message}")),
                )
            }
        }
    });
    *history = returned;
    (result, diagnostic)
}

/// What steerable work produced beside its outcome.
pub(super) struct Steered<T> {
    /// The work's own result.
    pub(super) outcome: Result<T>,
    /// A caught worker panic, settled once through the renderer.
    pub(super) diagnostic: Option<String>,
    /// Corrections the turn took in, in the order they were typed.
    pub(super) applied: Vec<String>,
    /// Corrections typed after the turn's last boundary, which it never saw.
    pub(super) unsent: Vec<String>,
    /// Whether the user interrupted the work.
    pub(super) interrupted: bool,
    /// Whether the work ended on an error other than an interrupt.
    pub(super) failed: bool,
}

impl<T> Steered<T> {
    /// Builds the report of work that took no input while it ran.
    fn alone(outcome: Result<T>, diagnostic: Option<String>) -> Self {
        let interrupted = matches!(&outcome, Err(err) if err.code() == ErrorCode::Cancelled);
        let failed = outcome.is_err() && !interrupted;
        Self {
            outcome,
            diagnostic,
            applied: Vec::new(),
            unsent: Vec::new(),
            interrupted,
            failed,
        }
    }
}

/// A message that waits for a turn to end, with the images of its draft.
pub(super) struct Queued {
    pub(super) text: String,
    /// Each file, its size, and the label that stands for it in the text.
    pub(super) images: Vec<(std::path::PathBuf, u64, String)>,
}

impl From<String> for Queued {
    fn from(text: String) -> Self {
        Self {
            text,
            images: Vec::new(),
        }
    }
}

impl Queued {
    /// The draft as a message of this text, which has its images as labels.
    fn of(reader: &rune_term::input::KeyReader, text: String) -> Self {
        let mut images = reader.images();
        for (_, _, marker) in &mut images {
            // `[image #1: shot.png 420 KB]` is sent as `[image #1]`.
            if let Some(end) = marker.find(':') {
                marker.truncate(end);
                marker.push(']');
            }
        }
        Self { text, images }
    }

    /// A message that was taken out of the prompt, with the images its labels stand for.
    pub(super) fn with_files(text: String, files: &[std::path::PathBuf]) -> Self {
        let labels = text.match_indices("[image #").filter_map(|(at, _)| {
            let label = text.get(at..)?.split_inclusive(']').next()?;
            let number = label.strip_prefix("[image #")?.strip_suffix(']')?;
            number.parse::<u32>().ok().map(|_| label.to_owned())
        });
        let images = files
            .iter()
            .zip(labels)
            .map(|(path, label)| {
                let bytes = std::fs::metadata(path).map_or(0, |file| file.len());
                (path.clone(), bytes, label)
            })
            .collect();
        Self { text, images }
    }

    pub(super) fn files(&self) -> Vec<std::path::PathBuf> {
        self.images
            .iter()
            .map(|(path, _, _)| path.clone())
            .collect()
    }
}

/// Said when a line that is not for the model is typed while a turn runs.
const OWN_WAITS_FOR_TURN: &str = "queued: it runs when this turn has finished";

/// The same while something else runs, such as a command of the user's.
const OWN_WAITS: &str = "queued: it runs when this has ended";

/// Said when a message is typed while something else than a turn runs.
const MESSAGE_WAITS: &str = "queued: sent when this has ended";

/// Said when a message with an image is sent while a turn runs.
const IMAGE_WAITS: &str = "a message with an image is sent when this turn has finished";

/// Said when a message that names lines of a file is sent while a turn runs.
const LINES_WAIT: &str = "a message with lines of a file is sent when this turn has finished";

/// Which lane a message typed during a turn went to, newest last.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Lane {
    /// Steering for the running turn.
    Steer,
    /// A new turn after this one.
    Queue,
}

/// Returns the text a draft sends to either lane, paste chips expanded.
pub(super) fn lane_text(reader: &rune_term::input::KeyReader) -> String {
    reader.expanded_line().trim().to_owned()
}

/// Puts one message back into the prompt, after what is being typed.
fn pull(reader: &mut rune_term::input::KeyReader, message: Queued) {
    let typed = Queued::of(reader, reader.expanded_line());
    put_in_draft(reader, &[typed, message]);
}

/// Gives back messages that were not sent, with every one that waits behind them, so
/// that nothing starts by itself. Leaving happens all the same. Returns the line that
/// says where they are, if there were any.
///
/// They go into the prompt, before what stands there, when the user `asked` for it or
/// nobody is typing. Somebody who is would send them with the rest, unseen: they are
/// under Up then.
pub(super) fn give_back(
    host: &SessionHost,
    reader: &mut rune_term::input::KeyReader,
    mut unsent: Vec<Queued>,
    asked: bool,
) -> Option<String> {
    let leaving = host.is_leaving();
    {
        let mut queued = lock_value(&host.lanes.queued);
        unsent.extend(queued.drain(..).filter(|message| !leaves(message)));
        if leaving {
            queued.push_back("/quit".to_owned().into());
        }
    }
    let count = unsent.len();
    if count == 0 {
        return None;
    }
    let typing = !reader.line().is_empty();
    // An image is only ever in the prompt, and what is left at the end is taken from there.
    let images = unsent.iter().any(|message| !message.images.is_empty());
    if typing && !asked && !leaving && !images {
        host.keep_for_up(unsent.into_iter().map(|message| message.text).collect());
        return Some(format!(
            "{count} unsent message(s) kept: up brings back the last one"
        ));
    }
    unsent.push(Queued::of(reader, reader.expanded_line()));
    put_in_draft(reader, &unsent);
    Some(format!("{count} unsent message(s) returned to the draft"))
}

/// Draws the frame that closes a turn: its settled lines, then the input row.
///
/// The input row shows whatever the reader holds, because a user who typed
/// during the turn is still typing. A correction the turn ended before taking
/// was sent all the same, so it is the next message. Work that was interrupted or
/// failed returns it with every queued message, so nothing starts by itself after a turn
/// the user stopped. Only leaving, once asked for, happens all the same, and what was
/// not sent is kept for the next session then.
pub(super) fn close_turn(
    host: &SessionHost,
    sink: &mut LockedSink,
    reader: &mut rune_term::input::KeyReader,
    lines: &[String],
    activity: Option<&str>,
    unsent: &[String],
    ended_early: bool,
) -> Result<()> {
    host.drop_notice();
    host.refresh_branch();
    // Read again in the background, so `@` finds what the turn made.
    host.files.refresh_if_changed(&lock_value(&host.touched));
    let mut lines = std::borrow::Cow::Borrowed(lines);
    let returned: Vec<Queued> = unsent.iter().cloned().map(Queued::from).collect();
    if ended_early {
        // Of one that leaves it is said once it ends.
        let leaving = host.is_leaving();
        let said = give_back(host, reader, returned, host.cancellation.is_cancelled());
        if let Some(said) = said.filter(|_| !leaving) {
            lines
                .to_mut()
                .extend(host.entry_rows(&[Entry::notice(said)]));
        }
    } else {
        let mut queued = lock_value(&host.lanes.queued);
        for message in returned.into_iter().rev() {
            queued.push_front(message);
        }
    }
    let marker = &prompt_marker(host);
    sync_layout(reader, host, marker);
    let (prompt_rows, caret) = draft_rows(
        marker,
        reader.line(),
        reader.column(),
        usize::from(host.width()),
    );
    if let Ok(mut typed) = host.typed.lock() {
        *typed = (reader.line().to_owned(), reader.column());
    }
    if let Some(recorder) = &host.recorder
        && let Some(warning) = recorder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take_metadata_warning()
    {
        let entry = Entry::warning(warning.to_string());
        host.transcript
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(entry.clone());
        lines.to_mut().extend(host.entry_rows(&[entry]));
    }
    let painted = host.paint(&lines, activity, &prompt_rows, &[], caret)?;
    if !painted.is_empty() {
        sink.write_all(&painted)?;
        sink.flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use rune_agent::turn::{Event, Host};
    use rune_term::footer::UiState;

    use super::*;
    use crate::session::screen::LiveSink;
    use crate::session::test_support::{SharedSink, plain_rows, test_host};
    use crate::session::turn_report::report_failed_turn;

    #[test]
    fn caught_worker_panic_renders_one_diagnostic_without_duplicate_status_rows() {
        // A subprocess makes writes from the default panic hook observable,
        // rather than letting the test harness capture and hide the defect.
        if std::env::var_os("RUNE_R059_PANIC_CHILD").is_none() {
            let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
                .args([
                    "--exact",
                    "session::turns::tests::caught_worker_panic_renders_one_diagnostic_without_duplicate_status_rows",
                    "--nocapture",
                ])
                .env("RUNE_R059_PANIC_CHILD", "1")
                .output()
                .expect("panic fixture subprocess");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{stdout}\n{stderr}");
            assert!(stderr.is_empty(), "panic bypassed the renderer: {stderr}");
            assert!(!stdout.contains("panicked at"), "{stdout}");
            assert!(
                !stdout.contains('\u{1b}'),
                "terminal writes bypassed the sink: {stdout}"
            );
            let capture = stdout
                .lines()
                // With one test thread the test's own name begins the line.
                .find_map(|line| line.split_once("R059_CAPTURE:"))
                .map(|(_, capture)| capture)
                .expect("renderer capture");
            let bytes: Vec<u8> = serde_json::from_str(capture).expect("frame bytes");
            let mut grid = rune_term::Grid::new(80, 24).expect("grid");
            grid.feed(&bytes).expect("replay");
            let screen = grid.text();
            assert_eq!(
                screen.matches("worker panicked: R059_FIXTURE").count(),
                1,
                "{screen}"
            );
            assert_eq!(screen.matches("/ commands").count(), 1, "{screen}");
            assert_eq!(screen.matches("auto · test").count(), 1, "{screen}");
            assert_eq!(screen.matches("draft after panic").count(), 1, "{screen}");
            assert!(screen.contains("partial before panic"), "{screen}");
            assert!(screen.contains("next turn answer"), "{screen}");
            return;
        }

        let bytes = Arc::new(Mutex::new(Vec::new()));
        let out: LiveSink = Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes))));
        let host = test_host();
        *host.screen.live_out.lock().expect("output") = Some(Arc::clone(&out));
        let mut reader = rune_term::input::KeyReader::new();
        reader.replace("draft after panic");
        host.draw_stream_with(reader.line(), reader.column());
        let mut history = History::new();
        history.push_user("panic fixture");
        let (result, diagnostic) = run_on_worker::<turn::TurnOutcome, _, _>(
            &mut history,
            |_| {
                host.emit(Event::TextDelta {
                    delta: "partial before panic".to_owned(),
                });
                // Bounded, debug-only fixture also checks terminal sanitization.
                std::panic::panic_any(String::from("R059_FIXTURE\u{1b}[2J"));
            },
            || std::thread::sleep(std::time::Duration::from_millis(1)),
        );
        let lines = report_failed_turn(
            &result.expect_err("caught panic"),
            &host,
            diagnostic.as_deref(),
            "test",
        );
        host.clear_events();
        host.clear_streaming();
        let mut sink = LockedSink { stream: out };
        close_turn(&host, &mut sink, &mut reader, &lines, None, &[], false).expect("closed");
        // A subsequent worker and frame must still be usable, and redraws must
        // not settle the diagnostic a second time.
        let (_, diagnostic) = run_on_worker::<turn::TurnOutcome, _, _>(
            &mut history,
            |_| Err(rune_agent::steering::cancelled_error()),
            || {},
        );
        assert!(diagnostic.is_none());
        host.draw_stream_with(reader.line(), reader.column());
        close_turn(
            &host,
            &mut sink,
            &mut reader,
            &["next turn answer".to_owned()],
            None,
            &[],
            false,
        )
        .expect("next turn closed");
        println!(
            "R059_CAPTURE:{}",
            serde_json::to_string(&*bytes.lock().expect("bytes")).expect("json")
        );
    }

    #[test]
    fn a_caught_worker_panic_reports_an_internal_failure() {
        let host = test_host();
        let mut history = History::new();
        history.push_user("panic fixture");
        let (result, diagnostic) = run_on_worker::<turn::TurnOutcome, _, _>(
            &mut history,
            |_| {
                host.emit(Event::TextDelta {
                    delta: "partial before panic".to_owned(),
                });
                panic!("R060_FIXTURE");
            },
            || std::thread::sleep(std::time::Duration::from_millis(1)),
        );

        let error = result.expect_err("caught worker panic");
        assert_eq!(error.code(), ErrorCode::Internal);
        let lines = report_failed_turn(&error, &host, diagnostic.as_deref(), "test").join("\n");
        assert!(lines.contains("error: internal worker failure"), "{lines}");
        assert!(lines.contains("partial before panic"), "{lines}");
        assert_eq!(
            lines.matches("worker panicked: R060_FIXTURE").count(),
            1,
            "{lines}"
        );
        assert!(!lines.contains("interrupted"), "{lines}");
    }

    #[test]
    fn a_turn_that_panics_keeps_the_conversation_it_started_with() {
        // A panic inside a turn ends that exchange and nothing more: falling
        // back to an empty history would throw away every earlier turn.
        let mut history = History::new();
        history.push_user("first question");
        history.push_assistant(vec![rune_net::message::ContentPart::Text {
            text: "first answer".to_owned(),
        }]);
        history.push_user("second question");

        let (result, diagnostic) = run_on_worker::<turn::TurnOutcome, _, _>(
            &mut history,
            |taken| {
                // Stopped partway: an assistant turn holding a call with no
                // result, which every later request would be refused for.
                taken.push_assistant(vec![rune_net::message::ContentPart::ToolCall {
                    id: rune_core::id::ToolCallId::new("call-1").expect("id"),
                    name: "read_file".to_owned(),
                    arguments: "{}".to_owned(),
                }]);
                panic!("the turn failed");
            },
            || std::thread::sleep(std::time::Duration::from_millis(1)),
        );

        assert_eq!(
            result.err().map(|err| err.code()),
            Some(ErrorCode::Internal)
        );
        assert_eq!(
            diagnostic.as_deref(),
            Some("worker panicked: the turn failed")
        );
        assert_eq!(history.len(), 3, "the conversation was not kept");
        assert_eq!(history.turns()[0].text(), "first question");
        assert_eq!(history.turns()[2].text(), "second question");
        history
            .validate()
            .expect("the kept conversation can still be sent");
    }

    #[test]
    fn a_finished_turn_hands_back_what_it_added() {
        let mut history = History::new();
        history.push_user("question");
        let (result, diagnostic) = run_on_worker::<turn::TurnOutcome, _, _>(
            &mut history,
            |taken| {
                taken.push_assistant(vec![rune_net::message::ContentPart::Text {
                    text: "answer".to_owned(),
                }]);
                Err(rune_agent::steering::cancelled_error())
            },
            || {},
        );
        assert_eq!(
            result.expect_err("cancelled turn").code(),
            ErrorCode::Cancelled
        );
        assert!(diagnostic.is_none());
        assert_eq!(history.len(), 2);
        assert_eq!(history.turns()[1].text(), "answer");
    }

    #[test]
    fn a_cancelled_turn_keeps_what_streamed_and_says_it_was_interrupted() {
        // The reader watched the partial answer arrive, so a transcript that
        // dropped it would disagree with the screen they just saw.
        let host = test_host();
        if let Ok(mut streaming) = host.stream.text.lock() {
            streaming.answer.push_str("half an answer");
        }
        let lines = report_failed_turn(
            &rune_agent::steering::cancelled_error(),
            &host,
            None,
            "test",
        )
        .join("\n");
        assert!(lines.contains("half an answer"), "{lines}");
        assert!(lines.contains("  interrupted"), "{lines}");
        assert!(
            !lines.contains("failed"),
            "a cancel is not a failure: {lines}"
        );
    }

    /// Input that has ended, counting how often it is asked.
    struct EndedInput(usize);

    impl InputSource for EndedInput {
        fn next_line(&mut self) -> Result<Option<String>> {
            Ok(None)
        }

        fn poll_line(&mut self, _timeout: std::time::Duration) -> Result<rune_term::shell::Polled> {
            self.0 = self.0.saturating_add(1);
            Ok(rune_term::shell::Polled::End)
        }
    }

    #[test]
    fn a_turn_without_input_does_not_keep_asking_for_it() {
        let host = test_host();
        let mut input = EndedInput(0);
        let started = std::time::Instant::now();
        let steered = run_accessible(&mut History::new(), &host, &mut input, |_| {
            std::thread::sleep(std::time::Duration::from_millis(200));
            Ok(())
        });
        steered.outcome.expect("the work ended");
        let most = started
            .elapsed()
            .as_millis()
            .checked_div(rune_term::shell::POLL_INTERVAL.as_millis())
            .and_then(|polls| usize::try_from(polls).ok())
            .expect("a count");
        assert!(input.0 <= most.saturating_add(1), "{} of {most}", input.0);
    }

    #[test]
    fn lane_rows_cap_at_three_with_a_remainder() {
        let host = test_host();
        assert!(host.lane_rows(100).is_empty());
        lock_value(&host.lanes.steered).push("a".to_owned());
        lock_value(&host.lanes.queued).extend(["b", "c", "d"].map(|text| text.to_owned().into()));
        assert_eq!(
            plain_rows(&host.lane_rows(100)),
            ["steering: a", "queued 1: b", "queued 2: c", "and 1 more"]
        );
    }

    #[test]
    fn lane_rows_cut_at_sixty_characters() {
        let mut host = test_host();
        lock_value(&host.lanes.queued)
            .extend(["x".repeat(70), "one\ntwo".to_owned()].map(Into::into));
        let long = format!("queued 1: {}\u{2026}", "x".repeat(60));
        assert_eq!(
            plain_rows(&host.lane_rows(100)),
            [long, "queued 2: one two".to_owned()]
        );
        host.ascii = true;
        let rows = plain_rows(&host.lane_rows(100));
        assert_eq!(rows[0], format!("queued 1: {}...", "x".repeat(60)));
        assert_eq!(
            plain_rows(&host.lane_rows(12)),
            ["queued 1: xx", "queued 2: on"]
        );
    }

    #[test]
    fn the_running_hints_offer_alt_up_only_while_something_waits() {
        let host = test_host();
        let hints = transcript::sanitize(&host.status_line_in(200, Some(UiState::Running)));
        assert!(
            hints.contains("enter tell it now   tab send later"),
            "{hints}"
        );
        assert!(!hints.contains("alt-up edit queued"), "{hints}");
        lock_value(&host.lanes.queued).push_back("later".to_owned().into());
        let hints = transcript::sanitize(&host.status_line_in(200, Some(UiState::Running)));
        assert!(
            hints.contains("tab send later   alt-up edit queued"),
            "{hints}"
        );
        assert!(hints.contains("queued 1"), "{hints}");
    }

    #[test]
    fn an_interrupted_turn_returns_steering_and_the_queue_to_the_draft() {
        let host = test_host();
        lock_value(&host.lanes.queued).extend(["x", "y"].map(|text| text.to_owned().into()));
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let mut sink = LockedSink {
            stream: Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes)))),
        };
        let mut reader = rune_term::input::KeyReader::line_mode();
        reader.replace("typing");
        host.cancellation.cancel();
        close_turn(
            &host,
            &mut sink,
            &mut reader,
            &[],
            None,
            &["steer".to_owned()],
            true,
        )
        .expect("closed");
        assert_eq!(reader.line(), "steer\n\nx\n\ny\n\ntyping");
        assert!(lock_value(&host.lanes.queued).is_empty());
        let shown = String::from_utf8_lossy(&bytes.lock().expect("bytes")).into_owned();
        assert!(
            shown.contains("3 unsent message(s) returned to the draft"),
            "{shown:?}"
        );
    }

    /// `/quit` stood in the prompt after a turn that failed, and the session stayed open.
    #[test]
    fn leaving_that_was_asked_for_outlasts_a_turn_that_failed() {
        for asked in ["/quit", "/exit", " exit ", ":q"] {
            let host = test_host();
            lock_value(&host.lanes.queued)
                .extend(["later", asked].map(|text| text.to_owned().into()));
            assert!(host.is_leaving());
            let mut sink = LockedSink {
                stream: Arc::new(Mutex::new(SharedSink(Arc::default()))),
            };
            let mut reader = rune_term::input::KeyReader::line_mode();
            close_turn(&host, &mut sink, &mut reader, &[], None, &[], true).expect("closed");
            assert_eq!(reader.line(), "later", "{asked}");
            let next = lock_value(&host.lanes.queued).pop_front().expect("a wish");
            assert_eq!(next.text, "/quit");
            assert!(lock_value(&host.lanes.queued).is_empty());
        }
    }

    #[test]
    fn a_queued_image_is_attached_again_when_its_message_returns_to_the_draft() {
        let host = test_host();
        let mut reader = rune_term::input::KeyReader::line_mode();
        let queue = |reader: &mut rune_term::input::KeyReader, name: &str| {
            reader.type_ahead("look at");
            reader.attach_image(name.into(), 2048);
            reader.type_ahead(" closely");
            let message = Queued::of(reader, lane_text(reader));
            assert_eq!(message.text, "look at [image #1] closely");
            assert_eq!(message.files(), [std::path::PathBuf::from(name)]);
            lock_value(&host.lanes.queued).push_back(message);
            reader.clear();
        };
        queue(&mut reader, "one.png");
        queue(&mut reader, "two.png");
        reader.type_ahead("typing");
        let mut sink = LockedSink {
            stream: Arc::new(Mutex::new(SharedSink(Arc::default()))),
        };
        close_turn(&host, &mut sink, &mut reader, &[], None, &[], true).expect("closed");
        assert_eq!(
            reader.expanded_line(),
            "look at [image #1] closely\n\nlook at [image #2] closely\n\ntyping"
        );
        let files: Vec<_> = reader.images().into_iter().map(|image| image.0).collect();
        assert_eq!(files, ["one.png", "two.png"].map(std::path::PathBuf::from));
        // Also one that had left the prompt already.
        let message = Queued::with_files(reader.expanded_line(), &files);
        reader.clear();
        give_back(&host, &mut reader, vec![message], true);
        let again: Vec<_> = reader.images().into_iter().map(|image| image.0).collect();
        assert_eq!(again, files, "{}", reader.line());
    }

    #[test]
    fn a_correction_that_came_too_late_is_the_next_message() {
        let host = test_host();
        lock_value(&host.lanes.queued).push_back("next".to_owned().into());
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let mut sink = LockedSink {
            stream: Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes)))),
        };
        let mut reader = rune_term::input::KeyReader::line_mode();
        // In the prompt it would grow together with what is being typed there.
        reader.replace("typing");
        close_turn(
            &host,
            &mut sink,
            &mut reader,
            &[],
            None,
            &["one".to_owned(), "two".to_owned()],
            false,
        )
        .expect("closed");
        assert_eq!(reader.line(), "typing");
        let queued = lock_value(&host.lanes.queued);
        let texts: Vec<&str> = queued.iter().map(|message| message.text.as_str()).collect();
        assert_eq!(texts, ["one", "two", "next"]);
    }

    /// A turn that fails by itself ends in the middle of a sentence.
    #[test]
    fn a_failed_turn_leaves_what_is_being_typed_alone() {
        let host = test_host();
        lock_value(&host.lanes.queued).push_back("next".to_owned().into());
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let mut sink = LockedSink {
            stream: Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes)))),
        };
        let mut reader = rune_term::input::KeyReader::line_mode();
        reader.replace("typing");
        let unsent = ["late".to_owned()];
        close_turn(&host, &mut sink, &mut reader, &[], None, &unsent, true).expect("closed");
        assert_eq!(reader.line(), "typing");
        assert!(lock_value(&host.lanes.queued).is_empty());
        let shown = String::from_utf8_lossy(&bytes.lock().expect("bytes")).into_owned();
        let said = "2 unsent message(s) kept: up brings back the last one";
        assert!(shown.contains(said), "{shown:?}");
        assert_eq!(host.recall_list(&[]), ["late", "next"]);
    }

    #[test]
    fn interrupt_reaches_the_tool_context() {
        let host = test_host();
        let context = Host::context(&host);
        assert!(!context.is_cancelled());
        host.interrupt();
        assert!(host.cancellation.is_cancelled());
        assert!(
            context.is_cancelled(),
            "the running tool sees the interrupt"
        );
        host.cancellation.reset();
        host.fresh_turn_context();
        assert!(
            !Host::context(&host).is_cancelled(),
            "the next turn starts with a flag of its own"
        );
        assert!(context.is_cancelled());
    }
}

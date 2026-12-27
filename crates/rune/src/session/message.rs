//! A message to the model: what is sent with it, the turn it starts, and what
//! is kept and said when that turn has ended.

use std::io::Write as _;
use std::sync::Arc;

use rune_agent::turn::{self, Event, Host, PLAN_MODE_NOTE, StopReason};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_term::theme::Slot;
use rune_term::transcript::{self, Entry};

use super::commands::{Step, TurnCommands, report};
use super::doing::Doing;
use super::line::{Conversation, Keys};
use super::mentions::names_a_file_without_a_mention;
use super::models::TurnModel;
use super::plan_block::plan_progress;
use super::rewind::REWIND_HINT_TURNS;
use super::saved::CONTINUING_TURN;
use super::screen::{LockedSink, RowKind};
use super::text::error_note;
use super::turn_report::{
    Recovery, report_failed_turn, report_turn, retain_partial_answer, summary_segments,
    summary_separator,
};
use super::turns::{
    Queued, TRANSCRIPT_HINT_CALLS, close_turn, give_back, run_turn_accessible, run_turn_steerable,
};
use super::{SessionHost, go_on, hooks, lock_value};
use crate::session_log;

/// Said when the user did not wait for what the hooks say to a message.
const STOPPED_HOOK: &str =
    "the user_prompt hook was stopped, so nothing was sent; enter sends what is in the prompt";

/// Gives back a message that cannot be sent and says why, and where it is when something
/// else is being typed.
fn not_sent(
    host: &SessionHost,
    reader: &mut rune_term::input::KeyReader,
    message: Queued,
    err: &RuneError,
) -> String {
    let alone = reader.line().is_empty();
    let mut said = error_note(err);
    let place = give_back(host, reader, vec![message], alone);
    if let Some(place) = place.filter(|_| !alone) {
        said.push('\n');
        said.push_str(&place);
    }
    said
}

/// A turn that has ended, whatever came of it.
struct Ran {
    number: u64,
    /// What it cost, as far as that is known.
    cost: rune_net::cost::Cost,
    /// Whether its message named a file without `@`.
    names_a_file: bool,
    /// What a thread that failed left to say.
    diagnostic: Option<String>,
    /// What was typed meanwhile and never sent.
    unsent: Vec<String>,
    /// Whether it was interrupted or failed.
    stopped: bool,
}

impl Conversation<'_> {
    /// Sends a message, or goes on with a turn that stopped, and runs the turn.
    pub(super) fn message(
        &mut self,
        text: String,
        sink: &mut LockedSink,
        keys: &mut Keys<'_>,
    ) -> Result<Step> {
        let (host, config, recorder) = (self.host, self.config, self.recorder);
        host.plan_block
            .finished
            .store(false, std::sync::atomic::Ordering::Relaxed);
        // A command's own model is for this message alone, and one of the provider
        // the session is on.
        let of_command = lock_value(&host.pending_model).clone();
        if of_command.is_some() && host.planning.load(std::sync::atomic::Ordering::Relaxed) {
            self.drop_model_of_command(sink)?;
        } else if let Some(mut to) =
            self.model_for_mode(keys.reader.is_active() || keys.lines.is_some(), sink)?
        {
            to.with_command_model(of_command);
            return Ok(Step::MoveFirst { to, text });
        }
        if let Err(err) = lock_value(recorder).takes_more() {
            let images = std::mem::take(&mut *lock_value(&host.drafts.pending_images));
            let message = Queued::with_files(text, &images);
            let said = not_sent(host, keys.reader, message, &err);
            return report(host, sink, &said);
        }
        // Enter on an empty draft after a resume continues the turn
        // that stopped; any message sent instead withdraws the offer.
        let offered = lock_value(&host.continue_offer).take();
        let continuing = offered.filter(|_| text.trim().is_empty());
        let retry_text = text.clone();
        let names_a_file = names_a_file_without_a_mention(&text);
        // Images are read before anything is sent, so a bad file
        // keeps the draft and sends nothing.
        let image_files = std::mem::take(&mut *lock_value(&host.drafts.pending_images));
        let attached = if image_files.is_empty() {
            None
        } else {
            let count = u64::try_from(image_files.len()).unwrap_or(u64::MAX);
            let first = host
                .next_image
                .fetch_add(count, std::sync::atomic::Ordering::Relaxed);
            match crate::attachments::Attachments::read_from(&image_files, first) {
                Ok(attached) => Some(attached),
                Err(err) => {
                    let message = Queued::with_files(text, &image_files);
                    let said = not_sent(host, keys.reader, message, &err);
                    return report(host, sink, &said);
                }
            }
        };
        host.note_choice(true)?;
        // Held until the end, so every way the turn ends puts the
        // session model back.
        let pending = lock_value(&host.pending_model).take();
        let _turn_model = pending.map(|model| TurnModel::apply(host, &model));
        if let Some(stop) = continuing {
            self.go_on(stop, sink)?;
        } else if let Some(step) =
            self.compose(text, attached.as_ref(), &image_files, sink, keys)?
        {
            return Ok(step);
        }
        // The turn runs on its own thread so this one keeps reading
        // keys. A turn that ran inline made the keyboard dead for as
        // long as the model took, which is the difference between
        // correcting a long turn and waiting it out.
        host.transcript_history_len
            .store(self.history.len(), std::sync::atomic::Ordering::Relaxed);
        host.asides.forget();
        let turn_number = {
            let mut recorder = recorder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            recorder.begin_turn()?;
            recorder.current_turn()
        };
        host.had_turn
            .store(true, std::sync::atomic::Ordering::Relaxed);
        host.absorb_helper_usage();
        let before = host.spend();
        let totals = lock_value(&host.costs.totals).clone();
        lock_value(&host.costs.spending).turn_begins(turn_number, totals);
        if let Some(checkpoints) = &host.undo.checkpoints {
            checkpoints.turn_started(turn_number);
        }
        host.show_checkpoint_notices();
        host.show_hook_notices();
        if let Some(note) = host.new_limit_note() {
            host.checkpoint_notice(note);
        }
        let steered = if let Some(input) = keys.lines.as_deref_mut() {
            run_turn_accessible(self.history, host, input)
        } else {
            let turn_commands = TurnCommands {
                commands: self.commands,
                provider: &self.provider_name,
                endpoint: &self.endpoint_url,
                workspace: &config.workspace,
                paths: &config.paths,
            };
            run_turn_steerable(
                self.history,
                host,
                keys.reader,
                keys.gesture,
                &turn_commands,
            )
        };
        host.absorb_helper_usage();
        // What was agreed held for this turn.
        host.limit.withdraw();
        recorder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .check_journal()?;
        // A correction the turn took in is part of the conversation the
        // model saw, so a resumed session must see it too. Those
        // written as they were applied are not written again.
        {
            let recorder = recorder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for correction in steered.applied.iter().skip(recorder.corrections_written()) {
                recorder.user_message(correction)?;
            }
        }
        let ran = Ran {
            number: turn_number,
            cost: host.settle_turn(before),
            names_a_file,
            diagnostic: steered.diagnostic,
            unsent: steered.unsent,
            stopped: steered.interrupted || steered.failed,
        };
        // A provider that declines ends its answer like any other, and
        // nothing was done: the exchange failed, for a reason to name.
        let refusal = lock_value(&host.refusal).take();
        let settled = steered
            .outcome
            .and_then(|outcome| match outcome.stop_reason {
                StopReason::Refused | StopReason::ContentFilter => {
                    Err(rune_net::error::refusal(refusal.as_deref()))
                }
                _ => Ok(outcome),
            });
        match settled {
            Ok(outcome) => {
                lock_value(&host.last_failed).take();
                if let Some(model) = host.setup.proven(&host.model_name()) {
                    // It was said when it was chosen that this follows.
                    let _ = super::model_picker::keep_model(self.config, &model);
                }
                self.finished(&outcome, &ran, sink, keys)
            }
            // A cancelled or failed turn ends that exchange, not the
            // session. Cancelling is something the keyboard offers while
            // a turn runs, so ending the session for it would make the
            // gesture indistinguishable from quitting. A pipe keeps the
            // failure, because a script reads it from the exit status.
            Err(err) => self.failed(err, &ran, retry_text, sink, keys),
        }
    }

    /// Goes on with a turn that stopped part way, without a new message.
    fn go_on(
        &mut self,
        stop: crate::continue_turn::StopPoint,
        sink: &mut LockedSink,
    ) -> Result<()> {
        let (host, recorder) = (self.host, self.recorder);
        let notice = if let Some(until) = host.limit.agreed() {
            Entry::notice(format!("going on at {}", crate::when::clock(until)))
        } else if stop == crate::continue_turn::StopPoint::Refused {
            let model = host.model_name();
            Entry::notice(format!("sending the same message to {model}"))
        } else {
            Entry::notice(CONTINUING_TURN)
        };
        let echo = host.entry_rows(std::slice::from_ref(&notice));
        let (prompt_row, caret) = host.idle_prompt();
        let painted = host.paint(&echo, None, &prompt_row, &[], caret)?;
        sink.write_all(&painted)?;
        sink.flush()?;
        host.transcript
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(notice);
        // The turn goes on with what the user asked when it began.
        let asked = lock_value(recorder).asked();
        host.review.begin_turn(asked.as_deref().unwrap_or_default());
        crate::continue_turn::begin(self.history, host, stop);
        Ok(())
    }

    /// Adds the message to the conversation with everything that goes along
    /// with it. Returns what is left to do when it is not to be sent.
    fn compose(
        &mut self,
        text: String,
        attached: Option<&crate::attachments::Attachments>,
        image_files: &[std::path::PathBuf],
        sink: &mut LockedSink,
        keys: &mut Keys<'_>,
    ) -> Result<Option<Step>> {
        let (host, config, recorder) = (self.host, self.config, self.recorder);
        // The submitted line is committed to the flow before the turn
        // runs, so what the user typed stays on screen once the reply
        // replaces the region it was typed in.
        let shown = lock_value(&host.drafts.echo_as)
            .take()
            .unwrap_or_else(|| text.clone());
        let echo = host.echo_rows(&shown);
        // `/init` is typed, and the prompt it sends is Rune's.
        let command = (shown != text).then_some(shown);
        // The typed line is committed and an empty input row is drawn
        // under it, so the caret has its own row from the moment the
        // line is submitted rather than only once streaming starts.
        let (prompt_row, caret) = host.idle_prompt();
        let painted = host.paint(&echo, None, &prompt_row, &[], caret)?;
        sink.write_all(&painted)?;
        sink.flush()?;
        host.hint_shown
            .store(false, std::sync::atomic::Ordering::Relaxed);

        // Recorded before the turn runs, so a prompt that is interrupted
        // or blocked is still recallable.
        if let Some(history) = self.history_file.as_mut() {
            let entry = crate::prompt_history::Entry::new(text.clone()).located(
                &config.workspace,
                recorder
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .id()
                    .as_str(),
            );
            let _ = history.record(entry);
        }
        let mut typed = text.clone();
        let (text, hook_context) =
            match hooks::ask_about_prompt(host, keys.reader, &sink.stream, &text)? {
                Some(crate::hooks::PromptOutcome::Send(context)) => (text, context),
                Some(crate::hooks::PromptOutcome::Rewritten {
                    prompt,
                    by,
                    context,
                }) => {
                    // The model is sent the hook's text, so the user is
                    // told it differs from what they typed.
                    host.checkpoint_notice(format!("hook {by} rewrote the prompt"));
                    typed = turn::words_left(&typed, &text, &prompt);
                    (prompt, context)
                }
                Some(crate::hooks::PromptOutcome::Blocked { hook, reason }) => {
                    let mut said = format!("prompt blocked by hook {hook}: {reason}");
                    if keys.reader.is_active() {
                        said.push_str("\nup brings it back");
                    }
                    return report(host, sink, &said).map(Some);
                }
                // What waits behind it is not sent without it either.
                None => {
                    let message = Queued::with_files(command.unwrap_or(text), image_files);
                    give_back(host, keys.reader, vec![message], true);
                    return report(host, sink, STOPPED_HOOK).map(Some);
                }
            };
        if *self.is_first_prompt {
            recorder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .set_title(&session_log::derive_title(&text))?;
            *self.is_first_prompt = false;
        }
        // What a hook, the harness or `!` output adds below is not
        // the user's, so a reviewer is told only this.
        host.review.begin_turn(&typed);
        // Changes since the last request ride on this message, so
        // the prefix the provider has cached stays as it was.
        host.watch_before_prompt();
        let updates = host.take_updates();
        recorder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .user_message(&text)?;
        lock_value(&host.drafts.sending).take();
        if command.is_some() || typed != text {
            lock_value(recorder).typed(command.as_deref().unwrap_or(&typed))?;
        }
        // The notes are journaled apart from the user's words, so a
        // resumed session rebuilds this exact message.
        let at = u64::try_from(self.history.len()).unwrap_or(u64::MAX);
        let mut composed = text.clone();
        if let Some(context) = hook_context {
            composed = format!("{composed}\n\n{context}");
            host.journal(&turn::JournalEntry::Note {
                at,
                placement: turn::NotePlacement::PromptSuffix,
                text: context,
            });
        }
        if let Some(shell) = host.take_user_shell() {
            composed = format!("{shell}\n\n{composed}");
            host.journal(&turn::JournalEntry::Note {
                at,
                placement: turn::NotePlacement::PromptPrefix,
                text: shell,
            });
        }
        if !updates.is_empty() {
            let update = turn::context_update(&updates);
            composed = format!("{composed}\n\n{update}");
            host.journal(&turn::JournalEntry::Note {
                at,
                placement: turn::NotePlacement::PromptSuffix,
                text: update,
            });
        }
        if host.planning.load(std::sync::atomic::Ordering::Relaxed) {
            composed = format!("{PLAN_MODE_NOTE}\n\n{composed}");
            host.journal(&turn::JournalEntry::Note {
                at,
                placement: turn::NotePlacement::PromptPrefix,
                text: PLAN_MODE_NOTE.to_owned(),
            });
        }
        match attached {
            Some(attached) => {
                lock_value(&host.images).extend(
                    attached
                        .data()
                        .iter()
                        .map(|(id, data)| (*id, Arc::clone(data))),
                );
                let mut parts = vec![rune_net::message::ContentPart::Text { text: composed }];
                parts.extend(attached.parts());
                self.history.push_user_parts(parts);
            }
            None => {
                self.history.push_user(composed);
            }
        }
        host.transcript
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(Entry::user(text));
        Ok(None)
    }

    /// Keeps and says what is left of a turn that did not finish, and what can
    /// be done about it.
    fn failed(
        &mut self,
        err: RuneError,
        ran: &Ran,
        retry_text: String,
        sink: &mut LockedSink,
        keys: &mut Keys<'_>,
    ) -> Result<Step> {
        let (host, recorder) = (self.host, self.recorder);
        let partial = host.partial_answer();
        // Save before clearing the live answer or reporting
        // the boundary, just as for a completed exchange.
        if err.code() == ErrorCode::Cancelled {
            recorder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .cancelled_turn(&partial)?;
        } else {
            recorder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .failed_turn(&partial, &err)?;
            host.notify("turn_failed", &format!("turn failed: {}", err.message()));
        }
        let mut missed = Vec::new();
        if let Some(checkpoints) = &host.undo.checkpoints {
            missed = checkpoints.turn_finished(ran.number, lock_value(&host.undo.own).take());
        }
        let history_start = host
            .transcript_history_len
            .load(std::sync::atomic::Ordering::Relaxed)
            .min(self.history.len());
        let limited = rune_net::error::is_limit(&err);
        let resets = host.limit.resets_at(&err);
        // Stopping the wait for a limit leaves the request where it was too.
        let stopped_waiting = host
            .limit_wait_stopped
            .swap(false, std::sync::atomic::Ordering::Relaxed);
        let refused = limited || stopped_waiting || rune_net::error::is_refusal(&err);
        if refused {
            // What a refused request began to answer is no part of
            // the conversation, so the same request can go out again.
            while self.history.len() > history_start
                && self
                    .history
                    .turns()
                    .last()
                    .is_some_and(|turn| turn.role == rune_net::message::Role::Assistant)
            {
                self.history
                    .truncate_to(self.history.len().saturating_sub(1));
            }
        } else {
            retain_partial_answer(self.history, history_start, &partial);
        }
        host.capture_history(self.history);
        {
            let mut transcript = host
                .transcript
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(diagnostic) = &ran.diagnostic {
                transcript.push(Entry::notice(diagnostic));
            }
            // In the words of the conversation.
            transcript.push(Entry::notice(if err.code() == ErrorCode::Cancelled {
                "interrupted"
            } else {
                err.message()
            }));
        }
        if !keys.reader.is_active() && !host.accessible {
            return Err(err);
        }
        host.set_progress(2);
        let (doing, how) = if err.code() == ErrorCode::Cancelled {
            (Doing::Idle, "finished")
        } else {
            (Doing::Failed, "failed")
        };
        host.set_doing(doing);
        host.notify_turn_end(keys.reader.focus(), host.turn_elapsed(), how);
        let mut lines =
            report_failed_turn(&err, host, ran.diagnostic.as_deref(), &self.provider_name);
        if let Some(said) = crate::checkpoint::not_covered(&missed) {
            lines.extend(host.entry_rows(&[Entry::warning(said)]));
        }
        if stopped_waiting {
            let others = host.other_providers();
            lines.extend(host.entry_rows(&[Entry::notice(go_on::limit_row(
                &self.provider_name,
                &others,
            ))]));
        }
        let recovery = if err.code() == ErrorCode::Cancelled {
            Recovery::None
        } else {
            go_on::recovery_here(host, &err, &self.provider_name)
        };
        // Another model of the same provider has the same limit.
        let elsewhere = match &recovery {
            Recovery::Limit { others, .. } => !others.is_empty(),
            _ => false,
        };
        // A continued turn has no message to send again;
        // what it did is saved, so a resume can continue it.
        *lock_value(&host.last_failed) = (!retry_text.is_empty()).then_some((retry_text, recovery));
        host.clear_events();
        host.clear_streaming();
        host.clear_provider_retry();
        close_turn(host, sink, keys.reader, &lines, None, &ran.unsent, true)?;
        // Nothing is offered to somebody who has left.
        if refused && !host.is_leaving() {
            *lock_value(&host.continue_offer) = Some(crate::continue_turn::StopPoint::Refused);
            if elsewhere || resets.is_some() || !(limited || stopped_waiting) {
                return Ok(Step::AnotherModel { elsewhere, resets });
            }
        }
        Ok(Step::Continue)
    }

    /// Records a finished turn and prints it.
    fn finished(
        &mut self,
        outcome: &turn::TurnOutcome,
        ran: &Ran,
        sink: &mut LockedSink,
        keys: &mut Keys<'_>,
    ) -> Result<Step> {
        let (host, recorder) = (self.host, self.recorder);
        // The turn is recorded before it is reported, so a session that
        // dies while rendering still has its exchange on disk.
        recorder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .turn(outcome)?;
        host.notify("turn_finished", "turn finished");
        let mut missed = Vec::new();
        if let Some(checkpoints) = &host.undo.checkpoints {
            missed = checkpoints.turn_finished(ran.number, lock_value(&host.undo.own).take());
        }
        let not_covered = crate::checkpoint::not_covered(&missed);
        host.capture_history(self.history);
        host.record_context_usage(self.history, &outcome.last_request)?;
        let elapsed = host
            .turn_started
            .lock()
            .ok()
            .and_then(|started| *started)
            .map(|started| started.elapsed());
        let tool_calls = lock_value(&host.events)
            .iter()
            .filter(|event| matches!(event, Event::ToolStarted { .. }))
            .count();
        host.clear_events();
        // The streamed text has been superseded by the finished turn,
        // so it is taken before the render that replaces it; only the
        // last step's reasoning is still unprinted.
        let reasoning = host
            .take_narration()
            .into_iter()
            .find(|entry| entry.speaker == transcript::Speaker::Reasoning)
            .map(|entry| entry.text)
            .unwrap_or_default();
        // A finished turn is printed once and becomes part of the
        // terminal's own scrollback, so it stays readable with the
        // terminal's search and copy. Nothing else writes to the
        // terminal: the region below is redrawn in place.
        host.set_doing(Doing::Done);
        host.notify_turn_end(keys.reader.focus(), elapsed.unwrap_or_default(), "finished");
        let mut lines = report_turn(outcome, host, &reasoning)?;
        // How far the plan is belongs to a turn that had to do with it.
        let plan = outcome
            .calls
            .iter()
            .any(|call| call.call.name == "update_plan" && !call.output.is_error)
            .then(|| plan_progress(self.history))
            .flatten();
        let proof = crate::proof::of_turn(outcome, host.context.workspace());
        if host.accessible
            && let Some(segments) =
                summary_segments(outcome, elapsed, ran.cost, plan, usize::MAX, true)
        {
            // Every segment, since nothing has to fit a width.
            let text = segments
                .into_iter()
                .map(|segment| segment.text)
                .collect::<Vec<_>>()
                .join(", ");
            lines.push(format!("Summary: {}", transcript::sanitize(&text)));
            for more in proof.iter().chain(&not_covered) {
                lines.push(format!("Summary: {}", transcript::sanitize(more)));
            }
        }
        if !host.accessible
            && let Some(segments) = summary_segments(
                outcome,
                elapsed,
                ran.cost,
                plan,
                usize::from(host.width()),
                host.ascii,
            )
        {
            let theme = host.theme();
            let dim = theme.sgr(Slot::Dim, host.depth);
            let reset = rune_term::engine::Style::RESET;
            let summary = segments
                .iter()
                .map(|segment| match segment.slot {
                    Some(slot) => {
                        format!("{}{}{dim}", theme.sgr(slot, host.depth), segment.text)
                    }
                    None => segment.text.clone(),
                })
                .collect::<Vec<_>>()
                .join(summary_separator(host.ascii));
            let mut rows = vec![format!("{dim}  {summary}{reset}")];
            if let Some(proof) = &proof {
                rows.extend(host.proof_rows(proof, outcome.verification));
            }
            if let Some(said) = &not_covered {
                rows.extend(host.proof_rows(said, turn::Verification::Unverified));
            }
            lines.extend(host.spaced(RowKind::Summary, &rows));
        }
        let activity = if host.accessible {
            None
        } else {
            SessionHost::activity_line(outcome)
        };
        if outcome.stop_reason != StopReason::Cancelled {
            host.start_warming();
        }
        close_turn(
            host,
            sink,
            keys.reader,
            &lines,
            activity.as_deref(),
            &ran.unsent,
            ran.stopped,
        )?;
        // An answer in plan mode is a plan, unless something typed comes first.
        let planned = host.planning.load(std::sync::atomic::Ordering::Relaxed)
            && outcome.stop_reason == StopReason::Completed
            && !outcome.answer.trim().is_empty()
            && !ran.stopped
            && ran.unsent.is_empty();
        host.plan_block
            .finished
            .store(planned, std::sync::atomic::Ordering::Relaxed);
        // After the work, never between a question and what comes of it.
        if ran.names_a_file {
            host.offer_hint(crate::hints::Hint::Mention);
        }
        if tool_calls >= TRANSCRIPT_HINT_CALLS {
            host.offer_hint(crate::hints::Hint::Transcript);
        }
        if lock_value(recorder).current_turn() >= REWIND_HINT_TURNS {
            host.offer_hint(crate::hints::Hint::Rewind);
        }
        Ok(Step::Continue)
    }
}

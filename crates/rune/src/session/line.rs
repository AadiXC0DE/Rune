//! What a submitted line does: a command, a message to the model, a command of
//! the user's own, or a note.

use std::io::Write as _;
use std::sync::{Arc, Mutex};

use rune_agent::history::History;
use rune_agent::steering::Cancellation;
use rune_agent::turn::{self, Event, Host, PLAN_MODE_NOTE, StopReason};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::id::SessionId;
use rune_term::footer::UiState;
use rune_term::shell::{Input, InputSource};
use rune_term::theme::Slot;
use rune_term::transcript::{self, Entry};

use super::commands::{
    GOAL_JUDGE_USAGE, Handled, INIT_PROMPT, Step, TurnCommands, handle_command, report,
};
use super::compaction::{compact_history, preview_compaction};
use super::completing::expand_into_draft;
use super::composer::attach_image_command;
use super::context_meter::context_view;
use super::costs::set_budget;
use super::export::{ExportFormat, copy_command, export_command, export_markdown, last_reply};
use super::mentions::names_a_file_without_a_mention;
use super::models::{TurnModel, set_effort};
use super::permissions::{set_network, set_permissions};
use super::pickers::confirm_choice;
use super::plan_block::plan_progress;
use super::profile::set_agent;
use super::rewind::{
    NOTHING_TO_REWIND, REWIND_HINT_TURNS, RewindAction, RewindChoice, choose_rewind, named_rewind,
    parse_rewind, restore_for_rewind, rewind_list,
};
use super::saved::{
    CONTINUING_TURN, RESUME_USAGE, adopt_session, attach_results, open_saved, render_entries,
};
use super::screen::{LockedSink, RowKind, flush_lines};
use super::servers::{mcp_command, mcp_login};
use super::status::set_statusline;
use super::text::{error_note, output_lines};
use super::theme::set_theme_named;
use super::turn_report::{
    Recovery, report_failed_turn, report_turn, retain_partial_answer, summary_segments,
    summary_separator,
};
use super::turns::{
    TRANSCRIPT_HINT_CALLS, close_turn, run_accessible, run_steerable, run_turn_accessible,
    run_turn_steerable,
};
use super::typed::append_memory_note;
use super::undo::diff_entries;
use super::viewer::view_text;
use super::warming::ends_warming;
use super::{SessionHost, Standing, aside, go_on, lock_value, model_picker};
use crate::checkpoint::RestoreAsk;
use crate::session_log::{self, Recorder};

/// The conversation a line is part of, on one connection.
pub(super) struct Conversation<'a> {
    pub(super) host: &'a SessionHost,
    pub(super) config: &'a Standing,
    pub(super) commands: &'a rune_context::commands::Discovery,
    pub(super) recorder: &'a Arc<Mutex<Recorder>>,
    pub(super) history: &'a mut History,
    /// The prompts typed before, in every session.
    pub(super) history_file: &'a mut Option<crate::prompt_history::History>,
    /// Whether the next prompt names the session.
    pub(super) is_first_prompt: &'a mut bool,
    pub(super) provider_name: String,
    pub(super) endpoint_url: String,
}

/// Where a line came from, which is also where a question it leads to is answered.
pub(super) struct Keys<'a> {
    pub(super) reader: &'a mut rune_term::input::KeyReader,
    /// The Escape gesture spans presses, so it outlives a single read.
    pub(super) gesture: &'a mut rune_term::shell::EscapeGesture,
    /// The lines of an accessible session, which has no keys.
    pub(super) lines: Option<&'a mut dyn InputSource>,
}

impl Conversation<'_> {
    /// Does what a line asks for, and says what the loop is left to do.
    ///
    /// One handler for every input path, so a keystroke and a piped line mean
    /// exactly the same thing.
    ///
    /// The model commands are reported to the caller rather than acted on here,
    /// because choosing one needs the input reader to run a picker and the
    /// status line to be redrawn, both of which belong to the loop.
    pub(super) fn handle(
        &mut self,
        input: Input,
        sink: &mut LockedSink,
        keys: &mut Keys<'_>,
    ) -> Result<Step> {
        // An empty line continues a resumed turn that stopped part way.
        let input = match input {
            Input::Empty if lock_value(&self.host.continue_offer).is_some() => {
                Input::Prompt(String::new())
            }
            input => input,
        };
        match input {
            Input::Command { name, arguments } => self.command(&name, &arguments, sink, keys),
            Input::Prompt(text) => self.message(text, sink, keys),
            Input::Shell(command) => self.shell_line(&command, true, sink, keys),
            Input::LocalShell(command) => self.shell_line(&command, false, sink, keys),
            Input::Memory(note) => self.note_line(&note, sink, keys),
            Input::Empty => Ok(Step::Continue),
        }
    }

    /// Runs a slash command.
    fn command(
        &mut self,
        name: &str,
        arguments: &str,
        sink: &mut LockedSink,
        keys: &mut Keys<'_>,
    ) -> Result<Step> {
        let (host, config, recorder) = (self.host, self.config, self.recorder);
        // Built here rather than captured, so the status a command
        // reports is the state at the moment it runs.
        host.absorb_helper_usage();
        let info = host.info(&self.provider_name, &self.endpoint_url);
        // Command output is buffered rather than written straight out,
        // because it has to be committed through the renderer: text
        // written directly lands at the caret, inside the region the
        // session repaints, and the screen then shows a mix of the two.
        let mut captured: Vec<u8> = Vec::new();
        let handled = handle_command(
            name,
            arguments,
            self.commands,
            self.history_file.as_ref(),
            &config.workspace,
            &info,
            &mut captured,
        )?;
        if name == "help" {
            let _ = writeln!(
                captured,
                "\n{}",
                rune_term::input::render_bindings_help(
                    keys.reader.is_active(),
                    keys.reader.keymap()
                )
            );
            // A terminal reads it in the viewer instead of scrollback.
            if keys.reader.is_active() && !host.accessible {
                let text = String::from_utf8_lossy(&captured).trim_end().to_owned();
                view_text(
                    keys.reader,
                    host,
                    vec![Entry::notice("commands and keys"), Entry::notice(&text)],
                )?;
                return Ok(Step::Continue);
            }
        }
        let mut note = |text: String| captured.extend_from_slice(text.as_bytes());
        // A model chosen by a command belongs to the prompt right after
        // it, so any other command in between drops it.
        lock_value(&host.pending_model).take();
        if ends_warming(&handled) {
            host.stop_warming();
        }
        match handled {
            Handled::Exit => return Ok(Step::Exit),
            Handled::PickModel => return Ok(Step::PickModel),
            Handled::Theme(None) => return Ok(Step::PickTheme),
            Handled::Tasks => return Ok(Step::Tasks),
            Handled::Theme(Some(name)) => {
                note(set_theme_named(host, &config.paths, &name));
            }
            Handled::Copy(_) if host.accessible => {
                note("accessible mode: copy the reply from terminal scrollback".to_owned());
            }
            Handled::Copy(arguments) => {
                // The reply is read from the conversation rather than
                // from the screen, because what is on screen has been
                // wrapped and styled and is no longer the text.
                let title = recorder
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .title();
                note(copy_command(
                    host,
                    &arguments,
                    last_reply(self.history),
                    || {
                        let written = lock_value(recorder).conversation()?;
                        Ok(export_markdown(
                            title.as_deref(),
                            &host.session_id_name(),
                            written.turns(),
                        ))
                    },
                ));
            }
            Handled::Diff(path) => match diff_entries(host, path.as_deref()) {
                Ok(entries) if keys.reader.is_active() && !host.accessible => {
                    view_text(keys.reader, host, entries)?;
                }
                Ok(entries) => {
                    for entry in entries {
                        note(format!("{}\n", entry.text));
                    }
                }
                Err(line) => note(line),
            },
            Handled::Export(arguments) => {
                let recorder = recorder
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                note(export_command(
                    &arguments,
                    &config.workspace,
                    &host.session_id_name(),
                    |format| match format {
                        ExportFormat::Markdown => Ok(export_markdown(
                            recorder.title().as_deref(),
                            &host.session_id_name(),
                            recorder.conversation()?.turns(),
                        )
                        .into_bytes()),
                        ExportFormat::Html => recorder.export_html().map(String::into_bytes),
                        ExportFormat::Jsonl => {
                            let mut bytes = Vec::new();
                            recorder.export_jsonl(&mut bytes)?;
                            Ok(bytes)
                        }
                    },
                ));
            }
            Handled::Retry => match host.failed_message() {
                Some(text) => return Ok(Step::Retry(text)),
                None => note("nothing to retry".to_owned()),
            },
            Handled::Connect(provider) => return Ok(Step::Connect(provider)),
            Handled::Image(path) => note(attach_image_command(
                host,
                keys.reader,
                &config.workspace,
                &path,
            )),
            Handled::Init => {
                let exists = config.workspace.join("AGENTS.md").exists();
                let go = !exists
                    || confirm_choice(
                        keys.reader,
                        host,
                        &sink.stream,
                        "AGENTS.md exists; ask the model to update it?",
                    )?;
                if go {
                    *lock_value(&host.drafts.echo_as) = Some("/init".to_owned());
                    return Ok(Step::Retry(INIT_PROMPT.to_owned()));
                }
                note("AGENTS.md left as it is".to_owned());
            }
            Handled::TerminalSetup if host.accessible => {
                note("terminal setup needs the interactive terminal".to_owned());
            }
            Handled::TerminalSetup => {
                let setup = crate::terminal_setup::plan(
                    &host.caps,
                    rune_core::paths::home_directory().as_deref(),
                    crate::terminal_setup::Os::current(),
                );
                flush_lines(host, sink, &setup.lines())?;
                if let crate::terminal_setup::Setup::Write { path, .. } = &setup {
                    let question = format!("write this to {path}?");
                    let reply = if confirm_choice(keys.reader, host, &sink.stream, &question)? {
                        crate::terminal_setup::apply(&setup)
                            .unwrap_or_else(|err| err.message().to_owned())
                    } else {
                        format!("left {path} unchanged")
                    };
                    note(reply);
                }
            }
            Handled::NewSession => {
                // Handled here because the recorder and the conversation
                // both live in this closure, and starting a fresh
                // conversation means replacing both together.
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
            }
            Handled::Fork => {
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
                            note(format!("{notice}\n"));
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
            Handled::Rewind(asked) => {
                // What the last turn did to the files is about to be told.
                host.settle_checkpoints();
                let listed = session_log::user_messages(&lock_value(recorder));
                let chosen = match listed {
                    Err(err) => {
                        note(format!("could not rewind: {}", error_note(&err)));
                        None
                    }
                    Ok(messages) if messages.is_empty() => {
                        note(NOTHING_TO_REWIND.to_owned());
                        None
                    }
                    Ok(messages) => match parse_rewind(&asked) {
                        Err(usage) => {
                            note(usage);
                            None
                        }
                        Ok(Some(asked)) => named_rewind(host, &messages, asked),
                        Ok(None) if !keys.reader.is_active() => {
                            note(rewind_list(host, &messages).join("\n"));
                            None
                        }
                        Ok(None) => choose_rewind(keys.reader, host, &sink.stream, &messages)?,
                    },
                };
                let fork = |index: usize| {
                    lock_value(recorder)
                        .fork_before(&config.paths, index)
                        .map_err(|err| error_note(&err))
                };
                // Made before any file goes back, so that the files stay
                // when the conversation cannot follow them.
                let mut forked = None;
                if let Some(choice) = &chosen
                    && let Some(turn) = choice.files_turn
                    && !restore_for_rewind(
                        keys.reader,
                        host,
                        &sink.stream,
                        turn,
                        choice.asked,
                        &mut || {
                            forked = choice.conversation.map(|_| fork(choice.index));
                            !matches!(forked, Some(Err(_)))
                        },
                    )?
                {
                    match forked {
                        Some(Err(err)) => {
                            host.commit_lines(&[format!("could not rewind: {err}")]);
                        }
                        Some(Ok(id)) => {
                            let _ = std::fs::remove_dir_all(config.paths.session_dir(&id));
                        }
                        None => {}
                    }
                    return Ok(Step::Continue);
                }
                if chosen.is_some() {
                    host.hint_used(crate::hints::Hint::Rewind);
                }
                if let Some(RewindChoice {
                    index,
                    text,
                    conversation: Some(action),
                    files_turn,
                    ..
                }) = chosen
                {
                    let original = host.session_id_name();
                    let forked = forked
                        .unwrap_or_else(|| fork(index))
                        .and_then(|id| open_saved(&config.paths, id.as_str()));
                    match forked {
                        Err(err) => note(format!("could not rewind: {err}")),
                        Ok((key, loaded, resumed, state)) => {
                            loaded.set_workspace(&config.workspace)?;
                            let (_, results) = adopt_session(
                                host,
                                recorder,
                                self.history,
                                &config.paths,
                                &key,
                                loaded,
                                resumed,
                                &state,
                                true,
                            )?;
                            *self.is_first_prompt = false;
                            if let Some(notice) = results {
                                note(format!("{notice}\n"));
                            }
                            match action {
                                RewindAction::Edit => keys.reader.replace(&text),
                                RewindAction::Fork => keys.reader.clear(),
                            }
                            let files = if files_turn.is_some() {
                                ", and /redo there brings the files back"
                            } else {
                                ""
                            };
                            note(format!(
                                "forked into session {key} before that message; /resume {original} returns{files}"
                            ));
                            if !keys.reader.is_active() {
                                note(format!("\nthat message was:\n{text}"));
                            }
                        }
                    }
                }
            }
            Handled::Undo => return Ok(Step::Restore(RestoreAsk::Undo)),
            Handled::UndoConfirm => return Ok(Step::Restore(RestoreAsk::UndoConfirm)),
            Handled::Redo => return Ok(Step::Restore(RestoreAsk::Redo)),
            Handled::RedoConfirm => return Ok(Step::Restore(RestoreAsk::RedoConfirm)),
            Handled::UndoPreview => {
                let lines = host
                    .checkpoint_restore(RestoreAsk::Undo, true)
                    .unwrap_or_else(|| host.preview_undo());
                flush_lines(host, sink, &lines)?;
                return Ok(Step::Continue);
            }
            Handled::Reload => {
                host.rebuild_prefix();
                self.history.freeze_pins();
                host.forget_context();
                note(
                    "instructions reloaded; the next request rebuilds the cached prefix".to_owned(),
                );
            }
            Handled::Context => {
                for row in context_view(host, self.history)? {
                    note(row);
                    note("\n".to_owned());
                }
            }
            Handled::Compact => {
                // Handled here because this closure already mutably
                // borrows the conversation, and a second borrower would
                // not compile for the right reason.
                return compact_history(
                    host,
                    self.history,
                    sink,
                    keys.reader,
                    keys.gesture,
                    match &mut keys.lines {
                        Some(lines) => Some(&mut **lines),
                        None => None,
                    },
                );
            }
            Handled::CompactPreview => {
                return preview_compaction(host, self.history, sink);
            }
            Handled::Aside(None) => note(aside::USAGE.to_owned()),
            Handled::Aside(Some(question)) => {
                match aside::prepare(host, Some(self.history), &question) {
                    Err(err) => note(error_note(&err)),
                    Ok(asked) if keys.reader.is_active() => {
                        asked.send(&host.asides);
                        note(aside::ASKING.to_owned());
                    }
                    Ok(asked) => {
                        for entry in host.aside_entries(asked.ask()) {
                            note(format!("{}\n", entry.text));
                        }
                    }
                }
            }
            Handled::Pin(constraint) => {
                if let Some(constraint) = constraint {
                    let mut candidate = self.history.clone();
                    if candidate.pin_constraint(&constraint)? {
                        recorder
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .pin_constraint(&constraint)?;
                        *self.history = candidate;
                        host.queue_update(format!("Pinned constraint: {constraint}"));
                        host.forget_context();
                        host.estimate_context(self.history)?;
                    }
                }
                if self.history.pinned_constraints().is_empty() {
                    note("no pinned constraints; usage: /pin <constraint>".to_owned());
                } else {
                    note(format!(
                        "pinned constraints:\n{}",
                        self.history.pinned_constraints().join("\n")
                    ));
                }
            }
            Handled::Resume(requested) => {
                let chosen = match requested {
                    Some(id) => Some(id),
                    None if !keys.reader.is_active() => {
                        let mut rows =
                            session_log::list_scoped(&config.paths, Some(&config.workspace));
                        crate::overview::waiting_first(&mut rows);
                        let now = crate::overview::now_ms();
                        note(crate::overview::render(&rows, false, None, now));
                        note(format!("\n{RESUME_USAGE}"));
                        None
                    }
                    None => {
                        let stream = Arc::clone(&sink.stream);
                        let mut draw = |rows: &[String], caret: (u16, u16)| -> Result<()> {
                            let painted = host.paint_in(
                                Some(UiState::Menu),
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
                                    RuneError::new(
                                        ErrorCode::Internal,
                                        "the output lock was poisoned",
                                    )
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
                            &host.theme(),
                            host.depth,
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
                    Some(id) => match open_saved(&config.paths, &id) {
                        Err(err) => note(err),
                        Ok((key, loaded, resumed, state)) => {
                            let (entries, results) = adopt_session(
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
                            // A resumed session keeps the title it was given.
                            *self.is_first_prompt = false;
                            // Replayed only where the opening of a resumed
                            // session would replay it.
                            if keys.reader.is_active() || host.accessible {
                                flush_lines(host, sink, &render_entries(&entries, host))?;
                            }
                            if let Some(notice) = results {
                                note(format!("{notice}\n"));
                            }
                            note(format!(
                                "resumed session {key} ({}); /resume {previous} returns",
                                state.title.as_deref().unwrap_or("untitled")
                            ));
                        }
                    },
                }
            }
            Handled::Rename(title) => {
                // The input loop and stream observer share one recorder;
                // its lock serializes every write to the session log.
                recorder
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .set_title(&session_log::derive_title(&title))?;
                host.set_title_state("idle");
                note(format!("renamed this session to {title}"));
            }
            Handled::Goal(request) => {
                let mut recorder = recorder
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let mut refused = false;
                if let Some(request) = request {
                    if let Some(objective) = &request.objective {
                        if let Some(budget) = request.budget {
                            recorder.set_budgeted_objective(objective, budget)?;
                        } else {
                            recorder.set_objective(objective)?;
                        }
                        host.queue_update(crate::ask::objective_update(objective));
                    }
                    refused = request.judge && recorder.objective().is_none();
                    host.goal_judge.store(
                        request.judge && !refused,
                        std::sync::atomic::Ordering::Relaxed,
                    );
                }
                if refused {
                    note(GOAL_JUDGE_USAGE.to_owned());
                } else {
                    note(recorder.objective().map_or_else(
                        || "no active objective".to_owned(),
                        |objective| format!("active objective: {objective}"),
                    ));
                    if let Some((budget, tokens)) = recorder.objective_budget() {
                        note(format!(
                            "\nobjective tokens: {tokens}/{budget}; {} remaining",
                            budget.saturating_sub(tokens)
                        ));
                    }
                    if recorder.objective().is_some()
                        && host.goal_judge.load(std::sync::atomic::Ordering::Relaxed)
                    {
                        note("\njudge: on".to_owned());
                    }
                }
            }
            // Without a connection there is nothing to set it on, and
            // another provider's model needs the loop to move there.
            Handled::SetModel(model)
                if !host.setup.is_connected()
                    || model_picker::is_elsewhere(host, config, &model) =>
            {
                return Ok(Step::UseModel(model));
            }
            Handled::SetModel(model) => {
                // Named inline, so no listing describes it; a window no
                // other source states leaves the one in force.
                let resolved =
                    crate::model_limits::resolve(&config.settings, &config.paths, &model, None);
                host.set_model(&model, resolved.context_window, resolved.max_output);
                lock_value(&host.model_vision).take();
                note(format!("model set to {}", host.model_name()));
            }
            Handled::Effort(requested) => note(set_effort(host, requested.as_deref())),
            Handled::Agent(requested) => note(set_agent(
                host,
                &config.settings,
                &config.paths,
                requested.as_deref(),
            )),
            Handled::Permissions(requested) => {
                note(set_permissions(host, requested.as_deref()));
            }
            Handled::Budget(requested) => note(set_budget(host, requested.as_deref())),
            Handled::Network(requested) => note(set_network(host, requested.as_deref())),
            Handled::Mcp(Some(requested)) if requested.starts_with("login ") => {
                let name = requested.trim_start_matches("login ").trim();
                note(mcp_login(
                    host,
                    &config.settings,
                    &config.paths,
                    &config.workspace,
                    name,
                ));
            }
            Handled::Mcp(requested) => {
                note(mcp_command(&host.mcp_panel, requested.as_deref()));
            }
            Handled::StatusLine(requested) => {
                note(set_statusline(host, requested.as_deref()));
            }
            Handled::Plan(argument) => {
                let leave = argument.as_deref() == Some("off");
                host.planning
                    .store(!leave, std::sync::atomic::Ordering::Relaxed);
                if leave {
                    note("plan mode is off; changes and commands may run again".to_owned());
                } else {
                    note(
                        "plan mode is on: only reads and plan updates run; /plan off to act on the plan"
                            .to_owned(),
                    );
                    if let Some(task) = argument {
                        keys.reader.replace(&task);
                    }
                }
            }
            Handled::ClearHistory => {
                // Forgetting is reported, because a silent success would
                // leave the user unsure whether anything was removed.
                match self.history_file.as_mut() {
                    Some(history) => {
                        let _ = history.clear();
                        note("forgot every recorded prompt".to_owned());
                    }
                    None => note("no prompt history is available".to_owned()),
                }
            }
            // Expanded text goes to the composer for review, never
            // straight to the model: a template with a wrong argument
            // should be visible before it is sent.
            Handled::Expand { text, model } => {
                // Reported once per session, so a command used often
                // does not repeat what it already said.
                let ignored = self
                    .commands
                    .commands
                    .iter()
                    .find(|command| command.name == name)
                    .and_then(rune_context::commands::Command::ignored_notice);
                if let Some(line) = ignored
                    && lock_value(&host.ignored_reported).insert(name.to_owned())
                {
                    host.transcript
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(Entry::notice(&line));
                    note(format!("{line}\n"));
                }
                let active = keys.reader.is_active();
                note(expand_into_draft(
                    keys.reader,
                    active,
                    name,
                    &text,
                    model.as_deref(),
                ));
                if let Some(model) = model {
                    *lock_value(&host.pending_model) = Some(model);
                }
            }
            Handled::Continue => {}
        }
        let lines = output_lines(&captured);
        flush_lines(host, sink, &lines)?;
        Ok(Step::Continue)
    }

    /// Sends a message, or goes on with a turn that stopped, and runs the turn.
    fn message(
        &mut self,
        text: String,
        sink: &mut LockedSink,
        keys: &mut Keys<'_>,
    ) -> Result<Step> {
        let (host, config, recorder) = (self.host, self.config, self.recorder);
        // Enter on an empty draft after a resume continues the turn
        // that stopped; any message sent instead withdraws the offer.
        let offered = lock_value(&host.continue_offer).take();
        let continuing = offered.filter(|_| text.trim().is_empty());
        let retry_text = text.clone();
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
                    keys.reader.replace(&text);
                    return report(host, sink, &error_note(&err));
                }
            }
        };
        // Held for the whole arm, so every way the turn ends puts the
        // session model back.
        let pending = lock_value(&host.pending_model).take();
        let _turn_model = pending.map(|model| TurnModel::apply(host, &model));
        if let Some(stop) = continuing {
            let notice = if stop == crate::continue_turn::StopPoint::Refused {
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
        } else {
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
            if names_a_file_without_a_mention(&text) {
                host.offer_hint(crate::hints::Hint::Mention);
            }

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
            // A fresh token: the last turn's may still be cancelled.
            let (text, hook_context) = match host
                .with_event_hooks(&Cancellation::new(), |hooks| hooks.user_prompt(&text))
            {
                crate::hooks::PromptOutcome::Send(context) => (text, context),
                crate::hooks::PromptOutcome::Rewritten {
                    prompt,
                    by,
                    context,
                } => {
                    // The model is sent the hook's text, so the user is
                    // told it differs from what they typed.
                    host.checkpoint_notice(format!("hook {by} rewrote the prompt"));
                    typed = turn::words_left(&typed, &text, &prompt);
                    (prompt, context)
                }
                crate::hooks::PromptOutcome::Blocked { hook, reason } => {
                    return report(
                        host,
                        sink,
                        &format!("prompt blocked by hook {hook}: {reason}"),
                    );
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
            match &attached {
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
        let totals = lock_value(&host.costs.totals).clone();
        lock_value(&host.costs.spending).turn_begins(turn_number, totals);
        if let Some(checkpoints) = &host.undo.checkpoints {
            checkpoints.turn_started(turn_number);
        }
        host.show_checkpoint_notices();
        host.show_hook_notices();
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
        let cost = host.settle_main_usage();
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
        let outcome = match settled {
            Ok(outcome) => {
                lock_value(&host.last_failed).take();
                outcome
            }
            // A cancelled or failed turn ends that exchange, not the
            // session. Cancelling is something the keyboard offers while
            // a turn runs, so ending the session for it would make the
            // gesture indistinguishable from quitting. A pipe keeps the
            // failure, because a script reads it from the exit status.
            Err(err) => {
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
                if let Some(checkpoints) = &host.undo.checkpoints {
                    checkpoints.turn_finished(turn_number);
                }
                let history_start = host
                    .transcript_history_len
                    .load(std::sync::atomic::Ordering::Relaxed)
                    .min(self.history.len());
                let limited = rune_net::error::is_limit(&err);
                let refused = limited || rune_net::error::is_refusal(&err);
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
                    if let Some(diagnostic) = &steered.diagnostic {
                        transcript.push(Entry::notice(diagnostic));
                    }
                    transcript.push(Entry::notice(err.message()));
                }
                if !keys.reader.is_active() && !host.accessible {
                    return Err(err);
                }
                host.set_progress(2);
                host.set_title_state("idle");
                let how = if err.code() == ErrorCode::Cancelled {
                    "finished"
                } else {
                    "failed"
                };
                host.notify_turn_end(keys.reader.focus(), host.turn_elapsed(), how);
                let lines = report_failed_turn(
                    &err,
                    host,
                    steered.diagnostic.as_deref(),
                    &self.provider_name,
                );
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
                *lock_value(&host.last_failed) =
                    (!retry_text.is_empty()).then(|| (retry_text.clone(), recovery));
                host.clear_events();
                host.clear_streaming();
                host.clear_provider_retry();
                close_turn(host, sink, keys.reader, &lines, None, &steered.unsent, true)?;
                if refused {
                    *lock_value(&host.continue_offer) =
                        Some(crate::continue_turn::StopPoint::Refused);
                    if elsewhere || !limited {
                        return Ok(Step::AnotherModel { elsewhere });
                    }
                }
                return Ok(Step::Continue);
            }
        };
        // The turn is recorded before it is reported, so a session that
        // dies while rendering still has its exchange on disk.
        recorder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .turn(&outcome)?;
        host.notify("turn_finished", "turn finished");
        if let Some(checkpoints) = &host.undo.checkpoints {
            checkpoints.turn_finished(turn_number);
        }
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
        host.set_progress(0);
        host.set_title_state("idle");
        host.notify_turn_end(keys.reader.focus(), elapsed.unwrap_or_default(), "finished");
        let mut lines = report_turn(&outcome, host, &reasoning)?;
        let proof = crate::proof::of_turn(&outcome, host.context.workspace());
        if host.accessible
            && let Some(segments) = summary_segments(
                &outcome,
                elapsed,
                cost,
                plan_progress(self.history),
                usize::MAX,
                true,
            )
        {
            // Every segment, since nothing has to fit a width.
            let text = segments
                .into_iter()
                .map(|segment| segment.text)
                .collect::<Vec<_>>()
                .join(", ");
            lines.push(format!("Summary: {}", transcript::sanitize(&text)));
            if let Some(proof) = &proof {
                lines.push(format!("Summary: {}", transcript::sanitize(proof)));
            }
        }
        if !host.accessible
            && let Some(segments) = summary_segments(
                &outcome,
                elapsed,
                cost,
                plan_progress(self.history),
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
                rows.push(host.proof_row(proof, outcome.verification));
            }
            lines.extend(host.spaced(RowKind::Summary, &rows));
        }
        let activity = if host.accessible {
            None
        } else {
            SessionHost::activity_line(&outcome)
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
            &steered.unsent,
            steered.interrupted || steered.failed,
        )?;
        if tool_calls >= TRANSCRIPT_HINT_CALLS {
            host.offer_hint(crate::hints::Hint::Transcript);
        }
        if lock_value(recorder).current_turn() >= REWIND_HINT_TURNS {
            host.offer_hint(crate::hints::Hint::Rewind);
        }
        Ok(Step::Continue)
    }

    /// Runs a command the user typed; with `carry` the model reads what it said.
    fn shell_line(
        &mut self,
        command: &str,
        carry: bool,
        sink: &mut LockedSink,
        keys: &mut Keys<'_>,
    ) -> Result<Step> {
        let host = self.host;
        if command.is_empty() {
            let usage = if carry {
                "usage: !<command>"
            } else {
                "usage: !!<command>"
            };
            flush_lines(host, sink, &[String::from(usage)])?;
            return Ok(Step::Continue);
        }
        let shown = format!("{} {command}", if carry { "!" } else { "!!" });
        let echo = host.echo_rows(&shown);
        let (prompt_row, caret) = host.idle_prompt();
        let painted = host.paint(&echo, None, &prompt_row, &[], caret)?;
        sink.write_all(&painted)?;
        sink.flush()?;
        host.transcript
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(Entry::user(shown));
        let job = |_: &mut History| {
            host.run_user_shell(command, carry);
            Ok(())
        };
        let steered = if let Some(input) = keys.lines.as_deref_mut() {
            run_accessible(self.history, host, input, job)
        } else {
            run_steerable(self.history, host, keys.reader, keys.gesture, None, job)
        };
        host.clear_events();
        let mut lines: Vec<String> = steered.diagnostic.into_iter().collect();
        if let Err(err) = &steered.outcome {
            lines.push(err.message().to_owned());
        }
        close_turn(
            host,
            sink,
            keys.reader,
            &lines,
            None,
            &steered.unsent,
            steered.interrupted || steered.failed,
        )?;
        Ok(Step::Continue)
    }

    /// Adds a note to the project's instruction file, once the user agrees.
    fn note_line(
        &mut self,
        note: &str,
        sink: &mut LockedSink,
        keys: &mut Keys<'_>,
    ) -> Result<Step> {
        let (host, config) = (self.host, self.config);
        if note.is_empty() {
            flush_lines(host, sink, &[String::from("usage: # <note>")])?;
            return Ok(Step::Continue);
        }
        flush_lines(host, sink, &[format!("add to AGENTS.md: - {note}")])?;
        let question = "add to AGENTS.md? y/n";
        let confirmed = if let Some(input) = keys.lines.as_deref_mut() {
            host.show(&transcript::append_lines(&transcript::accessible_lines(&[
                Entry::notice(question),
            ])));
            input.next_line()?.is_some_and(|line| {
                let line = line.trim();
                line.eq_ignore_ascii_case("y") || line.eq_ignore_ascii_case("yes")
            })
        } else {
            confirm_choice(keys.reader, host, &sink.stream, question)?
        };
        let reply = if confirmed {
            match append_memory_note(&config.workspace, note) {
                Ok(path) => {
                    host.queue_update(format!("The user added a note to AGENTS.md: {note}"));
                    lock_value(&host.prefix.watched).refresh(&path);
                    String::from("added to AGENTS.md")
                }
                Err(err) => err.message().to_owned(),
            }
        } else {
            String::from("AGENTS.md unchanged")
        };
        flush_lines(host, sink, &[reply])?;
        Ok(Step::Continue)
    }
}

//! Slash commands: what each one asks for, and which may run during a turn.

use camino::Utf8Path;
use rune_core::error::Result;
use rune_core::paths::Paths;
use rune_term::transcript::{self, Entry};

use super::background::task_list;
use super::compaction::{compact_history, preview_compaction};
use super::completing::expand_into_draft;
use super::composer::attach_image_command;
use super::context_meter::context_view;
use super::costs::{render_cost, set_budget};
use super::export::{copy_command, no_conversation};
use super::line::{Conversation, Keys};
use super::models::set_effort;
use super::permissions::{set_network, set_permissions};
use super::pickers::{confirm_choice, pick_index};
use super::profile::set_agent;
use super::screen::{LockedSink, flush_lines};
use super::servers::{self, mcp_command, mcp_login};
use super::status::{SessionInfo, render_settings, render_status, set_statusline};
use super::text::{error_note, output_lines};
use super::theme::{set_theme_named, theme_names};
use super::viewer::view_page;
use super::warming::ends_warming;
use super::{SessionHost, aside, lock_value, model_picker, review};
use crate::checkpoint::RestoreAsk;
use crate::session_log;

/// Slash commands that run while a turn is in flight. They read or change
/// session settings and never touch the conversation the turn is using.
const TURN_SAFE_COMMANDS: &[&str] = &[
    "status",
    "cost",
    "context",
    "help",
    "tasks",
    "diff",
    "copy",
    "permissions",
    "effort",
    "network",
    "statusline",
    "theme",
    "btw",
];

/// What a slash command typed during a turn does.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum TurnCommandKind {
    /// Runs now.
    Run,
    /// Waits for the turn to end; the draft is kept.
    Later,
    /// Not a command name, so the text is steering.
    Steer,
}

impl Conversation<'_> {
    /// Runs a slash command.
    pub(super) fn command(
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
            // A terminal reads it in the viewer instead of scrollback.
            if keys.reader.is_active() && !host.accessible {
                show_help(keys.reader, host, self.commands, false)?;
                return Ok(Step::Continue);
            }
            captured = help_page(None, self.commands).into_bytes();
        }
        if rune_term::commands::canonical(name) == "settings"
            && keys.reader.is_active()
            && !host.accessible
        {
            return self.change_setting(&info, sink, keys);
        }
        // Each note is a line of its own, however many a command writes.
        let mut note = |text: String| {
            captured.extend_from_slice(text.as_bytes());
            if !text.ends_with('\n') {
                captured.push(b'\n');
            }
        };
        // A model chosen by a command belongs to the prompt right after
        // it, so any other command in between drops it.
        lock_value(&host.pending_model).take();
        if ends_warming(&handled) {
            host.stop_warming();
        }
        let mut judge_unnamed = false;
        let mut next = Step::Continue;
        match handled {
            Handled::Exit => return Ok(Step::Exit),
            Handled::PickModel => return Ok(Step::PickModel(String::new())),
            Handled::Theme(None) => return Ok(Step::PickTheme),
            Handled::Tasks => return Ok(Step::Tasks),
            Handled::Theme(Some(name)) => {
                note(set_theme_named(host, &config.paths, &name));
            }
            Handled::Copy(_) if host.accessible => {
                note("accessible mode: copy the reply from terminal scrollback".to_owned());
            }
            Handled::Copy(arguments) => note(self.copy(&arguments)),
            Handled::Diff(path) if keys.reader.is_active() && !host.accessible => {
                if let Err(line) = review::review(keys.reader, host, path.as_deref(), false) {
                    note(line);
                }
            }
            Handled::Diff(path) => match review::diff_entries(host, path.as_deref(), false) {
                Ok(entries) => {
                    for entry in entries {
                        note(entry.text);
                    }
                }
                Err(line) => note(line),
            },
            Handled::Export(arguments) => note(self.export(&arguments)),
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
            Handled::TerminalSetup => self.terminal_setup(sink, keys, &mut note)?,
            handled @ (Handled::NewSession
            | Handled::Fork
            | Handled::Rewind(_)
            | Handled::Undo
            | Handled::UndoConfirm
            | Handled::UndoPreview
            | Handled::Redo
            | Handled::RedoConfirm)
                if !host.wait_for_snapshots(
                    !matches!(handled, Handled::NewSession | Handled::Fork),
                    keys.reader,
                    &sink.stream,
                )? =>
            {
                note("nothing was done: the project is still being saved for undo".to_owned());
            }
            Handled::NewSession => self.start_new(&mut note)?,
            Handled::Fork => self.fork(&mut note),
            Handled::Rewind(asked) => self.rewind(&asked, sink, keys, &mut note)?,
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
                    "instructions, skills and the map are read again, for the next message"
                        .to_owned(),
                );
                if let Some(left) = servers::not_taken_up(host, config) {
                    note(left);
                }
            }
            Handled::Context => {
                for row in context_view(host, self.history)? {
                    note(row);
                }
            }
            Handled::Compact => {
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
            Handled::Aside(Some(question)) => self.aside(&question, keys, &mut note),
            Handled::Pin(constraint) => self.pin(constraint, &mut note)?,
            // Its conversation is not sent to another account unasked.
            Handled::Resume(_) if !host.wait_for_snapshots(false, keys.reader, &sink.stream)? => {
                note("nothing was done: the project is still being saved for undo".to_owned());
            }
            Handled::Resume(requested) => match self.resume(requested, sink, keys, &mut note)? {
                Some(Ok(model)) => return Ok(Step::UseModel { model, keep: false }),
                Some(Err(why)) => note(why),
                None => {}
            },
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
                judge_unnamed = request.as_ref().is_some_and(|request| !request.judge);
                self.goal(request, &mut note)?;
            }
            // Without a connection there is nothing to set it on, and
            // another provider's model needs the loop to move there.
            Handled::SetModel(model)
                if !host.setup.is_connected()
                    || model_picker::is_elsewhere(host, config, &model) =>
            {
                return Ok(Step::UseModel { model, keep: true });
            }
            Handled::SetModel(model) => {
                let model = crate::other_provider::here(&config.settings, &model).to_owned();
                let keyed = keys.reader.is_active() && !host.accessible;
                match model_picker::named(host, config, &model, keyed) {
                    model_picker::Named::Look => return Ok(Step::PickModel(model)),
                    model_picker::Named::Several(why) => note(why),
                    model_picker::Named::Take(model, said) => {
                        // Named inline, so no listing describes it; a window no
                        // other source states leaves the one in force.
                        let resolved = crate::model_limits::resolve(
                            &config.settings,
                            &config.paths,
                            &model,
                            None,
                        );
                        host.set_model(&model, resolved.context_window, resolved.max_output);
                        lock_value(&host.model_vision).take();
                        host.chose_model();
                        let said = said.map_or_else(
                            || "; the list of /model can keep it".to_owned(),
                            |said| format!(". {said}"),
                        );
                        note(format!("model set to {model} for this session{said}"));
                    }
                }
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
                host.keep_choice();
            }
            Handled::Budget(requested) => note(set_budget(host, requested.as_deref())),
            Handled::Network(requested) => note(set_network(host, requested.as_deref())),
            Handled::Mcp(Some(requested)) if requested.starts_with("login ") => {
                let name = requested.trim_start_matches("login ").trim();
                match mcp_login(host, config, name, &sink.stream, keys)? {
                    Ok(said) => {
                        note(said);
                        note(servers::reconnect(host, config, name, &sink.stream, keys)?);
                    }
                    Err(said) => note(said),
                }
            }
            Handled::Mcp(requested) => match servers::to_reconnect(requested.as_deref()) {
                Some(name) => note(servers::reconnect(host, config, name, &sink.stream, keys)?),
                None if requested.is_none() => note(servers::list(host, config)),
                None => note(mcp_command(&host.mcp_panel, requested.as_deref())),
            },
            Handled::StatusLine(requested) => {
                note(set_statusline(host, requested.as_deref()));
            }
            Handled::Plan(argument) => next = self.plan_mode(argument, &mut note),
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
                self.expand(name, &text, model, keys, &mut note);
            }
            Handled::Continue => {}
        }
        let lines = output_lines(&captured);
        flush_lines(host, sink, &lines)?;
        if judge_unnamed {
            host.hint_shown
                .store(false, std::sync::atomic::Ordering::Relaxed);
            host.offer_hint(crate::hints::Hint::Judge);
        }
        Ok(next)
    }

    /// `/settings` where a list can be shown: what the session is set to, each
    /// with the command that changes it.
    fn change_setting(
        &self,
        info: &SessionInfo<'_>,
        sink: &LockedSink,
        keys: &mut Keys<'_>,
    ) -> Result<Step> {
        let host = self.host;
        let theme = lock_value(&host.theme_name).clone();
        let shown = lock_value(&host.statusline).len();
        let settings = [
            ("model", info.model.clone(), "/model"),
            ("provider", info.provider.to_owned(), "/connect"),
            ("effort", info.effort.to_string(), "/effort "),
            ("permissions", info.mode.label().to_owned(), "/permissions "),
            ("colours", theme, "/theme"),
            (
                "row above the prompt",
                format!("{shown} fields"),
                "/statusline ",
            ),
        ];
        let rows: Vec<String> = settings
            .iter()
            .map(|(name, value, _)| format!("{name:<22}{value}"))
            .collect();
        let title = "what this session is set to";
        let chosen = pick_index(
            keys.reader,
            host,
            &sink.stream,
            title,
            "enter change",
            &rows,
        )?;
        keys.reader.clear();
        Ok(match chosen.and_then(|at| settings.get(at)) {
            None => Step::Continue,
            Some((_, _, "/model")) => Step::PickModel(String::new()),
            Some((_, _, "/theme")) => Step::PickTheme,
            Some((_, _, "/connect")) => Step::Connect(None),
            // Its values are offered as if it had been typed.
            Some((_, _, command)) => {
                keys.reader.replace(command);
                Step::Continue
            }
        })
    }

    /// `/terminal-setup`: shows what a terminal needs for its newline key, and
    /// writes it once the user agrees.
    fn terminal_setup(
        &self,
        sink: &mut LockedSink,
        keys: &mut Keys<'_>,
        note: &mut dyn FnMut(String),
    ) -> Result<()> {
        let host = self.host;
        let setup = crate::terminal_setup::plan(
            &host.caps,
            rune_core::paths::home_directory().as_deref(),
            crate::terminal_setup::Os::current(),
        );
        flush_lines(host, sink, &setup.lines())?;
        if let crate::terminal_setup::Setup::Write { path, .. } = &setup {
            let question = format!("write this to {path}?");
            let reply = if confirm_choice(keys.reader, host, &sink.stream, &question)? {
                crate::terminal_setup::apply(&setup).unwrap_or_else(|err| err.message().to_owned())
            } else {
                format!("left {path} unchanged")
            };
            note(reply);
        }
        Ok(())
    }

    /// `/pin`: adds a constraint that every shortened conversation keeps, or
    /// lists them.
    fn pin(&mut self, constraint: Option<String>, note: &mut dyn FnMut(String)) -> Result<()> {
        let (host, recorder) = (self.host, self.recorder);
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
        Ok(())
    }

    /// `/goal`: sets the objective, or shows it.
    fn goal(&self, request: Option<GoalRequest>, note: &mut dyn FnMut(String)) -> Result<()> {
        let (host, recorder) = (self.host, self.recorder);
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
            if request.judge {
                host.hint_used(crate::hints::Hint::Judge);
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
                || "no goal is set; /goal <text> sets one".to_owned(),
                |objective| format!("goal: {objective}"),
            ));
            if let Some((budget, tokens)) = recorder.objective_budget() {
                note(format!(
                    "tokens for it: {tokens} of {budget} used, {} left",
                    budget.saturating_sub(tokens)
                ));
            }
            if recorder.objective().is_some()
                && host.goal_judge.load(std::sync::atomic::Ordering::Relaxed)
            {
                note("judge: on".to_owned());
            }
        }
        Ok(())
    }

    /// Puts what a command of the user's own expands to in the draft.
    fn expand(
        &self,
        name: &str,
        text: &str,
        model: Option<String>,
        keys: &mut Keys<'_>,
        note: &mut dyn FnMut(String),
    ) {
        let host = self.host;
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
            note(line);
        }
        let active = keys.reader.is_active();
        note(expand_into_draft(
            keys.reader,
            active,
            name,
            text,
            model.as_deref(),
        ));
        if let Some(model) = model {
            *lock_value(&host.pending_model) = Some(model);
        }
    }
}

/// Everything there is to know about using a session, on one page: the first steps,
/// the commands by what they are about, and the keys, where keys are read.
pub(super) fn help_page(
    keymap: Option<&rune_term::keys::Keymap>,
    commands: &rune_context::commands::Discovery,
) -> String {
    let mode_key = keymap
        .and_then(|keymap| keymap.keys("mode_cycle").first().cloned())
        .map(|key| key.replace('+', "-"));
    let mut parts = vec![
        format!(
            "First steps\n{}",
            rune_term::commands::render_first_steps(
                keymap.is_some(),
                &mode_key.unwrap_or_else(|| "/permissions".to_owned())
            )
        ),
        rune_term::commands::render_help(),
    ];
    if !commands.commands.is_empty() {
        let listing = rune_context::commands::render_listing(&commands.commands);
        parts.push(format!("Commands of your own\n{}", listing.trim_end()));
    }
    let ignored = commands
        .commands
        .iter()
        .filter_map(rune_context::commands::Command::ignored_notice);
    // A command file that was refused is invisible otherwise, and a silent skip
    // looks like a file that was never read.
    let refused = commands
        .warnings
        .iter()
        .map(|warning| format!("skipped {}: {}", warning.path, warning.reason));
    let notes: Vec<String> = ignored
        .chain(refused)
        .map(|note| format!("  {note}"))
        .collect();
    if !notes.is_empty() {
        parts.push(notes.join("\n"));
    }
    parts.push(keymap.map_or_else(
        || rune_term::input::LINE_INPUT_HELP.to_owned(),
        rune_term::keys::help_text,
    ));
    parts.join("\n\n")
}

/// Shows that page in the viewer, from its top or from the keys on.
pub(super) fn show_help(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    commands: &rune_context::commands::Discovery,
    at_keys: bool,
) -> Result<()> {
    let page = help_page(Some(reader.keymap()), commands);
    let at = at_keys.then_some(rune_term::keys::KEYS_HEADING);
    view_page(reader, host, page, at)
}

/// Classifies a command name typed during a turn. `custom` says whether a
/// discovered command has the name.
pub(super) fn turn_command_kind(name: &str, custom: bool) -> TurnCommandKind {
    let name = if custom {
        name
    } else {
        rune_term::commands::canonical(name)
    };
    let builtin = rune_term::commands::find(name).is_some();
    if builtin && TURN_SAFE_COMMANDS.contains(&name) {
        TurnCommandKind::Run
    } else if builtin || custom {
        TurnCommandKind::Later
    } else {
        TurnCommandKind::Steer
    }
}

/// What a slash command needs while a turn holds the conversation.
pub(super) struct TurnCommands<'a> {
    /// The discovered custom commands.
    pub(super) commands: &'a rune_context::commands::Discovery,
    /// The provider name as configured.
    pub(super) provider: &'a str,
    /// The endpoint requests go to.
    pub(super) endpoint: &'a str,
    /// The workspace the session runs in.
    pub(super) workspace: &'a Utf8Path,
    /// Where themes and settings are saved.
    pub(super) paths: &'a Paths,
}

/// What to say of a line that is one word with a slash and no command, but nearly one.
/// A path that exists, and a word like no command, is a message.
pub(super) fn turn_command_mistyped(line: &str, context: &TurnCommands<'_>) -> Option<String> {
    let line = line.trim();
    let name = line.strip_prefix('/')?;
    let word = !name.is_empty() && !name.contains(char::is_whitespace);
    // `/Undo` is one, also where a file is called `undo` and case does not count.
    let known = rune_term::commands::canonical(&name.to_ascii_lowercase()).to_owned();
    let known = rune_term::commands::find(&known).is_some();
    let is_path = || Utf8Path::new(line).exists() || context.workspace.join(name).exists();
    if !word || !known && is_path() {
        return None;
    }
    let custom = context.commands.commands.iter();
    rune_term::commands::nearly(name, custom.map(|command| command.name.as_str()))
}

/// The notice for a command that has to wait for the turn to end.
pub(super) fn turn_command_later(name: &str) -> String {
    format!("/{name} is available when the turn has finished")
}

/// The notice for a /quit queued behind the running turn.
pub(super) fn turn_quit_queued() -> String {
    String::from("the session ends when this turn finishes; ctrl-c stops the turn now")
}

/// Runs a turn-safe command while a turn is in flight and returns the lines to
/// commit. Commands that need the conversation say they have to wait.
pub(super) fn turn_command(
    host: &SessionHost,
    context: &TurnCommands<'_>,
    name: &str,
    arguments: &str,
) -> Vec<String> {
    host.absorb_helper_usage();
    let info = host.info(context.provider, context.endpoint);
    let mut captured: Vec<u8> = Vec::new();
    let handled = match handle_command(
        name,
        arguments,
        context.commands,
        None,
        context.workspace,
        &info,
        &mut captured,
    ) {
        Ok(handled) => handled,
        Err(err) => return vec![error_note(&err)],
    };
    let mut lines = output_lines(&captured);
    let note =
        match handled {
            Handled::Continue => None,
            Handled::Effort(requested) => {
                let reply = set_effort(host, requested.as_deref());
                Some(
                    if requested.is_some() && reply.starts_with("effort set to") {
                        let from = if host.effort_starts_with_a_message() {
                            "your next message"
                        } else {
                            "the next request"
                        };
                        format!("{reply}; applies from {from}")
                    } else {
                        reply
                    },
                )
            }
            Handled::Permissions(requested) => {
                let reply = set_permissions(host, requested.as_deref());
                host.keep_choice();
                Some(reply)
            }
            Handled::Network(requested) => Some(set_network(host, requested.as_deref())),
            Handled::StatusLine(requested) => Some(set_statusline(host, requested.as_deref())),
            Handled::Theme(Some(theme)) => Some(set_theme_named(host, context.paths, &theme)),
            Handled::Theme(None) => Some(format!(
                "themes: {}; /theme <name> switches",
                theme_names(context.paths).join(", ")
            )),
            Handled::Tasks => {
                lines.extend(task_list(host));
                None
            }
            Handled::Aside(None) => Some(aside::USAGE.to_owned()),
            Handled::Aside(Some(question)) => Some(match aside::prepare(host, None, &question) {
                Ok(asked) => {
                    asked.send(&host.asides);
                    aside::ASKING.to_owned()
                }
                Err(err) => error_note(&err),
            }),
            Handled::Copy(_) if host.accessible => {
                Some("accessible mode: copy the reply from terminal scrollback".to_owned())
            }
            // The conversation belongs to the running turn, so `all` waits.
            Handled::Copy(arguments) if arguments == "all" => Some(turn_command_later("copy all")),
            Handled::Copy(arguments) => Some(copy_command(
                host,
                &arguments,
                turn_reply(host),
                no_conversation,
            )),
            Handled::Diff(path) => match review::diff_entries(host, path.as_deref(), true) {
                Ok(entries) => {
                    lines.extend(entries.into_iter().flat_map(|entry| {
                        entry.text.lines().map(str::to_owned).collect::<Vec<_>>()
                    }));
                    None
                }
                Err(line) => Some(line),
            },
            _ => Some(turn_command_later(name)),
        };
    lines.extend(note);
    lines
}

/// Returns the reply `/copy` takes during a turn: the newest committed
/// answer, or the answer being written when this turn has produced text.
fn turn_reply(host: &SessionHost) -> Option<String> {
    let partial = host.partial_answer();
    if !partial.trim().is_empty() {
        return Some(partial);
    }
    lock_value(&host.transcript)
        .iter()
        .rev()
        .find(|entry| entry.speaker == transcript::Speaker::Assistant)
        .map(|entry| entry.text.clone())
        .filter(|text| !text.trim().is_empty())
}

/// Commits one line of command output through the renderer.
pub(super) fn report(host: &SessionHost, sink: &mut LockedSink, line: &str) -> Result<Step> {
    flush_lines(host, sink, &output_lines(line.as_bytes()))?;
    Ok(Step::Continue)
}

/// The prompt `/init` sends, as a normal turn.
const INIT_PROMPT: &str =
    "Write an AGENTS.md file at the repository root for coding agents working here. Find out,
by reading files and running only read-only commands, and include only what you verified:
1. How to build, test, lint and format, as exact commands, and how to run one test.
2. The layout: the main directories and what each holds, in one line each.
3. Conventions the code follows that a newcomer would get wrong (error handling, naming,
   test placement), each with a file that shows it.
Keep it under 60 lines, plain Markdown, no marketing, no guesses. If AGENTS.md exists,
keep what is still true and correct the rest. Create or update it with a file tool.";

/// What handling a slash command decided.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) enum Handled {
    /// Carry on with the session.
    Continue,
    /// List the commands still running.
    Tasks,
    /// End the session.
    Exit,
    /// Place this text in the composer for review, with the model the next
    /// turn runs on when the command names one.
    Expand { text: String, model: Option<String> },
    /// Answer this question from the conversation without adding to it.
    Aside(Option<String>),
    /// Forget every recorded prompt.
    ClearHistory,
    /// Send later turns to this model.
    SetModel(String),
    /// Show the reasoning effort, or set it for the requests that follow.
    Effort(Option<String>),
    /// List the agent profiles, or switch the session to one.
    Agent(Option<String>),
    /// Show the mode and saved rules, switch the mode for the calls that
    /// follow, or delete a saved rule.
    Permissions(Option<String>),
    /// Copy this conversation into a new session and continue in the copy.
    Fork,
    /// Fork to before an earlier user message, chosen in a picker.
    Rewind(String),
    /// Enter plan mode, optionally with a task for the composer, or leave it.
    Plan(Option<String>),
    /// Show the spend limit, or set it in dollars, or turn it off.
    Budget(Option<String>),
    /// Show whether shell commands may use the network, or switch it.
    Network(Option<String>),
    /// List the MCP servers, or reconnect, log in to or disable one.
    Mcp(Option<String>),
    /// List the status row fields, or turn one on or off.
    StatusLine(Option<String>),
    /// Ask the user to choose a model from a list.
    PickModel,
    /// Put back the files the session changed.
    Undo,
    /// Undo also the files that changed outside the session as well as in it.
    UndoConfirm,
    /// Show what an undo would change without changing anything.
    UndoPreview,
    /// Put back what the last undo restored.
    Redo,
    /// Redo although files changed outside the session.
    RedoConfirm,
    /// Summarize older turns to free the context window.
    Compact,
    /// Show exact summarized and retained record counts without compacting.
    CompactPreview,
    /// Pin an explicit user constraint, or list current pins.
    Pin(Option<String>),
    /// Rebuild the instructions, skills and repository map now.
    Reload,
    /// Switch to the named theme, or choose one.
    Theme(Option<String>),
    /// Show what fills the context window.
    Context,
    /// Put the last reply, a code block of it or the conversation on the
    /// clipboard.
    Copy(String),
    /// Show the changes this session made, under a path when one is given.
    Diff(Option<String>),
    /// Write the conversation to a file, as Markdown, the event log, or HTML.
    Export(String),
    /// Start a fresh conversation in this terminal.
    NewSession,
    /// Give the session a new title.
    Rename(String),
    /// Switch to a saved session, chosen in a picker when no id is given.
    Resume(Option<String>),
    /// Set an explicit objective, or inspect the current one without changes.
    Goal(Option<GoalRequest>),
    /// Configure this terminal so Shift-Enter inserts a newline.
    TerminalSetup,
    /// Send the last failed or interrupted message again.
    Retry,
    /// Ask the model to write `AGENTS.md`.
    Init,
    /// Attach an image file to the next message.
    Image(String),
    /// Connect a provider or replace its key, inside the session.
    Connect(Option<String>),
}

/// What a `/goal` command with arguments asks for.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) struct GoalRequest {
    /// The new objective; absent when the judge is turned on for the active one.
    pub(super) objective: Option<String>,
    /// The objective's token budget.
    pub(super) budget: Option<u64>,
    /// Whether the objective is checked before a turn finishes.
    pub(super) judge: bool,
}

/// Printed for a `/goal --judge` that names no usable objective.
const GOAL_JUDGE_USAGE: &str = "usage: /goal --judge [--budget <tokens>] <text>";

/// What the input loop does after handling one line.
pub(super) enum Step {
    /// Carry on reading input.
    Continue,
    /// Leave the session.
    Exit,
    /// Ask the user to choose a model before continuing.
    PickModel(String),
    /// Ask the user to choose a theme.
    PickTheme,
    /// List the commands still running, with a picker where there are keys.
    Tasks,
    /// Send this message again as a new turn.
    Retry(String),
    /// The provider refused: offer to send the same request to another model,
    /// one of another provider first when `elsewhere`.
    AnotherModel {
        elsewhere: bool,
        /// When the limit that was reached resets, if that is known.
        resets: Option<std::time::SystemTime>,
    },
    /// Connect a provider, then maybe send the failed message again.
    Connect(Option<String>),
    /// Go on with this model, named without the list, and start the next session
    /// on it too when it is to be kept.
    UseModel { model: String, keep: bool },
    /// Go on with another connection and send this message there.
    MoveFirst {
        to: Box<super::reconnect::Destination>,
        text: String,
    },
    /// Put back files: undo, undo despite outside changes, or redo.
    Restore(RestoreAsk),
}

/// Handles a slash command.
///
/// An unknown command is reported and the loop continues, because a typo should
/// not end a session.
pub(super) fn handle_command<W: std::io::Write>(
    name: &str,
    arguments: &str,
    commands: &rune_context::commands::Discovery,
    history: Option<&crate::prompt_history::History>,
    self_workspace: &Utf8Path,
    info: &SessionInfo<'_>,
    output: &mut W,
) -> Result<Handled> {
    // A command somebody wrote comes before another name of one of ours.
    let name = if commands.commands.iter().any(|command| command.name == name) {
        name
    } else {
        rune_term::commands::canonical(name)
    };
    match name {
        "quit" => Ok(Handled::Exit),
        // A model named inline is taken as given rather than checked against a
        // catalog, because an endpoint may serve a model it does not advertise
        // and a typo is visible in the status line right after.
        "model" => {
            let requested = arguments.trim();
            if requested.is_empty() {
                return Ok(Handled::PickModel);
            }
            Ok(Handled::SetModel(requested.to_owned()))
        }
        "budget" => Ok(Handled::Budget(
            (!arguments.trim().is_empty()).then(|| arguments.trim().to_owned()),
        )),
        "network" => Ok(Handled::Network(
            (!arguments.trim().is_empty()).then(|| arguments.trim().to_owned()),
        )),
        "mcp" => Ok(Handled::Mcp(
            (!arguments.trim().is_empty()).then(|| arguments.trim().to_owned()),
        )),
        "statusline" => Ok(Handled::StatusLine(
            (!arguments.trim().is_empty()).then(|| arguments.trim().to_owned()),
        )),
        "plan" => Ok(Handled::Plan(
            (!arguments.trim().is_empty()).then(|| arguments.trim().to_owned()),
        )),
        "fork" => Ok(Handled::Fork),
        "rewind" => Ok(Handled::Rewind(arguments.trim().to_owned())),
        "permissions" => Ok(Handled::Permissions(
            (!arguments.trim().is_empty()).then(|| arguments.trim().to_owned()),
        )),
        "effort" => Ok(Handled::Effort(
            (!arguments.trim().is_empty()).then(|| arguments.trim().to_ascii_lowercase()),
        )),
        "agent" => Ok(Handled::Agent(
            (!arguments.trim().is_empty()).then(|| arguments.trim().to_owned()),
        )),
        "compact" if arguments.trim() == "preview" => Ok(Handled::CompactPreview),
        "compact" => Ok(Handled::Compact),
        "btw" => Ok(Handled::Aside(
            (!arguments.trim().is_empty()).then(|| arguments.trim().to_owned()),
        )),
        "reload" => Ok(Handled::Reload),
        "context" => Ok(Handled::Context),
        "theme" => Ok(Handled::Theme(
            (!arguments.trim().is_empty()).then(|| arguments.trim().to_owned()),
        )),
        "pin" => Ok(Handled::Pin(
            (!arguments.trim().is_empty()).then(|| arguments.to_owned()),
        )),
        // Read-only view of this saved branch. CLI forks create independent
        // sessions that can be selected with resume.
        "tree" => {
            let state = session_log::inspect(&Paths::from_process(), &info.session_id.parse()?)?;
            let tree = session_log::tree_of(&state);
            let _ = writeln!(output, "{}", session_log::render_tree(&tree, &state));
            Ok(Handled::Continue)
        }
        "copy" => Ok(Handled::Copy(arguments.trim().to_owned())),
        "diff" => Ok(Handled::Diff(
            (!arguments.trim().is_empty()).then(|| arguments.trim().to_owned()),
        )),
        "export" => Ok(Handled::Export(arguments.trim().to_owned())),
        "tasks" => Ok(Handled::Tasks),
        "terminal-setup" => Ok(Handled::TerminalSetup),
        "retry" => Ok(Handled::Retry),
        "init" => Ok(Handled::Init),
        "image" => Ok(Handled::Image(arguments.trim().to_owned())),
        "connect" => Ok(Handled::Connect(
            (!arguments.trim().is_empty()).then(|| arguments.trim().to_owned()),
        )),
        "new" => Ok(Handled::NewSession),
        "undo" if arguments.trim() == "preview" => Ok(Handled::UndoPreview),
        "undo" if arguments.trim() == "confirm" => Ok(Handled::UndoConfirm),
        "undo" if arguments.trim().is_empty() => Ok(Handled::Undo),
        "redo" if arguments.trim() == "confirm" => Ok(Handled::RedoConfirm),
        "redo" if arguments.trim().is_empty() => Ok(Handled::Redo),
        // Half a word is no reason to go back at once.
        "undo" | "redo" => {
            let _ = writeln!(output, "{}", crate::checkpoint::usage(name == "redo"));
            Ok(Handled::Continue)
        }
        "resume" => {
            let id = arguments.trim();
            Ok(Handled::Resume((!id.is_empty()).then(|| id.to_owned())))
        }
        "rename" => {
            let title = arguments.trim();
            if title.is_empty() {
                let _ = writeln!(output, "usage: /rename <title>");
                return Ok(Handled::Continue);
            }
            Ok(Handled::Rename(title.to_owned()))
        }
        "goal" => {
            let arguments = arguments.trim();
            if arguments.is_empty() {
                return Ok(Handled::Goal(None));
            }
            // The options come first, in any order; the rest is the objective.
            let (mut judge, mut budget, mut rest) = (false, None, arguments);
            let usable = loop {
                let (word, after) = rest
                    .split_once(char::is_whitespace)
                    .map_or((rest, ""), |(word, after)| (word, after.trim_start()));
                match word {
                    "--judge" => (judge, rest) = (true, after),
                    "--budget" => {
                        let (count, after) = after
                            .split_once(char::is_whitespace)
                            .map_or((after, ""), |(count, after)| (count, after.trim_start()));
                        budget = count.parse::<u64>().ok().filter(|count| *count > 0);
                        rest = after;
                        if budget.is_none() {
                            break false;
                        }
                    }
                    _ => break !rest.is_empty() || judge && budget.is_none(),
                }
            };
            if !usable {
                let usage = if arguments.split_whitespace().any(|word| word == "--judge") {
                    GOAL_JUDGE_USAGE
                } else {
                    "usage: /goal --budget <tokens> <text>"
                };
                let _ = writeln!(output, "{usage}");
                return Ok(Handled::Continue);
            }
            Ok(Handled::Goal(Some(GoalRequest {
                objective: (!rest.is_empty()).then(|| rest.to_owned()),
                budget,
                judge,
            })))
        }
        "status" => {
            let _ = writeln!(output, "{}", render_status(info));
            Ok(Handled::Continue)
        }
        "cost" => {
            let _ = writeln!(output, "{}", render_cost(info));
            Ok(Handled::Continue)
        }
        "settings" => {
            let _ = writeln!(output, "{}", render_settings(info));
            Ok(Handled::Continue)
        }
        "skills" => {
            let found = crate::skills_cmd::list(&Paths::from_process(), self_workspace)?;
            let _ = write!(output, "{}", crate::skills_cmd::render_names(&found));
            Ok(Handled::Continue)
        }
        "history" => {
            let Some(history) = history else {
                let _ = writeln!(output, "no prompt history is available");
                return Ok(Handled::Continue);
            };
            // `here` scopes recall to the workspace the session is running in,
            // which is what a composer offers; anything else is read as a
            // session identifier.
            let entries = match arguments.trim() {
                "" => history.entries(),
                "here" => history.for_workspace(self_workspace),
                "clear" => {
                    // Clearing needs the mutable handle, so it is handled by the
                    // caller, which owns it.
                    return Ok(Handled::ClearHistory);
                }
                session => history.for_session(session),
            };
            if entries.is_empty() {
                // The path is named so a user can find or remove the file, and
                // so an empty result is distinguishable from a missing file.
                let _ = writeln!(output, "no prompts recorded in {}", history.path());
            }
            for (index, entry) in entries.iter().enumerate() {
                let _ = writeln!(output, "{:>4}  {}", index.saturating_add(1), entry.text);
            }
            if !entries.is_empty() {
                let _ = writeln!(
                    output,
                    "\n{} prompt(s) recorded in {}",
                    history.len(),
                    history.path()
                );
            }
            Ok(Handled::Continue)
        }
        "help" => {
            let _ = writeln!(output, "{}", help_page(None, commands));
            Ok(Handled::Continue)
        }
        other => {
            let Some(command) = commands.commands.iter().find(|c| c.name == other) else {
                let custom = commands.commands.iter().map(|c| c.name.as_str());
                let _ = writeln!(output, "{}", rune_term::commands::unknown(other, custom));
                return Ok(Handled::Continue);
            };
            let expanded = rune_context::commands::split_arguments(arguments)
                .and_then(|parts| command.expand(&parts));
            match expanded {
                Ok(text) => Ok(Handled::Expand {
                    text,
                    model: command.model.clone(),
                }),
                Err(err) => {
                    let _ = writeln!(output, "{err}");
                    if let Some(hint) = err.hint() {
                        let _ = writeln!(output, "hint: {hint}");
                    }
                    Ok(Handled::Continue)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use camino::Utf8PathBuf;
    use rune_agent::history::History;
    use rune_net::transport::Endpoint;
    use rune_term::shell::{Action, ExitReason, Input, ScriptedSource, Shell};

    use super::*;
    use crate::session::test_support::{empty_commands, prepare_next, test_host, test_info};

    fn goal(objective: Option<&str>, budget: Option<u64>, judge: bool) -> Handled {
        Handled::Goal(Some(GoalRequest {
            objective: objective.map(str::to_owned),
            budget,
            judge,
        }))
    }

    #[test]
    fn a_judge_goal_with_a_bad_budget_prints_the_judge_usage() {
        let mut output = Vec::new();
        let handled = handle_command(
            "goal",
            "--judge --budget 0 work",
            &empty_commands(),
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut output,
        )
        .expect("command");
        assert_eq!(handled, Handled::Continue);
        assert_eq!(
            String::from_utf8(output).expect("utf8"),
            format!("{GOAL_JUDGE_USAGE}\n")
        );
    }

    #[test]
    fn budgeted_goal_dispatch_requires_an_explicit_positive_budget_and_objective() {
        for (arguments, expected) in [
            ("", Handled::Goal(None)),
            (
                "Fix café parsing",
                goal(Some("Fix café parsing"), None, false),
            ),
            (
                "--budget 30 Fix café parsing",
                goal(Some("Fix café parsing"), Some(30), false),
            ),
            ("--judge", goal(None, None, true)),
            ("--judge Fix it", goal(Some("Fix it"), None, true)),
            (
                "--judge --budget 30 Fix it",
                goal(Some("Fix it"), Some(30), true),
            ),
            (
                "--budget 30 --judge  Fix it --judge",
                goal(Some("Fix it --judge"), Some(30), true),
            ),
            ("--budget 30 --judge", Handled::Continue),
            ("--budget --judge Fix it", Handled::Continue),
            ("--judge --budget 0 work", Handled::Continue),
            ("--judge --budget 30", Handled::Continue),
            ("--budget 0 work", Handled::Continue),
            ("--budget -1 work", Handled::Continue),
            ("--budget 18446744073709551616 work", Handled::Continue),
            ("--budget nope work", Handled::Continue),
            ("--budget 30", Handled::Continue),
        ] {
            let mut output = Vec::new();
            assert_eq!(
                handle_command(
                    "goal",
                    arguments,
                    &empty_commands(),
                    None,
                    Utf8Path::new("/w"),
                    &test_info(),
                    &mut output
                )
                .expect("command"),
                expected
            );
            assert_eq!(!output.is_empty(), expected == Handled::Continue);
        }
    }

    #[test]
    fn the_shell_reports_an_unknown_command_without_leaving() {
        let mut output = Vec::new();
        let action = handle_command(
            "nope",
            "",
            &empty_commands(),
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut output,
        )
        .expect("handled");
        assert_eq!(action, Handled::Continue);
        let text = String::from_utf8_lossy(&output);
        assert!(text.contains("unknown command"), "{text}");
        assert!(text.contains("/help"), "{text}");
    }

    #[test]
    fn naming_a_model_inline_asks_for_a_switch() {
        let mut output = Vec::new();
        let action = handle_command(
            "model",
            "vendor/name",
            &empty_commands(),
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut output,
        )
        .expect("handled");
        assert_eq!(action, Handled::SetModel("vendor/name".to_owned()));
    }

    #[test]
    fn the_plural_models_spelling_means_the_same_thing() {
        // Reaching for the plural is what most people do first, and refusing it
        // would teach nothing.
        let mut output = Vec::new();
        let action = handle_command(
            "models",
            "",
            &empty_commands(),
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut output,
        )
        .expect("handled");
        assert_eq!(action, Handled::PickModel);

        let mut output = Vec::new();
        let action = handle_command(
            "models",
            "beta-1",
            &empty_commands(),
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut output,
        )
        .expect("handled");
        assert_eq!(action, Handled::SetModel("beta-1".to_owned()));
    }

    #[test]
    fn a_bare_model_command_asks_for_the_picker() {
        // The whole point of the command without an argument is the list, so a
        // bare invocation must not be read as switching to the empty model.
        let mut output = Vec::new();
        let action = handle_command(
            "model",
            "   ",
            &empty_commands(),
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut output,
        )
        .expect("handled");
        assert_eq!(action, Handled::PickModel);
    }

    #[test]
    fn pin_dispatch_preserves_exact_arguments_and_supports_listing() {
        for arguments in ["", "  Keep café and 日本語.\nNever commit.  "] {
            let mut output = Vec::new();
            assert_eq!(
                handle_command(
                    "pin",
                    arguments,
                    &empty_commands(),
                    None,
                    Utf8Path::new("/w"),
                    &test_info(),
                    &mut output,
                )
                .expect("dispatch"),
                Handled::Pin((!arguments.is_empty()).then(|| arguments.to_owned()))
            );
        }
        assert!(rune_term::commands::find("pin").is_some());
    }

    #[test]
    fn the_copy_and_new_commands_are_recognized() {
        for (name, expected) in [
            ("copy", Handled::Copy(String::new())),
            ("new", Handled::NewSession),
            ("fork", Handled::Fork),
        ] {
            let mut output = Vec::new();
            let action = handle_command(
                name,
                "",
                &empty_commands(),
                None,
                Utf8Path::new("/w"),
                &test_info(),
                &mut output,
            )
            .expect("handled");
            assert_eq!(action, expected, "/{name}");
        }
    }

    #[test]
    fn terminal_setup_is_a_listed_command() {
        assert!(rune_term::commands::find("terminal-setup").is_some());
        let mut output = Vec::new();
        let action = handle_command(
            "terminal-setup",
            "",
            &empty_commands(),
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut output,
        )
        .expect("handled");
        assert_eq!(action, Handled::TerminalSetup);
        assert!(output.is_empty());
    }

    #[test]
    fn the_help_text_names_the_commands_that_exist() {
        // A command that is handled but unlisted is one nobody finds.
        let mut output = Vec::new();
        handle_command(
            "help",
            "",
            &empty_commands(),
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut output,
        )
        .expect("handled");
        let text = String::from_utf8_lossy(&output);
        for command in [
            "/model",
            "/settings",
            "/status",
            "/cost",
            "/compact",
            "/undo",
            "/copy",
            "/new",
            "/rename",
            "/tree",
        ] {
            assert!(text.contains(command), "{command} is missing from: {text}");
        }
    }

    #[test]
    fn the_quit_command_leaves_the_shell() {
        let mut output = Vec::new();
        assert_eq!(
            handle_command(
                "quit",
                "",
                &empty_commands(),
                None,
                Utf8Path::new("/w"),
                &test_info(),
                &mut output
            )
            .expect("handled"),
            Handled::Exit
        );
        assert_eq!(
            handle_command(
                "exit",
                "",
                &empty_commands(),
                None,
                Utf8Path::new("/w"),
                &test_info(),
                &mut output
            )
            .expect("handled"),
            Handled::Exit
        );
    }

    #[test]
    fn help_lists_ignored_directives_once() {
        let mut discovery = rune_context::commands::Discovery::default();
        for (name, ignored) in [
            (
                "commit",
                vec![
                    "frontmatter key allowed-tools".to_owned(),
                    "!`command` lines (2)".to_owned(),
                ],
            ),
            ("plain", Vec::new()),
        ] {
            discovery.commands.push(rune_context::commands::Command {
                name: name.to_owned(),
                description: "does a thing".to_owned(),
                argument_hint: None,
                body: "Body".to_owned(),
                model: None,
                ignored,
                origin: rune_context::commands::Origin::Project,
                source: None,
            });
        }

        let mut output = Vec::new();
        handle_command(
            "help",
            "",
            &discovery,
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut output,
        )
        .expect("handled");
        let text = String::from_utf8_lossy(&output);
        let lines: Vec<&str> = text
            .lines()
            .filter(|line| line.contains("ignored"))
            .collect();
        assert_eq!(
            lines,
            ["  /commit: ignored frontmatter key allowed-tools, !`command` lines (2)"],
            "{text}"
        );
        let listing = text.find("/plain").expect("listing");
        let notice = text.find("/commit: ignored").expect("notice");
        assert!(listing < notice, "the notice follows the listing: {text}");
    }

    #[test]
    fn a_command_with_an_unterminated_quote_expands_nothing() {
        let mut discovery = rune_context::commands::Discovery::default();
        discovery.commands.push(rune_context::commands::Command {
            name: "fix".to_owned(),
            description: "Fix it".to_owned(),
            argument_hint: None,
            body: "Fix $ARGUMENTS".to_owned(),
            model: Some("claude-haiku-4-5".to_owned()),
            ignored: Vec::new(),
            origin: rune_context::commands::Origin::Project,
            source: None,
        });

        let mut output = Vec::new();
        let handled = handle_command(
            "fix",
            "\"open",
            &discovery,
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut output,
        )
        .expect("handled");
        assert_eq!(handled, Handled::Continue);
        let text = String::from_utf8_lossy(&output);
        assert!(text.contains("unterminated quote"), "{text}");
        assert!(text.contains("hint: close the quote"), "{text}");

        let quoted = handle_command(
            "fix",
            "\"two words\" three",
            &discovery,
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut Vec::new(),
        )
        .expect("handled");
        assert_eq!(
            quoted,
            Handled::Expand {
                text: "Fix two words three".to_owned(),
                model: Some("claude-haiku-4-5".to_owned()),
            }
        );
    }

    #[test]
    fn a_question_during_a_turn_joins_its_last_request() {
        use crate::helper_usage::fixture::{answer_one, anthropic_reply};
        let (port, body) = answer_one(anthropic_reply("It is forty-two.", "end_turn"));
        let mut host = test_host();
        host.dialect = Box::new(rune_net::anthropic::Anthropic);
        host.permission_settings.provider = rune_core::config::Provider::Anthropic;
        *lock_value(&host.endpoint) = Endpoint::new(format!("http://127.0.0.1:{port}"), "k");
        let discovery = empty_commands();
        let paths = Paths::resolve(Some("/tmp"), None, None, None, Some("/tmp/rune-state"));
        let context = TurnCommands {
            commands: &discovery,
            provider: "anthropic",
            endpoint: "e",
            workspace: Utf8Path::new("/w"),
            paths: &paths,
        };
        // Nothing has been sent, so there is nothing to join.
        let early = turn_command(&host, &context, "btw", "why?");
        assert!(early[0].contains("has not sent anything yet"), "{early:?}");
        assert_eq!(turn_command(&host, &context, "btw", ""), [aside::USAGE]);

        let mut history = History::new();
        history.push_user("find the answer");
        prepare_next(&host, &mut history);
        assert_eq!(
            turn_command(&host, &context, "btw", "why?"),
            [aside::ASKING]
        );
        let body: serde_json::Value =
            serde_json::from_str(&body.join().expect("one request")).expect("body");
        let sent = body["messages"].to_string();
        let asked = sent.find("why?").expect("the question");
        assert!(
            sent.find("find the answer").expect("the turn") < asked,
            "{sent}"
        );
        assert_eq!(body["system"][0]["text"], "Be brief.");

        let started = std::time::Instant::now();
        while !host.show_asides() {
            assert!(started.elapsed().as_secs() < 20, "no answer landed");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!host.asides.pending());
        assert_eq!(history.len(), 1);
        assert_eq!(
            lock_value(&host.costs.totals).requests,
            1,
            "it was not counted"
        );
    }

    #[test]
    fn turn_safe_commands_are_recognised() {
        assert_eq!(turn_command_kind("status", false), TurnCommandKind::Run);
        assert_eq!(turn_command_kind("effort", false), TurnCommandKind::Run);
        assert_eq!(turn_command_kind("tasks", false), TurnCommandKind::Run);
        assert_eq!(turn_command_kind("model", false), TurnCommandKind::Later);
        assert_eq!(turn_command_kind("compact", false), TurnCommandKind::Later);
        assert_eq!(turn_command_kind("greet", true), TurnCommandKind::Later);
        // These work at the prompt without being listed, so they are no message.
        for name in ["exit", "settings", "login", "models"] {
            assert_eq!(turn_command_kind(name, false), TurnCommandKind::Later);
        }
        // A partial name or a path is text for the model.
        assert_eq!(turn_command_kind("stat", false), TurnCommandKind::Steer);
        assert_eq!(turn_command_kind("usr/bin", false), TurnCommandKind::Steer);
        let discovery = empty_commands();
        let paths = Paths::resolve(Some("/tmp"), None, None, None, Some("/tmp/rune-state"));
        let folder = tempfile::tempdir().expect("temp");
        std::fs::create_dir(folder.path().join("udno")).expect("folder");
        let typed = |line: &str, workspace: &str| {
            let context = TurnCommands {
                commands: &discovery,
                provider: "p",
                endpoint: "e",
                workspace: Utf8Path::new(workspace),
                paths: &paths,
            };
            turn_command_mistyped(line, &context)
        };
        assert_eq!(
            typed("/udno", "/w").as_deref(),
            Some("unknown command `/udno`; did you mean /undo?")
        );
        for message in ["/udno it", "/nope", "/", "udno", "/usr/bin"] {
            assert_eq!(typed(message, "/w"), None, "{message}");
        }
        let folder = folder.path().to_str().expect("utf8");
        assert_eq!(
            typed("/udno", folder),
            None,
            "a folder of that name is there"
        );
        std::fs::create_dir(Utf8Path::new(folder).join("Undo")).expect("folder");
        assert_eq!(
            typed("/Undo", folder).as_deref(),
            Some("unknown command `/Undo`; did you mean /undo?")
        );
        for name in TURN_SAFE_COMMANDS {
            assert!(
                rune_term::commands::find(name).is_none()
                    || turn_command_kind(name, false) == TurnCommandKind::Run,
                "{name}"
            );
        }
        assert_eq!(
            Input::parse("/status extra"),
            Input::Command {
                name: "status".to_owned(),
                arguments: "extra".to_owned()
            }
        );
    }

    #[test]
    fn a_user_command_expands_for_review_instead_of_running() {
        let mut discovery = rune_context::commands::Discovery::default();
        discovery.commands.push(rune_context::commands::Command {
            name: "fix".to_owned(),
            description: "Fix it".to_owned(),
            argument_hint: None,
            body: "Fix $1 now".to_owned(),
            model: None,
            ignored: Vec::new(),
            origin: rune_context::commands::Origin::Project,
            source: None,
        });

        let mut output = Vec::new();
        let handled = handle_command(
            "fix",
            "parser",
            &discovery,
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut output,
        )
        .expect("handled");
        assert_eq!(
            handled,
            Handled::Expand {
                text: "Fix parser now".to_owned(),
                model: None,
            }
        );
    }

    #[test]
    fn a_command_missing_its_argument_reports_instead_of_expanding() {
        let mut discovery = rune_context::commands::Discovery::default();
        discovery.commands.push(rune_context::commands::Command {
            name: "fix".to_owned(),
            description: "Fix it".to_owned(),
            argument_hint: None,
            body: "Fix $1 now".to_owned(),
            model: None,
            ignored: Vec::new(),
            origin: rune_context::commands::Origin::Project,
            source: None,
        });

        let mut output = Vec::new();
        let handled = handle_command(
            "fix",
            "",
            &discovery,
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut output,
        )
        .expect("handled");
        assert_eq!(handled, Handled::Continue);
        let text = String::from_utf8_lossy(&output);
        assert!(text.contains("$1"), "{text}");
    }

    #[test]
    fn help_reports_a_command_file_that_was_skipped() {
        let mut discovery = rune_context::commands::Discovery::default();
        discovery.warnings.push(rune_context::commands::Warning {
            path: Utf8PathBuf::from("/p/.rune/commands/help.md"),
            reason: "`/help` is a built-in command, so this file was skipped".to_owned(),
        });

        let mut output = Vec::new();
        handle_command(
            "help",
            "",
            &discovery,
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut output,
        )
        .expect("handled");
        let text = String::from_utf8_lossy(&output);
        assert!(text.contains("skipped"), "{text}");
        assert!(text.contains("built-in"), "{text}");
    }

    #[test]
    fn help_lists_the_commands() {
        let mut output = Vec::new();
        handle_command(
            "help",
            "",
            &empty_commands(),
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut output,
        )
        .expect("handled");
        let text = String::from_utf8_lossy(&output);
        assert!(text.contains("/help"));
        assert!(text.contains("/quit"));
    }

    #[test]
    fn a_session_driven_by_a_script_runs_every_line() {
        let mut source = ScriptedSource::new(["first", "second", "/quit", "never"]);
        let mut seen = 0_usize;
        {
            let mut shell = Shell::new(&mut source);
            let reason = shell
                .run(|input| {
                    seen = seen.saturating_add(1);
                    match input {
                        Input::Command { name, .. } if name == "quit" => Ok(Action::Exit),
                        _ => Ok(Action::Continue),
                    }
                })
                .expect("ran");
            assert_eq!(reason, ExitReason::Requested);
        }
        // The line after the exit was never read.
        assert_eq!(seen, 3);
    }
}

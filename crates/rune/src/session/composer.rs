//! The prompt while no turn runs: keys, drafts, pastes and images, until
//! something is submitted.

use std::sync::Mutex;

use camino::{Utf8Path, Utf8PathBuf};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::paths::Paths;
use rune_term::footer::UiState;
use rune_term::input::KeyAction;
use rune_term::shell::Input;
use rune_term::theme::Slot;
use rune_term::transcript;
use rune_tools::contract::ExecutionContext;

use super::answer::{QUIET, Quiet};
use super::completing::{
    CommandCandidate, CommandValues, command_values, completion_matches, completion_rows,
    matching_values, open_completion, value_key, value_query, value_rows,
};
use super::line::typed_line;
use super::mentions::{
    INDEX_POLL, Mentions, line_range_block, mention_key, mention_rows, mentions,
    path_completion_rows, path_key, split_line_range,
};
use super::models::{cycle_effort, cycle_model};
use super::permissions::cycle_mode;
use super::plan_ready::{PlanCard, PlanKey};
use super::prompt_search::{RecordedPrompts, search_prompt_history};
use super::screen::{LiveSink, RowKind, sync_layout};
use super::setup::draft_rows;
use super::text::{shorten, styled};
use super::turn_report::{Recovery, retry_on_enter};
use super::turns::{Queued, leaves};
use super::viewer::{TranscriptScreen, view_transcript};
use super::{SessionHost, lock_value, setup};

/// What is typed at the idle prompt and not sent yet.
#[derive(Default)]
pub(super) struct Drafts {
    /// Drafts cleared by Escape or Control-C, newest last, for Up to recall.
    cleared: Mutex<std::collections::VecDeque<String>>,
    /// How many messages an earlier session left unsent, which are among them.
    left: std::sync::atomic::AtomicUsize,
    /// The message handed over last, while it is not in the session's log yet.
    pub(super) sending: Mutex<Option<String>>,
    /// When a first Escape over a typed draft armed the interrupt.
    escape_armed: Mutex<Option<std::time::Instant>>,
    /// Whether the last key pressed during a turn was an Enter that became a line break
    /// of the draft.
    line_broken: std::sync::atomic::AtomicBool,
    /// Whether the idle caret touches a paste chip, which Ctrl-O expands.
    pub(super) on_chip: std::sync::atomic::AtomicBool,
    /// What the next submitted prompt is echoed as, when not its own text.
    pub(super) echo_as: Mutex<Option<String>>,
    /// Saves what is typed and not sent, when keys are read.
    pub(super) autosave: Mutex<Option<crate::draft::Autosave>>,
    /// The image files of the prompt just submitted.
    pub(super) pending_images: Mutex<Vec<std::path::PathBuf>>,
}

/// How many cleared drafts Up can bring back.
const CLEARED_DRAFTS: usize = 10;

impl SessionHost {
    /// Keeps a draft the user cleared, so Up can bring it back.
    pub(super) fn save_cleared(&self, text: &str) {
        if text.trim().is_empty() {
            return;
        }
        let mut cleared = lock_value(&self.drafts.cleared);
        cleared.push_back(text.to_owned());
        let left = self.drafts.left.load(std::sync::atomic::Ordering::Relaxed);
        while cleared.len() > left.saturating_add(CLEARED_DRAFTS) {
            cleared.pop_front();
        }
    }

    /// Puts what an earlier session left unsent where Up finds it, and says so. It is
    /// never put in the prompt: somebody may be typing there already, who would send
    /// both as one message.
    pub(super) fn take_up_left(&self, left: Vec<String>) -> Option<String> {
        /// Columns of the message that are shown.
        const SHOWN: usize = 50;
        // The card of a session without a provider has that key.
        let how = if self.setup.is_connected() {
            "up"
        } else {
            "esc, then up"
        };
        let said = match left.as_slice() {
            [] => return None,
            [one] => {
                let line = one.split_whitespace().collect::<Vec<_>>().join(" ");
                let line = shorten(&transcript::sanitize(&line), SHOWN, self.ascii);
                format!("not sent last time: \"{line}\"; {how} brings it back")
            }
            more => format!(
                "{} messages were not sent last time; {how} brings them back, the last one first",
                more.len()
            ),
        };
        self.keep_for_up(left);
        Some(said)
    }

    /// Puts messages that were not sent, oldest first, where Up finds them. However many
    /// they are, all stay, and they outlast a session that is ended.
    pub(super) fn keep_for_up(&self, messages: Vec<String>) {
        self.drafts
            .left
            .fetch_add(messages.len(), std::sync::atomic::Ordering::Relaxed);
        if let Some(autosave) = lock_value(&self.drafts.autosave).as_mut() {
            autosave.keep(&messages);
        }
        lock_value(&self.drafts.cleared).extend(messages);
    }

    /// The prompts Up walks: the recorded ones, then the cleared drafts.
    pub(super) fn recall_list(&self, prompts: &[String]) -> Vec<String> {
        let mut list = prompts.to_vec();
        for text in lock_value(&self.drafts.cleared).iter() {
            if list.last() != Some(text) {
                list.push(text.clone());
            }
        }
        list
    }

    /// Shows the second-Escape hint for as long as the gesture waits.
    pub(super) fn arm_escape_hint(&self, armed: bool) {
        *lock_value(&self.drafts.escape_armed) = armed.then(std::time::Instant::now);
    }

    /// Says until the next key of a turn that an Enter did not send, when it did not.
    pub(super) fn note_line_break(&self, kept: bool) {
        self.drafts
            .line_broken
            .store(kept, std::sync::atomic::Ordering::Relaxed);
    }

    /// The hint row's text while a first Escape waits for its second, or after an
    /// Enter that did not send.
    pub(super) fn gesture_hint(&self) -> Option<&'static str> {
        let armed = lock_value(&self.drafts.escape_armed)
            .is_some_and(|at| at.elapsed() <= rune_term::shell::ESCAPE_CANCEL_WINDOW);
        if armed {
            Some("esc again stops")
        } else {
            self.drafts
                .line_broken
                .load(std::sync::atomic::Ordering::Relaxed)
                .then_some(ENTER_WAS_PASTE)
        }
    }

    /// Shows a one-time hint as a dim committed row, at most one per turn.
    pub(super) fn offer_hint(&self, hint: crate::hints::Hint) {
        use std::sync::atomic::Ordering;
        if self.hint_shown.load(Ordering::Relaxed) {
            return;
        }
        // Line input has no Tab, Ctrl-O or Escape gestures, so only the hints
        // about typed text apply there.
        let typed = matches!(
            hint,
            crate::hints::Hint::Mention | crate::hints::Hint::Judge
        );
        if self.accessible && !typed {
            return;
        }
        let Some(text) = lock_value(&self.hints).offer(hint) else {
            return;
        };
        self.hint_shown.store(true, Ordering::Relaxed);
        if self.accessible {
            self.commit_lines(&[format!("Hint: {text}")]);
            return;
        }
        let dim = self.theme().sgr(Slot::Dim, self.depth);
        let room = usize::from(self.width()).saturating_sub(3).max(1);
        let lines = rune_term::width::wrap(&format!("tip: {text}"), room);
        let rows: Vec<String> = lines
            .iter()
            .map(|line| styled(&dim, &format!("  {line}")))
            .collect();
        self.commit_lines(&rows);
    }

    /// Keeps on disk what was typed and is not sent: `draft`, and what waits for its
    /// turn. Returns how long until it is written, where that is not at once.
    pub(super) fn keep_typed(&self, draft: &str) -> Option<std::time::Duration> {
        self.with_waiting(|autosave, waiting| autosave.observe(waiting, draft))
            .flatten()
    }

    /// The same without waiting for its time.
    pub(super) fn keep_typed_now(&self, draft: &str) {
        self.with_waiting(|autosave, waiting| autosave.flush(waiting, draft));
    }

    /// The same before a `key` that may open something the prompt waits behind.
    pub(super) fn keep_typed_at(&self, key: KeyAction, reader: &rune_term::input::KeyReader) {
        use KeyAction::{Ignored, Queue, Submit};
        if !matches!(key, Ignored | Queue | Submit) {
            self.keep_typed_now(&reader.expanded_line());
        }
    }

    /// Leaves what was not sent to the next session, and says so.
    pub(super) fn leave_unsent(&self, draft: &str) -> Option<&'static str> {
        self.with_waiting(|autosave, waiting| {
            autosave.close(waiting, draft);
            !(waiting.is_empty() && draft.trim().is_empty())
        })?
        .then_some("what was not sent is kept: up brings it back next time")
    }

    fn with_waiting<T>(
        &self,
        body: impl FnOnce(&mut crate::draft::Autosave, &[&str]) -> T,
    ) -> Option<T> {
        let mut autosave = lock_value(&self.drafts.autosave);
        let autosave = autosave.as_mut()?;
        let sending = lock_value(&self.drafts.sending).clone();
        let steered = lock_value(&self.lanes.steered).clone();
        let queued = lock_value(&self.lanes.queued);
        let waiting: Vec<&str> = sending
            .iter()
            .chain(&steered)
            .map(String::as_str)
            .chain(
                queued
                    .iter()
                    .filter(|one| !leaves(one))
                    .map(|one| one.text.as_str()),
            )
            .collect();
        Some(body(autosave, &waiting))
    }

    /// Records that a hinted feature was used, so its hint stops.
    pub(super) fn hint_used(&self, hint: crate::hints::Hint) {
        lock_value(&self.hints).used(hint);
    }
}

/// Makes these messages the draft, one after the other, their images attached.
pub(super) fn put_in_draft(reader: &mut rune_term::input::KeyReader, messages: &[Queued]) {
    reader.replace("");
    for message in messages {
        if message.text.trim().is_empty() {
            continue;
        }
        if !reader.line().is_empty() {
            reader.type_ahead("\n\n");
        }
        let mut rest = message.text.as_str();
        for (path, bytes, label) in &message.images {
            if let Some((before, after)) = rest.split_once(label.as_str()) {
                reader.type_ahead(before);
                reader.attach_image(path.clone(), *bytes);
                rest = after;
            }
        }
        reader.type_ahead(rest);
    }
}

/// Uses the same terminal ownership as the transcript to keep worker output
/// away from the editor and preserve the main screen underneath it.
pub(super) fn edit_draft(reader: &mut rune_term::input::KeyReader, host: &SessionHost) {
    let screen = {
        let _frame = host
            .screen
            .frame
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        host.screen
            .transcript_open
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let screen = TranscriptScreen(host);
        host.show(b"\x1b[?1049h\x1b[0m\x1b[2J\x1b[H\x1b[?25h");
        rune_term::modes::mark(|modes| modes.alternate_screen = true);
        screen
    };
    let result = reader.edit_external();
    if let Ok(mut typed) = host.typed.lock() {
        *typed = (reader.line().to_owned(), reader.column());
    }
    drop(screen);
    if let Err(error) = result {
        let _frame = host
            .screen
            .frame
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (prompt, caret) = draft_rows(
            &prompt_marker(host),
            reader.line(),
            reader.column(),
            usize::from(host.width()),
        );
        let message = format!("external editor failed: {error}");
        let lines = host.spaced(RowKind::Notice, &[transcript::sanitize(&message)]);
        if let Ok(painted) = host.paint(&lines, None, &prompt, &[], caret) {
            host.show(&painted);
        }
    }
}

/// Waits for a line to be submitted, drawing the prompt as it is typed.
///
/// Returns the submitted input, or `None` when the user asked to leave. The
/// cursor is placed at the editor's caret within the visible draft.
///
/// `recall` supplies earlier prompts for the up and down arrows. Passing an
/// empty slice leaves those keys doing nothing, which is what a session with no
/// recorded history wants.
#[allow(clippy::too_many_arguments)]
pub(super) fn await_submission(
    commands: &[CommandCandidate<'_>],
    discovered: &rune_context::commands::Discovery,
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    out: &LiveSink,
    prompts: RecordedPrompts<'_>,
    context: &ExecutionContext,
    limits: &rune_tools::workspace::FileLimits,
) -> Result<Option<Input>> {
    let recall = prompts.here;
    // Recorded prompts followed by cleared drafts, rebuilt after each clear.
    let mut recall_list = host.recall_list(recall);
    let mut gestures = IdleGestures::default();
    // Which completion row is highlighted. While the dropdown is open the
    // arrows move it rather than walking the prompt history, because the list is
    // what the user is looking at.
    let mut selected = 0_usize;
    let mut paths: Option<crate::path_completion::Paths> = None;
    // The draft an `@` menu was closed over; it stays closed until the draft changes.
    let mut dismissed: Option<String> = None;
    // The `@` menu drawn last.
    let mut mention: Option<Mentions> = None;
    // The line naming a mode just chosen, and when it is taken down.
    let mut flash: Option<(String, std::time::Instant)> = None;
    // The values of the command whose argument is being typed, read once when
    // its menu opens.
    let mut values: Option<(String, CommandValues)> = None;
    // The card of a plan that waits for its answer.
    let mut plan: Option<PlanCard> = None;
    // An Enter held since before the prompt opened sends nothing again.
    let mut quiet = Quiet::begins(QUIET);
    // When it was last looked at what goes on beside the prompt.
    let mut looked: Option<std::time::Instant> = None;
    // Whether the last wait brought no key. A terminal nobody types at is written to
    // only when something changed, since some programs mark one that is.
    let mut idle = false;

    loop {
        let typed = value_query(reader.line())
            .map(|(name, partial, _)| (name.to_owned(), partial.to_owned()));
        match &typed {
            Some((name, _)) if values.as_ref().is_none_or(|(held, _)| held != name) => {
                values = command_values(host, name).map(|found| (name.clone(), found));
            }
            Some(_) => {}
            None => values = None,
        }
        let value_menu = typed
            .as_ref()
            .zip(values.as_ref())
            .map(|((_, partial), (_, found))| {
                value_rows(
                    &matching_values(found, partial),
                    found.1.as_deref(),
                    selected,
                    &host.menu_look(),
                    host.menu_room(),
                )
            });
        if dismissed.as_deref() != Some(reader.line()) {
            dismissed = None;
        }
        mention = if paths.is_none() && dismissed.is_none() {
            Mentions::follow(mention, host, reader.line(), reader.cursor_byte())
        } else {
            None
        };
        let rows = if let Some(paths) = &paths {
            path_completion_rows(paths, selected, &host.menu_look(), host.menu_room())
        } else if let Some(menu) = &mention {
            mention_rows(menu, selected, &host.menu_look(), host.menu_room())
        } else if let Some(rows) = value_menu.clone() {
            rows
        } else {
            completion_rows(
                commands,
                reader.line(),
                selected,
                &host.menu_look(),
                host.menu_room(),
            )
        };
        host.show_asides();
        if looked.is_none_or(|at: std::time::Instant| at.elapsed() >= LOOK_AROUND) {
            host.look_around();
            looked = Some(std::time::Instant::now());
        }
        let typed = (reader.line(), reader.typed_at());
        PlanCard::follow(&mut plan, host, typed, !rows.is_empty());
        // The setup card takes the place under the prompt that no menu needs.
        let card = if rows.is_empty() {
            setup::card_rows(host)
        } else {
            Vec::new()
        };
        let below = if rows.is_empty() { &card } else { &rows };
        let notice = flash
            .as_ref()
            .map(|(line, _)| line.as_str())
            .or_else(|| line_break_notice(reader));
        host.drafts
            .on_chip
            .store(reader.caret_on_chip(), std::sync::atomic::Ordering::Relaxed);
        let marker = prompt_marker(host);
        draw_prompt_as(reader, host, out, below, &marker, notice, idle)?;

        let draft = reader.line().to_owned();
        let caret = reader.cursor_byte();
        reader.set_menu_open(!below.is_empty());
        reader.set_images_allowed(host.image_refusal().is_none());
        // A size that has not settled yet is drawn once it has, so the wait
        // for a key ends then. What goes on beside the prompt is looked at all the
        // same, since nobody may press a key for hours.
        let mut wait = host.resize_wait().unwrap_or(LOOK_AROUND).min(LOOK_AROUND);
        if let Some((_, until)) = &flash {
            wait = wait.min(until.saturating_duration_since(std::time::Instant::now()));
        }
        if let Some(due) = host.setup.wait() {
            wait = wait.min(due);
        }
        // An index build the menu waits for is drawn when it lands, without a key,
        // and an answer on the side is printed then.
        if mention.as_ref().is_some_and(Mentions::waits) || host.asides.pending() {
            wait = wait.min(INDEX_POLL);
        }
        // A draft change not yet saved is saved once its interval has passed,
        // even when no further key arrives.
        if let Some(due) = host.keep_typed(&reader.expanded_line()) {
            wait = wait.min(due);
        }
        reader.set_context(rune_term::keys::Context::Editor);
        let key = reader.read_key_within(Some(wait));
        idle = key.is_none();
        reader.set_context(rune_term::keys::Context::Menu);
        reader.set_menu_open(false);
        let Some(key) = key else {
            if flash
                .as_ref()
                .is_some_and(|(_, until)| std::time::Instant::now() >= *until)
            {
                flash = None;
            }
            continue;
        };
        host.keep_typed_at(key, reader);
        if key == KeyAction::TogglePlan {
            host.toggle_plan();
            continue;
        }
        if key == KeyAction::PullQueued {
            host.pull_queued(reader);
            continue;
        }
        if key == KeyAction::Help {
            super::commands::show_help(reader, host, discovered, true)?;
            continue;
        }
        if key == KeyAction::PasteImage {
            if let Some(refusal) = host.image_refusal() {
                host.commit_lines(&[refusal]);
            } else if let Some(path) = crate::clipboard::read_image(
                &host.usage_paths.clone().unwrap_or_else(Paths::from_process),
                &host.session_id_name(),
            ) {
                let bytes = std::fs::metadata(&path).map_or(0, |meta| meta.len());
                reader.attach_image(path, bytes);
            }
            continue;
        }
        if reader.take_image_refusal()
            && let Some(refusal) = host.image_refusal()
        {
            host.commit_lines(&[refusal]);
        }
        if key == KeyAction::ModeCycle {
            let line = cycle_mode(host);
            flash = std::time::Instant::now()
                .checked_add(std::time::Duration::from_secs(1))
                .map(|until| (line, until));
            continue;
        }
        if matches!(key, KeyAction::EffortCycle | KeyAction::ModelCycle) {
            let line = if key == KeyAction::EffortCycle {
                cycle_effort(host)
            } else {
                cycle_model(host)
            };
            flash = std::time::Instant::now()
                .checked_add(std::time::Duration::from_secs(2))
                .map(|until| (line, until));
            continue;
        }
        match setup::card_key(host, reader, key, !rows.is_empty()) {
            setup::CardKey::Unused => {}
            setup::CardKey::Used => continue,
            // The draft stays where it is: it is not what was submitted.
            setup::CardKey::Submit(input) => return Ok(Some(input)),
        }
        // Resize and other non-edit events still redraw the prompt, but must
        // not reset its completion selection or dismiss an open path menu.
        if key == KeyAction::Ignored && reader.line() == draft && reader.cursor_byte() == caret {
            continue;
        }
        if key == KeyAction::Transcript {
            view_transcript(reader, host)?;
            continue;
        }
        if key == KeyAction::ExpandChip {
            reader.expand_chip_at_caret();
            selected = 0;
            paths = None;
            continue;
        }
        if key == KeyAction::ExternalEditor {
            edit_draft(reader, host);
            selected = 0;
            paths = None;
            continue;
        }
        if key == KeyAction::HistorySearch {
            search_prompt_history(reader, host, out, recall, prompts.all)?;
            selected = 0;
            paths = None;
            continue;
        }
        if paths.is_none()
            && let Some((_, found)) = &values
            && value_key(key, reader, found, &mut selected)
        {
            continue;
        }
        if let Some(menu) = &mention
            && mention_key(key, reader, menu, &mut selected, &mut dismissed)
        {
            continue;
        }
        if path_key(
            commands,
            key,
            reader,
            &mut paths,
            &mut selected,
            context,
            limits,
            &host.files,
        ) {
            continue;
        }
        if key == KeyAction::Suspend {
            suspend_session(host, out)?;
            continue;
        }
        if key == KeyAction::CycleReasoning {
            host.cycle_reasoning();
            continue;
        }
        if let Some(card) = &mut plan
            && rows.is_empty()
        {
            match card.key(host, key, reader.line()) {
                PlanKey::Unused => {}
                PlanKey::Used => continue,
                PlanKey::Send(text) => {
                    reader.clear();
                    lock_value(&host.screen.card).clear();
                    return Ok(Some(Input::Prompt(text)));
                }
            }
        }
        let empty = reader.line().trim().is_empty();
        if key == KeyAction::Submit && empty && !quiet.is_over() {
            continue;
        }
        // After a resume that found the last turn unfinished, Enter on an
        // empty draft continues it and Escape dismisses the offer.
        if empty && lock_value(&host.continue_offer).is_some() {
            if key == KeyAction::Submit {
                return Ok(Some(Input::Prompt(String::new())));
            }
            if key == KeyAction::Escape {
                lock_value(&host.continue_offer).take();
                continue;
            }
        }
        // After a retryable failure, Enter on an empty draft sends the message
        // again and Escape dismisses the offer.
        let last = lock_value(&host.last_failed).clone();
        if key == KeyAction::Submit
            && let Some(text) = retry_on_enter(reader.line(), last.as_ref())
        {
            return Ok(Some(Input::Prompt(text)));
        }
        // After a refused key it asks for another one.
        if key == KeyAction::Submit
            && reader.line().trim().is_empty()
            && let Some((_, Recovery::Connect(provider))) = &last
        {
            return Ok(Some(Input::Command {
                name: "connect".to_owned(),
                arguments: provider.clone(),
            }));
        }
        if key == KeyAction::Escape
            && reader.line().is_empty()
            && last.as_ref().is_some_and(|(_, recovery)| {
                matches!(recovery, Recovery::Retry | Recovery::Connect(_))
            })
        {
            lock_value(&host.last_failed).take();
            continue;
        }
        let typed = reader.expanded_line();
        let had_draft = !reader.line().is_empty();
        let images = draft_images(reader);
        let step = idle_key(
            commands,
            key,
            reader,
            &mut selected,
            &rows,
            &recall_list,
            &mut gestures,
        );
        if let Some(text) = gestures.cleared.take() {
            host.save_cleared(&text);
            recall_list = host.recall_list(recall);
        }
        if let Some(hint) = gestures.hint.take() {
            flash = std::time::Instant::now()
                .checked_add(rune_term::shell::INTERRUPT_WINDOW)
                .map(|until| (hint.to_owned(), until));
        }
        match step {
            // Clearing the draft abandons the prompt a command prepared, and
            // the model it chose with it.
            Idle::Stay
                if had_draft
                    && reader.line().is_empty()
                    && matches!(key, KeyAction::Escape | KeyAction::Cancel) =>
            {
                lock_value(&host.pending_model).take();
            }
            Idle::Stay => {}
            Idle::Leave => {
                lock_value(&host.screen.card).clear();
                host.drafts
                    .on_chip
                    .store(false, std::sync::atomic::Ordering::Relaxed);
                return Ok(None);
            }
            Idle::Submit(input) => {
                lock_value(&host.screen.card).clear();
                if let Some(autosave) = lock_value(&host.drafts.autosave).as_mut() {
                    autosave.sent(&typed);
                }
                take_submission(host, &input, images);
                host.keep_typed_now("");
                return Ok(Some(input));
            }
        }
    }
}

/// The image files attached to the draft.
pub(super) fn draft_images(reader: &rune_term::input::KeyReader) -> Vec<std::path::PathBuf> {
    reader
        .images()
        .into_iter()
        .map(|(path, _, _)| path)
        .collect()
}

/// Records what an input taken out of the draft brings along: its images and the
/// files it mentions. A message is kept until it is in the session's log.
pub(super) fn take_submission(host: &SessionHost, input: &Input, images: Vec<std::path::PathBuf>) {
    host.drafts
        .on_chip
        .store(false, std::sync::atomic::Ordering::Relaxed);
    *lock_value(&host.drafts.pending_images) = images;
    let Input::Prompt(text) = input else {
        return;
    };
    *lock_value(&host.drafts.sending) = Some(text.clone());
    for mention in mentions(text) {
        host.touch(split_line_range(&mention).0);
        host.hint_used(crate::hints::Hint::Mention);
        lock_value(&host.user_shell).extend(named_lines(host, &mention));
    }
}

/// The lines of a file a mention like `@app.py#1-2` names, for the model.
fn named_lines(host: &SessionHost, mention: &str) -> Option<String> {
    let (path, range) = split_line_range(mention);
    line_range_block(host.context.workspace(), path, range?)
}

/// Whether a message brings lines of a file along.
pub(super) fn names_lines(host: &SessionHost, text: &str) -> bool {
    mentions(text)
        .iter()
        .any(|mention| named_lines(host, mention).is_some())
}

/// Said where Enter came with a paste, or so soon after it that it became a line of it.
const ENTER_WAS_PASTE: &str = "that enter became a line break; enter again sends";

/// The same until the next key, which may be long after: nobody has to look at once.
pub(super) fn line_break_notice(reader: &rune_term::input::KeyReader) -> Option<&'static str> {
    reader.took_enter_for_paste().then_some(ENTER_WAS_PASTE)
}

/// How often it is looked at what goes on beside a prompt nobody types at.
const LOOK_AROUND: std::time::Duration = std::time::Duration::from_secs(1);

/// What a key pressed at the idle prompt leads to.
pub(super) enum Idle {
    /// Keep reading keys.
    Stay,
    /// Leave the session.
    Leave,
    /// Hand this input to the session.
    Submit(Input),
}

/// Applies one key read at the idle prompt.
///
/// `selected` is the highlighted completion row, and `rows` are the rows drawn
/// for the completions, empty when none are open.
/// Key gestures of the idle prompt that span presses, and what a key left for
/// the caller to keep or show.
#[derive(Default)]
pub(super) struct IdleGestures {
    /// Control-C presses on an empty draft; a second inside the window leaves.
    interrupts: rune_term::shell::Interrupts,
    /// A draft the key cleared, for the host to keep.
    cleared: Option<String>,
    /// A hint for the activity line.
    hint: Option<&'static str>,
    /// When an Escape on an empty draft armed the rewind.
    escape: Option<std::time::Instant>,
}

pub(super) fn idle_key(
    commands: &[CommandCandidate<'_>],
    key: KeyAction,
    reader: &mut rune_term::input::KeyReader,
    selected: &mut usize,
    rows: &[String],
    recall: &[String],
    gestures: &mut IdleGestures,
) -> Idle {
    if key != KeyAction::Cancel {
        gestures.interrupts.clear();
    }
    if key != KeyAction::Escape {
        gestures.escape = None;
    }
    match key {
        KeyAction::Suspend
        | KeyAction::CycleReasoning
        | KeyAction::ModeCycle
        | KeyAction::TogglePlan
        | KeyAction::EffortCycle
        | KeyAction::ModelCycle
        | KeyAction::Help
        | KeyAction::PasteImage
        | KeyAction::ExpandChip
        | KeyAction::PullQueued
        | KeyAction::Agents
        | KeyAction::Queue => Idle::Stay,
        KeyAction::Submit => {
            // Enter takes the highlighted completion when the list is open
            // and the command is not yet complete, so a half-typed name is
            // never run. Once the name is complete, Enter runs it.
            if let Some(chosen) = open_completion(commands, reader.line(), rows, *selected)
                && chosen.name != reader.line().trim_start_matches('/')
            {
                reader.replace(&format!("/{}", chosen.name));
                *selected = 0;
                return Idle::Stay;
            }
            let text = reader.expanded_line().trim().to_owned();
            reader.clear();
            if text.is_empty() {
                return Idle::Stay;
            }
            Idle::Submit(typed_line(&text))
        }
        // An empty line is the only thing there is to leave behind, so
        // interrupting it means leaving the session.
        KeyAction::Interrupt => Idle::Leave,
        // Escape only clears the line, keeping it for Up. A turn that ends
        // between two presses hands the second to this prompt, where leaving
        // would end the session the user only meant to stop a turn in.
        // Two presses on an empty draft with no menu open rewind.
        KeyAction::Escape if reader.line().is_empty() && rows.is_empty() => {
            let armed = gestures
                .escape
                .take()
                .is_some_and(|at| at.elapsed() <= rune_term::shell::ESCAPE_CANCEL_WINDOW);
            *selected = 0;
            if armed {
                return Idle::Submit(Input::Command {
                    name: "rewind".to_owned(),
                    arguments: String::new(),
                });
            }
            gestures.escape = Some(std::time::Instant::now());
            Idle::Stay
        }
        KeyAction::Escape => {
            gestures.escape = None;
            if !reader.line().is_empty() {
                gestures.cleared = Some(reader.expanded_line());
            }
            reader.clear();
            *selected = 0;
            Idle::Stay
        }
        KeyAction::Cancel => {
            // Control-C on a partly typed line abandons the line rather
            // than the session, matching what the key does elsewhere. On an
            // empty line only a second press inside the window leaves.
            if reader.line().is_empty() {
                if gestures.interrupts.record() {
                    return Idle::Leave;
                }
                gestures.hint = Some("ctrl-c again to quit");
                return Idle::Stay;
            }
            gestures.interrupts.clear();
            gestures.cleared = Some(reader.expanded_line());
            reader.clear();
            *selected = 0;
            Idle::Stay
        }
        response @ (KeyAction::Up | KeyAction::Down) => {
            // The dropdown owns the arrows while it is open. The bound is
            // the number of matches, not the number of rows drawn: the rows
            // include a position line, so clamping on them would strand
            // every command past the first window.
            let matches = completion_matches(commands, reader.line());
            if matches > 0 {
                *selected = if response == KeyAction::Up {
                    selected.saturating_sub(1)
                } else {
                    selected.saturating_add(1).min(matches.saturating_sub(1))
                };
            } else if response == KeyAction::Up {
                reader.recall_previous(recall);
            } else {
                reader.recall_next(recall);
            }
            Idle::Stay
        }
        // Tab completes the highlighted command, which is what every other
        // shell does and what a reader reaches for first.
        KeyAction::Complete => {
            if let Some(chosen) = open_completion(commands, reader.line(), rows, *selected) {
                reader.replace(&format!("/{}", chosen.name));
                *selected = 0;
            }
            Idle::Stay
        }
        KeyAction::Transcript | KeyAction::ExternalEditor | KeyAction::HistorySearch => Idle::Stay,
        KeyAction::Ignored => {
            // Typing narrows the list, so the highlight returns to the top
            // rather than pointing at a row that may no longer exist.
            *selected = 0;
            Idle::Stay
        }
    }
}

/// What stands in the prompt of a conversation nothing was said in yet.
const FIRST_WORDS: &str = "say what to change, or ask about this project";

impl SessionHost {
    /// Whether nothing was said in this conversation.
    fn is_untouched(&self) -> bool {
        !self.had_turn.load(std::sync::atomic::Ordering::Relaxed)
            && lock_value(&self.transcript).is_empty()
            && !self.accessible
    }
}

/// Draws the prompt row, with any rows that belong below it.
///
/// The visible draft scrolls with the caret so the terminal's cursor is where
/// the next character will go.
pub(super) fn draw_prompt(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    out: &LiveSink,
    menu: &[String],
    marker: &str,
    notice: Option<&str>,
) -> Result<()> {
    draw_prompt_as(reader, host, out, menu, marker, notice, false)
}

/// The same, and with `if_changed` only when that changes the screen.
pub(super) fn draw_prompt_as(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    out: &LiveSink,
    menu: &[String],
    marker: &str,
    notice: Option<&str>,
    if_changed: bool,
) -> Result<()> {
    // A size that settled is applied before the draft is wrapped for it.
    host.refresh_size();
    sync_layout(reader, host, marker);
    let mut sink = out
        .lock()
        .map_err(|_| RuneError::new(ErrorCode::Internal, "the output lock was poisoned"))?;
    let (mut rows, caret) = draft_rows(
        marker,
        reader.line(),
        reader.column(),
        usize::from(host.width()),
    );
    // What one can do here, until something was said or is being typed.
    if reader.line().is_empty()
        && menu.is_empty()
        && host.is_untouched()
        && let Some(row) = rows.first_mut()
    {
        let room = usize::from(host.width())
            .saturating_sub(rune_term::width::str_width(marker))
            .saturating_sub(1);
        let dim = host.theme().sgr(Slot::Dim, host.depth);
        *row = format!(
            "{marker}{}",
            styled(&dim, &shorten(FIRST_WORDS, room, host.ascii))
        );
    }
    // Whatever stands under the prompt says its keys itself, where there is room.
    let ui = (!menu.is_empty()).then(|| {
        if host.menu_room() < super::completing::KEYS_FROM {
            UiState::Menu
        } else {
            UiState::Card
        }
    });
    let painted = host.paint_in(ui, &[], notice, &rows, &[], menu, caret, if_changed)?;
    if !painted.is_empty() {
        sink.write_all(&painted)?;
        sink.flush()?;
    }
    Ok(())
}

/// Waits for a key, or until a size that has not settled yet settles, when
/// it returns `None` so the caller draws at the new size.
pub(super) fn next_key(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
) -> Option<KeyAction> {
    match host.resize_wait() {
        Some(wait) => reader.poll_key(wait),
        None => Some(reader.read_key()),
    }
}

/// Pauses the process for the terminal's suspend key: the live region is
/// cleared so the shell gets a clean screen, and the first frame after the
/// process resumes repaints everything.
pub(super) fn suspend_session(host: &SessionHost, out: &LiveSink) -> Result<()> {
    let cleared = host.clear_region()?;
    if !cleared.is_empty() {
        let mut sink = out
            .lock()
            .map_err(|_| RuneError::new(ErrorCode::Internal, "the output lock was poisoned"))?;
        sink.write_all(&cleared)?;
        sink.flush()?;
    }
    rune_term::modes::suspend();
    crate::program_resume::repeat();
    crate::herdr::repeat();
    Ok(())
}

/// Returns the prompt marker. The mode is told by its word in the status row, and
/// plan mode here as well, since it changes what a message does.
pub(super) fn prompt_marker(host: &SessionHost) -> String {
    let planning = host.planning.load(std::sync::atomic::Ordering::Relaxed);
    let marker = open_marker(host);
    if planning {
        let open = host.theme().sgr(Slot::Accent, host.depth());
        format!("{} {marker}", styled(&open, "plan"))
    } else {
        marker
    }
}

/// The sign in front of whatever one types, also where it narrows a list.
pub(super) fn open_marker(host: &SessionHost) -> String {
    let open = host.theme().sgr(Slot::Accent, host.depth());
    styled(&open, rune_term::shell::prompt())
}

/// Runs `/image <path>`: puts the file in the draft as an image chip.
pub(super) fn attach_image_command(
    host: &SessionHost,
    reader: &mut rune_term::input::KeyReader,
    workspace: &Utf8Path,
    path: &str,
) -> String {
    if path.is_empty() {
        return "usage: /image <path>".to_owned();
    }
    if let Some(refusal) = host.image_refusal() {
        return refusal;
    }
    let resolved = if Utf8Path::new(path).is_absolute() {
        Utf8PathBuf::from(path)
    } else {
        workspace.join(path)
    };
    let Ok(meta) = std::fs::metadata(&resolved).map(|meta| (meta.is_file(), meta.len())) else {
        return format!("{path} does not exist");
    };
    let image = resolved.extension().is_some_and(|extension| {
        matches!(
            extension.to_ascii_lowercase().as_str(),
            "png" | "jpg" | "jpeg" | "gif" | "webp"
        )
    });
    if !meta.0 || !image {
        return format!("{path} is not a PNG, JPEG, GIF or WebP image");
    }
    reader.attach_image(resolved.into_std_path_buf(), meta.1);
    String::new()
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use rune_term::theme::Theme;

    use super::*;
    use crate::session::completing::command_candidates;
    use crate::session::screen::LockedSink;
    use crate::session::test_support::{SharedSink, capture_output, test_host};
    use crate::session::turns::{close_turn, lane_text};

    #[test]
    fn accessible_sessions_offer_only_hints_that_apply_to_line_input() {
        let mut host = test_host();
        host.accessible = true;
        let dir = tempfile::tempdir().expect("state");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_owned()).expect("utf8");
        *lock_value(&host.hints) = crate::hints::Hints::load(&root);
        let bytes = capture_output(&host);
        host.offer_hint(crate::hints::Hint::Transcript);
        host.offer_hint(crate::hints::Hint::Mention);
        let written = String::from_utf8_lossy(&bytes.lock().expect("bytes")).into_owned();
        assert_eq!(written, "Hint: @ mentions a file\n");
    }

    #[test]
    fn the_idle_hint_row_names_the_newline_key_when_it_fits() {
        // The test host's terminal answered no probe, so Shift+Enter cannot be
        // told apart and Ctrl+J is the key to name; the Windows console reports
        // Shift+Enter itself.
        let host = test_host();
        let wide = host.status_line_in(120, Some(UiState::Idle));
        let newline = if cfg!(windows) {
            "shift-enter newline"
        } else {
            "ctrl-j newline"
        };
        assert!(
            wide.contains(&format!(
                "/ commands   @ files   shift-tab mode   ? keys   {newline}"
            )),
            "{wide:?}"
        );
        let narrow = host.status_line_in(20, Some(UiState::Idle));
        assert!(!narrow.contains("newline"), "{narrow:?}");
        let running = host.status_line_in(120, Some(UiState::Running));
        assert!(!running.contains("newline"), "{running:?}");
    }

    #[test]
    fn the_idle_hint_row_offers_to_expand_a_paste_under_the_caret() {
        let host = test_host();
        let plain = host.status_line_in(120, Some(UiState::Idle));
        assert!(!plain.contains("ctrl-o expands the paste"), "{plain:?}");
        host.drafts
            .on_chip
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let idle = host.status_line_in(120, Some(UiState::Idle));
        assert!(
            idle.contains("/ commands   ctrl-o expands the paste   @ files   shift-tab mode"),
            "{idle:?}"
        );
        let running = host.status_line_in(120, Some(UiState::Running));
        assert!(!running.contains("expands the paste"), "{running:?}");
    }

    #[test]
    fn escape_at_the_prompt_clears_the_line_and_never_leaves() {
        let commands = command_candidates(&[]);
        // While a turn runs, Escape asks for a second press to cancel. A turn
        // that ends between the two presses hands the second to this prompt,
        // where it must not end the session.
        let mut reader = rune_term::input::KeyReader::new();
        let mut selected = 3;
        reader.replace("a draft");
        let step = idle_key(
            &commands,
            KeyAction::Escape,
            &mut reader,
            &mut selected,
            &[],
            &[],
            &mut IdleGestures::default(),
        );
        assert!(matches!(step, Idle::Stay));
        assert_eq!(reader.line(), "");
        assert_eq!(selected, 0);

        let step = idle_key(
            &commands,
            KeyAction::Escape,
            &mut reader,
            &mut selected,
            &[],
            &[],
            &mut IdleGestures::default(),
        );
        assert!(
            matches!(step, Idle::Stay),
            "escape on an empty line ended the session"
        );

        // Control-D on an empty line still leaves at once.
        let step = idle_key(
            &commands,
            KeyAction::Interrupt,
            &mut reader,
            &mut selected,
            &[],
            &[],
            &mut IdleGestures::default(),
        );
        assert!(matches!(step, Idle::Leave));
    }

    #[test]
    fn idle_ctrl_c_needs_a_second_press_to_leave() {
        let commands = command_candidates(&[]);
        let mut reader = rune_term::input::KeyReader::new();
        let mut selected = 0;
        let mut gestures = IdleGestures::default();
        let mut press =
            |key, reader: &mut rune_term::input::KeyReader, gestures: &mut IdleGestures| {
                idle_key(&commands, key, reader, &mut selected, &[], &[], gestures)
            };
        assert!(matches!(
            press(KeyAction::Cancel, &mut reader, &mut gestures),
            Idle::Stay
        ));
        assert_eq!(gestures.hint, Some("ctrl-c again to quit"));
        assert!(matches!(
            press(KeyAction::Cancel, &mut reader, &mut gestures),
            Idle::Leave
        ));

        // Any other key between the two presses disarms the first.
        let mut gestures = IdleGestures::default();
        press(KeyAction::Cancel, &mut reader, &mut gestures);
        press(KeyAction::Down, &mut reader, &mut gestures);
        assert!(matches!(
            press(KeyAction::Cancel, &mut reader, &mut gestures),
            Idle::Stay
        ));

        // A press after the window has passed arms again rather than leaving.
        let mut gestures = IdleGestures::default();
        let start = std::time::Instant::now();
        assert!(!gestures.interrupts.record_at(start));
        let late = start + std::time::Duration::from_millis(1200);
        assert!(!gestures.interrupts.record_at(late));

        // Control-C over a typed draft clears it and keeps it for the host.
        let mut gestures = IdleGestures::default();
        reader.replace("draft one");
        assert!(matches!(
            press(KeyAction::Cancel, &mut reader, &mut gestures),
            Idle::Stay
        ));
        assert_eq!(reader.line(), "");
        assert_eq!(gestures.cleared.as_deref(), Some("draft one"));
        assert_eq!(gestures.hint, None);
    }

    #[test]
    fn a_double_escape_on_an_empty_prompt_rewinds() {
        let commands = command_candidates(&[]);
        let mut reader = rune_term::input::KeyReader::new();
        let mut selected = 0;
        let mut press =
            |key, reader: &mut rune_term::input::KeyReader, gestures: &mut IdleGestures| {
                idle_key(&commands, key, reader, &mut selected, &[], &[], gestures)
            };
        let mut gestures = IdleGestures::default();
        assert!(matches!(
            press(KeyAction::Escape, &mut reader, &mut gestures),
            Idle::Stay
        ));
        assert!(matches!(
            press(KeyAction::Escape, &mut reader, &mut gestures),
            Idle::Submit(Input::Command { name, arguments }) if name == "rewind" && arguments.is_empty()
        ));

        // The first press must find the draft empty: clearing a draft does not arm.
        let mut gestures = IdleGestures::default();
        reader.replace("draft");
        press(KeyAction::Escape, &mut reader, &mut gestures);
        assert_eq!(gestures.cleared.as_deref(), Some("draft"));
        press(KeyAction::Escape, &mut reader, &mut gestures);
        assert!(matches!(
            press(KeyAction::Escape, &mut reader, &mut gestures),
            Idle::Submit(Input::Command { .. })
        ));

        // Another key between the presses disarms.
        let mut gestures = IdleGestures::default();
        press(KeyAction::Escape, &mut reader, &mut gestures);
        press(KeyAction::Down, &mut reader, &mut gestures);
        assert!(matches!(
            press(KeyAction::Escape, &mut reader, &mut gestures),
            Idle::Stay
        ));

        // A press after the window arms again.
        let mut gestures = IdleGestures {
            escape: std::time::Instant::now().checked_sub(std::time::Duration::from_secs(2)),
            ..IdleGestures::default()
        };
        assert!(matches!(
            press(KeyAction::Escape, &mut reader, &mut gestures),
            Idle::Stay
        ));
        assert!(gestures.escape.is_some());
    }

    #[test]
    fn paste_chips_are_sent_and_kept_expanded() {
        let commands = command_candidates(&[]);
        let pasted = "one\ntwo\nthree\nfour";
        let mut reader = rune_term::input::KeyReader::new();
        let mut selected = 0;
        let mut gestures = IdleGestures::default();

        // A turn's lanes and the idle prompt both send the pasted text.
        reader.replace("see ");
        reader.paste(pasted);
        assert_eq!(reader.line(), "see [pasted #1: 4 lines]");
        assert_eq!(lane_text(&reader), format!("see {pasted}"));
        let step = idle_key(
            &commands,
            KeyAction::Submit,
            &mut reader,
            &mut selected,
            &[],
            &[],
            &mut gestures,
        );
        let Idle::Submit(Input::Prompt(text)) = step else {
            panic!("the draft was not submitted");
        };
        assert_eq!(text, format!("see {pasted}"));

        // A cleared draft is kept with its paste, not with the marker alone.
        reader.paste(pasted);
        idle_key(
            &commands,
            KeyAction::Escape,
            &mut reader,
            &mut selected,
            &[],
            &[],
            &mut gestures,
        );
        assert_eq!(gestures.cleared.as_deref(), Some(pasted));

        // A chip holding only whitespace sends nothing.
        reader.paste(" \n \n \n \n");
        assert!(reader.line().starts_with("[pasted #1"));
        let step = idle_key(
            &commands,
            KeyAction::Submit,
            &mut reader,
            &mut selected,
            &[],
            &[],
            &mut gestures,
        );
        assert!(matches!(step, Idle::Stay));
    }

    #[test]
    fn returned_messages_keep_the_paste_typed_beside_them() {
        let host = test_host();
        let sink = Arc::new(Mutex::new(Vec::new()));
        let mut locked = LockedSink {
            stream: Arc::new(Mutex::new(SharedSink(Arc::clone(&sink)))),
        };
        let mut reader = rune_term::input::KeyReader::line_mode();
        reader.paste("one\ntwo\nthree\nfour");
        host.cancellation.cancel();
        close_turn(
            &host,
            &mut locked,
            &mut reader,
            &[],
            None,
            &["unsent".to_owned()],
            true,
        )
        .expect("close turn");
        assert_eq!(reader.line(), "unsent\n\none\ntwo\nthree\nfour");
    }

    #[test]
    fn cleared_drafts_are_recalled_first() {
        let commands = command_candidates(&[]);
        let host = test_host();
        let prompts = vec!["older prompt".to_owned(), "draft two".to_owned()];
        let mut reader = rune_term::input::KeyReader::new();
        let mut selected = 0;
        let mut gestures = IdleGestures::default();
        reader.replace("draft one");
        idle_key(
            &commands,
            KeyAction::Escape,
            &mut reader,
            &mut selected,
            &[],
            &prompts,
            &mut gestures,
        );
        assert_eq!(reader.line(), "");
        let text = gestures.cleared.take().expect("escape kept the draft");
        host.save_cleared(&text);
        let recall = host.recall_list(&prompts);
        assert_eq!(recall, ["older prompt", "draft two", "draft one"]);
        idle_key(
            &commands,
            KeyAction::Up,
            &mut reader,
            &mut selected,
            &[],
            &recall,
            &mut gestures,
        );
        assert_eq!(reader.line(), "draft one");

        // A cleared draft equal to the last recorded prompt appears once.
        let host = test_host();
        host.save_cleared("draft two");
        assert_eq!(host.recall_list(&prompts), prompts);
    }

    #[test]
    fn eleven_clears_keep_ten() {
        let host = test_host();
        for index in 0..11 {
            host.save_cleared(&format!("draft {index}"));
        }
        let recall = host.recall_list(&[]);
        assert_eq!(recall.len(), 10);
        assert_eq!(recall.first().map(String::as_str), Some("draft 1"));
        assert_eq!(recall.last().map(String::as_str), Some("draft 10"));
    }

    #[test]
    fn prompt_marker_names_plan_without_colour() {
        let host = test_host();
        assert_eq!(prompt_marker(&host), "> ");
        host.planning
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(prompt_marker(&host), "plan > ");
        *lock_value(&host.theme) = Theme::dark();
        let coloured = prompt_marker(&host);
        assert_ne!(coloured, "plan > ");
        assert_eq!(rune_term::width::str_width(&coloured), 7);
        assert!(
            coloured.contains("plan") && coloured.contains("> "),
            "{coloured:?}"
        );
    }
}

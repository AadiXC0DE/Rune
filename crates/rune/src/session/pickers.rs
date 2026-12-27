//! Lists, fields and yes or no questions drawn under the prompt.

use std::io::Write as _;

use rune_core::error::{ErrorCode, Result, RuneError};
use rune_term::footer::UiState;
use rune_term::input::KeyAction;
use rune_term::transcript;

use super::approval::COMMENT_HINT;
use super::completing::{MenuLook, menu_window};
use super::composer::{draw_prompt, next_key, suspend_session};
use super::screen::{LiveSink, LockedSink};
use super::setup::{KEY_NOT_SENT, draft_rows, is_key};
use super::viewer::view_transcript;
use super::{SessionHost, lock_value};

/// Keeps streamed frames and committed rows off the screen while a menu is
/// drawn over a running turn; rows committed meanwhile reach scrollback once
/// it is dropped.
pub(super) struct ScreenHold<'a>(&'a SessionHost);

impl<'a> ScreenHold<'a> {
    pub(super) fn take(host: &'a SessionHost) -> Self {
        let _frame = host
            .screen
            .frame
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        host.screen
            .transcript_open
            .store(true, std::sync::atomic::Ordering::Relaxed);
        Self(host)
    }

    /// Takes the screen again after something that releases it on its own,
    /// such as the transcript viewer.
    pub(super) fn retake(&self) {
        let _frame = self
            .0
            .screen
            .frame
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.0
            .screen
            .transcript_open
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

impl Drop for ScreenHold<'_> {
    fn drop(&mut self) {
        {
            let _frame = self
                .0
                .screen
                .frame
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.0
                .screen
                .transcript_open
                .store(false, std::sync::atomic::Ordering::Relaxed);
        }
        self.0.release_withheld();
    }
}

/// Reads one line in a field under the menu. Returns `None` when the user
/// goes back or the turn is cancelled.
pub(super) fn read_line_field(
    host: &SessionHost,
    reader: &mut rune_term::input::KeyReader,
    title: &str,
) -> Option<String> {
    let previous = lock_value(&host.approvals.hint).replace(COMMENT_HINT);
    reader.set_context(rune_term::keys::Context::Editor);
    let mut title = title.to_owned();
    let line = reader.with_temporary_line(|field| {
        loop {
            if host.cancellation.is_cancelled() {
                return None;
            }
            let (rows, caret) = draft_rows(
                &super::composer::open_marker(host),
                field.line(),
                field.column(),
                usize::from(host.width()),
            );
            if draw_field(host, &title, &rows, caret).is_err() {
                return None;
            }
            match field.poll_key(rune_term::shell::POLL_INTERVAL) {
                Some(KeyAction::Submit) => {
                    let text = field.line().trim().to_owned();
                    if is_key(&text) {
                        field.forget();
                        KEY_NOT_SENT.clone_into(&mut title);
                    } else if !text.is_empty() {
                        return Some(text);
                    }
                }
                Some(KeyAction::Escape | KeyAction::Cancel | KeyAction::Interrupt) => return None,
                Some(KeyAction::Suspend) => rune_term::modes::suspend(),
                Some(_) | None => {}
            }
        }
    });
    *lock_value(&host.approvals.hint) = previous;
    line
}

/// Draws a one-line field under an activity line, like [`draw_choice`].
pub(super) fn draw_field(
    host: &SessionHost,
    title: &str,
    rows: &[String],
    caret: (u16, u16),
) -> Result<()> {
    let _frame = host
        .screen
        .frame
        .lock()
        .map_err(|_| RuneError::new(ErrorCode::Internal, "the frame lock was poisoned"))?;
    let out = host
        .screen
        .live_out
        .lock()
        .ok()
        .and_then(|slot| slot.clone())
        .ok_or_else(|| RuneError::new(ErrorCode::InputRequired, "choice output is unavailable"))?;
    let painted = host.paint_in(
        Some(UiState::Approval),
        &[],
        Some(title),
        rows,
        &[],
        &[],
        caret,
        true,
    )?;
    if painted.is_empty() {
        return Ok(());
    }
    let mut sink = LockedSink { stream: out };
    sink.write_all(&painted)?;
    sink.flush()?;
    Ok(())
}

/// Asks a yes or no question under the input row.
///
/// `y` answers yes; `n`, Escape, Control-C and Control-D answer no; other
/// keys are ignored. The draft is set aside while the question is open.
pub(super) fn confirm_choice(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    out: &LiveSink,
    question: &str,
) -> Result<bool> {
    if !reader.is_active() {
        return Ok(false);
    }
    let hint = [host.menu_look().dim("y yes   n no")];
    reader.with_temporary_line(|answer| {
        loop {
            {
                let mut sink = out.lock().map_err(|_| {
                    RuneError::new(ErrorCode::Internal, "the output lock was poisoned")
                })?;
                let (rows, caret) = transcript::render_draft_at(
                    &super::composer::open_marker(host),
                    "",
                    0,
                    usize::from(host.width()),
                );
                let painted =
                    host.paint_with_menu(&[], Some(question), &rows, &[], &hint, caret, false)?;
                if !painted.is_empty() {
                    sink.write_all(&painted)?;
                    sink.flush()?;
                }
            }
            match answer.read_key() {
                KeyAction::Suspend => suspend_session(host, out)?,
                KeyAction::Ignored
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
                | KeyAction::Queue => {
                    let typed = answer.line().to_owned();
                    answer.clear();
                    match typed.as_str() {
                        "y" | "Y" => return Ok(true),
                        "n" | "N" => return Ok(false),
                        _ => {}
                    }
                }
                KeyAction::Escape | KeyAction::Cancel | KeyAction::Interrupt => return Ok(false),
                KeyAction::Submit
                | KeyAction::Up
                | KeyAction::Down
                | KeyAction::Complete
                | KeyAction::Transcript
                | KeyAction::ExternalEditor
                | KeyAction::HistorySearch => {}
            }
        }
    })
}

/// Runs an inline picker and returns the chosen entry.
///
/// The list is drawn under the input line, so the transcript above stays
/// readable while a choice is made. Typing narrows the list, the vertical
/// arrows move the highlight, Enter accepts, and Escape abandons the choice
/// without changing anything. A valid model identifier absent from the list
/// can be typed and accepted verbatim.
///
/// Returns `None` when the user cancelled or asked to leave.
pub(super) fn run_picker(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    out: &LiveSink,
    mut picker: rune_term::picker::Picker,
) -> Result<Option<String>> {
    // The draft is set aside whole, so a half-typed prompt is not lost to a
    // look at the list, nor are the pastes and images in it.
    reader.with_temporary_line(|reader| {
        loop {
            let room = host.menu_room();
            let mut below = picker_menu(&mut picker, "enter use", &host.menu_look(), room);
            let typed = (picker.selected().is_none()
                && rune_net::catalog::looks_like_model_id(picker.query()))
            .then(|| picker.query().to_owned());
            if let Some(id) = &typed
                && let Some(row) = below.get_mut(usize::from(room >= 4))
            {
                *row = format!("> use {id} (not listed)");
            }
            // With nothing to list, the picker is the place to type a model.
            if picker.is_empty()
                && picker.query().is_empty()
                && let Some(row) = below.get_mut(usize::from(room >= 4))
            {
                "  type a model id".clone_into(row);
            }
            // What is cut says so.
            let width = usize::from(host.width()).saturating_sub(1).max(1);
            let below = super::setup::fitted(below, width, host.ascii);
            draw_prompt(
                reader,
                host,
                out,
                &below,
                &super::composer::open_marker(host),
                None,
            )?;

            let Some(key) = next_key(reader, host) else {
                continue;
            };
            match key {
                KeyAction::Suspend => suspend_session(host, out)?,
                // Tab and Enter both accept: the picker is the only thing on
                // screen, so there is no typed argument for Enter to mean.
                KeyAction::Submit | KeyAction::Complete => {
                    if let Some(choice) = picker.selected().map(str::to_owned).or(typed) {
                        return Ok(Some(choice));
                    }
                }
                KeyAction::Interrupt | KeyAction::Cancel | KeyAction::Escape => return Ok(None),
                // Both branches fall through to the redraw at the top of the loop.
                response @ (KeyAction::Up | KeyAction::Down) => {
                    if response == KeyAction::Up {
                        picker.up();
                    } else {
                        picker.down();
                    }
                }
                KeyAction::Transcript => {
                    view_transcript(reader, host)?;
                }
                KeyAction::ExternalEditor | KeyAction::HistorySearch => {}
                KeyAction::Ignored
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
                | KeyAction::Queue => {
                    picker.set_query(reader.line());
                }
            }
        }
    })
}

/// Fits the model menu to the remaining rows before rendering its choices.
pub(super) fn picker_menu(
    picker: &mut rune_term::picker::Picker,
    enter: &str,
    look: &MenuLook,
    max_rows: usize,
) -> Vec<String> {
    if max_rows == 0 {
        return Vec::new();
    }
    // Keep a choice visible even when the title and key hint cannot fit.
    let decorated = max_rows >= 4;
    let room = max_rows.saturating_sub(if decorated { 2 } else { 0 });
    picker.set_window(menu_window(
        picker.matches().len(),
        rune_term::picker::DEFAULT_WINDOW,
        room,
    ));
    let mut rows = picker.rows(&look.theme, look.depth);
    rows.truncate(room);
    if decorated {
        rows.insert(0, picker.title().to_owned());
        rows.push(look.keys(enter, &["type to search"]));
    }
    rows
}

/// Runs a picker over `items` and returns the index of the chosen one.
pub(super) fn pick_index(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    out: &LiveSink,
    title: &str,
    enter: &str,
    items: &[String],
) -> Result<Option<usize>> {
    let mut picker =
        rune_term::picker::Picker::new(title, items.to_vec(), rune_term::picker::DEFAULT_WINDOW);
    loop {
        let room = host.menu_room();
        let below = picker_menu(&mut picker, enter, &host.menu_look(), room);
        draw_prompt(
            reader,
            host,
            out,
            &below,
            &super::composer::open_marker(host),
            None,
        )?;
        let Some(key) = next_key(reader, host) else {
            continue;
        };
        match key {
            KeyAction::Suspend => suspend_session(host, out)?,
            KeyAction::Submit | KeyAction::Complete => {
                // By position, so two equal rows stay two choices.
                if picker.selected().is_some() {
                    return Ok(Some(picker.cursor()));
                }
            }
            KeyAction::Interrupt | KeyAction::Cancel | KeyAction::Escape => return Ok(None),
            KeyAction::Up => {
                picker.up();
            }
            KeyAction::Down => {
                picker.down();
            }
            KeyAction::Transcript => view_transcript(reader, host)?,
            KeyAction::ExternalEditor | KeyAction::HistorySearch => {}
            KeyAction::Ignored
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
            | KeyAction::Queue => {
                picker.set_query(reader.line());
            }
        }
    }
}

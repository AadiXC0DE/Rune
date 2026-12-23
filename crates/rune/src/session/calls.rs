//! The rows of tool calls: running, finished, held back to be told as one, and
//! the lines a file change touched.

use std::sync::{Arc, Mutex};

use camino::Utf8Path;
use rune_agent::turn::{self, Event};
use rune_term::theme::{ColorDepth, Slot};
use rune_term::transcript;
use rune_tools::contract::ToolOutput;

use super::screen::RowKind;
use super::text::{error_line, format_elapsed, plural, shorten, shorten_middle};
use super::turn_report::retry_row;
use super::{SessionHost, lock_value};

/// The tool calls whose rows can still change.
pub(super) struct Calls {
    /// Whether the spinner is replaced by a static glyph and ticks slowly.
    reduced_motion: bool,
    /// Calls still running in the current step, by call id, with the row that
    /// stands for each in the live region.
    pub(super) running: Mutex<Vec<Running>>,
    /// Finished exploration calls not yet committed, drawn dim in the live
    /// region until they commit as one row or one each.
    pub(super) held: Mutex<Vec<HeldRow>>,
    /// Whether bursts of exploration calls fold into one row.
    collapse: bool,
    /// The newest output lines of a running command, filled by the shell tool.
    pub(super) live_tail: Arc<Mutex<Vec<String>>>,
    /// When the live region was last redrawn by the turn's idle tick.
    last_tick: Mutex<Option<std::time::Instant>>,
}

impl Calls {
    /// No calls yet. With `collapse`, a burst of lookups becomes one row.
    pub(super) fn new(
        collapse: bool,
        live_tail: Arc<Mutex<Vec<String>>>,
        reduced_motion: bool,
    ) -> Self {
        Self {
            running: Mutex::default(),
            held: Mutex::default(),
            collapse,
            live_tail,
            last_tick: Mutex::new(None),
            reduced_motion,
        }
    }
}

impl SessionHost {
    /// Shows a call as running.
    pub(super) fn call_started(&self, call: &turn::PreparedCall, activity: rune_tools::Activity) {
        // What the model said before calling a tool is finished, so it
        // moves into scrollback ahead of the call it led to.
        let lines = self.narration_rows();
        lock_value(&self.calls.live_tail).clear();
        if let Ok(mut running) = self.calls.running.lock() {
            running.push(Running {
                id: call.id.clone(),
                label: self.running_label(call, activity),
                started: std::time::Instant::now(),
                tail: call.name == "shell",
            });
        }
        if lines.is_empty() {
            self.draw_stream();
        } else {
            self.commit_lines(&lines);
        }
    }

    /// Shows what became of a call, or holds its row back to be told with others.
    pub(super) fn call_finished(
        &self,
        call: &turn::PreparedCall,
        output: &ToolOutput,
        elapsed: std::time::Duration,
    ) {
        self.touch_tool_paths(call);
        if let Ok(mut running) = self.calls.running.lock() {
            running.retain(|running| running.id != call.id);
        }
        // A plan change is reported by its own event.
        if call.name == "update_plan" && !output.is_error {
            self.request_frame();
        } else if let Some(activity) = self.held_activity(call, output) {
            lock_value(&self.calls.held).push(HeldRow {
                activity,
                row: self.finished_row(call, output, elapsed),
                elapsed,
            });
            // Drawn at once, as a committed row would be.
            self.draw_stream();
        } else {
            self.commit_finished(call, output, elapsed);
        }
    }

    /// Draws a finished call's row: the status glyph in the success or error
    /// colour, the tool and target as text, and the details after them dimmed.
    pub(super) fn styled_tool_rows(&self, row: &ToolRow, failed: bool) -> Vec<String> {
        let theme = self.theme();
        let style = RowStyle {
            status: theme.sgr(if failed { Slot::Error } else { Slot::Success }, self.depth),
            dim: theme.sgr(Slot::Dim, self.depth),
            ascii: self.ascii,
            links: self.hyperlinks,
        };
        render_tool_row(row, usize::from(self.width()), &style)
    }

    /// Returns the activity a finished call is held under, or `None` when it
    /// commits at once: grouping is off, it failed, it repeated an earlier
    /// call, or it is not an exploration call.
    fn held_activity(
        &self,
        call: &turn::PreparedCall,
        output: &ToolOutput,
    ) -> Option<rune_tools::Activity> {
        if !self.calls.collapse || self.accessible || output.is_error {
            return None;
        }
        if output.text.starts_with(turn::REPEAT_MARKER) {
            return None;
        }
        self.registry
            .activity(&call.name)
            .filter(|activity| groupable(*activity))
    }

    /// Returns true when an event leaves held exploration calls held: another
    /// exploration call starting, or one finishing that is held too.
    pub(super) fn keeps_hold(&self, event: &Event) -> bool {
        match event {
            Event::ToolStarted { activity, .. } => groupable(*activity),
            Event::ToolFinished { call, output, .. } => self.held_activity(call, output).is_some(),
            _ => false,
        }
    }

    /// Commits held exploration calls: three or more as one row, fewer as a
    /// row each.
    pub(super) fn flush_held(&self) {
        let held = std::mem::take(&mut *lock_value(&self.calls.held));
        if held.is_empty() {
            return;
        }
        let lines: Vec<String> = if held.len() >= GROUP_MIN {
            self.styled_tool_rows(&group_row(&held, self.glyphs()), false)
        } else {
            held.iter()
                .flat_map(|held| self.styled_tool_rows(&held.row, false))
                .collect()
        };
        self.commit_as(RowKind::Tool, &lines);
    }

    /// Returns how this session marks a finished call.
    const fn glyphs(&self) -> RowGlyphs {
        if self.accessible {
            RowGlyphs::Words
        } else if self.ascii {
            RowGlyphs::Ascii
        } else {
            RowGlyphs::Unicode
        }
    }

    /// The lines a write or an edit changed, one labelled line each without
    /// line numbers, at most [`EDIT_PREVIEW_LINES`], then how many more there
    /// were.
    pub(super) fn accessible_changes(
        call: &turn::PreparedCall,
        output: &ToolOutput,
    ) -> Vec<String> {
        use rune_term::diff::Op;
        with_change_hunks(call, output, |hunks, _| {
            let changed: Vec<String> = hunks
                .iter()
                .flat_map(|hunk| &hunk.lines)
                .filter_map(|line| {
                    let sign = match line.op {
                        Op::Added => '+',
                        Op::Removed => '-',
                        Op::Context => return None,
                    };
                    Some(format!("Tool: {sign} {}", transcript::sanitize(line.text)))
                })
                .collect();
            let more = changed.len().saturating_sub(EDIT_PREVIEW_LINES);
            let mut lines: Vec<String> = changed.into_iter().take(EDIT_PREVIEW_LINES).collect();
            if more > 0 {
                lines.push(format!("Tool: {more} more changed lines"));
            }
            lines
        })
        .unwrap_or_default()
    }

    /// Draws the lines a write or an edit removed and added, cut to a few,
    /// under its row.
    pub(super) fn change_preview(
        &self,
        call: &turn::PreparedCall,
        output: &ToolOutput,
    ) -> Vec<String> {
        use rune_term::diff::Op;
        with_change_hunks(call, output, |hunks, cut| {
            let style = self.diff_style();
            let changed = hunks
                .iter()
                .flat_map(|hunk| &hunk.lines)
                .filter(|line| line.op != Op::Context)
                .count();
            let mut shown = rune_term::diff::render(
                hunks,
                &style,
                Some(EDIT_PREVIEW_LINES),
                usize::from(self.width()),
                self.ascii,
            );
            // The tool cut its preview; say so unless the view already does.
            if cut && changed <= EDIT_PREVIEW_LINES {
                let ellipsis = if self.ascii { "..." } else { "\u{2026}" };
                shown.push(format!("    {}{ellipsis}{}", style.dim, style.reset));
            }
            shown
        })
        .unwrap_or_default()
    }

    /// The diff colours of this session's theme: tinted rows where the terminal
    /// has 256 colours or more, else coloured signs and bold changed words.
    pub(super) fn diff_style(&self) -> rune_term::diff::DiffStyle {
        let sgr = |slot| self.theme().sgr(slot, self.depth);
        let tinted = matches!(self.depth, ColorDepth::TrueColor | ColorDepth::Ansi256);
        let tint = |slot| if tinted { sgr(slot) } else { String::new() };
        rune_term::diff::DiffStyle {
            number: sgr(Slot::Dim),
            added_sign: sgr(Slot::Success),
            removed_sign: sgr(Slot::Error),
            added_bg: tint(Slot::DiffAddedBg),
            removed_bg: tint(Slot::DiffRemovedBg),
            added_word: tint(Slot::DiffAddedWord),
            removed_word: tint(Slot::DiffRemovedWord),
            emphasis: if tinted {
                String::new()
            } else {
                "\u{1b}[1m".to_owned()
            },
            dim: sgr(Slot::Dim),
            reset: rune_term::engine::Style::RESET.to_owned(),
        }
    }

    /// Returns what a running call is doing, such as `Reading src/app.js`.
    fn running_label(&self, call: &turn::PreparedCall, activity: rune_tools::Activity) -> String {
        let target = self.call_target(call);
        let subject = if target.is_empty() {
            &call.name
        } else {
            &target
        };
        format!("{} {subject}", activity.running_label())
    }

    /// Returns the rows that show work in progress: each running call, or,
    /// while the model has said nothing yet, that it is working.
    ///
    /// Each row carries a turning glyph and the time spent so far, so a long
    /// call or a slow first token is visibly alive rather than a frozen screen.
    pub(super) fn live_rows(&self) -> Vec<String> {
        let dim = self.theme().sgr(Slot::Dim, self.depth);
        let reset = rune_term::engine::Style::RESET;
        let row = |label: &str, started: std::time::Instant| {
            let elapsed = started.elapsed();
            let frame = spinner_frame(elapsed, self.ascii, self.calls.reduced_motion);
            format!("{dim}  {frame} {label} {}{reset}", format_elapsed(elapsed))
        };
        let width = usize::from(self.width());
        let tail = self.tail_rows(width, &dim);
        let mut rows = Vec::new();
        if let Ok(running) = self.calls.running.lock() {
            let mut tail = Some(tail);
            for call in running.iter() {
                rows.push(row(&call.label, call.started));
                if call.tail
                    && let Some(tail) = tail.take()
                {
                    rows.extend(tail);
                }
            }
        }
        let waiting = (*lock_value(&self.provider_retry)).filter(|retry| retry.delay.is_some());
        if rows.is_empty()
            && let Some(retry) = waiting
        {
            let since = self
                .turn_started
                .lock()
                .ok()
                .and_then(|started| *started)
                .unwrap_or_else(std::time::Instant::now);
            let frame = spinner_frame(since.elapsed(), self.ascii, self.calls.reduced_motion);
            let text = retry_row(&retry, std::time::SystemTime::now());
            rows.push(format!("{dim}  {frame} {text}{reset}"));
        } else if rows.is_empty() {
            rows.extend(self.thinking_rows(&row, width, &dim));
        }
        let style = RowStyle {
            status: String::new(),
            dim: String::new(),
            ascii: self.ascii,
            links: false,
        };
        for held in lock_value(&self.calls.held).iter() {
            for line in render_tool_row(&held.row, width, &style) {
                rows.push(format!("{dim}{line}{reset}"));
            }
        }
        rows
    }

    /// Returns the newest output lines of a running command as dim rows,
    /// indented under its row: each line's text after its last carriage
    /// return, sanitized, with tabs expanded and cut to fit.
    fn tail_rows(&self, width: usize, dim: &str) -> Vec<String> {
        let reset = rune_term::engine::Style::RESET;
        lock_value(&self.calls.live_tail)
            .iter()
            .filter_map(|line| {
                let line = line.trim_end_matches('\r');
                let line = line.rsplit('\r').next().unwrap_or_default();
                let text = rune_term::width::expand_tabs(&transcript::sanitize(line));
                let text = text.trim_end();
                (!text.trim().is_empty()).then(|| {
                    let cut = shorten(text, width.saturating_sub(4), self.ascii);
                    format!("{dim}    {cut}{reset}")
                })
            })
            .take(TAIL_ROWS)
            .collect()
    }

    /// Redraws the live region while a turn is quiet, at most four times a
    /// second, so the spinner and the elapsed time move. The pause between
    /// redraws is long enough that a reader waiting for a quiet terminal,
    /// such as a PTY harness, still sees one while a turn is held.
    pub(super) fn tick(&self) {
        let interval = tick_interval(self.calls.reduced_motion);
        if self.accessible {
            return;
        }
        let live = self
            .turn_started
            .lock()
            .is_ok_and(|started| started.is_some());
        if !live {
            return;
        }
        let Ok(mut last) = self.calls.last_tick.lock() else {
            return;
        };
        if last.is_some_and(|last| last.elapsed() < interval) {
            return;
        }
        *last = Some(std::time::Instant::now());
        drop(last);
        self.request_frame();
    }

    /// Returns the scrollback row for a call that has finished.
    pub(super) fn finished_row(
        &self,
        call: &turn::PreparedCall,
        output: &ToolOutput,
        elapsed: std::time::Duration,
    ) -> ToolRow {
        let mut row = tool_row(
            &call.name,
            &self.call_target(call),
            output,
            elapsed,
            self.glyphs(),
        );
        row.link = self.target_link(call);
        row
    }

    /// Returns the `file://` URI a call's target links to: the absolute path
    /// a read, list, search, edit or write call names.
    fn target_link(&self, call: &turn::PreparedCall) -> Option<String> {
        use rune_tools::Activity;
        let activity = self.registry.activity(&call.name)?;
        if !matches!(
            activity,
            Activity::Read | Activity::List | Activity::Search | Activity::Edit | Activity::Write
        ) {
            return None;
        }
        let arguments: serde_json::Value = serde_json::from_str(&call.arguments).ok()?;
        let path = arguments.get("path")?.as_str()?;
        if path.is_empty() || path.contains('\n') {
            return None;
        }
        let path = Utf8Path::new(path);
        let absolute = if path.is_absolute() {
            path.to_owned()
        } else {
            self.context.workspace().join(path)
        };
        Some(rune_term::width::file_uri(absolute.as_str()))
    }

    /// Returns what a call acts on, such as a path or a command, cut to fit.
    fn call_target(&self, call: &turn::PreparedCall) -> String {
        let arguments = serde_json::from_str(&call.arguments).unwrap_or_default();
        let target =
            turn::permission_target_for(&self.registry, &call.name, &arguments).unwrap_or_default();
        let width = usize::from(self.width()).saturating_sub(40).clamp(16, 72);
        shorten_middle(target.lines().next().unwrap_or_default(), width, self.ascii)
    }

    /// Clears retry state when a request advances or the turn is finalized.
    pub(super) fn clear_provider_retry(&self) -> bool {
        self.provider_retry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .is_some()
    }

    /// Drops the events of the turn that just finished.
    pub(super) fn clear_events(&self) {
        if let Ok(mut events) = self.events.lock() {
            events.clear();
        }
        if let Ok(mut running) = self.calls.running.lock() {
            running.clear();
        }
        lock_value(&self.calls.held).clear();
        if let Ok(mut started) = self.turn_started.lock() {
            *started = None;
        }
    }
}

/// A call that is running, as the live region shows it.
#[derive(Clone, Debug)]
pub(super) struct Running {
    pub(super) id: String,
    pub(super) label: String,
    pub(super) started: std::time::Instant,
    /// Whether the call's newest output lines are drawn under it.
    pub(super) tail: bool,
}

/// Builds the hunks a write or an edit changed and hands them to `render`,
/// with whether the tool cut its own preview. An edit is read from its
/// arguments, numbered from the line its result names; another write from the
/// tool's preview. `None` for a call that changed no file.
fn with_change_hunks<R>(
    call: &turn::PreparedCall,
    output: &ToolOutput,
    render: impl FnOnce(&[rune_term::diff::Hunk<'_>], bool) -> R,
) -> Option<R> {
    use rune_term::diff::{DiffLine, Hunk, Op};
    if call.name == "edit_file" {
        let arguments: serde_json::Value =
            serde_json::from_str(&call.arguments).unwrap_or_default();
        let pairs = rune_tools::preview::edit_pairs(&arguments);
        let hunks = edit_hunks(&pairs, first_changed_line(&output.text));
        return Some(render(&hunks, false));
    }
    let diff = output.diff.as_ref()?;
    let mut cut = false;
    let lines = diff
        .lines()
        .filter_map(|line| {
            if line == "..." {
                cut = true;
            }
            let (mark, text) = line.split_at_checked(2)?;
            let op = match mark {
                "- " => Op::Removed,
                "+ " => Op::Added,
                _ => return None,
            };
            Some(DiffLine {
                op,
                old: None,
                new: None,
                text,
            })
        })
        .collect::<Vec<_>>();
    Some(render(&[Hunk { lines }], cut))
}

/// A finished call's row, before it is drawn.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) struct ToolRow {
    /// The status mark.
    glyph: &'static str,
    /// The tool, or what a group of calls did.
    label: String,
    /// What the call acted on, already cut to fit.
    target: String,
    /// What the call produced; empty for a failure.
    result: String,
    /// How long it ran; empty when too short to matter.
    elapsed: String,
    /// The first line of a failed call's error.
    failure: Option<String>,
    /// The `file://` URI the target links to, when it is a file.
    link: Option<String>,
}

impl ToolRow {
    /// Returns the row as one line, as accessible output reads it, with the
    /// details after ` - ` and joined by `, ` when `ascii` is set.
    pub(super) fn plain(&self, ascii: bool) -> String {
        let mut row = format!("{} {}", self.glyph, self.label);
        if !self.target.is_empty() {
            row.push(' ');
            row.push_str(&self.target);
        }
        let failure = self
            .failure
            .as_deref()
            .filter(|failure| !failure.is_empty())
            .map(|failure| shorten(failure, 96, ascii));
        let details: Vec<String> = failure
            .into_iter()
            .chain([self.result.clone(), self.elapsed.clone()])
            .filter(|part| !part.is_empty())
            .collect();
        if !details.is_empty() {
            row.push_str(if ascii { " - " } else { " \u{b7} " });
            row.push_str(&details.join(if ascii { ", " } else { " \u{b7} " }));
        }
        row
    }
}

/// How a tool row is drawn.
struct RowStyle {
    /// Escape for the status glyph.
    status: String,
    /// Escape for the result and the elapsed time.
    dim: String,
    /// Whether only ASCII is drawn.
    ascii: bool,
    /// Whether a file target is written as a hyperlink.
    links: bool,
}

/// Widest a tool row is laid out for, so results stay near the call on a
/// wide terminal.
const TOOL_ROW_MAX_WIDTH: usize = 100;

/// Draws a tool row: `  {glyph} {label} {target}`, then its result and time.
///
/// The result and time end one column short of the row's width when they fit
/// with three spaces to spare, and follow the call after a separator
/// otherwise. A failure's first error line is the row below.
fn render_tool_row(row: &ToolRow, width: usize, style: &RowStyle) -> Vec<String> {
    let reset = rune_term::engine::Style::RESET;
    let separator = if style.ascii { " - " } else { " \u{b7} " };
    let mut left = format!("  {} {}", row.glyph, row.label);
    let mut styled = format!("  {}{}{reset} {}", style.status, row.glyph, row.label);
    if !row.target.is_empty() {
        left.push(' ');
        left.push_str(&row.target);
        styled.push(' ');
        match row.link.as_deref() {
            Some(uri) if style.links => styled.push_str(&rune_term::width::hyperlink(
                uri,
                &row.target,
                &rune_term::width::link_id(),
            )),
            _ => styled.push_str(&row.target),
        }
    }
    let right = [row.result.as_str(), row.elapsed.as_str()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(separator);
    let mut rows = Vec::with_capacity(2);
    if right.is_empty() {
        rows.push(styled);
    } else {
        let limit = width.min(TOOL_ROW_MAX_WIDTH).saturating_sub(1);
        let (left_width, right_width) = (
            rune_term::width::str_width(&left),
            rune_term::width::str_width(&right),
        );
        let gap = if left_width.saturating_add(3).saturating_add(right_width) <= limit {
            " ".repeat(limit.saturating_sub(left_width).saturating_sub(right_width))
        } else {
            separator.to_owned()
        };
        rows.push(format!("{styled}{}{gap}{right}{reset}", style.dim));
    }
    if let Some(failure) = row.failure.as_deref().filter(|failure| !failure.is_empty()) {
        let cut = shorten(failure, width.saturating_sub(4), style.ascii);
        rows.push(format!("{}    {cut}{reset}", style.dim));
    }
    rows
}

/// Builds the row for a finished call: status, tool, target, and what it
/// produced, or for a failure the first line of its error.
///
/// The body is what the model asked for and already has, so only its outcome
/// reaches the conversation; printing it again would bury the answer under the
/// material it was drawn from.
fn tool_row(
    name: &str,
    target: &str,
    output: &ToolOutput,
    elapsed: std::time::Duration,
    glyphs: RowGlyphs,
) -> ToolRow {
    let ascii = glyphs != RowGlyphs::Unicode;
    ToolRow {
        glyph: row_glyph(!output.is_error, glyphs),
        label: transcript::sanitize(name),
        target: transcript::sanitize(target),
        result: if output.is_error {
            String::new()
        } else {
            transcript::sanitize(&result_summary(name, output, ascii))
        },
        elapsed: shown_elapsed(elapsed),
        failure: output.is_error.then(|| error_line(&output.text)),
        link: None,
    }
}

/// Returns the status mark of a finished row.
const fn row_glyph(succeeded: bool, glyphs: RowGlyphs) -> &'static str {
    match (succeeded, glyphs) {
        (true, RowGlyphs::Unicode) => "\u{2713}",
        (false, RowGlyphs::Unicode) => "\u{2717}",
        (true, RowGlyphs::Ascii) => "+",
        (false, RowGlyphs::Ascii) => "x",
        (true, RowGlyphs::Words) => "done",
        (false, RowGlyphs::Words) => "failed",
    }
}

/// Returns a call's time as a row shows it, empty under a tenth of a second.
fn shown_elapsed(elapsed: std::time::Duration) -> String {
    if elapsed >= std::time::Duration::from_millis(100) {
        format_elapsed(elapsed)
    } else {
        String::new()
    }
}

/// A successful exploration call held to be folded into one row with others.
#[derive(Clone, Debug)]
pub(super) struct HeldRow {
    pub(super) activity: rune_tools::Activity,
    pub(super) row: ToolRow,
    pub(super) elapsed: std::time::Duration,
}

/// Returns true for the calls a burst of exploration is folded from.
const fn groupable(activity: rune_tools::Activity) -> bool {
    matches!(
        activity,
        rune_tools::Activity::Read | rune_tools::Activity::List | rune_tools::Activity::Search
    )
}

/// Held calls at or above which they commit as one row.
const GROUP_MIN: usize = 3;

/// Returns the one row that stands for a group of held calls, such as
/// `read 3 files, searched 1 pattern`.
fn group_row(held: &[HeldRow], glyphs: RowGlyphs) -> ToolRow {
    let count = |activity| held.iter().filter(|row| row.activity == activity).count();
    let parts: Vec<String> = [
        (rune_tools::Activity::Read, "read", "file"),
        (rune_tools::Activity::List, "listed", "path"),
        (rune_tools::Activity::Search, "searched", "pattern"),
    ]
    .into_iter()
    .filter_map(|(activity, verb, noun)| {
        let n = count(activity);
        (n > 0).then(|| format!("{verb} {}", plural(n, noun)))
    })
    .collect();
    let elapsed = held.iter().fold(std::time::Duration::ZERO, |sum, row| {
        sum.saturating_add(row.elapsed)
    });
    ToolRow {
        glyph: row_glyph(true, glyphs),
        label: parts.join(", "),
        target: String::new(),
        result: String::new(),
        elapsed: shown_elapsed(elapsed),
        failure: None,
        link: None,
    }
}

/// Most output lines drawn under a running command.
const TAIL_ROWS: usize = 3;

/// Cuts a live answer row wider than `width` to end in an ellipsis. Rows in
/// scrollback are written whole; only the region that is repainted must fit.
pub(super) fn fit_live_row(row: String, width: usize, ascii: bool) -> String {
    if rune_term::width::str_width(&row) <= width {
        return row;
    }
    let (kept, _) = rune_term::width::truncate_to_width(&row, width.saturating_sub(1));
    let reset = if kept.contains('\u{1b}') {
        rune_term::engine::Style::RESET
    } else {
        ""
    };
    let ellipsis = if ascii { ">" } else { "\u{2026}" };
    format!("{kept}{reset}{ellipsis}")
}

/// Returns whether file targets are written as hyperlinks.
///
/// `auto` leaves them out where a terminal is known to show the escape as
/// text or to corrupt the screen with it: a dumb terminal, accessible output,
/// screen, Emacs, tmux, and VTE before 0.50.
pub(super) fn hyperlinks_enabled(
    setting: &str,
    caps: &rune_term::probe::TerminalCaps,
    depth: ColorDepth,
    accessible: bool,
    lookup: impl Fn(&str) -> Option<String>,
) -> bool {
    match setting {
        "on" => return true,
        "off" => return false,
        _ => {}
    }
    let term = caps.env.term.as_deref().unwrap_or_default();
    let old_vte = caps
        .env
        .vte_version
        .as_deref()
        .and_then(|version| version.trim().parse::<u32>().ok())
        .is_some_and(|version| version < 5000);
    !((depth == ColorDepth::None && term == "dumb")
        || accessible
        || (term.starts_with("screen") && caps.env.tmux.is_none())
        || term.starts_with("eterm")
        || lookup("INSIDE_EMACS").is_some_and(|value| !value.is_empty())
        || caps.tmux
        || old_vte)
}

/// How a finished call's status is marked.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RowGlyphs {
    /// A check or a cross.
    Unicode,
    /// Plain characters, for a terminal limited to ASCII.
    Ascii,
    /// Words, for a screen reader, which reads a symbol by its name.
    Words,
}

/// Summarizes what a call produced in a few words.
/// Shortest pause between redraws of a running turn's live region.
const TICK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(125);

/// How often the live region redraws with reduced motion.
const REDUCED_TICK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(1000);

/// The spinner, one frame per [`TICK_INTERVAL`].
const SPINNER: [&str; 10] = [
    "\u{280b}", "\u{2819}", "\u{2839}", "\u{2838}", "\u{283c}", "\u{2834}", "\u{2826}", "\u{2827}",
    "\u{2807}", "\u{280f}",
];

/// The spinner in ASCII.
const ASCII_SPINNER: [&str; 4] = ["-", "\\", "|", "/"];

/// Returns how often the live region redraws while a turn is quiet.
const fn tick_interval(reduced: bool) -> std::time::Duration {
    if reduced {
        REDUCED_TICK_INTERVAL
    } else {
        TICK_INTERVAL
    }
}

/// Returns the spinner glyph for a row that has run for `elapsed`.
fn spinner_frame(elapsed: std::time::Duration, ascii: bool, reduced: bool) -> &'static str {
    if reduced {
        return if ascii { "..." } else { "\u{2026}" };
    }
    let frames: &[&str] = if ascii { &ASCII_SPINNER } else { &SPINNER };
    let step = elapsed
        .as_millis()
        .checked_div(TICK_INTERVAL.as_millis())
        .unwrap_or(0);
    let index = usize::try_from(step)
        .unwrap_or(0)
        .checked_rem(frames.len())
        .unwrap_or(0);
    frames.get(index).copied().unwrap_or_default()
}

/// Changed lines drawn under an edit's tool row before the rest is counted.
const EDIT_PREVIEW_LINES: usize = 12;

/// The hunks of each replacement an edit asks for, numbered from
/// `first_line` when one replacement's place in the file is known; otherwise
/// the numbers are left blank, since they would count from the snippet.
pub(super) fn edit_hunks(
    pairs: &[(String, String)],
    first_line: Option<usize>,
) -> Vec<rune_term::diff::Hunk<'_>> {
    let first_line = first_line.filter(|_| pairs.len() == 1);
    pairs
        .iter()
        .flat_map(|(old, new)| {
            let mut hunks = rune_term::diff::hunks(old, new, first_line.unwrap_or(1));
            if first_line.is_none() {
                for line in hunks.iter_mut().flat_map(|hunk| hunk.lines.iter_mut()) {
                    line.old = None;
                    line.new = None;
                }
            }
            hunks
        })
        .collect()
}

/// The first line of the `line N` or `lines A-B` detail of an edit's result.
fn first_changed_line(text: &str) -> Option<usize> {
    let rest = text
        .split_once("lines ")
        .or_else(|| text.split_once("line "))
        .map(|(_, rest)| rest)?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok().filter(|line| *line > 0)
}

fn result_summary(name: &str, output: &ToolOutput, ascii: bool) -> String {
    let lines = || {
        output
            .text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
    };
    let headline = lines().next().unwrap_or_default();
    if output.is_error {
        return shorten(headline, 96, ascii);
    }
    if output.text.starts_with(turn::REPEAT_MARKER) {
        return "unchanged, not re-run".to_owned();
    }
    match name {
        "shell" => {
            let state = output
                .text
                .lines()
                .rev()
                .map(str::trim)
                .find(|line| line.starts_with('[') && line.ends_with(']'))
                .map(|state| {
                    let state = &state[1..state.len().saturating_sub(1)];
                    state
                        .strip_prefix("exited with status ")
                        .map_or_else(|| shorten(state, 48, ascii), |code| format!("exit {code}"))
                })
                .unwrap_or_default();
            let tests = output
                .text
                .lines()
                .find_map(|line| line.strip_prefix("[tests: ")?.strip_suffix(']'));
            match tests {
                Some(tests) if !state.is_empty() => {
                    format!("{state}{}{tests}", if ascii { ", " } else { " \u{b7} " })
                }
                Some(tests) => tests.to_owned(),
                None => state,
            }
        }
        "read_file" => {
            let count = output
                .text
                .lines()
                .filter(|line| {
                    line.split_once('\t').is_some_and(|(number, _)| {
                        !number.trim().is_empty()
                            && number.trim().bytes().all(|b| b.is_ascii_digit())
                    })
                })
                .count();
            plural(count, "line")
        }
        "grep_files" | "glob_files" => {
            let count = lines().filter(|line| !line.starts_with('[')).count();
            if count == 0 {
                shorten(headline, 48, ascii)
            } else {
                plural(count, if name == "grep_files" { "line" } else { "path" })
            }
        }
        "apply_patch" => shorten(headline.trim_end_matches(':'), 64, ascii),
        // The detail reads like `1 replacement, +3 -1, lines 4-6`; the line
        // counts are the part a reader scans for.
        "edit_file" | "write_file" => headline
            .rsplit_once('(')
            .and_then(|(_, rest)| rest.strip_suffix(')'))
            .map_or_else(
                || shorten(headline, 64, ascii),
                |detail| {
                    let parts: Vec<&str> = detail.split(", ").collect();
                    parts
                        .iter()
                        .position(|part| part.starts_with("new file"))
                        .map(|at| {
                            parts[at..]
                                .iter()
                                .take(2)
                                .copied()
                                .collect::<Vec<_>>()
                                .join(", ")
                        })
                        .or_else(|| {
                            parts
                                .iter()
                                .find(|part| part.starts_with('+'))
                                .map(|part| (*part).to_owned())
                        })
                        .unwrap_or_else(|| detail.to_owned())
                },
            ),
        // What a child changed comes before what it says.
        "subagent" if output.changes.is_some() => {
            let files = output.changes.as_ref().map_or(0, |done| done.files.len());
            format!(
                "{} changed, {}",
                plural(files, "file"),
                shorten(headline, 48, ascii)
            )
        }
        _ => shorten(headline, 64, ascii),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use rune_agent::Host;
    use rune_agent::turn::StopReason;
    use rune_core::error::{ErrorCode, Result, RuneError};
    use rune_term::probe::TerminalEnv;
    use rune_tools::contract::ExecutionContext;

    use super::*;
    use crate::session::test_support::{SharedSink, capture_output, test_host};
    use crate::session::turn_report::report_turn;

    #[test]
    fn the_spinner_has_ten_frames_at_eight_per_second() {
        use std::time::Duration;
        assert_eq!(TICK_INTERVAL, Duration::from_millis(125));
        let frames: Vec<&str> = (0..10)
            .map(|step| spinner_frame(Duration::from_millis(step * 125), false, false))
            .collect();
        assert_eq!(frames, SPINNER.to_vec());
        assert_eq!(
            spinner_frame(Duration::from_millis(1250), false, false),
            SPINNER[0]
        );
        assert_eq!(spinner_frame(Duration::from_millis(250), true, false), "|");
    }

    #[test]
    fn reduced_motion_draws_a_static_glyph_and_ticks_once_a_second() {
        use std::time::Duration;
        for ms in [0, 125, 900, 5_000] {
            assert_eq!(
                spinner_frame(Duration::from_millis(ms), false, true),
                "\u{2026}"
            );
            assert_eq!(spinner_frame(Duration::from_millis(ms), true, true), "...");
        }
        assert_eq!(tick_interval(true), Duration::from_secs(1));
        assert_eq!(tick_interval(false), Duration::from_millis(125));
    }

    #[test]
    fn a_finished_write_shows_the_preview_the_tool_sent() {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let host = test_host();
        *host.screen.live_out.lock().expect("lock") =
            Some(Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes)))));
        let mut output = ToolOutput::success("wrote notes.txt (+2 -1, lines 1-2)");
        output.diff = Some("- before\n+ after\n+ more\n...".to_owned());
        host.emit(Event::ToolFinished {
            call: turn::PreparedCall {
                id: "c1".to_owned(),
                name: "write_file".to_owned(),
                arguments: r#"{"path":"notes.txt","content":"after\nmore"}"#.to_owned(),
            },
            output,
            elapsed: std::time::Duration::from_millis(2),
        });
        let shown = String::from_utf8_lossy(&bytes.lock().expect("lock")).into_owned();
        let plain = shown.replace("\u{1b}[0m", "");
        assert!(plain.contains("    - before"), "{plain}");
        assert!(plain.contains("    + more"), "{plain}");
        assert!(plain.contains('\u{2026}'), "{plain}");
    }

    #[test]
    fn a_finished_edit_shows_the_lines_it_changed_under_its_row() {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let host = test_host();
        *host.screen.live_out.lock().expect("lock") =
            Some(Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes)))));
        host.emit(Event::ToolFinished {
            call: turn::PreparedCall {
                id: "c1".to_owned(),
                name: "edit_file".to_owned(),
                arguments: serde_json::json!({
                    "path": "src/lib.rs",
                    "old_string": "keep\nold line\nkeep too",
                    "new_string": "keep\nnew line\nkeep too",
                })
                .to_string(),
            },
            output: ToolOutput::success("edited src/lib.rs (1 replacement, +1 -1, line 2)"),
            elapsed: std::time::Duration::from_millis(3),
        });
        let shown = String::from_utf8_lossy(&bytes.lock().expect("lock")).into_owned();
        let plain = shown.replace("\u{1b}[0m", "");
        // Numbered from the line the result names, shared lines as context.
        for row in [
            "    2 2   keep",
            "    3   - old line",
            "      3 + new line",
            "    4 4   keep too",
        ] {
            assert!(plain.contains(row), "{row:?} in {plain}");
        }
    }

    #[test]
    fn an_edit_preview_leaves_out_shared_lines_between_two_changes() {
        use rune_term::diff::Op::{Added, Removed};
        let old = "first\nb\nc\nd\ne\nf\ng\nh\nlast";
        let new = "FIRST\nb\nc\nd\ne\nf\ng\nh\nLAST";
        let pairs = [(old.to_owned(), new.to_owned())];
        let changed: Vec<(rune_term::diff::Op, &str)> = edit_hunks(&pairs, None)
            .into_iter()
            .flat_map(|hunk| hunk.lines)
            .filter(|line| line.op != rune_term::diff::Op::Context)
            .map(|line| (line.op, line.text))
            .collect();
        assert_eq!(
            changed,
            [
                (Removed, "first"),
                (Added, "FIRST"),
                (Removed, "last"),
                (Added, "LAST")
            ]
        );
    }

    #[test]
    fn reporting_a_denied_call_names_the_tool() {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let host = test_host();
        *host.screen.live_out.lock().expect("lock") =
            Some(Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes)))));
        host.emit(Event::ToolDenied {
            call: turn::PreparedCall {
                id: "c1".to_owned(),
                name: "shell".to_owned(),
                arguments: "{}".to_owned(),
            },
            reason: "denied by a rule".to_owned(),
        });
        let outcome = turn::TurnOutcome {
            error: None,
            judge: None,
            stop_reason: StopReason::Completed,
            text: String::new(),
            answer: String::new(),
            narration: Vec::new(),
            reasoning: String::new(),
            usage: rune_net::stream::Usage::default(),
            last_request: rune_net::stream::Usage::default(),
            steps: 1,
            verification: turn::Verification::NotApplicable,
            checks: rune_agent::verify::CheckSummary::default(),
            calls: Vec::new(),
            repairs: Vec::new(),
            repaired_calls: 0,
        };
        // The refusal reaches scrollback when it happens, and the end of the
        // turn does not print it a second time.
        let shown = String::from_utf8_lossy(&bytes.lock().expect("lock")).into_owned();
        assert!(shown.contains("refused shell"), "{shown}");
        let lines = report_turn(&outcome, &host, "").expect("reported");
        assert!(!lines.join("\n").contains("refused shell"), "{lines:?}");
    }

    #[test]
    fn narration_and_finished_calls_reach_scrollback_in_order() {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let host = test_host();
        *host.screen.live_out.lock().expect("lock") =
            Some(Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes)))));
        let call = turn::PreparedCall {
            id: "c1".to_owned(),
            name: "read_file".to_owned(),
            arguments: r#"{"path":"src/session.js"}"#.to_owned(),
        };
        host.emit(Event::TextDelta {
            delta: "Inspecting the module.".to_owned(),
        });
        host.emit(Event::ToolStarted {
            call: call.clone(),
            activity: rune_tools::Activity::Read,
        });
        assert_eq!(host.calls.running.lock().expect("running").len(), 1);
        host.emit(Event::ToolFinished {
            call,
            output: ToolOutput::success("     1\ta\n     2\tb\n"),
            elapsed: std::time::Duration::from_millis(5),
        });
        assert!(host.calls.running.lock().expect("running").is_empty());
        assert!(host.partial_answer().is_empty(), "narration was moved out");

        let shown = String::from_utf8_lossy(&bytes.lock().expect("lock")).into_owned();
        let narration = shown.find("Inspecting the module.").expect("narration");
        let row = shown.find("read_file src/session.js").expect("tool row");
        assert!(narration < row, "{shown}");
        assert!(shown.contains("2 lines"), "{shown}");
    }

    #[test]
    fn a_test_run_row_shows_its_exit_status_and_counts() {
        let output = ToolOutput::success(
            "$ npm test\n[tests: 3 passed, 1 failed]\n...\n[exited with status 1]\n",
        );
        assert_eq!(
            result_summary("shell", &output, false),
            "exit 1 \u{b7} 3 passed, 1 failed"
        );
    }

    #[test]
    fn an_edit_row_shows_the_line_counts() {
        let edited = ToolOutput::success("Edited `/w/a.rs` (1 replacement, +3 -1, lines 4-6)");
        assert_eq!(result_summary("edit_file", &edited, false), "+3 -1");
        let created = ToolOutput::success("Wrote `/w/b.rs` (new file, 12 lines, lines 1-12)");
        assert_eq!(
            result_summary("write_file", &created, false),
            "new file, 12 lines"
        );
    }

    #[test]
    fn a_patch_row_shows_its_first_line() {
        let patched = ToolOutput::success("Updated 2 files:\nM a.rs (+1 -1)\nA b.rs (+3)");
        assert_eq!(
            result_summary("apply_patch", &patched, false),
            "Updated 2 files"
        );
    }

    #[test]
    fn a_custom_read_tool_keeps_its_activity_in_transcript_summaries() {
        use rune_tools::{Activity, Tool};

        struct CustomRead;

        impl Tool for CustomRead {
            fn name(&self) -> &'static str {
                "custom_read"
            }

            fn description(&self) -> &'static str {
                "Read fixture content."
            }

            fn input_schema(&self) -> serde_json::Value {
                serde_json::json!({"type": "object"})
            }

            fn activity(&self) -> Activity {
                Activity::Read
            }

            fn call(
                &self,
                _arguments: &serde_json::Value,
                _context: &ExecutionContext,
            ) -> Result<ToolOutput> {
                Ok(ToolOutput::success("fixture content"))
            }
        }

        let mut host = test_host();
        host.registry
            .insert(Box::new(CustomRead))
            .expect("register");
        let activity = host.tool_activity("custom_read").expect("activity");
        assert_eq!(activity, Activity::Read);
        host.emit(Event::ToolStarted {
            call: turn::PreparedCall {
                id: "call_fixture".to_owned(),
                name: "custom_read".to_owned(),
                arguments: "{}".to_owned(),
            },
            activity,
        });

        // A running call is drawn with its own activity, not the generic one.
        let running = host.calls.running.lock().expect("running").clone();
        assert_eq!(running.len(), 1);
        assert_eq!(running[0].label, "Reading custom_read");
        let rows = host.live_rows();
        assert!(rows[0].contains("Reading custom_read"), "{rows:?}");
        assert!(
            rows[0].contains("ms"),
            "the row shows the time so far: {rows:?}"
        );
    }

    /// Returns the screen rows the bytes draw on an 80 by 40 grid.
    fn screen_rows(bytes: &Arc<Mutex<Vec<u8>>>) -> Vec<String> {
        let mut grid = rune_term::Grid::new(80, 40).expect("grid");
        grid.feed(&bytes.lock().expect("bytes")).expect("replay");
        (0..40).map(|row| grid.row_text(row)).collect()
    }

    /// Runs one read of `path` through the host, failing when `error` is set.
    fn emit_read(host: &SessionHost, path: &str, error: Option<&str>) {
        let call = turn::PreparedCall {
            id: format!("read-{path}"),
            name: "read_file".to_owned(),
            arguments: serde_json::json!({ "path": path }).to_string(),
        };
        host.emit(Event::ToolStarted {
            call: call.clone(),
            activity: rune_tools::Activity::Read,
        });
        host.emit(Event::ToolFinished {
            call,
            output: error.map_or_else(|| ToolOutput::success("     1\ta\n"), ToolOutput::failure),
            elapsed: std::time::Duration::from_millis(40),
        });
    }

    /// Returns the rows that hold `needle`.
    fn rows_with<'a>(rows: &'a [String], needle: &str) -> Vec<&'a String> {
        rows.iter().filter(|row| row.contains(needle)).collect()
    }

    /// A row with a result and a time, for the layout tests.
    fn sample_row(target: &str) -> ToolRow {
        ToolRow {
            glyph: "\u{2713}",
            label: "read_file".to_owned(),
            target: target.to_owned(),
            result: "3 lines".to_owned(),
            elapsed: "1.2s".to_owned(),
            failure: None,
            link: None,
        }
    }

    /// Draws a row and strips its escapes.
    fn drawn(row: &ToolRow, width: usize, style: &RowStyle) -> Vec<String> {
        render_tool_row(row, width, style)
            .iter()
            .map(|line| transcript::sanitize(line))
            .collect()
    }

    fn plain_style() -> RowStyle {
        RowStyle {
            status: String::new(),
            dim: String::new(),
            ascii: false,
            links: false,
        }
    }

    #[test]
    fn results_align_at_the_right_when_they_fit() {
        let row = sample_row("src/lib.rs");
        let at_80 = drawn(&row, 80, &plain_style());
        assert_eq!(at_80.len(), 1);
        let line = &at_80[0];
        assert!(
            line.starts_with("  \u{2713} read_file src/lib.rs   "),
            "{line}"
        );
        assert!(line.ends_with("3 lines \u{b7} 1.2s"), "{line}");
        assert_eq!(
            rune_term::width::str_width(line),
            79,
            "ends one column short"
        );
        // A wide terminal still lays the row out within a hundred columns.
        let at_140 = drawn(&row, 140, &plain_style());
        assert_eq!(rune_term::width::str_width(&at_140[0]), 99);
        // Too narrow for three spaces of gap: the result follows the call.
        let long = sample_row(&"x".repeat(30));
        let at_40 = drawn(&long, 40, &plain_style());
        assert_eq!(
            at_40[0],
            format!(
                "  \u{2713} read_file {} \u{b7} 3 lines \u{b7} 1.2s",
                "x".repeat(30)
            )
        );
        let ascii = RowStyle {
            ascii: true,
            ..plain_style()
        };
        let at_40 = drawn(&long, 40, &ascii);
        assert!(at_40[0].ends_with(" - 3 lines - 1.2s"), "{}", at_40[0]);
        // No result and no time: nothing is padded.
        let bare = ToolRow {
            result: String::new(),
            elapsed: String::new(),
            ..row
        };
        assert_eq!(
            drawn(&bare, 80, &plain_style()),
            ["  \u{2713} read_file src/lib.rs"]
        );
    }

    #[test]
    fn targets_are_cut_in_the_middle() {
        let path = "src/very/long/path/to/the/file.rs";
        assert_eq!(shorten_middle(path, 16, false), "src/ver\u{2026}/file.rs");
        assert_eq!(shorten_middle(path, 16, true), "src/ve...file.rs");
        assert_eq!(shorten_middle("short.rs", 16, false), "short.rs");
        // Wide characters are kept whole, and the end gets the larger half.
        assert_eq!(
            shorten_middle("\u{754c}\u{754c}\u{754c}\u{754c}\u{754c}", 8, false),
            "\u{754c}\u{2026}\u{754c}\u{754c}"
        );
        let host = test_host();
        let call = turn::PreparedCall {
            id: "c".to_owned(),
            name: "read_file".to_owned(),
            arguments: serde_json::json!({ "path": format!("{}/end.rs", "d".repeat(40)) })
                .to_string(),
        };
        let target = host.call_target(&call);
        assert!(target.starts_with("ddd"), "{target}");
        assert!(target.ends_with("/end.rs"), "{target}");
        assert_eq!(rune_term::width::str_width(&target), 40);
    }

    #[test]
    fn three_reads_fold_into_one_row_and_two_do_not() {
        let host = test_host();
        let bytes = capture_output(&host);
        for path in ["a.rs", "b.rs", "c.rs"] {
            emit_read(&host, path, None);
        }
        // Held, they are drawn in the live region until something else happens.
        let rows = screen_rows(&bytes);
        assert_eq!(rows_with(&rows, "read_file").len(), 3, "{rows:#?}");
        host.emit(Event::TextDelta {
            delta: "DONE".to_owned(),
        });
        let rows = screen_rows(&bytes);
        assert!(rows_with(&rows, "read_file").is_empty(), "{rows:#?}");
        let group = rows_with(&rows, "read 3 files");
        assert_eq!(group.len(), 1, "{rows:#?}");
        assert!(group[0].starts_with("  \u{2713} read 3 files"), "{rows:#?}");
        assert!(group[0].ends_with("120ms"), "summed time: {rows:#?}");

        // Two reads then an edit: two rows of their own, then the edit.
        let host = test_host();
        let bytes = capture_output(&host);
        emit_read(&host, "a.rs", None);
        emit_read(&host, "b.rs", None);
        host.emit(Event::ToolFinished {
            call: turn::PreparedCall {
                id: "e".to_owned(),
                name: "edit_file".to_owned(),
                arguments: r#"{"path":"a.rs"}"#.to_owned(),
            },
            output: ToolOutput::success("edited"),
            elapsed: std::time::Duration::from_millis(1),
        });
        let rows = screen_rows(&bytes);
        let reads: Vec<usize> = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.contains("read_file"))
            .map(|(at, _)| at)
            .collect();
        let edit = rows
            .iter()
            .position(|row| row.contains("edit_file"))
            .expect("edit row");
        assert_eq!(reads.len(), 2, "{rows:#?}");
        assert!(reads.iter().all(|at| *at < edit), "{rows:#?}");
        assert!(rows_with(&rows, "read 2 files").is_empty(), "{rows:#?}");
    }

    #[test]
    fn grouping_is_off_when_collapse_tool_calls_is_false() {
        let mut host = test_host();
        host.calls.collapse = false;
        let bytes = capture_output(&host);
        for path in ["a.rs", "b.rs", "c.rs"] {
            emit_read(&host, path, None);
        }
        assert!(lock_value(&host.calls.held).is_empty(), "nothing is held");
        let rows = screen_rows(&bytes);
        assert_eq!(rows_with(&rows, "read_file").len(), 3, "{rows:#?}");
        assert!(rows_with(&rows, "read 3 files").is_empty(), "{rows:#?}");
    }

    #[test]
    fn a_failure_ends_a_group() {
        let host = test_host();
        let bytes = capture_output(&host);
        emit_read(&host, "one.rs", None);
        emit_read(&host, "two.rs", None);
        emit_read(&host, "three.rs", Some("three.rs does not exist"));
        emit_read(&host, "four.rs", None);
        emit_read(&host, "five.rs", None);
        host.emit(Event::TextDelta {
            delta: "DONE".to_owned(),
        });
        let rows = screen_rows(&bytes);
        let at = |needle: &str| {
            rows.iter()
                .position(|row| row.contains(needle))
                .unwrap_or_else(|| panic!("{needle}: {rows:#?}"))
        };
        let order = [
            at("read_file one.rs"),
            at("read_file two.rs"),
            at("\u{2717} read_file three.rs"),
            at("    three.rs does not exist"),
            at("read_file four.rs"),
            at("read_file five.rs"),
        ];
        assert!(order.windows(2).all(|pair| pair[0] < pair[1]), "{rows:#?}");
        // The idle hint row names `@ files`; no row groups the reads.
        assert!(
            rows_with(&rows, "files")
                .iter()
                .all(|row| row.starts_with("/ commands")),
            "no group: {rows:#?}"
        );
    }

    #[test]
    fn a_failed_call_shows_its_error_on_the_next_row() {
        let error = RuneError::new(ErrorCode::NotFound, "`missing.txt` does not exist");
        let output = ToolOutput::from_error(&error);
        let row = tool_row(
            "read_file",
            "missing.txt",
            &output,
            std::time::Duration::from_millis(1500),
            RowGlyphs::Unicode,
        );
        let rows = drawn(&row, 80, &plain_style());
        assert_eq!(rows.len(), 2, "{rows:#?}");
        assert!(
            rows[0].starts_with("  \u{2717} read_file missing.txt "),
            "{rows:#?}"
        );
        assert!(rows[0].ends_with(" 1.5s"), "only the time: {rows:#?}");
        assert!(!rows[0].contains("exist"), "{rows:#?}");
        assert_eq!(rows[1], "    `missing.txt` does not exist");
        // A plain error keeps its first non-empty line, cut to the width.
        let output = ToolOutput::failure(format!("\n{}\nsecond line", "e".repeat(60)));
        let row = tool_row(
            "shell",
            "make",
            &output,
            std::time::Duration::ZERO,
            RowGlyphs::Unicode,
        );
        let rows = drawn(&row, 40, &plain_style());
        assert_eq!(rows[0], "  \u{2717} shell make");
        assert_eq!(rows[1], format!("    {}\u{2026}", "e".repeat(35)));
        // Accessible output keeps the error on the row.
        let words = tool_row(
            "shell",
            "make",
            &output,
            std::time::Duration::ZERO,
            RowGlyphs::Words,
        );
        assert!(words.plain(true).starts_with("failed shell make - eee"));
        let done = tool_row(
            "read_file",
            "a.rs",
            &ToolOutput::success("     1\ta\n"),
            std::time::Duration::from_millis(1200),
            RowGlyphs::Words,
        );
        assert_eq!(done.plain(true), "done read_file a.rs - 1 line, 1.2s");
    }

    #[test]
    fn hyperlinks_auto_is_off_inside_tmux_and_on_elsewhere() {
        let caps = |term: &str, vte: Option<&str>, tmux: bool| {
            let env = TerminalEnv {
                term: Some(term.to_owned()),
                vte_version: vte.map(str::to_owned),
                tmux: tmux.then(|| "/tmp/tmux".to_owned()),
                ..TerminalEnv::default()
            };
            let mut caps = rune_term::probe::TerminalCaps::from_env(env);
            caps.tmux = tmux;
            caps
        };
        let none = |_: &str| None;
        let xterm = caps("xterm-256color", None, false);
        let tmux = caps("tmux-256color", None, true);
        let auto = |caps: &rune_term::probe::TerminalCaps| {
            hyperlinks_enabled("auto", caps, ColorDepth::Ansi256, false, none)
        };
        assert!(auto(&xterm));
        assert!(!auto(&tmux));
        assert!(hyperlinks_enabled(
            "on",
            &tmux,
            ColorDepth::Ansi256,
            false,
            none
        ));
        assert!(!hyperlinks_enabled(
            "off",
            &xterm,
            ColorDepth::Ansi256,
            false,
            none
        ));
        assert!(!auto(&caps("screen-256color", None, false)));
        assert!(!auto(&caps("eterm-color", None, false)));
        assert!(!auto(&caps("xterm", Some("4800"), false)));
        assert!(auto(&caps("xterm", Some("7600"), false)));
        assert!(!hyperlinks_enabled(
            "auto",
            &caps("dumb", None, false),
            ColorDepth::None,
            false,
            none
        ));
        assert!(!hyperlinks_enabled(
            "auto",
            &xterm,
            ColorDepth::Ansi256,
            true,
            none
        ));
        assert!(!hyperlinks_enabled(
            "auto",
            &xterm,
            ColorDepth::Ansi256,
            false,
            |key: &str| (key == "INSIDE_EMACS").then(|| "29.1,comint".to_owned())
        ));
    }

    #[test]
    fn a_file_target_links_to_its_absolute_path_with_an_id() {
        let mut host = test_host();
        host.hyperlinks = true;
        let bytes = capture_output(&host);
        let call = turn::PreparedCall {
            id: "c".to_owned(),
            name: "read_file".to_owned(),
            arguments: r#"{"path":"src/a b.rs"}"#.to_owned(),
        };
        let row = host.finished_row(
            &call,
            &ToolOutput::success("     1\ta\n"),
            std::time::Duration::ZERO,
        );
        let uri = row.link.clone().expect("a file target links");
        assert!(uri.starts_with("file://"), "{uri}");
        assert!(uri.ends_with("/tmp/src/a b.rs"), "{uri}");
        let drawn = host.styled_tool_rows(&row, false).join("");
        let id = format!("\u{1b}]8;id=rune-{}-", std::process::id());
        assert!(drawn.contains(&id), "{drawn:?}");
        assert!(
            drawn.contains("/tmp/src/a%20b.rs\u{1b}\\src/a b.rs\u{1b}]8;;\u{1b}\\"),
            "{drawn:?}"
        );
        host.commit_as(RowKind::Tool, &host.styled_tool_rows(&row, false));
        let mut grid = rune_term::Grid::new(80, 40).expect("grid");
        grid.feed(&bytes.lock().expect("bytes")).expect("replay");
        let (line, col) = (0..40)
            .find_map(|line| {
                let text = grid.row_text(line);
                let at = text.find("src/a b.rs")?;
                let col = rune_term::width::str_width(&text[..at]);
                Some((line, u16::try_from(col).expect("column")))
            })
            .expect("target drawn");
        let linked = grid.cell_hyperlink(line, col).expect("linked cell");
        assert!(linked.ends_with("/tmp/src/a%20b.rs"), "{linked}");
        // A call that names no file, and a session with links off, write none.
        let shell = turn::PreparedCall {
            id: "s".to_owned(),
            name: "shell".to_owned(),
            arguments: r#"{"command":"ls"}"#.to_owned(),
        };
        assert!(host.target_link(&shell).is_none());
        host.hyperlinks = false;
        assert!(
            !host
                .styled_tool_rows(&row, false)
                .join("")
                .contains("\u{1b}]8;")
        );
    }

    #[test]
    fn a_running_command_shows_its_newest_output_under_its_row() {
        let host = test_host();
        let call = turn::PreparedCall {
            id: "s".to_owned(),
            name: "shell".to_owned(),
            arguments: r#"{"command":"make"}"#.to_owned(),
        };
        *lock_value(&host.calls.live_tail) = vec!["stale".to_owned()];
        host.emit(Event::ToolStarted {
            call: call.clone(),
            activity: rune_tools::Activity::Execute,
        });
        assert!(
            lock_value(&host.calls.live_tail).is_empty(),
            "a start clears the tail"
        );
        *lock_value(&host.calls.live_tail) = vec![
            "TAIL-1".to_owned(),
            "\tTAIL-2".to_owned(),
            "10%\r50%\rTAIL-3 done\r".to_owned(),
            format!("TAIL-4 {}", "z".repeat(100)),
        ];
        let rows = host.live_rows();
        assert!(rows[0].contains("make"), "{rows:#?}");
        let tail: Vec<String> = rows[1..]
            .iter()
            .map(|row| transcript::sanitize(row))
            .collect();
        assert_eq!(tail.len(), 3, "at most three: {rows:#?}");
        assert_eq!(tail[0], "    TAIL-1");
        assert_eq!(tail[1], "            TAIL-2");
        assert_eq!(tail[2], "    TAIL-3 done");
        host.emit(Event::ToolFinished {
            call,
            output: ToolOutput::success("$ make\n[exited with status 0]\n"),
            elapsed: std::time::Duration::from_millis(5),
        });
        assert!(
            host.live_rows().iter().all(|row| !row.contains("TAIL-")),
            "the rows go when the call ends"
        );
    }
}

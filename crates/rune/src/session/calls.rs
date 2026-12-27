//! The rows of tool calls: running, finished, held back to be told as one, and
//! the lines a file change touched.

use std::sync::{Arc, Mutex};

use camino::Utf8Path;
use rune_agent::turn::{self, Event};
use rune_term::theme::{ColorDepth, Slot};
use rune_term::transcript;
use rune_tools::contract::ToolOutput;

use super::did::{self, Did, Tense};
use super::screen::RowKind;
use super::text::{format_elapsed, plural, shorten, shorten_middle};
use super::turn_report::retry_row;
use super::{SessionHost, lock_value, went_wrong};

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
    /// The newest output lines of a running command, or what an MCP server last
    /// said of a running call.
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
                call: call.clone(),
                said: self.call_words(call, Some(activity), "", Tense::Present),
                started: std::time::Instant::now(),
                tail: call.name == "shell" || call.name.starts_with("mcp_"),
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
        if self.may_change_files(&call.name) {
            self.files.note_change();
        }
        if let Ok(mut running) = self.calls.running.lock() {
            running.retain(|running| running.call.id != call.id);
        }
        // A plan change is reported by its own event.
        if call.name == "update_plan" && !output.is_error {
            self.request_frame();
        } else if let Some(row) = self.held_row(call, output, elapsed) {
            lock_value(&self.calls.held).push(row);
            // Drawn at once, as a committed row would be.
            self.draw_stream();
        } else {
            self.commit_finished(call, output, elapsed);
        }
    }

    /// Whether a call of this tool may have made or removed files. One that is
    /// not in the registry says nothing about itself.
    fn may_change_files(&self, name: &str) -> bool {
        use rune_tools::Activity::{Delegate, Edit, Execute, Write};
        self.registry
            .activity(name)
            .is_none_or(|activity| matches!(activity, Write | Edit | Execute | Delegate))
    }

    /// Draws a call's row: the status glyph in the colour of its state, what was
    /// done to what as text, and the details after them dimmed.
    pub(super) fn styled_tool_rows(&self, row: &ToolRow) -> Vec<String> {
        let theme = self.theme();
        let status = match row.state {
            RowState::Done => Slot::Success,
            RowState::Failed => Slot::Error,
            RowState::Running => Slot::Accent,
        };
        let style = RowStyle {
            status: theme.sgr(status, self.depth),
            error: theme.sgr(Slot::Error, self.depth),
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

    /// The row of a finished call that is held back, to be told with others.
    pub(super) fn held_row(
        &self,
        call: &turn::PreparedCall,
        output: &ToolOutput,
        elapsed: std::time::Duration,
    ) -> Option<HeldRow> {
        Some(HeldRow {
            activity: self.held_activity(call, output)?,
            row: self.finished_row(call, output, elapsed),
            elapsed,
        })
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
        let lines = held_lines(self, &held);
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

    /// Says what a call does, or did once `result` is there.
    fn call_words(
        &self,
        call: &turn::PreparedCall,
        activity: Option<rune_tools::Activity>,
        result: &str,
        tense: Tense,
    ) -> Did {
        let arguments = serde_json::from_str(&call.arguments).unwrap_or_default();
        let target = self.call_target(call);
        let mut said = did::words(&call.name, activity, &arguments, &target, result, tense);
        // A tool of a server is named by the server, which the user chose.
        let known = self.mcp.as_ref().and_then(|client| {
            let tools = client.tools();
            tools.iter().find(|tool| tool.name == call.name).cloned()
        });
        if let Some(tool) = known {
            let verb = if tense == Tense::Past {
                "used"
            } else {
                "using"
            };
            verb.clone_into(&mut said.verb);
            said.object = format!("{}: {}", tool.server, tool.server_tool);
        }
        Did {
            verb: transcript::sanitize(&said.verb),
            object: transcript::sanitize(&said.object),
        }
    }

    /// Returns the rows that show work in progress: each running call, or,
    /// while the model has said nothing yet, that it is working.
    ///
    /// Each row carries a turning glyph and the time spent so far, so a long
    /// call or a slow first token is visibly alive rather than a frozen screen.
    pub(super) fn live_rows(&self) -> Vec<String> {
        // While a card is open the person is waited for, not the model.
        if self.card_is_open() {
            return Vec::new();
        }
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
                let elapsed = call.started.elapsed();
                rows.extend(self.styled_tool_rows(&ToolRow {
                    glyph: spinner_frame(elapsed, self.ascii, self.calls.reduced_motion),
                    state: RowState::Running,
                    label: call.said.verb.clone(),
                    target: call.said.object.clone(),
                    elapsed: format_elapsed(elapsed),
                    ..ToolRow::default()
                }));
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
            let still = self.calls.reduced_motion || retry.kind == rune_term::footer::LIMIT;
            let frame = spinner_frame(since.elapsed(), self.ascii, still);
            let text = retry_row(
                &retry,
                self.provider_name(),
                &lock_value(&self.endpoint).base_url,
                crate::when::now(),
            );
            rows.push(format!("{dim}  {frame} {text}{reset}"));
        } else if let Some((what, since)) = *lock_value(&self.lanes.other) {
            if rows.is_empty() && !what.is_empty() {
                rows.push(row(what, since));
            }
        } else if rows.is_empty() {
            rows.extend(self.thinking_rows(&row, width, &dim));
        }
        let style = RowStyle {
            status: String::new(),
            error: String::new(),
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

    /// The rows of the calls that ran when the turn was stopped, each with what it
    /// printed last: they would go with the live region, and nothing would say what
    /// was stopped.
    pub(super) fn stopped_rows(&self) -> Vec<String> {
        let stopped = std::mem::take(&mut *lock_value(&self.calls.running));
        let dim = self.theme().sgr(Slot::Dim, self.depth);
        let mut tail = Some(self.tail_rows(usize::from(self.width()), &dim));
        let mut rows = Vec::new();
        for running in stopped {
            let output = ToolOutput::failure("interrupted");
            let elapsed = running.started.elapsed();
            let mut row = self.finished_row(&running.call, &output, elapsed);
            row.under = went_wrong::Told::default();
            "interrupted".clone_into(&mut row.result);
            rows.extend(if self.accessible {
                transcript::accessible_lines(&[transcript::Entry::tool(row.plain(true))])
            } else {
                self.styled_tool_rows(&row)
            });
            if running.tail {
                rows.extend(tail.take().unwrap_or_default());
            }
        }
        self.spaced(RowKind::Tool, &rows)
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
            .is_ok_and(|started| started.is_some())
            || lock_value(&self.lanes.other).is_some();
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
        let activity = self.registry.activity(&call.name);
        let said = self.call_words(call, activity, &output.text, Tense::Past);
        let target = self.call_target(call);
        let mut row = finished(&call.name, &target, said, output, elapsed, self.glyphs());
        // What stands there is the file itself, and not a pattern or a sentence.
        row.link = self.target_link(call).filter(|_| row.target == target);
        // All it printed follows the row.
        if call.id == TYPED {
            row.under = went_wrong::Told::default();
        }
        let arguments = serde_json::from_str(&call.arguments).unwrap_or_default();
        let target = turn::permission_target_for(&self.registry, &call.name, &arguments);
        if self.was_allowed(&call.name, target.as_deref().unwrap_or(&call.name)) {
            if !row.result.is_empty() {
                row.result
                    .push_str(if self.ascii { " - " } else { " \u{b7} " });
            }
            row.result.push_str("allowed by you");
        }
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

    /// Returns what a call acts on, such as a path or the first line of a command.
    fn call_target(&self, call: &turn::PreparedCall) -> String {
        let arguments = serde_json::from_str(&call.arguments).unwrap_or_default();
        let target = handed_over(&call.name, &arguments)
            .map(str::to_owned)
            .or_else(|| turn::permission_target_for(&self.registry, &call.name, &arguments))
            .unwrap_or_default();
        target.lines().next().unwrap_or_default().to_owned()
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
        lock_value(&self.approvals.allowed).clear();
        if let Ok(mut started) = self.turn_started.lock() {
            *started = None;
        }
    }
}

/// The id of a call that is a command the user typed after `!`.
pub(super) const TYPED: &str = "user-shell";

/// What a subagent was asked to do, which is what a reader knows its call by.
pub(crate) fn handed_over<'a>(name: &str, arguments: &'a serde_json::Value) -> Option<&'a str> {
    let task = arguments.get("task")?.as_str()?.trim();
    (name == "subagent" && !task.is_empty()).then_some(task)
}

/// The rows of held exploration calls: three or more as one, fewer as a row each.
pub(super) fn held_lines(host: &SessionHost, held: &[HeldRow]) -> Vec<String> {
    if held.len() >= GROUP_MIN {
        return host.styled_tool_rows(&group_row(held, host.glyphs()));
    }
    held.iter()
        .flat_map(|held| host.styled_tool_rows(&held.row))
        .collect()
}

/// A call that is running, as the live region shows it.
#[derive(Clone, Debug)]
pub(super) struct Running {
    pub(super) call: turn::PreparedCall,
    /// What it does, in words.
    pub(super) said: Did,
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

/// What became of a call.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum RowState {
    #[default]
    Done,
    Failed,
    /// It runs, or what it started goes on.
    Running,
}

/// A call's row, before it is drawn.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub(super) struct ToolRow {
    /// The status mark; empty where the words say enough.
    glyph: &'static str,
    state: RowState,
    /// What was done, or what a group of calls did.
    label: String,
    /// What the call acted on, whole: it is cut to the room its row leaves.
    target: String,
    /// How a command that failed ended, such as `exit 3`.
    ended: String,
    /// What the call produced; empty for most failures.
    result: String,
    /// How long it ran; empty when too short to matter.
    elapsed: String,
    /// What stands under it: what went wrong, or what a subagent said.
    under: went_wrong::Told,
    /// The `file://` URI the target links to, when it is a file.
    link: Option<String>,
}

impl ToolRow {
    /// Returns the row as one line, as accessible output reads it, with the
    /// details after ` - ` and joined by `, ` when `ascii` is set.
    pub(super) fn plain(&self, ascii: bool) -> String {
        let mut row = if self.glyph.is_empty() {
            self.label.clone()
        } else {
            format!("{} {}", self.glyph, self.label)
        };
        if !self.target.is_empty() {
            row.push(' ');
            row.push_str(&shorten_middle(&self.target, 72, ascii));
        }
        let failure = shorten(self.under.reason(), 160, ascii);
        let details: Vec<&str> = [&self.ended, &failure, &self.result, &self.elapsed]
            .into_iter()
            .map(String::as_str)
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
    /// Escape for how a failed command ended.
    error: String,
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

/// Fewest columns of what a call acted on beside its result. With less, the
/// result has a row of its own.
const TARGET_LEAST: usize = 16;

/// Columns of what was done, so that what it was done to begins at one column.
const VERB: usize = 8;

/// Draws a tool row: `  {glyph} {label} {target}`, then its result and time.
///
/// The result and time end one column short of the row's width, and what the
/// call acted on is cut to the room they leave. Where that is too little they
/// stand on the row below. What went wrong follows.
fn render_tool_row(row: &ToolRow, width: usize, style: &RowStyle) -> Vec<String> {
    let reset = rune_term::engine::Style::RESET;
    let separator = if style.ascii { " - " } else { " \u{b7} " };
    let limit = width.min(TOOL_ROW_MAX_WIDTH).saturating_sub(1);
    let columns = rune_term::width::str_width;
    let pad = if row.target.is_empty() {
        0
    } else {
        VERB.saturating_sub(columns(&row.label))
    };
    let start = columns(&row.label).saturating_add(pad).saturating_add(4);
    let facts = [row.result.as_str(), row.elapsed.as_str()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(separator);
    let between = if row.ended.is_empty() || facts.is_empty() {
        ""
    } else {
        separator
    };
    let right_width = columns(&row.ended)
        .saturating_add(columns(between))
        .saturating_add(columns(&facts));
    let ended = if row.ended.is_empty() {
        String::new()
    } else {
        format!("{}{}{reset}", style.error, row.ended)
    };
    let right = format!("{ended}{}{between}{facts}{reset}", style.dim);
    // The space before the target, and three before the result.
    let taken = start.saturating_add(right_width).saturating_add(3);
    let target_width = columns(&row.target);
    let beside = right_width == 0
        || taken.saturating_add(if target_width == 0 {
            0
        } else {
            target_width.min(TARGET_LEAST).saturating_add(1)
        }) <= limit;
    let room = if beside && right_width > 0 {
        limit.saturating_sub(taken).saturating_sub(1)
    } else {
        limit.saturating_sub(start).saturating_sub(1)
    };
    let target = shorten_middle(&row.target, room, style.ascii);
    let mut line = format!(
        "  {}{}{reset} {}{:pad$}",
        style.status, row.glyph, row.label, ""
    );
    let mut line_width = start;
    if !target.is_empty() {
        line.push(' ');
        line_width = start.saturating_add(columns(&target)).saturating_add(1);
        match row.link.as_deref() {
            Some(uri) if style.links => line.push_str(&rune_term::width::hyperlink(
                uri,
                &target,
                &rune_term::width::link_id(),
            )),
            _ => line.push_str(&target),
        }
    }
    let mut rows = Vec::new();
    if right_width > 0 && beside {
        let gap = limit.saturating_sub(line_width).saturating_sub(right_width);
        line.push_str(&" ".repeat(gap));
        line.push_str(&right);
        rows.push(line);
    } else {
        rows.push(line);
        if right_width > 0 {
            rows.push(format!("    {right}"));
        }
    }
    let under = width.saturating_sub(4).max(1);
    rows.extend(
        row.under
            .rows(under, style.ascii)
            .into_iter()
            .map(|text| format!("{}    {text}{reset}", style.dim)),
    );
    rows
}

/// Builds the row for a finished call: status, tool, target, and what it
/// produced, or for a failure how it ended and why.
///
/// The body is what the model asked for and already has, so only its outcome
/// reaches the conversation; printing it again would bury the answer under the
/// material it was drawn from.
fn finished(
    name: &str,
    target: &str,
    said: Did,
    output: &ToolOutput,
    elapsed: std::time::Duration,
    glyphs: RowGlyphs,
) -> ToolRow {
    let ascii = glyphs != RowGlyphs::Unicode;
    // A search that ends with 1 and prints nothing has worked.
    let nothing_found = name == "shell"
        && output.is_error
        && output.check.as_ref().and_then(|check| check.exit_code) == Some(1)
        && printed_lines(&output.text).is_empty()
        && is_search(target);
    let failed = output.is_error && !nothing_found;
    let command = failed && name == "shell";
    let state = if failed {
        RowState::Failed
    } else if goes_on(name, &output.text) {
        RowState::Running
    } else {
        RowState::Done
    };
    let started = state == RowState::Running && name == "shell";
    let stopped = said.verb == "stopped";
    ToolRow {
        glyph: row_glyph(state, glyphs),
        state,
        label: if started {
            "started".to_owned()
        } else {
            said.verb
        },
        target: said.object,
        ended: if command {
            transcript::sanitize(&command_end(&output.text, ascii))
        } else {
            String::new()
        },
        result: if nothing_found {
            "no match".to_owned()
        } else if command {
            failed_tests(&output.text).unwrap_or_default()
        } else if failed || stopped {
            // How a command ended that was stopped says nothing more.
            String::new()
        } else {
            transcript::sanitize(&result_summary(name, output, ascii))
        },
        elapsed: shown_elapsed(elapsed),
        under: match did::child(&output.text) {
            _ if failed => went_wrong::told(name, target, output),
            Some((_, said)) if name == "subagent" && !target.is_empty() => {
                if state == RowState::Running {
                    went_wrong::Told::default()
                } else {
                    went_wrong::Told::said(said)
                }
            }
            _ => went_wrong::Told::default(),
        },
        link: None,
    }
}

/// Whether what a call started goes on: a command left running, or a subagent.
fn goes_on(name: &str, text: &str) -> bool {
    match name {
        "shell" => command_end(text, true) == IN_THE_BACKGROUND,
        "subagent" => {
            did::child(text).is_some_and(|(_, said)| said.starts_with("started in the background."))
        }
        _ => false,
    }
}

/// Said of what was started and goes on.
const IN_THE_BACKGROUND: &str = "in the background, /tasks";

/// How a command ended, from the line in brackets under what it printed: nothing
/// for one that worked, `exit 3` for one that did not.
fn command_end(text: &str, ascii: bool) -> String {
    let state = text
        .lines()
        .rev()
        .map(str::trim)
        .filter_map(|line| line.strip_prefix('[')?.strip_suffix(']'))
        .find(|state| !state.starts_with("tests: ") && !state.starts_with("note: "));
    let Some(state) = state else {
        return String::new();
    };
    // The rest of it is for the model, which has to name the command.
    if state.starts_with("still running after ") {
        return IN_THE_BACKGROUND.to_owned();
    }
    // One that was started earlier is named by its session, for the model.
    let state = match state.split_once(" ended: ") {
        Some((session, state)) if session.starts_with("session ") => state,
        _ => state,
    };
    let code = state
        .strip_prefix("exited with status ")
        .or_else(|| state.strip_prefix("exit "));
    match code {
        Some("0") => String::new(),
        Some(code) => format!("exit {code}"),
        None => shorten(state, 48, ascii),
    }
}

/// The counts in the `[tests: ...]` line of a command that ran tests.
fn tests_of(text: &str) -> Option<&str> {
    text.lines()
        .find_map(|line| line.strip_prefix("[tests: ")?.strip_suffix(']'))
}

/// How many tests failed: `1 failed` out of `3 passed, 1 failed`.
fn failed_tests(text: &str) -> Option<String> {
    tests_of(text)?
        .split(", ")
        .find(|count| count.ends_with(" failed") && !count.starts_with("0 "))
        .map(str::to_owned)
}

/// The line a session of plain lines has for a finished call, for a run that has
/// no session.
pub(crate) fn call_line(
    name: &str,
    arguments: &serde_json::Value,
    target: &str,
    output: &ToolOutput,
    elapsed: std::time::Duration,
) -> String {
    let mut lines = target.lines();
    let mut target = lines.next().unwrap_or_default().to_owned();
    if lines.next().is_some() {
        target.push_str(" ...");
    }
    let said = did::words(name, None, arguments, &target, &output.text, Tense::Past);
    let said = Did {
        verb: transcript::sanitize(&said.verb),
        object: transcript::sanitize(&said.object),
    };
    let row = finished(name, &target, said, output, elapsed, RowGlyphs::Words);
    format!("Tool: {}", row.plain(true))
}

/// The same for a call that was not allowed.
pub(crate) fn refusal_line(name: &str, target: Option<&str>, reason: &str) -> String {
    /// The most columns of it.
    const SAID: usize = 240;
    let said = super::asked::refused(name, target, reason);
    let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
    format!("Notice: {}", shorten(&said, SAID, true))
}

/// What a command printed, line by line: its result without the command at the
/// top and what Rune says about it in brackets. Empty for a result that is not
/// one of a command that ran.
pub(super) fn printed_lines(text: &str) -> Vec<&str> {
    let Some((_, printed)) = text.strip_prefix("$ ").and_then(|it| it.split_once('\n')) else {
        return Vec::new();
    };
    // The counts of a test run are Rune's as well.
    let mut lines: Vec<&str> = printed
        .lines()
        .skip_while(|line| line.starts_with("[tests: ") && line.ends_with(']'))
        .collect();
    while let Some(last) = lines.last()
        && (last.trim().is_empty() || last.starts_with('[') && last.ends_with(']'))
    {
        lines.pop();
    }
    lines
}

/// Whether the last program of a line only looks for text, which says with 1
/// that there is none.
fn is_search(line: &str) -> bool {
    let last = line.rsplit(['|', ';', '&']).next().unwrap_or_default();
    let mut words = last.split_whitespace();
    match words.next() {
        Some("grep" | "egrep" | "fgrep" | "rg" | "ag" | "ack" | "findstr") => true,
        Some("git") => words.next() == Some("grep"),
        _ => false,
    }
}

/// Returns the status mark of a row.
const fn row_glyph(state: RowState, glyphs: RowGlyphs) -> &'static str {
    match (state, glyphs) {
        (RowState::Done, RowGlyphs::Unicode) => "\u{2713}",
        (RowState::Failed, RowGlyphs::Unicode) => "\u{2717}",
        (RowState::Running, RowGlyphs::Unicode) => "\u{25cf}",
        (RowState::Done, RowGlyphs::Ascii) => "+",
        (RowState::Failed, RowGlyphs::Ascii) => "x",
        (RowState::Running, RowGlyphs::Ascii) => "*",
        // The verb says that it was done.
        (_, RowGlyphs::Words) if !matches!(state, RowState::Failed) => "",
        (_, RowGlyphs::Words) => "failed:",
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
        glyph: row_glyph(RowState::Done, glyphs),
        label: parts.join(", "),
        elapsed: shown_elapsed(elapsed),
        ..ToolRow::default()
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
    if output.text.starts_with(turn::REPEAT_MARKER) {
        return "unchanged, not re-run".to_owned();
    }
    match name {
        "shell" => {
            let state = command_end(&output.text, ascii);
            match tests_of(&output.text) {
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
            // The notes after it, such as that the walk ended early, are no path either.
            if count == 0 || headline.starts_with("no files match `") {
                shorten(headline, 48, ascii)
            } else {
                plural(count, if name == "grep_files" { "line" } else { "path" })
            }
        }
        "apply_patch" => match did::patched(&output.text).as_slice() {
            // Its file is named already, so what is left are its lines.
            [(_, file)] => file
                .rsplit_once('(')
                .and_then(|(_, rest)| rest.strip_suffix(')'))
                .unwrap_or_default()
                .to_owned(),
            [] => shorten(headline.trim_end_matches(':'), 64, ascii),
            files => plural(files.len(), "file"),
        },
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
                                .skip(1)
                                .take(1)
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
        // The row has both names already.
        "rename_file" if !output.is_error => String::new(),
        // The rest of that line is written for the model.
        "subagent" if goes_on(name, &output.text) => "in the background".to_owned(),
        // What it says stands under the row.
        "subagent" => {
            // What it ran on, where that was chosen for it.
            let runs_on = did::child(&output.text)
                .and_then(|(name, _)| name.split_once(" (")?.1.strip_suffix(')'))
                .map(str::to_owned);
            let changed = output
                .changes
                .as_ref()
                .map(|done| format!("{} changed", plural(done.files.len(), "file")));
            let facts: Vec<String> = changed.into_iter().chain(runs_on).collect();
            facts.join(if ascii { ", " } else { " \u{b7} " })
        }
        _ => shorten(headline, 64, ascii),
    }
}

#[cfg(test)]
mod tests;

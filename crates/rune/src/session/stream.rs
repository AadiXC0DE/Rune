//! The answer and the reasoning while they arrive.
//!
//! What is still changing is drawn below; a paragraph that can no longer change is
//! put in the scrollback once.

use std::sync::{Arc, Mutex};

use rune_term::theme::Slot;
use rune_term::transcript::{self, Entry};

use super::calls::fit_live_row;
use super::screen::RowKind;
use super::text::shorten;
use super::{SessionHost, lock_value};

/// The text of the step under way, and how its reasoning is shown.
pub(super) struct Stream {
    /// Escape that opens a reasoning line, resolved from the theme once.
    pub(super) reasoning_style: Mutex<String>,
    /// How reasoning is shown this session; Alt+T cycles it.
    reasoning_mode: Mutex<ReasoningMode>,
    /// When the current step's reasoning began, until it is summarised.
    reasoning_started: Mutex<Option<std::time::Instant>>,
    /// Text streamed so far in the current step, drawn below the input.
    ///
    /// Shared and mutable because a delta arrives on the turn's own thread
    /// while the renderer needs to read what has accumulated.
    pub(super) text: Arc<Mutex<StreamingText>>,
}

impl Stream {
    /// Nothing yet. A reasoning line opens with `reasoning_style`.
    pub(super) fn new(reasoning_style: String, reasoning_mode: ReasoningMode) -> Self {
        Self {
            text: Arc::default(),
            reasoning_style: Mutex::new(reasoning_style),
            reasoning_mode: Mutex::new(reasoning_mode),
            reasoning_started: Mutex::new(None),
        }
    }
}

/// Text that has streamed in but is not yet a finished line.
///
/// Held apart from the transcript because it is redrawn on every delta: the
/// transcript is printed once, while this is replaced in place until the step
/// ends and the text becomes final.
#[derive(Default)]
pub(super) struct StreamingText {
    /// Assistant text so far in the current step.
    pub(super) answer: String,
    /// Reasoning text so far, shown while the model is thinking.
    pub(super) reasoning: String,
    /// Wrapped rows for each lane, and how much of the source they cover.
    ///
    /// Kept so a delta wraps only the text that arrived, rather than the whole
    /// answer again. Re-wrapping everything per delta is quadratic in the length
    /// of the response, which is what made a long answer stutter.
    answer_rows: transcript::AssistantRows,
    reasoning_rows: LazyRows,
    /// Where the answer's finished blocks end.
    sealer: transcript::Sealer,
    /// Bytes of the answer already printed to scrollback.
    committed: usize,
    /// Blank rows at the end of what was printed, held back until more of
    /// the answer follows them, as a finished answer drops its trailing ones.
    held_blanks: usize,
    /// Whether the open table outgrew the screen and is printed row by row,
    /// unaligned.
    raw_table: bool,
}

impl StreamingText {
    /// Forgets the answer and everything derived from it.
    fn reset_answer(&mut self) {
        self.answer.clear();
        self.answer_rows = transcript::AssistantRows::default();
        self.sealer.reset();
        self.committed = 0;
        self.held_blanks = 0;
        self.raw_table = false;
    }
}

/// Rows of an open table held back so it can still be aligned.
const TABLE_HOLD_ROWS: usize = 40;

/// Returns the byte offset of the space to split an over-tall unfinished line
/// at: the last one whose text before it fits `rows - 1` rows of `width` and
/// leaves no code span, emphasis or link open.
fn split_point(line: &str, rows: usize, width: usize) -> Option<usize> {
    let limit = rows.saturating_sub(1).saturating_mul(width);
    let (mut ticks, mut stars, mut unders) = (0_usize, 0_usize, 0_usize);
    let mut link = false;
    let mut used = 0_usize;
    let mut from = 0;
    let mut best = None;
    for (at, ch) in line.char_indices() {
        if ch != ' ' {
            continue;
        }
        let piece = &line[from..at];
        used = used.saturating_add(rune_term::width::str_width(piece));
        ticks = ticks.saturating_add(piece.matches('`').count());
        stars = stars.saturating_add(piece.matches("**").count());
        unders = unders.saturating_add(piece.matches("__").count());
        for ch in piece.chars() {
            match ch {
                '[' => link = true,
                ')' => link = false,
                _ => {}
            }
        }
        if used > limit {
            break;
        }
        if at > 0 && ticks % 2 == 0 && stars % 2 == 0 && unders % 2 == 0 && !link {
            best = Some(at);
        }
        used = used.saturating_add(1);
        from = at.saturating_add(1);
    }
    best
}

/// Trims committed answer rows as a finished answer's rows are trimmed.
///
/// Trailing blank rows are held in `held` and written before the next rows
/// that have text, so a streamed answer and a finished one leave the same rows.
fn answer_chunk(rows: Vec<String>, held: &mut usize) -> Vec<String> {
    let mut rows: Vec<String> = rows
        .into_iter()
        .map(|row| row.trim_end_matches(' ').to_owned())
        .collect();
    let Some(last) = rows.iter().rposition(|row| !row.trim().is_empty()) else {
        *held = held.saturating_add(rows.len());
        return Vec::new();
    };
    let trailing = rows.len().saturating_sub(last).saturating_sub(1);
    rows.truncate(last.saturating_add(1));
    let mut out = vec![String::new(); *held];
    out.extend(rows);
    *held = trailing;
    out
}

/// Wrapped rows derived from a growing string.
///
/// Every complete line is wrapped once and kept. Only the line being written is
/// wrapped again on the next delta, so the cost of a delta is bounded by one
/// line rather than by the whole answer. Rewrapping everything per delta is
/// quadratic in the length of the response, which is what made a long answer
/// stutter: a twenty thousand character answer was re-wrapped twenty million
/// characters' worth.
///
/// The boundary is a newline because that is a hard break the wrapper already
/// respects, so a line that is complete can never be wrapped differently by
/// later text.
#[derive(Default)]
struct LazyRows {
    /// Rows for every line that is finished, ending in a newline.
    finished: Vec<String>,
    /// Bytes of the source those rows cover.
    covered: usize,
    /// The width those rows were wrapped at.
    width: usize,
}

/// Returns the rows for a growing string, wrapping only what is new.
fn rows_for(lazy: &mut LazyRows, text: &str, width: usize) -> Vec<String> {
    // Text that shrank, or a new width, leaves the cached rows describing
    // something no longer on screen.
    if text.len() < lazy.covered || lazy.width != width {
        lazy.finished.clear();
        lazy.covered = 0;
        lazy.width = width;
    }

    // Everything up to the last newline is final. A newline is a hard break, so
    // no later text can change how the text before it wraps, and the wrap for
    // that prefix is computed once no matter how many deltas follow it.
    let sealed = text.rfind('\n').map_or(0, |at| at.saturating_add(1));
    if sealed > lazy.covered {
        // Only the newly sealed lines are wrapped. The rows so far end in the
        // empty row their final newline wraps to, which the new lines start on.
        let added =
            rune_term::width::wrap(text.get(lazy.covered..sealed).unwrap_or_default(), width);
        if lazy.covered > 0 {
            lazy.finished.pop();
        }
        lazy.finished.extend(added);
        lazy.covered = sealed;
    }

    let tail = text.get(lazy.covered..).unwrap_or_default();
    if tail.is_empty() {
        return lazy.finished.clone();
    }

    // The tail continues the row the sealed prefix ended on. A prefix ending in
    // a newline wraps to a trailing empty row, which the tail fills rather than
    // sitting under, so that row is dropped before the tail is appended.
    let mut rows = lazy.finished.clone();
    rows.pop();
    rows.extend(rune_term::width::wrap(tail, width));
    rows
}

impl SessionHost {
    /// Draws answer text as it lands. Returns whether it was written to the
    /// session log, without which it is not shown.
    pub(super) fn text_arrived(&self, delta: &str) -> bool {
        // Text is accumulated as it arrives and drawn straight away, which is
        // what makes an answer appear while it is being written rather than
        // after the whole response has been received.
        //
        // Each delta is sanitized on its own before it is kept. Model output can
        // carry sequences a terminal acts on, such as a clipboard write or a
        // screen clear, and the rows drawn from this text reach the terminal
        // as they are. A sequence split across two deltas loses its introducer
        // in the first, so what arrives in the second is plain text.
        let delta = transcript::sanitize(delta);
        if !self.journal_text(Some(&delta)) {
            return false;
        }
        // The answer has begun, so collapsed reasoning becomes its one row.
        if let Some(summary) = self.settle_reasoning() {
            self.commit(&[summary]);
        }
        let mut reasoning = String::new();
        let rows = match self.stream.text.lock() {
            Ok(mut streaming) => {
                streaming.answer.push_str(&delta);
                let rows = self.sealed_answer_rows(&mut streaming);
                // Reasoning shown in full is above the answer, so it
                // reaches scrollback first.
                if !rows.is_empty()
                    && *lock_value(&self.stream.reasoning_mode) == ReasoningMode::Full
                {
                    reasoning = std::mem::take(&mut streaming.reasoning);
                    streaming.reasoning_rows = LazyRows::default();
                }
                rows
            }
            Err(_) => Vec::new(),
        };
        if rows.is_empty() {
            self.request_frame();
        } else {
            let mut lines = Vec::new();
            if !reasoning.trim().is_empty() {
                lines = self.entry_rows(&[Entry::reasoning(reasoning)]);
            }
            lines.extend(self.spaced(RowKind::Assistant, &rows));
            self.commit_lines(&lines);
        }
        true
    }

    /// Draws reasoning as it lands.
    pub(super) fn reasoning_arrived(&self, delta: &str) {
        lock_value(&self.stream.reasoning_started).get_or_insert_with(std::time::Instant::now);
        if let Ok(mut streaming) = self.stream.text.lock() {
            streaming.reasoning.push_str(&transcript::sanitize(delta));
        }
        self.request_frame();
    }

    /// Forgets the text of an attempt that failed. Returns whether that was
    /// written to the session log.
    pub(super) fn step_restarted(&self) -> bool {
        if !self.journal_text(None) {
            return false;
        }
        let committed = self
            .stream
            .text
            .lock()
            .is_ok_and(|streaming| streaming.committed > 0);
        self.clear_streaming();
        if let Some(retry) = self
            .provider_retry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
        {
            retry.delay = None;
        }
        if committed {
            // What reached scrollback stays there: it was shown and is
            // true of the attempt that failed.
            self.commit(&[Entry::notice(
                "the response restarted; the text above is from the failed attempt",
            )]);
        } else {
            self.request_frame();
        }
        true
    }

    /// Returns the escape that opens the reasoning lane.
    ///
    /// Resolved from the theme once per call and cached on the host, because
    /// `Lanes` holds a `&'static str` and the renderer must not allocate per
    /// line.
    pub(super) fn reasoning_style(&self) -> String {
        self.stream
            .reasoning_style
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Returns the rows the streamed text occupies, newest last.
    pub(super) fn streaming_rows(&self) -> Vec<String> {
        let Ok(mut streaming) = self.stream.text.lock() else {
            return Vec::new();
        };
        let width = usize::from(self.width());
        let dim = self.theme().sgr(Slot::Dim, self.depth);
        let reset = rune_term::engine::Style::RESET;

        // The fields are borrowed separately, because each lane's text and the
        // rows derived from it are written together.
        let StreamingText {
            answer,
            reasoning,
            answer_rows,
            reasoning_rows,
            committed,
            ..
        } = &mut *streaming;

        // Reasoning comes first, drawn apart from the answer, in a secondary
        // colour and indented, so a reader can tell thinking from the reply.
        let mut rows: Vec<String> = Vec::new();
        let full = *lock_value(&self.stream.reasoning_mode) == ReasoningMode::Full;
        if full && !reasoning.trim().is_empty() {
            for line in rows_for(reasoning_rows, reasoning, width) {
                rows.push(format!("{dim}  {line}{reset}"));
            }
        }
        if !answer[*committed..].trim().is_empty() {
            answer_rows.set_markdown(&self.markdown_style());
            let width = width.saturating_sub(2).max(1);
            rows.extend(
                answer_rows
                    .rows_with_ascii(answer, width, self.ascii)
                    .into_iter()
                    .map(|row| fit_live_row(row, width, self.ascii)),
            );
        }

        // Every row of the answer is handed over. The renderer owns the region
        // height, because only it knows how tall the region it drew was and
        // therefore which rows it can paint over. Trimming here as well would
        // mean two components each holding a different idea of the limit, and
        // the rows dropped here could not be erased by the frame that follows.
        rows
    }

    /// Saves a delta or retry reset before changing the visible answer.
    fn journal_text(&self, delta: Option<&str>) -> bool {
        let Some(recorder) = &self.recorder else {
            return true;
        };
        let mut recorder = recorder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let result = match delta {
            Some(text) => recorder.assistant_delta(text),
            None => recorder.reset_assistant(),
        };
        if let Err(error) = result {
            recorder.journal_failed(error);
            self.interrupt();
            return false;
        }
        true
    }

    /// Clears the streamed text, which a finished step has taken over.
    pub(super) fn clear_streaming(&self) {
        *lock_value(&self.stream.reasoning_started) = None;
        if let Ok(mut streaming) = self.stream.text.lock() {
            streaming.reset_answer();
            streaming.reasoning.clear();
            streaming.reasoning_rows = LazyRows::default();
        }
    }

    /// Takes the current step's reasoning and narration as transcript entries,
    /// leaving the live text empty.
    ///
    /// An answer that has begun to reach scrollback is left for
    /// [`Self::take_answer_rows`], so no part of it is printed twice.
    pub(super) fn take_narration(&self) -> Vec<Entry> {
        let summary = self.settle_reasoning();
        *lock_value(&self.stream.reasoning_started) = None;
        let Ok(mut streaming) = self.stream.text.lock() else {
            return Vec::new();
        };
        let reasoning = summary.map_or_else(
            || std::mem::take(&mut streaming.reasoning),
            |entry| entry.text,
        );
        streaming.reasoning_rows = LazyRows::default();
        if streaming.committed > 0 {
            return vec![Entry::reasoning(reasoning)];
        }
        let answer = std::mem::take(&mut streaming.answer);
        streaming.reset_answer();
        vec![Entry::reasoning(reasoning), Entry::assistant(answer)]
    }

    /// Returns the rows that print the step's reasoning and narration, spaced
    /// for scrollback, leaving the live text empty.
    pub(super) fn narration_rows(&self) -> Vec<String> {
        let answer = self.take_answer_rows();
        let mut entries = self.take_narration();
        entries.retain(|entry| !entry.text.trim().is_empty());
        let mut rows = self.entry_rows(&entries);
        if let Some(answer) = answer {
            rows.extend(self.spaced(RowKind::Assistant, &answer));
        }
        rows
    }

    /// Takes the answer rows that can no longer change, once a delta was
    /// appended. Empty in accessible mode, which prints an answer whole.
    ///
    /// An open block taller than half the screen is printed through its last
    /// complete line, so the live region never has to hold it whole.
    fn sealed_answer_rows(&self, streaming: &mut StreamingText) -> Vec<String> {
        use transcript::Block;
        if self.accessible {
            return Vec::new();
        }
        let width = usize::from(self.width()).saturating_sub(2).max(1);
        let ascii = self.ascii;
        let half = usize::from(
            self.screen
                .height
                .load(std::sync::atomic::Ordering::Relaxed),
        ) / 2;
        let markdown = self.markdown_style();
        let StreamingText {
            answer,
            answer_rows,
            sealer,
            committed,
            held_blanks,
            raw_table,
            ..
        } = streaming;
        let sealed = sealer.advance(answer);
        answer_rows.set_markdown(&markdown);
        let open_rows = |rows: &mut transcript::AssistantRows, answer: &str| {
            rows.rows_with_ascii(answer, width, ascii).len()
        };
        let mut rows = Vec::new();
        if sealed > *committed {
            let _ = open_rows(answer_rows, answer);
            let in_code = answer_rows.base_in_code();
            rows = answer_rows.take_through(answer, sealed);
            // A table is aligned once all its rows exist, as in a finished answer.
            let range = &answer[*committed..sealed];
            let aligned = rune_term::markdown::align_tables(range, &markdown, ascii, width);
            if !in_code && !*raw_table && aligned != range {
                let aligned = aligned.strip_suffix('\n').unwrap_or(&aligned);
                rows = transcript::AssistantRows::with_markdown(markdown)
                    .rows_with_ascii(aligned, width, ascii);
            }
            *committed = sealed;
        }
        let line_start = sealer.line_start();
        // An unfinished line after a finished block starts a paragraph, unless
        // it may still become a fence or a table row.
        let opening = answer[line_start..].trim_start_matches(' ');
        let block = match sealer.block() {
            Block::None if !opening.is_empty() && !opening.starts_with(['|', '`', '~']) => {
                Block::Paragraph
            }
            block => block,
        };
        if block != Block::Table {
            *raw_table = false;
        }
        let through_line = match block {
            Block::None => false,
            Block::Table => {
                *raw_table
                    || (sealer.open_table_rows() > TABLE_HOLD_ROWS
                        && open_rows(answer_rows, answer) > half)
            }
            Block::Code | Block::Paragraph | Block::List | Block::Quote => {
                open_rows(answer_rows, answer) > half
            }
        };
        if through_line && line_start > *committed {
            rows.extend(answer_rows.take_through(answer, line_start));
            *committed = line_start;
            *raw_table = block == Block::Table;
        }
        if through_line && matches!(block, Block::Paragraph | Block::List | Block::Quote) {
            let line_rows = open_rows(answer_rows, answer);
            if line_rows > half
                && let Some(at) = split_point(&answer[*committed..], line_rows, width)
            {
                // The space at the split is dropped, as a wrap drops it.
                let end = committed.saturating_add(at).saturating_add(1);
                rows.extend(answer_rows.take_through(answer, end));
                *committed = end;
            }
        }
        answer_chunk(rows, held_blanks)
    }

    /// Takes the rest of an answer that has begun to reach scrollback, and
    /// resets the streaming answer. None when nothing of it was printed yet.
    pub(super) fn take_answer_rows(&self) -> Option<Vec<String>> {
        let width = usize::from(self.width()).saturating_sub(2).max(1);
        let markdown = self.markdown_style();
        let mut streaming = self.stream.text.lock().ok()?;
        if streaming.committed == 0 {
            return None;
        }
        let StreamingText {
            answer,
            answer_rows,
            committed,
            held_blanks,
            raw_table,
            ..
        } = &mut *streaming;
        let rows = if answer_rows.base_in_code() || *raw_table {
            answer_rows.set_markdown(&markdown);
            answer_rows.rows_with_ascii(answer, width, self.ascii)
        } else {
            let aligned = rune_term::markdown::align_tables(
                &answer[*committed..],
                &markdown,
                self.ascii,
                width,
            );
            transcript::AssistantRows::with_markdown(markdown)
                .rows_with_ascii(&aligned, width, self.ascii)
        };
        let mut held = *held_blanks;
        let rows = answer_chunk(rows, &mut held);
        streaming.reset_answer();
        Some(rows)
    }

    /// Ends a step's hidden reasoning: returns its one `thought for` row and
    /// drops the text from the live state. None in `full` mode, or when the
    /// step has no reasoning.
    fn settle_reasoning(&self) -> Option<Entry> {
        if *lock_value(&self.stream.reasoning_mode) == ReasoningMode::Full {
            return None;
        }
        let mut streaming = self.stream.text.lock().ok()?;
        if streaming.reasoning.trim().is_empty() {
            return None;
        }
        let started = lock_value(&self.stream.reasoning_started).take()?;
        streaming.reasoning.clear();
        streaming.reasoning_rows = LazyRows::default();
        let seconds = started.elapsed().as_secs().max(1);
        Some(Entry::reasoning(format!("thought for {seconds}s")))
    }

    /// Moves to the next reasoning display for this session and says which.
    pub(super) fn cycle_reasoning(&self) {
        let mode = {
            let mut mode = lock_value(&self.stream.reasoning_mode);
            *mode = mode.next();
            *mode
        };
        // Reasoning hidden so far is not replayed: from here it streams in full.
        if mode == ReasoningMode::Full {
            *lock_value(&self.stream.reasoning_started) = None;
            if let Ok(mut streaming) = self.stream.text.lock() {
                streaming.reasoning.clear();
                streaming.reasoning_rows = LazyRows::default();
            }
        }
        self.draw_notice(&format!("reasoning display: {}", mode.name()));
    }

    /// Returns how Markdown in an answer is drawn with this session's theme.
    ///
    /// Emphasis uses terminal attributes, which a colourless theme still
    /// draws; colours come from the theme, so a theme without them simply
    /// leaves them out.
    pub(super) fn markdown_style(&self) -> rune_term::markdown::MarkdownStyle {
        let sgr = |slot| self.theme().sgr(slot, self.depth);
        rune_term::markdown::MarkdownStyle {
            enabled: true,
            heading: format!("\u{1b}[1m{}", sgr(Slot::Heading)),
            bold: "\u{1b}[1m".to_owned(),
            italic: "\u{1b}[3m".to_owned(),
            code: sgr(Slot::String),
            strike: rune_term::markdown::STRIKE.to_owned(),
            link: format!("{}\u{1b}[4m", sgr(Slot::Link)),
            dim: sgr(Slot::Dim),
            reset: rune_term::engine::Style::RESET.to_owned(),
            code_block: rune_term::highlight::CodeStyle {
                keyword: sgr(Slot::Keyword),
                string: sgr(Slot::String),
                number: sgr(Slot::Number),
                comment: sgr(Slot::Comment),
                function: sgr(Slot::Function),
                reset: rune_term::engine::Style::RESET.to_owned(),
            },
            code_bg: sgr(Slot::CodeBg),
            links: rune_term::markdown::LinkContext {
                hyperlinks: self.hyperlinks,
                workspace: Some(self.context.workspace().to_owned()),
                host: rune_term::width::host().to_owned(),
                vscode: self.caps.env.term_program.as_deref() == Some("vscode"),
            },
        }
    }

    /// Returns the rows that show the model is working while nothing runs:
    /// a `thinking` row, and in `tail` mode the newest reasoning line.
    pub(super) fn thinking_rows(
        &self,
        row: &dyn Fn(&str, std::time::Instant) -> String,
        width: usize,
        dim: &str,
    ) -> Vec<String> {
        let reset = rune_term::engine::Style::RESET;
        let mode = *lock_value(&self.stream.reasoning_mode);
        let (answer_empty, newest) = self.stream.text.lock().map_or((false, None), |streaming| {
            let newest = streaming
                .reasoning
                .lines()
                .rev()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(str::to_owned);
            (streaming.answer.trim().is_empty(), newest)
        });
        let quiet = answer_empty && (mode != ReasoningMode::Full || newest.is_none());
        let reasoning_started = *lock_value(&self.stream.reasoning_started);
        let started = self.turn_started.lock().ok().and_then(|started| *started);
        let Some(started) = started.filter(|_| quiet) else {
            return Vec::new();
        };
        // Hidden reasoning is timed from its own start; a quiet model from the turn's.
        let hidden = mode != ReasoningMode::Full && newest.is_some();
        let since = reasoning_started.filter(|_| hidden).unwrap_or(started);
        let mut rows = vec![row("thinking", since)];
        if mode == ReasoningMode::Tail
            && let Some(line) = newest
        {
            let line = shorten(
                &transcript::sanitize(&line),
                width.saturating_sub(4).max(1),
                self.ascii,
            );
            rows.push(format!("{dim}  {line}{reset}"));
        }
        rows
    }

    /// Returns the sanitized answer currently visible in the live transcript.
    pub(super) fn partial_answer(&self) -> String {
        self.stream
            .text
            .lock()
            .map(|streaming| streaming.answer.clone())
            .unwrap_or_default()
    }
}

/// How reasoning is shown while a turn runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReasoningMode {
    /// A live `thinking` row, then one `thought for` row.
    Collapsed,
    /// As collapsed, with the newest reasoning line under the activity row.
    Tail,
    /// Every reasoning line, streamed and kept in scrollback.
    Full,
}

impl ReasoningMode {
    pub(super) fn from_setting(value: &str) -> Self {
        match value {
            "tail" => Self::Tail,
            "full" => Self::Full,
            _ => Self::Collapsed,
        }
    }

    const fn next(self) -> Self {
        match self {
            Self::Collapsed => Self::Tail,
            Self::Tail => Self::Full,
            Self::Full => Self::Collapsed,
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Collapsed => "collapsed",
            Self::Tail => "tail",
            Self::Full => "full",
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use camino::Utf8PathBuf;
    use rune_agent::Host;
    use rune_agent::turn::{self, Event, StopReason};
    use rune_core::id::SessionId;
    use rune_core::paths::Paths;
    use rune_term::theme::{ColorDepth, Theme};

    use super::*;
    use crate::session::saved::render_entries;
    use crate::session::screen::LockedSink;
    use crate::session::test_support::{SharedSink, test_host, written};
    use crate::session::turn_report::report_turn;
    use crate::session::turns::close_turn;
    use crate::session_log::Recorder;

    #[test]
    fn a_metadata_write_failure_keeps_showing_durable_text_and_reports_repair() {
        let root = tempfile::tempdir().expect("temp");
        let base = Utf8PathBuf::from_path_buf(root.path().to_owned()).expect("utf8");
        let paths = Paths {
            config_root: base.join("config"),
            state_root: base.join("state"),
            data_root: base.join("data"),
        };
        let id = SessionId::generate();
        let mut recorder = Recorder::create(&paths, &id).expect("created");
        recorder.user_message("slow").expect("prompt");
        recorder.begin_turn().expect("started");
        let metadata = paths.session_dir(&id).join("session.json");
        std::fs::remove_file(&metadata).expect("removed metadata");
        std::fs::create_dir(&metadata).expect("prevent metadata writes");
        let recorder = Arc::new(Mutex::new(recorder));
        let mut host = test_host();
        host.recorder = Some(Arc::clone(&recorder));
        host.emit(Event::TextDelta {
            delta: "durable".to_owned(),
        });
        assert!(!host.cancellation.is_cancelled());
        assert_eq!(host.partial_answer(), "durable");
        host.emit(Event::TextDelta {
            delta: " text".to_owned(),
        });
        assert_eq!(host.partial_answer(), "durable text");
        assert!(!host.cancellation.is_cancelled());
        let state = rune_session::load_read_only(&paths.session_dir(&id)).expect("log");
        assert_eq!(state.len(), 4);
        assert!(matches!(
            &state.events[2].event,
            rune_session::SessionEvent::AssistantDelta { text, .. } if text == "durable"
        ));
        assert!(matches!(
            &state.events[3].event,
            rune_session::SessionEvent::AssistantDelta { text, .. } if text == " text"
        ));
        assert!(recorder.lock().expect("lock").check_journal().is_ok());

        let sink = Arc::new(Mutex::new(Vec::new()));
        let mut locked = LockedSink {
            stream: Arc::new(Mutex::new(SharedSink(Arc::clone(&sink)))),
        };
        let mut reader = rune_term::input::KeyReader::line_mode();
        close_turn(&host, &mut locked, &mut reader, &[], None, &[], false).expect("close turn");
        let output = String::from_utf8(sink.lock().expect("lock").clone()).expect("utf8");
        let output = transcript::sanitize(&output)
            .replace(['\r', '\n'], " ")
            .replace("][", " ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(output.contains("is durable"));
        assert!(output.contains("metadata refresh failed"), "{output:?}");
        assert!(output.starts_with("warning: "), "{output:?}");
        assert!(output.contains("do not retry this event"));
        assert!(
            recorder
                .lock()
                .expect("lock")
                .take_metadata_warning()
                .is_none()
        );
    }

    #[test]
    fn a_streamed_delta_is_drawn_before_the_turn_ends() {
        // The point of streaming: text appears while it is being produced. A
        // delta that only reached the screen once the turn finished would look
        // identical on the final screen, so the assertion is that a write
        // happened while the turn was still running.
        let sink: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let host = test_host();
        if let Ok(mut slot) = host.screen.live_out.lock() {
            *slot = Some(Arc::new(Mutex::new(SharedSink(Arc::clone(&sink)))));
        }

        host.emit(Event::TextDelta {
            delta: "streamed".to_owned(),
        });

        let written = String::from_utf8_lossy(&sink.lock().expect("lock")).into_owned();
        assert!(
            written.contains("streamed"),
            "the delta was not drawn when it arrived: {written:?}"
        );
    }

    #[test]
    fn a_restarted_step_drops_the_text_of_the_failed_attempt() {
        // The retry streams the answer again from the start, so keeping the
        // failed attempt's text would show the answer's opening twice.
        let host = test_host();
        host.emit(Event::TextDelta {
            delta: "partial".to_owned(),
        });
        host.emit(Event::StepRestarted { step: 1 });
        host.emit(Event::TextDelta {
            delta: "complete".to_owned(),
        });
        let answer = host.stream.text.lock().expect("lock").answer.clone();
        assert_eq!(answer, "complete");
    }

    /// A host that writes to a sink, for answers streamed into it.
    fn streaming_host() -> (SessionHost, Arc<Mutex<Vec<u8>>>) {
        let sink: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let host = test_host();
        *host.screen.live_out.lock().expect("lock") =
            Some(Arc::new(Mutex::new(SharedSink(Arc::clone(&sink)))));
        (host, sink)
    }

    fn stream(host: &SessionHost, text: &str) {
        host.emit(Event::TextDelta {
            delta: text.to_owned(),
        });
    }

    /// Keeps paced frames from drawing, so only commits write.
    fn hold_frames(host: &SessionHost) {
        *host.screen.last_frame.lock().expect("last frame") =
            std::time::Instant::now().checked_add(std::time::Duration::from_secs(60));
    }

    fn completed(text: &str) -> turn::TurnOutcome {
        turn::TurnOutcome {
            error: None,
            judge: None,
            stop_reason: StopReason::Completed,
            text: text.to_owned(),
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
        }
    }

    fn screen(sink: &Arc<Mutex<Vec<u8>>>) -> Vec<String> {
        let mut grid = rune_term::Grid::new(80, 24).expect("grid");
        grid.feed(&sink.lock().expect("lock")).expect("feed");
        (0..24).map(|row| grid.row_text(row)).collect()
    }

    #[test]
    fn sealed_paragraphs_reach_scrollback_before_the_step_ends() {
        let (host, sink) = streaming_host();
        stream(&host, "PARA-ONE\n\nPARA-TWO");
        let live = host.streaming_rows().join("\n");
        assert!(live.contains("PARA-TWO"), "{live:?}");
        assert!(!live.contains("PARA-ONE"), "{live:?}");
        assert!(written(&sink).contains("PARA-ONE"));
        assert_eq!(host.partial_answer(), "PARA-ONE\n\nPARA-TWO");
    }

    #[test]
    fn the_finished_turn_prints_only_what_was_not_committed() {
        let (host, sink) = streaming_host();
        stream(&host, "PARA-ONE\n\n");
        stream(&host, "PARA-TWO\n\n");
        hold_frames(&host);
        stream(&host, "PARA-THREE");
        let text = "PARA-ONE\n\nPARA-TWO\n\nPARA-THREE";
        let reasoning: String = host
            .take_narration()
            .into_iter()
            .filter(|entry| entry.speaker == transcript::Speaker::Reasoning)
            .map(|entry| entry.text)
            .collect();
        let lines = report_turn(&completed(text), &host, &reasoning).expect("reported");
        let joined = lines.join("\n");
        assert!(joined.contains("PARA-THREE"), "{lines:?}");
        assert!(!joined.contains("PARA-ONE") && !joined.contains("PARA-TWO"));
        host.commit_lines(&lines);
        let out = written(&sink);
        for para in ["PARA-ONE", "PARA-TWO", "PARA-THREE"] {
            assert_eq!(out.matches(para).count(), 1, "{para} in {out:?}");
        }
        // The rows read as the finished answer's rows would.
        let rows = screen(&sink);
        let at = rows
            .iter()
            .position(|row| row == "PARA-ONE")
            .expect("first paragraph");
        assert_eq!(
            rows[at..at + 5],
            ["PARA-ONE", "", "PARA-TWO", "", "PARA-THREE"]
        );
        assert_eq!(render_entries(&[Entry::assistant(text)], &host).len(), 5);
    }

    #[test]
    fn a_sealed_table_is_committed_aligned() {
        let (host, sink) = streaming_host();
        let table = "| a | b |\n| - | - |\n| long cell | 2 |";
        stream(&host, &format!("{table}\nafter\nmore"));
        let expected = render_entries(&[Entry::assistant(table)], &host);
        assert_eq!(expected.len(), 3, "{expected:?}");
        let out = written(&sink);
        for row in &expected {
            assert!(out.contains(row.as_str()), "{row:?} in {out:?}");
        }
        let live = host.streaming_rows().join("\n");
        assert!(!live.contains("long cell"), "{live:?}");
        assert!(live.contains("after"), "{live:?}");
    }

    #[test]
    fn a_restarted_step_after_a_commit_says_so() {
        let (host, sink) = streaming_host();
        stream(&host, "FAILED-ATTEMPT\n\n");
        host.emit(Event::StepRestarted { step: 1 });
        let out = written(&sink);
        let notice = "[the response restarted; the text above is from the failed attempt]";
        assert!(out.contains(notice), "{out:?}");
        assert!(out.find("FAILED-ATTEMPT") < out.find(notice));
        stream(&host, "NEW-ATTEMPT");
        assert_eq!(host.partial_answer(), "NEW-ATTEMPT");
        assert!(host.take_answer_rows().is_none());
        // A restart before anything was committed says nothing.
        let (host, sink) = streaming_host();
        stream(&host, "unsealed");
        host.emit(Event::StepRestarted { step: 1 });
        assert!(!written(&sink).contains("restarted"));
    }

    /// Everything written, replayed into a screen tall enough never to scroll.
    fn tall_screen(sink: &Arc<Mutex<Vec<u8>>>) -> Vec<String> {
        let mut grid = rune_term::Grid::new(80, 400).expect("grid");
        grid.feed(&sink.lock().expect("lock")).expect("feed");
        (0..400).map(|row| grid.row_text(row)).collect()
    }

    #[test]
    fn an_over_tall_code_block_commits_completed_lines() {
        let (host, sink) = streaming_host();
        hold_frames(&host);
        stream(&host, "```\n");
        for index in 1..=30 {
            stream(&host, &format!("CODE-{index:02}\n"));
            assert!(host.streaming_rows().len() <= 13, "line {index}");
        }
        stream(&host, "CODE-31");
        let live = host.streaming_rows().join("\n");
        assert!(!live.contains("CODE-01"), "{live:?}");
        assert!(live.contains("CODE-31"), "{live:?}");
        let screen = tall_screen(&sink);
        for index in 1..=18 {
            let code = format!("CODE-{index:02}");
            assert_eq!(
                screen.iter().filter(|row| **row == code).count(),
                1,
                "{code}"
            );
        }
    }

    #[test]
    fn an_over_tall_paragraph_commits_all_but_its_last_row() {
        let (host, sink) = streaming_host();
        hold_frames(&host);
        let words: Vec<String> = (1..=400).map(|index| format!("w{index:04}")).collect();
        let mut splits = 0;
        for word in &words {
            let before = host.stream.text.lock().expect("streaming").committed;
            stream(&host, &format!("{word} "));
            let rows = host.streaming_rows();
            assert!(rows.len() <= 13, "{word}: {rows:?}");
            if host.stream.text.lock().expect("streaming").committed != before {
                assert_eq!(rows.len(), 1, "{word}: {rows:?}");
                splits += 1;
            }
        }
        assert!(splits >= 2, "{splits}");
        // What was committed and what is still live hold the source once.
        host.draw_stream();
        let screen = tall_screen(&sink);
        let shown: Vec<&str> = screen
            .iter()
            .flat_map(|row| row.split_whitespace())
            .filter(|word| word.len() == 5 && word.starts_with('w'))
            .collect();
        assert_eq!(shown, words);
        assert!(screen[0].starts_with("w0001 w0002"), "{screen:?}");
    }

    #[test]
    fn a_split_avoids_inline_code() {
        let (host, _sink) = streaming_host();
        hold_frames(&host);
        let lead: Vec<String> = (1..=60).map(|index| format!("w{index:04}")).collect();
        stream(&host, &format!("{} `", lead.join(" ")));
        for index in 1..=400 {
            stream(&host, &format!("c{index:04} "));
        }
        let streaming = host.stream.text.lock().expect("streaming");
        assert!(streaming.committed > 0, "nothing was split off");
        let committed = &streaming.answer[..streaming.committed];
        assert_eq!(committed.matches('`').count(), 0, "{committed:?}");
        assert!(streaming.answer[streaming.committed..].starts_with('`'));
    }

    #[test]
    fn a_long_table_falls_back_to_raw_rows_after_forty() {
        let (host, sink) = streaming_host();
        hold_frames(&host);
        stream(&host, "| key | value |\n| --- | --- |\n");
        for index in 1..=38 {
            stream(&host, &format!("| r{index:02} | x |\n"));
        }
        // Forty rows with the header are still held for alignment.
        assert_eq!(host.stream.text.lock().expect("streaming").committed, 0);
        stream(&host, "| r39 | x |\n");
        let at_41 = host.stream.text.lock().expect("streaming").committed;
        assert_eq!(at_41, host.partial_answer().len());
        for index in 40..=43 {
            stream(&host, &format!("| r{index:02} | x |\n"));
            let streaming = host.stream.text.lock().expect("streaming");
            assert_eq!(streaming.committed, streaming.answer.len(), "row {index}");
        }
        stream(&host, "\nafter");
        let rows = host.take_answer_rows().expect("rows");
        assert_eq!(rows, ["", "after"]);
        let screen = tall_screen(&sink);
        assert!(
            screen.iter().any(|row| row == "| key | value |"),
            "{screen:?}"
        );
        assert!(screen.iter().any(|row| row == "| r43 | x |"), "{screen:?}");
        assert!(
            !screen.iter().any(|row| row.contains('\u{2502}')),
            "{screen:?}"
        );
    }

    /// A host showing reasoning in `mode`, a turn under way, and what it writes.
    fn reasoning_host(mode: ReasoningMode) -> (SessionHost, Arc<Mutex<Vec<u8>>>) {
        let sink: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let host = test_host();
        *host.stream.reasoning_mode.lock().expect("mode") = mode;
        *host.turn_started.lock().expect("started") = Some(std::time::Instant::now());
        *host.screen.live_out.lock().expect("lock") =
            Some(Arc::new(Mutex::new(SharedSink(Arc::clone(&sink)))));
        (host, sink)
    }

    fn reason(host: &SessionHost, text: &str) {
        host.emit(Event::ReasoningDelta {
            delta: text.to_owned(),
        });
    }

    #[test]
    fn collapsed_reasoning_shows_a_thinking_row_and_commits_one_line() {
        let (host, sink) = reasoning_host(ReasoningMode::Collapsed);
        reason(&host, "THINK-1\n");
        reason(&host, "THINK-2\n");
        let live = host.live_rows().join("\n");
        assert!(live.contains("thinking"), "{live}");
        assert!(!live.contains("THINK"), "{live}");
        assert!(
            host.streaming_rows()
                .iter()
                .all(|row| !row.contains("THINK"))
        );

        host.emit(Event::TextDelta {
            delta: "the answer".to_owned(),
        });
        let out = written(&sink);
        assert!(out.contains("  thought for 1s"), "{out:?}");
        assert!(!out.contains("THINK"), "{out:?}");
        let entries = host.take_narration();
        assert!(entries.iter().all(|entry| !entry.text.contains("THINK")));
        assert!(
            entries
                .iter()
                .all(|entry| !entry.text.contains("thought for")),
            "committed once"
        );
        assert!(entries.iter().any(|entry| entry.text == "the answer"));
    }

    #[test]
    fn tail_reasoning_shows_the_newest_line() {
        let (host, sink) = reasoning_host(ReasoningMode::Tail);
        reason(&host, "first idea\nsecond idea\n\n");
        let live = host.live_rows();
        assert_eq!(live.len(), 2, "{live:?}");
        assert!(live[0].contains("thinking"), "{live:?}");
        assert!(
            live[1].contains("second idea") && !live[1].contains("first idea"),
            "{live:?}"
        );
        reason(&host, &"x".repeat(400));
        let live = host.live_rows();
        let width = usize::from(host.width()).saturating_sub(4);
        assert!(live[1].contains('\u{2026}'), "{live:?}");
        assert!(live[1].matches('x').count() < width, "{live:?}");
        host.emit(Event::TextDelta {
            delta: "done".to_owned(),
        });
        assert!(written(&sink).contains("thought for"));
    }

    #[test]
    fn full_reasoning_is_unchanged() {
        let (host, sink) = reasoning_host(ReasoningMode::Full);
        reason(&host, "THINK-1\n");
        assert!(
            host.streaming_rows()
                .iter()
                .any(|row| row.contains("THINK-1"))
        );
        assert!(
            host.live_rows().is_empty(),
            "the reasoning itself shows the model is working"
        );
        host.emit(Event::TextDelta {
            delta: "the answer".to_owned(),
        });
        assert!(!written(&sink).contains("thought for"));
        let entries = host.take_narration();
        assert!(
            entries
                .iter()
                .any(|entry| entry.speaker == transcript::Speaker::Reasoning
                    && entry.text.contains("THINK-1"))
        );
    }

    #[test]
    fn reasoning_before_a_tool_call_is_summarised_first() {
        let (host, sink) = reasoning_host(ReasoningMode::Collapsed);
        reason(&host, "THINK-1\n");
        host.emit(Event::ToolStarted {
            call: turn::PreparedCall {
                id: "c1".to_owned(),
                name: "read_file".to_owned(),
                arguments: r#"{"path":"a.txt"}"#.to_owned(),
            },
            activity: rune_tools::Activity::Read,
        });
        let out = written(&sink);
        assert!(out.contains("thought for 1s"), "{out:?}");
        assert!(!out.contains("THINK"), "{out:?}");
        // Switching to full mid-stream shows what follows, not what was hidden.
        reason(&host, "HIDDEN\n");
        host.cycle_reasoning();
        host.cycle_reasoning();
        assert_eq!(
            *host.stream.reasoning_mode.lock().expect("mode"),
            ReasoningMode::Full
        );
        reason(&host, "SHOWN\n");
        let rows = host.streaming_rows().join("\n");
        assert!(rows.contains("SHOWN") && !rows.contains("HIDDEN"), "{rows}");
        assert!(written(&sink).contains("reasoning display: full"));
    }

    #[test]
    fn a_streamed_delta_cannot_drive_the_terminal() {
        // Streamed rows reach the terminal as they are, so a clipboard write, a
        // screen clear, or a switch to the alternate screen in model output
        // would act on the reader's terminal mid-answer. Both lanes are checked,
        // including a sequence whose introducer arrives in an earlier delta.
        let sink: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let host = test_host();
        if let Ok(mut slot) = host.screen.live_out.lock() {
            *slot = Some(Arc::new(Mutex::new(SharedSink(Arc::clone(&sink)))));
        }

        let deltas = [
            "before \u{1b}]52;c;SGVsbG8=\u{7} after",
            "wiped\u{1b}[2J",
            "\u{1b}[?1049h alternate",
            "split \u{1b}",
            "]52;c;c3BsaXQ=\u{7} tail",
            "\u{9d}52;c;YzE=\u{9c} c1",
        ];
        for delta in deltas {
            host.emit(Event::ReasoningDelta {
                delta: delta.to_owned(),
            });
            host.emit(Event::TextDelta {
                delta: delta.to_owned(),
            });
        }

        let written = String::from_utf8_lossy(&sink.lock().expect("lock")).into_owned();
        for forbidden in ["\u{1b}]", "\u{1b}[2J", "\u{1b}[?1049", "\u{9d}", "\u{9c}"] {
            assert!(
                !written.contains(forbidden),
                "{forbidden:?} reached the terminal: {written:?}"
            );
        }
        let streaming = host.stream.text.lock().expect("lock");
        for lane in [&streaming.answer, &streaming.reasoning] {
            assert!(!lane.contains('\u{1b}'), "an escape was kept: {lane:?}");
            assert!(
                lane.contains("after"),
                "the text around it was lost: {lane:?}"
            );
            assert!(
                lane.contains("tail"),
                "the text around it was lost: {lane:?}"
            );
        }
    }

    #[test]
    fn streamed_text_is_drawn_above_the_status_and_input() {
        // The answer sits directly above the status block, under the question it
        // answers, and the input stays at the bottom. Putting it below the input
        // made the input rise as the answer grew, because the region is anchored
        // at the bottom of the screen.
        let host = test_host();
        // Accumulated without drawing, so this test sees one frame rather than
        // the deltas that produced it overlap on the same screen.
        if let Ok(mut streaming) = host.stream.text.lock() {
            streaming.answer.push_str("answer");
        }
        let prompt_row = transcript::render_prompt(rune_term::shell::prompt(), "", 80);
        let rows = host.streaming_rows();
        let bytes = host
            .paint(&[], None, std::slice::from_ref(&prompt_row), &rows, (0, 2))
            .expect("painted");
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let input = text.find("> ").expect("the input row");
        let answer = text.find("answer").expect("the streamed answer");
        assert!(
            answer < input,
            "the answer was not drawn above the input: {text:?}"
        );
    }

    #[test]
    fn wrapping_incrementally_matches_wrapping_the_whole_text() {
        // The cache exists to make a delta cheap, not to change what is drawn.
        // A word straddling a delta boundary must still break where wrapping the
        // finished text would break it.
        let text = "the quick brown fox jumps over the lazy dog again and again";
        let mut lazy = LazyRows::default();
        let mut prefix = String::new();
        for word in text.split_inclusive(' ') {
            prefix.push_str(word);
            let incremental = rows_for(&mut lazy, &prefix, 20);
            let whole = rune_term::width::wrap(&prefix, 20);
            assert_eq!(
                incremental, whole,
                "incremental wrapping diverged at {prefix:?}"
            );
        }
    }

    #[test]
    fn streamed_fenced_code_matches_the_finished_transcript_across_resize() {
        let host = test_host();
        host.screen
            .width
            .store(20, std::sync::atomic::Ordering::Relaxed);
        // A live row wider than the answer is cut to end in an ellipsis; the
        // finished row is written whole.
        let live = |rows: Vec<String>, width: usize| -> Vec<String> {
            rows.into_iter()
                .map(|row| fit_live_row(row, width.saturating_sub(2), false))
                .collect()
        };
        let mut text = String::new();
        for ch in "```rust\n    call(\"alpha  beta\",  gamma);\n```\nafter".chars() {
            text.push(ch);
            // Accumulate without painting, which refreshes the size from the
            // runner's own terminal rather than this test's chosen width.
            host.stream.text.lock().expect("streaming").answer.push(ch);
            assert_eq!(
                host.streaming_rows().join("\n").trim_end(),
                live(render_entries(&[Entry::assistant(&text)], &host), 20).join("\n"),
                "streamed and finished code disagree at {text:?}"
            );
        }
        assert!(
            host.streaming_rows()
                .iter()
                .any(|row| row.ends_with('\u{2026}'))
        );
        assert!(
            render_entries(&[Entry::assistant(&text)], &host)
                .iter()
                .any(|row| row.contains("    call(\"alpha  beta\",  gamma);"))
        );
        for width in [12, 40, 20] {
            host.screen
                .width
                .store(width, std::sync::atomic::Ordering::Relaxed);
            assert_eq!(
                host.streaming_rows(),
                live(
                    render_entries(&[Entry::assistant(&text)], &host),
                    usize::from(width)
                )
            );
        }
        host.clear_streaming();
        host.stream
            .text
            .lock()
            .expect("streaming")
            .answer
            .push_str("words after the code");
        assert_eq!(
            host.streaming_rows(),
            render_entries(&[Entry::assistant("words after the code")], &host)
        );
    }

    #[test]
    fn wrapping_across_several_lines_keeps_every_line() {
        let mut lazy = LazyRows::default();
        let mut prefix = String::new();
        for part in ["first line\n", "second line\n", "third line"] {
            prefix.push_str(part);
            let incremental = rows_for(&mut lazy, &prefix, 20);
            assert_eq!(incremental, rune_term::width::wrap(&prefix, 20));
        }
        let rows = rows_for(&mut lazy, &prefix, 20);
        assert_eq!(rows.len(), 3, "{rows:?}");
    }

    #[test]
    fn clearing_a_lane_forgets_its_rows() {
        // A cleared lane must not redraw the response that was dropped.
        let mut lazy = LazyRows::default();
        let rows = rows_for(&mut lazy, "an old answer", 20);
        assert!(!rows.is_empty());
        let rows = rows_for(&mut lazy, "", 20);
        assert!(rows.is_empty(), "stale rows survived: {rows:?}");
    }

    #[test]
    fn a_quiet_turn_shows_that_the_model_is_working() {
        let host = test_host();
        assert!(host.live_rows().is_empty(), "no turn is running");
        host.emit(Event::TurnStarted { step: 1 });
        let rows = host.live_rows();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].contains("thinking"), "{rows:?}");
        host.emit(Event::TextDelta {
            delta: "Answering.".to_owned(),
        });
        assert!(host.live_rows().is_empty(), "streamed text replaces it");
    }

    #[test]
    fn answer_headings_are_bold_in_the_heading_slot() {
        let mut host = test_host();
        let mut theme = Theme::dark();
        theme.set(Slot::Heading, rune_term::engine::Color::Rgb(1, 2, 3));
        host.theme = Mutex::new(theme);
        host.depth = ColorDepth::TrueColor;
        let style = host.markdown_style();
        assert_eq!(style.heading, "\u{1b}[1m\u{1b}[38;2;1;2;3m");
        assert_eq!(style.strike, "\u{1b}[9m");
    }

    #[test]
    fn answer_links_follow_the_hyperlinks_setting() {
        let mut host = test_host();
        host.hyperlinks = true;
        let style = host.markdown_style();
        assert!(style.links.hyperlinks);
        assert_eq!(
            style.links.workspace.as_deref(),
            Some(host.context.workspace())
        );
        let row = rune_term::markdown::style_line("see https://a.test/x", &style, false, 80);
        assert!(row.body.contains("\u{1b}]8;id=rune-"), "{row:?}");
        host.hyperlinks = false;
        let style = host.markdown_style();
        assert!(!style.links.hyperlinks);
        let row = rune_term::markdown::style_line("see [x](https://a.test/x)", &style, false, 80);
        assert!(row.body.ends_with(" (https://a.test/x)"), "{row:?}");
    }
}

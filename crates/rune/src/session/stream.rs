//! The answer and the reasoning while they arrive.
//!
//! What is still changing is drawn below; a paragraph that can no longer change is
//! put in the scrollback once.

use std::sync::{Arc, Mutex};

use rune_agent::turn;
use rune_term::theme::{ColorDepth, Slot};
use rune_term::transcript::{self, Entry};

use super::calls::fit_live_row;
use super::screen::RowKind;
use super::text::{shorten, styled};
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
    /// Whether the answer began before a cut, and that part is printed already.
    goes_on: bool,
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
        self.goes_on = false;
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

    /// Whether every line of reasoning is kept on screen.
    pub(super) fn shows_reasoning(&self) -> bool {
        *lock_value(&self.stream.reasoning_mode) == ReasoningMode::Full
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
        let (committed, goes_on) = self.stream.text.lock().map_or((false, false), |streaming| {
            (streaming.committed > 0, streaming.goes_on)
        });
        self.clear_streaming();
        if let Ok(mut streaming) = self.stream.text.lock() {
            streaming.goes_on = goes_on;
        }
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

    /// Prints what came before the connection was lost, and a line between that
    /// and what the model goes on with, which may begin anew.
    pub(super) fn answer_cut(&self) {
        if self.accessible {
            // The answer is read whole once the turn has ended.
            return self.draw_notice(turn::CUT_NOTICE);
        }
        let mut lines = self.narration_rows();
        let dim = self.theme().sgr(Slot::Dim, self.depth);
        let line = styled(&dim, &format!("  {}", turn::CUT_NOTICE));
        lines.extend(self.spaced(RowKind::Notice, &[line]));
        if let Ok(mut streaming) = self.stream.text.lock() {
            streaming.goes_on = true;
        }
        self.commit_lines(&lines);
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
        if streaming.committed > 0 || streaming.goes_on {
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
        if streaming.committed == 0 && !streaming.goes_on {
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
            subheading: "\u{1b}[1m".to_owned(),
            bold: "\u{1b}[1m".to_owned(),
            italic: "\u{1b}[3m".to_owned(),
            // A colour of its own would be read as a sign, so it is only set apart.
            code: match (sgr(Slot::CodeBg), self.depth) {
                (ground, _) if !ground.is_empty() => sgr(Slot::Variable) + &ground,
                (_, ColorDepth::None) => String::new(),
                _ => "\u{1b}[1m".to_owned(),
            },
            code_mark: if self.depth == ColorDepth::None {
                "`"
            } else {
                ""
            },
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
mod tests;

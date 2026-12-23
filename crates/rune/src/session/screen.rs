//! The rows a session draws at the bottom of the terminal, and the ones it leaves
//! in the scrollback above them.
//!
//! Everything written to the terminal goes through here: the size it has, one
//! frame at a time, the window title and the progress indicator.

use std::io::Write as _;
use std::sync::{Arc, Mutex};

use camino::Utf8Path;
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_term::footer::UiState;
use rune_term::theme::Slot;
use rune_term::transcript::{self, Entry};

use super::composer::prompt_marker;
use super::saved::render_entries;
use super::{SessionHost, lock_value};

/// What is on the terminal, and what is still to be put there.
pub(super) struct Screen {
    /// Whether the terminal shows a progress indicator for the escape sent to it.
    progress_supported: bool,
    /// Whether the window title shows the session and its state.
    pub(super) title_enabled: bool,
    /// The window title last written.
    window_title: Mutex<String>,
    /// Escape sequences to send with the next frame, in one write with it.
    pub(super) pending_escapes: Mutex<Vec<u8>>,
    /// Terminal width the live region is drawn for.
    ///
    /// Held behind an atomic because a resize is noticed while the region is
    /// being drawn, and the width the status line was measured against has to
    /// move with it.
    pub(super) width: std::sync::atomic::AtomicU16,
    /// Terminal height, kept for the layout the status line is solved in.
    pub(super) height: std::sync::atomic::AtomicU16,
    /// Terminal size a test draws for, when it pins one.
    ///
    /// A real session leaves this `None` and reads the size from the terminal on
    /// every frame. A test pins it, because the terminal that runs the test
    /// reports a size that has nothing to do with the fixed grid the test
    /// replays the frame into.
    pinned_size: Option<(u16, u16)>,
    /// The size the live region was last laid out for; zero until the first.
    applied_size: Mutex<(u16, u16)>,
    /// A size the terminal reports that is not applied yet, and when it was
    /// last seen to change.
    ///
    /// A window dragged to a new size reports many sizes in a row. Each one
    /// applied would repaint the region whole, so a size is applied once it
    /// has held for [`RESIZE_SETTLE`].
    pending_size: Mutex<Option<((u16, u16), std::time::Instant)>>,
    /// Draws the live region and owns every write to the terminal.
    pub(super) inline: Mutex<rune_term::inline::Inline>,
    /// Held across a whole frame, paint and write together.
    ///
    /// Two threads draw once a turn runs on its own thread: the turn draws the
    /// text arriving, and the loop draws the line being typed. Without one lock
    /// covering both steps, one frame's bytes can land inside another's and the
    /// screen shows a mix of two.
    pub(super) frame: Mutex<()>,
    /// Prevents streaming frames from painting over the transcript or editor.
    pub(super) transcript_open: std::sync::atomic::AtomicBool,
    /// Rows committed while the transcript or editor held the screen, put in
    /// scrollback once it is given back.
    pub(super) withheld: Mutex<Vec<String>>,
    /// What the last rows committed to scrollback were.
    pub(super) last_kind: Mutex<RowKind>,
    /// Whether the stream changed since the last frame was written.
    frame_dirty: std::sync::atomic::AtomicBool,
    /// When the last stream frame was written.
    pub(super) last_frame: Mutex<Option<std::time::Instant>>,
    /// Where the live region is written, so a delta can be shown as it lands.
    ///
    /// Absent until a session attaches one, which keeps every other caller of
    /// this host, including the tests, free of a terminal.
    pub(super) live_out: Arc<Mutex<Option<LiveSink>>>,
}

impl Screen {
    /// A screen of this size with nothing on it.
    pub(super) fn new(
        (width, height): (u16, u16),
        progress_supported: bool,
        title_enabled: bool,
    ) -> Self {
        Self {
            progress_supported,
            title_enabled,
            window_title: Mutex::default(),
            pending_escapes: Mutex::default(),
            width: std::sync::atomic::AtomicU16::new(width),
            height: std::sync::atomic::AtomicU16::new(height),
            pinned_size: None,
            applied_size: Mutex::new((0, 0)),
            pending_size: Mutex::new(None),
            inline: Mutex::new(rune_term::inline::Inline::new(width)),
            frame: Mutex::new(()),
            transcript_open: std::sync::atomic::AtomicBool::new(false),
            withheld: Mutex::default(),
            last_kind: Mutex::new(RowKind::Start),
            frame_dirty: std::sync::atomic::AtomicBool::new(false),
            last_frame: Mutex::new(None),
            live_out: Arc::default(),
        }
    }

    /// A screen a test draws on, whatever terminal the test runs in.
    #[cfg(test)]
    pub(super) fn pinned(width: u16, height: u16) -> Self {
        Self {
            pinned_size: Some((width, height)),
            ..Self::new((width, height), false, false)
        }
    }
}

/// A writer that locks the shared stream for the length of one write.
///
/// Holding the lock across a turn would deadlock: the turn draws streamed text
/// through the same stream, so it would wait on a lock its own caller holds.
/// Locking per write keeps the bytes ordered without ever holding it that long.
pub(super) struct LockedSink {
    pub(super) stream: LiveSink,
}

impl std::io::Write for LockedSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut stream = self
            .stream
            .lock()
            .map_err(|_| std::io::Error::other("the output lock was poisoned"))?;
        stream.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let mut stream = self
            .stream
            .lock()
            .map_err(|_| std::io::Error::other("the output lock was poisoned"))?;
        stream.flush()
    }
}

/// The stream a session draws on.
///
/// Shared rather than borrowed because the host draws from inside a turn, where
/// the caller holds no lock. Every write takes the lock for its own duration
/// only, so a delta arriving mid-turn can never wait on the turn that is
/// producing it.
pub(super) type LiveSink = Arc<Mutex<dyn std::io::Write + Send>>;

/// What a block of committed rows is, for the spacing between blocks.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum RowKind {
    /// Nothing but the opening banner yet.
    Start,
    User,
    Reasoning,
    Assistant,
    Tool,
    Notice,
    /// The dim line that closes a finished turn.
    Summary,
}

impl RowKind {
    /// The kind of rows an entry renders to.
    fn of(entry: &Entry) -> Self {
        match entry.speaker {
            transcript::Speaker::User => Self::User,
            transcript::Speaker::Reasoning => Self::Reasoning,
            transcript::Speaker::Assistant => Self::Assistant,
            transcript::Speaker::Tool => Self::Tool,
            transcript::Speaker::Notice => Self::Notice,
        }
    }

    /// Whether one blank row separates rows of this kind from `next` below.
    fn gap_before(self, next: Self) -> bool {
        use RowKind::{Assistant, Notice, Reasoning, Start, Summary, Tool, User};
        match (self, next) {
            (_, Summary | Start) => false,
            (_, User) => true,
            (Start, _) => false,
            (User | Summary, _) => true,
            (Reasoning, next) => next == Tool,
            (Assistant, next) => matches!(next, Tool | Notice),
            (Tool, next) => matches!(next, Reasoning | Assistant),
            (Notice, next) => matches!(next, Assistant | Tool),
        }
    }
}

impl SessionHost {
    /// Puts one notice in scrollback, after what the model has said so far.
    pub(super) fn commit_notice(&self, text: &str) {
        // A child may speak while the model's own reply is still arriving,
        // which must not be cut where it happens to be.
        if rune_agent::acting::seq().is_some() {
            return self.draw_notice(text);
        }
        let mut lines = self.narration_rows();
        lines.extend(self.entry_rows(&[Entry::notice(text)]));
        self.commit_lines(&lines);
    }

    /// Returns the current terminal width.
    pub(super) fn width(&self) -> u16 {
        self.screen.width.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Takes the terminal's current size, keeping the last known one when the
    /// terminal cannot report it.
    ///
    /// Read every frame rather than once, because a resized window would
    /// otherwise keep a layout measured for the old width. A changed size is
    /// applied once it has held for [`RESIZE_SETTLE`].
    pub(super) fn refresh_size(&self) {
        self.take_size(false);
    }

    /// Reads the terminal's size and applies it when it has settled, or at
    /// once when `now` is set. Returns whether a size is still waiting.
    fn take_size(&self, now: bool) -> bool {
        let Some((cols, rows)) = self
            .screen
            .pinned_size
            .or_else(rune_term::shell::terminal_size)
        else {
            return lock_value(&self.screen.pending_size).is_some();
        };
        if cols == 0 || rows == 0 {
            return lock_value(&self.screen.pending_size).is_some();
        }
        let mut applied = lock_value(&self.screen.applied_size);
        let mut pending = lock_value(&self.screen.pending_size);
        if *applied == (cols, rows) {
            // Back to the size already laid out before the new one settled.
            *pending = None;
            return false;
        }
        let settled = match *pending {
            Some((size, since)) if size == (cols, rows) => since.elapsed() >= RESIZE_SETTLE,
            _ => {
                *pending = Some(((cols, rows), std::time::Instant::now()));
                false
            }
        };
        if !(now || settled || *applied == (0, 0)) {
            return true;
        }
        *applied = (cols, rows);
        *pending = None;
        drop(pending);
        drop(applied);
        self.screen
            .width
            .store(cols, std::sync::atomic::Ordering::Relaxed);
        self.screen
            .height
            .store(rows, std::sync::atomic::Ordering::Relaxed);
        if let Ok(mut inline) = self.screen.inline.lock() {
            inline.set_width(cols);
            // Two rows of slack: a region that fills the screen still has
            // somewhere to move the caret and never writes into the terminal's
            // last row, which is what makes it scroll, and the rows above it
            // keep showing what reached scrollback last.
            inline.set_max_rows(rows.saturating_sub(2));
        }
        false
    }

    /// Returns how long until a size that is waiting settles, or `None` when
    /// no size is waiting.
    pub(super) fn resize_wait(&self) -> Option<std::time::Duration> {
        lock_value(&self.screen.pending_size)
            .map(|(_, since)| RESIZE_SETTLE.saturating_sub(since.elapsed()))
    }

    /// Draws the live region and returns the bytes the terminal must receive.
    ///
    /// This is the only method that produces output for the interactive path. A
    /// line printed beside it would move the rows the region is drawn at, so
    /// there is exactly one writer: finished lines are handed here and printed
    /// once, and everything after them is redrawn in place.
    pub(super) fn paint(
        &self,
        settled: &[String],
        activity: Option<&str>,
        prompt: &[String],
        arriving: &[String],
        caret: (u16, u16),
    ) -> Result<Vec<u8>> {
        self.paint_in(None, settled, activity, prompt, arriving, &[], caret, false)
    }

    /// Draws the live region with a list opened under the input.
    ///
    /// Separate from [`SessionHost::paint`] so the many callers that draw no
    /// menu do not have to pass an empty slice for one. A `paced` frame that
    /// would change nothing on screen returns no bytes.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn paint_with_menu(
        &self,
        settled: &[String],
        activity: Option<&str>,
        prompt: &[String],
        arriving: &[String],
        menu: &[String],
        caret: (u16, u16),
        paced: bool,
    ) -> Result<Vec<u8>> {
        self.paint_in(
            None, settled, activity, prompt, arriving, menu, caret, paced,
        )
    }

    /// Draws the live region with the footer hints of `ui`, when a menu, picker
    /// or approval decides them.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn paint_in(
        &self,
        ui: Option<UiState>,
        settled: &[String],
        activity: Option<&str>,
        prompt: &[String],
        arriving: &[String],
        menu: &[String],
        caret: (u16, u16),
        paced: bool,
    ) -> Result<Vec<u8>> {
        if self.accessible {
            let mut lines: Vec<String> = settled
                .iter()
                .map(|line| transcript::sanitize(line))
                .collect();
            if let Some(activity) = activity {
                lines.extend(transcript::accessible_lines(&[Entry::notice(activity)]));
            }
            return Ok(transcript::append_lines(&lines));
        }
        // Settled lines are never held back, so a frame with some takes a
        // waiting size at once. Any other frame waits for the size to settle
        // and is drawn then.
        if self.take_size(!settled.is_empty()) {
            self.screen
                .frame_dirty
                .store(true, std::sync::atomic::Ordering::Relaxed);
            return Ok(Vec::new());
        }
        let footer_rows = self.status_rows(ui);
        let overflow_style = self.theme().sgr(Slot::Dim, self.depth);
        let mut inline =
            self.screen.inline.lock().map_err(|_| {
                RuneError::new(ErrorCode::Internal, "the renderer lock was poisoned")
            })?;
        let frame = rune_term::inline::Frame {
            settled,
            arriving,
            activity,
            footer: &footer_rows,
            prompt,
            menu,
            caret,
            overflow_style: &overflow_style,
        };
        let painted = if paced {
            inline.frame_if_changed(&frame)
        } else {
            inline.frame(&frame)
        };
        // Waiting escapes ride inside the next frame, after its begin mark, so
        // they share its write and its synchronized update.
        if painted.is_empty() {
            return Ok(painted);
        }
        let pending = std::mem::take(&mut *lock_value(&self.screen.pending_escapes));
        if pending.is_empty() {
            return Ok(painted);
        }
        let begin = rune_term::inline::BEGIN_SYNC.as_bytes();
        let at = if painted.starts_with(begin) {
            begin.len()
        } else {
            0
        };
        let mut bytes = Vec::with_capacity(painted.len().saturating_add(pending.len()));
        bytes.extend_from_slice(&painted[..at]);
        bytes.extend(pending);
        bytes.extend_from_slice(&painted[at..]);
        Ok(bytes)
    }

    /// Sets the terminal's progress indicator, where the terminal has one:
    /// 3 working, 0 done, 2 failed, 4 paused (shown while the user is needed,
    /// which Windows Terminal marks in the tab and on the taskbar).
    pub(super) fn set_progress(&self, state: u8) {
        if !self.screen.progress_supported {
            return;
        }
        lock_value(&self.screen.pending_escapes)
            .extend_from_slice(format!("\u{1b}]9;4;{state};0\u{7}").as_bytes());
        rune_term::modes::mark(|modes| modes.progress_sent = true);
    }

    /// Names the session and its state in the window title, when it changed.
    pub(super) fn set_title_state(&self, state: &str) {
        if !self.screen.title_enabled {
            return;
        }
        let session = self
            .recorder
            .as_ref()
            .and_then(|recorder| lock_value(recorder).title())
            .unwrap_or_else(|| {
                Utf8Path::new(&self.workspace)
                    .file_name()
                    .unwrap_or_default()
                    .to_owned()
            });
        let title = window_title(&session, state, self.ascii);
        let mut last = lock_value(&self.screen.window_title);
        if *last == title {
            return;
        }
        lock_value(&self.screen.pending_escapes)
            .extend_from_slice(format!("\u{1b}]2;{title}\u{1b}\\").as_bytes());
        *last = title;
    }

    /// Removes the live region, for a clean exit.
    pub(super) fn clear_region(&self) -> Result<Vec<u8>> {
        if self.accessible {
            return Ok(Vec::new());
        }
        let mut inline =
            self.screen.inline.lock().map_err(|_| {
                RuneError::new(ErrorCode::Internal, "the renderer lock was poisoned")
            })?;
        Ok(inline.clear())
    }

    /// Rows left below the one-line prompt, including menu headings and hints.
    pub(super) fn menu_room(&self) -> usize {
        self.refresh_size();
        usize::from(
            self.screen
                .height
                .load(std::sync::atomic::Ordering::Relaxed),
        )
        .saturating_sub(2)
        .saturating_sub(self.status_rows(None).len())
        .saturating_sub(1)
    }

    /// Writes bytes to the session's stream.
    ///
    /// Silently ignores a failure. Presentation must never be able to end a
    /// turn, and a closed stream is not a reason to lose a conversation.
    pub(super) fn show(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let Ok(slot) = self.screen.live_out.lock() else {
            return;
        };
        let Some(sink) = slot.as_ref() else {
            return;
        };
        if let Ok(mut sink) = sink.lock() {
            let _ = sink.write_all(bytes);
            let _ = sink.flush();
        }
    }

    /// Returns the line being typed and the caret's column within it.
    fn typed_line(&self) -> (String, usize) {
        self.typed
            .lock()
            .map_or_else(|_| (String::new(), 0), |typed| typed.clone())
    }

    /// Draws one frame: the arriving text, a notice, and the line being typed.
    ///
    /// Every writer funnels through here so the line being typed is recorded
    /// once, in one place. Two threads draw during a turn, and a frame drawn
    /// without the current line would put an empty prompt over the correction
    /// the user is halfway through typing.
    ///
    /// `notice` is drawn as the activity line, above the input. A `paced`
    /// frame writes nothing when nothing on screen would change.
    fn draw_frame(&self, notice: Option<&str>, line: &str, column: usize, paced: bool) {
        if self.accessible {
            if let Some(notice) = notice {
                let _frame = self
                    .screen
                    .frame
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                self.show(&transcript::append_lines(&transcript::accessible_lines(&[
                    Entry::notice(notice),
                ])));
            }
            return;
        }
        if let Ok(mut typed) = self.typed.lock() {
            line.clone_into(&mut typed.0);
            typed.1 = column;
        }
        // A size that settled is applied before any row is wrapped for it.
        self.refresh_size();
        // Cleared before the rows are read, so a delta that lands while this
        // frame is painted marks the next one dirty.
        self.screen
            .frame_dirty
            .store(false, std::sync::atomic::Ordering::Relaxed);
        if let Ok(mut last) = self.screen.last_frame.lock() {
            *last = Some(std::time::Instant::now());
        }
        let mut rows = self.streaming_rows();
        rows.extend(self.live_rows());
        // One lock across painting and writing, so a frame from one thread
        // cannot land inside a frame from the other.
        let Ok(_frame) = self.screen.frame.lock() else {
            return;
        };
        if self
            .screen
            .transcript_open
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return;
        }
        // Even a frame with nothing in it is painted, because the one before it
        // may have shown a line or a notice that has to be taken off the screen.
        // A frame that changes nothing costs only a caret move.
        let marker = &prompt_marker(self);
        let width = usize::from(self.width());
        let (prompt_rows, caret) = transcript::render_draft_at(marker, line, column, width);
        let Ok(painted) = self.paint_with_menu(&[], notice, &prompt_rows, &rows, &[], caret, paced)
        else {
            return;
        };
        self.show(&painted);
    }

    /// Draws the arriving text with the line being typed.
    pub(super) fn draw_stream_with(&self, line: &str, column: usize) {
        self.draw_frame(None, line, column, false);
    }

    /// Draws the arriving text with the line the user has typed so far.
    pub(super) fn draw_stream(&self) {
        let (line, column) = self.typed_line();
        self.draw_frame(None, &line, column, false);
    }

    /// Draws the stream frame, at most once per [`FRAME_INTERVAL`].
    ///
    /// A request inside the interval only marks the frame dirty; the input
    /// loop's next idle poll draws it through [`SessionHost::flush_frame`].
    pub(super) fn request_frame(&self) {
        if self.accessible {
            return;
        }
        if !self.claim_frame() {
            self.screen
                .frame_dirty
                .store(true, std::sync::atomic::Ordering::Relaxed);
            return;
        }
        let (line, column) = self.typed_line();
        self.draw_frame(None, &line, column, true);
    }

    /// Draws a frame left pending by [`SessionHost::request_frame`], once the
    /// interval has passed.
    pub(super) fn flush_frame(&self) {
        if self
            .screen
            .frame_dirty
            .load(std::sync::atomic::Ordering::Relaxed)
            && self.claim_frame()
        {
            let (line, column) = self.typed_line();
            self.draw_frame(None, &line, column, true);
        }
    }

    /// Takes the right to write a stream frame now, once per [`FRAME_INTERVAL`].
    ///
    /// The check and the claim are one step under the lock. The provider thread
    /// and the input loop both ask, and two separate steps would let both pass
    /// and draw the same interval twice.
    fn claim_frame(&self) -> bool {
        self.screen.last_frame.lock().map_or(true, |mut last| {
            let free = last.is_none_or(|last| last.elapsed() >= FRAME_INTERVAL);
            if free {
                *last = Some(std::time::Instant::now());
            }
            free
        })
    }

    /// Draws one notice above the input, keeping the line being typed.
    pub(super) fn draw_notice(&self, notice: &str) {
        let (line, column) = self.typed_line();
        self.draw_frame(Some(notice), &line, column, false);
    }

    /// Draws one notice, with the line being typed given explicitly.
    pub(super) fn draw_notice_with(&self, notice: &str, line: &str, column: usize) {
        self.draw_frame(Some(notice), line, column, false);
    }

    /// Returns the empty input row, with the caret at its start.
    ///
    /// Every frame draws this, so the region is the same shape whether text is
    /// arriving or not and the caret always has a row of its own.
    pub(super) fn idle_prompt(&self) -> (Vec<String>, (u16, u16)) {
        let marker = &prompt_marker(self);
        let row = transcript::render_prompt(marker, "", usize::from(self.width()));
        let caret = rune_term::width::str_width(marker);
        (vec![row], (0, u16::try_from(caret).unwrap_or(u16::MAX)))
    }

    /// Prints finished entries into scrollback above the live region.
    ///
    /// A turn's tool calls are written as they finish rather than when the
    /// turn ends, so the scrollback reads in the order things happened and a
    /// long turn shows its progress while it runs.
    pub(super) fn commit(&self, entries: &[Entry]) {
        if entries.is_empty() {
            self.draw_stream();
            return;
        }
        self.commit_lines(&self.entry_rows(entries));
    }

    /// Prints rows of one kind into scrollback, after a blank row when the
    /// rows above are of a kind that calls for one.
    pub(super) fn commit_as(&self, kind: RowKind, lines: &[String]) {
        self.commit_lines(&self.spaced(kind, lines));
    }

    /// Returns `lines` with the blank row the previous block calls for, and
    /// records `kind` as the last block. Accessible output has no spacing.
    pub(super) fn spaced(&self, kind: RowKind, lines: &[String]) -> Vec<String> {
        if lines.is_empty() || self.accessible {
            return lines.to_vec();
        }
        let mut last = lock_value(&self.screen.last_kind);
        let mut out = Vec::with_capacity(lines.len().saturating_add(1));
        if last.gap_before(kind) {
            out.push(String::new());
        }
        out.extend_from_slice(lines);
        *last = kind;
        out
    }

    /// Returns the rows that keep a submitted message in scrollback: all of
    /// it, under the user's rail.
    pub(super) fn echo_rows(&self, text: &str) -> Vec<String> {
        self.spaced(RowKind::User, &render_entries(&[Entry::user(text)], self))
    }

    /// Renders entries one by one, each spaced from what is above it.
    pub(super) fn entry_rows(&self, entries: &[Entry]) -> Vec<String> {
        entries
            .iter()
            .flat_map(|entry| {
                self.spaced(
                    RowKind::of(entry),
                    &render_entries(std::slice::from_ref(entry), self),
                )
            })
            .collect()
    }

    /// Prints finished lines into scrollback above the live region.
    pub(super) fn commit_lines(&self, lines: &[String]) {
        if self.accessible {
            let _frame = self
                .screen
                .frame
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.show(&transcript::append_lines(lines));
            return;
        }
        let (line, column) = self.typed_line();
        let mut rows = self.streaming_rows();
        rows.extend(self.live_rows());
        let Ok(_frame) = self.screen.frame.lock() else {
            return;
        };
        if self
            .screen
            .transcript_open
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            // Kept, not dropped: these rows belong in scrollback once the
            // screen is back.
            lock_value(&self.screen.withheld).extend(lines.iter().cloned());
            return;
        }
        let marker = &prompt_marker(self);
        let width = usize::from(self.width());
        let (prompt_rows, caret) = transcript::render_draft_at(marker, &line, column, width);
        if let Ok(painted) = self.paint(lines, None, &prompt_rows, &rows, caret) {
            self.show(&painted);
        }
    }

    /// Commits the rows held while the screen was handed over.
    pub(super) fn release_withheld(&self) {
        let rows = std::mem::take(&mut *lock_value(&self.screen.withheld));
        if !rows.is_empty() {
            self.commit_lines(&rows);
        }
    }
}

/// Writes a sequence that draws nothing.
pub(super) fn write_sequence(out: &LiveSink, sequence: Option<String>) {
    if let Some(sequence) = sequence
        && let Ok(mut sink) = out.lock()
    {
        let _ = sink.write_all(sequence.as_bytes());
        let _ = sink.flush();
    }
}

/// Tells the reader how the draft is drawn, so the arrows move by drawn rows.
pub(super) fn sync_layout(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    marker: &str,
) {
    let width = usize::from(host.width());
    let prompt_width = rune_term::width::str_width(marker).min(width.saturating_sub(1));
    reader.set_layout(prompt_width, width);
}

/// Wraps finished command output and leaves the prompt under it.
///
/// Every writer must go through the renderer: text written straight to the
/// stream lands at the caret, which is inside the region the session repaints,
/// and the two then disagree about what is on screen. Lines committed here
/// become part of the terminal's own scrollback.
pub(super) fn flush_lines(
    host: &SessionHost,
    sink: &mut LockedSink,
    lines: &[String],
) -> Result<()> {
    if lines.is_empty() {
        return Ok(());
    }
    let rendered;
    let lines = if host.accessible {
        rendered = transcript::accessible_lines(&[Entry::notice(lines.join("\n"))]);
        &rendered
    } else {
        // Inline expects display rows and clips anything wider. Captured
        // command output still holds logical lines, so wrap at the terminal's
        // current width before committing it to scrollback.
        host.refresh_size();
        let width = usize::from(host.width()).max(1);
        let wrapped = lines
            .iter()
            .flat_map(|line| rune_term::width::wrap(line, width))
            .collect::<Vec<_>>();
        rendered = host.spaced(RowKind::Notice, &wrapped);
        &rendered
    };
    let (prompt_row, caret) = host.idle_prompt();
    let painted = host.paint(lines, None, &prompt_row, &[], caret)?;
    if !painted.is_empty() {
        sink.write_all(&painted)?;
        sink.flush()?;
    }
    Ok(())
}

/// Returns the terminal width to compose for.
///
/// Read from the terminal rather than assumed. A width that disagrees with the
/// real one makes every row either wrap onto a row the renderer did not count,
/// or leave a gap, and both put later content in the wrong place.
pub(super) fn terminal_width() -> u16 {
    rune_term::shell::terminal_size().map_or(80, |size| size.0)
}

/// Returns the terminal height to compose for.
///
/// A terminal that does not report a size gets a conventional height rather than
/// zero, which would compose a frame with no room for anything.
pub(super) fn terminal_height() -> u16 {
    rune_term::shell::terminal_size().map_or(24, |size| size.1)
}

/// Returns true for a terminal known to show the progress escape, and never
/// inside tmux, which would pass it to whatever terminal is attached.
pub(super) fn supports_progress(lookup: impl Fn(&str) -> Option<String>) -> bool {
    if lookup("TMUX").is_some() {
        return false;
    }
    let program = lookup("TERM_PROGRAM").unwrap_or_default();
    lookup("WT_SESSION").is_some()
        || program == "ghostty"
        || program == "vscode"
        || lookup("ConEmuANSI").as_deref() == Some("ON")
        || (program == "iTerm.app"
            && lookup("TERM_FEATURES").is_some_and(|features| features.contains('P')))
}

/// Returns the window title for a session in a state, without control
/// characters and at most 80 characters long.
fn window_title(session: &str, state: &str, ascii: bool) -> String {
    let dot = if ascii { "-" } else { "\u{b7}" };
    format!("rune {dot} {session} {dot} {state}")
        .chars()
        .filter(|c| !c.is_control())
        .take(80)
        .collect()
}

/// Shortest time between two stream frames, about sixty a second.
const FRAME_INTERVAL: std::time::Duration = std::time::Duration::from_millis(16);

/// How long a new terminal size must hold before the live region is laid out
/// for it.
const RESIZE_SETTLE: std::time::Duration = std::time::Duration::from_millis(50);

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use rune_agent::Host;
    use rune_agent::turn::Event;

    use super::*;
    use crate::session::approval::{ApprovalRequest, collect_approval, draw_choice};
    use crate::session::composer::draw_prompt;
    use crate::session::questions::collect_questions;
    use crate::session::test_support::{
        SharedSink, end_frame_interval, fixture_question, test_host,
    };
    use crate::session::turns::close_turn;

    #[test]
    fn progress_is_sent_only_to_supporting_terminals() {
        let with = |pairs: &'static [(&'static str, &'static str)]| {
            move |key: &str| {
                pairs
                    .iter()
                    .find(|(name, _)| *name == key)
                    .map(|(_, value)| (*value).to_owned())
            }
        };
        assert!(supports_progress(with(&[("WT_SESSION", "1")])));
        assert!(supports_progress(with(&[("TERM_PROGRAM", "ghostty")])));
        assert!(supports_progress(with(&[("TERM_PROGRAM", "vscode")])));
        assert!(supports_progress(with(&[("ConEmuANSI", "ON")])));
        assert!(supports_progress(with(&[
            ("TERM_PROGRAM", "iTerm.app"),
            ("TERM_FEATURES", "T3LrMSc7UUw9Ts3BFGsSyHNoSxF:P"),
        ])));
        assert!(!supports_progress(with(&[("TERM_PROGRAM", "iTerm.app")])));
        assert!(!supports_progress(with(&[
            ("WT_SESSION", "1"),
            ("TMUX", "/tmp/t")
        ])));
        assert!(!supports_progress(with(&[])));
    }

    #[test]
    fn a_failed_turn_sets_the_error_state() {
        let mut host = test_host();
        host.screen.progress_supported = true;
        host.set_progress(3);
        host.set_progress(2);
        let sent = String::from_utf8(std::mem::take(&mut *lock_value(
            &host.screen.pending_escapes,
        )))
        .expect("utf8");
        assert_eq!(sent, "\u{1b}]9;4;3;0\u{7}\u{1b}]9;4;2;0\u{7}");
        host.screen.progress_supported = false;
        host.set_progress(3);
        assert!(lock_value(&host.screen.pending_escapes).is_empty());
    }

    #[test]
    fn a_wait_for_the_user_pauses_the_progress_indicator() {
        let mut host = test_host();
        host.screen.progress_supported = true;
        host.cancellation.cancel();
        let (answer, _response) = mpsc::sync_channel(1);
        let request = ApprovalRequest {
            tool: "shell".to_owned(),
            target: "touch file".to_owned(),
            reason: "no rule allows it".to_owned(),
            rememberable: true,
            project_pattern: None,
            preview: Vec::new(),
            header: None,
            cwd: None,
            answer,
        };
        let mut reader = rune_term::input::KeyReader::line_mode();
        let _ = collect_approval(&request, &host, &mut reader);
        let _ = collect_questions(&[fixture_question()], &host, &mut reader);
        let sent = String::from_utf8(std::mem::take(&mut *lock_value(
            &host.screen.pending_escapes,
        )))
        .expect("utf8");
        let paused = "\u{1b}]9;4;4;0\u{7}";
        let working = "\u{1b}]9;4;3;0\u{7}";
        assert_eq!(sent, [paused, working, paused, working].concat());
    }

    #[test]
    fn the_title_names_the_session_and_its_state() {
        let mut host = test_host();
        host.screen.title_enabled = true;
        host.workspace = "/w/project".to_owned();
        host.set_title_state("working");
        let sent = String::from_utf8(std::mem::take(&mut *lock_value(
            &host.screen.pending_escapes,
        )))
        .expect("utf8");
        assert_eq!(sent, "\u{1b}]2;rune \u{b7} project \u{b7} working\u{1b}\\");
        let long = format!("a\u{7}b{}", "x".repeat(200));
        let title = window_title(&long, "idle", false);
        assert_eq!(window_title("s", "idle", true), "rune - s - idle");
        assert_eq!(title.chars().count(), 80);
        assert!(!title.contains('\u{7}'), "{title:?}");
        assert!(title.starts_with("rune \u{b7} ab"), "{title}");
    }

    #[test]
    fn the_title_is_written_only_when_it_changes() {
        let mut host = test_host();
        host.screen.title_enabled = true;
        host.set_title_state("idle");
        host.set_title_state("idle");
        host.set_title_state("working");
        host.set_title_state("working");
        let sent = String::from_utf8(std::mem::take(&mut *lock_value(
            &host.screen.pending_escapes,
        )))
        .expect("utf8");
        assert_eq!(sent.matches("\u{1b}]2;").count(), 2, "{sent:?}");
        host.screen.title_enabled = false;
        host.set_title_state("idle");
        assert!(lock_value(&host.screen.pending_escapes).is_empty());
    }

    /// Returns the one-based column of the last caret move in a frame.
    fn last_caret_column(bytes: &[u8]) -> Option<usize> {
        let text = String::from_utf8_lossy(bytes);
        let end = text.rfind('G')?;
        let start = text.get(..end)?.rfind("\u{1b}[")?.saturating_add(2);
        text.get(start..end)?.parse().ok()
    }

    /// Moves a waiting size's last change back by the settle time, as if that
    /// much time had passed.
    fn let_size_settle(host: &SessionHost) {
        if let Some((_, since)) = host
            .screen
            .pending_size
            .lock()
            .expect("pending size")
            .as_mut()
        {
            *since = since
                .checked_sub(RESIZE_SETTLE)
                .expect("an earlier instant");
        }
    }

    #[test]
    fn resize_events_inside_the_settle_time_repaint_once() {
        let mut host = test_host();
        let prompt = vec![String::from("> ")];
        let first = host
            .paint(&[], None, &prompt, &[], (2, 0))
            .expect("first frame");
        assert!(!first.is_empty());
        for size in [(60, 24), (50, 20), (40, 24)] {
            host.screen.pinned_size = Some(size);
            let bytes = host
                .paint(&[], None, &prompt, &[], (2, 0))
                .expect("waiting frame");
            assert!(bytes.is_empty(), "drawn before the size settled: {size:?}");
            assert!(
                host.screen
                    .frame_dirty
                    .load(std::sync::atomic::Ordering::Relaxed)
            );
        }
        assert!(host.resize_wait().is_some());
        assert_eq!(host.width(), 80);
        let_size_settle(&host);
        let settled = String::from_utf8(
            host.paint(&[], None, &prompt, &[], (2, 0))
                .expect("settled frame"),
        )
        .expect("utf-8");
        assert_eq!(
            settled.matches(rune_term::inline::SHOW_CURSOR).count(),
            1,
            "{settled:?}"
        );
        assert!(settled.contains("\u{1b}[J"), "{settled:?}");
        assert_eq!(host.width(), 40);
        assert_eq!(host.resize_wait(), None);
        let again = String::from_utf8(
            host.paint(&[], None, &prompt, &[], (2, 0))
                .expect("next frame"),
        )
        .expect("utf-8");
        assert!(!again.contains("\u{1b}[J"), "{again:?}");
    }

    #[test]
    fn a_frame_with_settled_lines_takes_a_waiting_size_at_once() {
        let mut host = test_host();
        let prompt = vec![String::from("> ")];
        let _ = host
            .paint(&[], None, &prompt, &[], (2, 0))
            .expect("first frame");
        host.screen.pinned_size = Some((40, 24));
        assert!(
            host.paint(&[], None, &prompt, &[], (2, 0))
                .expect("waiting frame")
                .is_empty()
        );
        let bytes = host
            .paint(&[String::from("DONE")], None, &prompt, &[], (2, 0))
            .expect("settled lines");
        assert!(String::from_utf8_lossy(&bytes).contains("DONE"));
        assert_eq!(host.width(), 40);
        assert_eq!(host.resize_wait(), None);
    }

    #[test]
    fn threads_racing_for_one_frame_interval_draw_it_once() {
        const RACERS: usize = 4;
        const ROUNDS: usize = 5_000;
        let host = test_host();
        let ready = std::sync::Barrier::new(RACERS);
        let claims = std::sync::atomic::AtomicUsize::new(0);
        let began = std::time::Instant::now();
        std::thread::scope(|scope| {
            for _ in 0..RACERS {
                scope.spawn(|| {
                    for _ in 0..ROUNDS {
                        // One racer opens the interval while the rest wait.
                        if ready.wait().is_leader() {
                            end_frame_interval(&host);
                        }
                        ready.wait();
                        if host.claim_frame() {
                            claims.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                });
            }
        });
        // An interval that passes while a racer is held back may be claimed too.
        let passed = began.elapsed().as_millis() / FRAME_INTERVAL.as_millis();
        let allowed = ROUNDS.saturating_add(usize::try_from(passed).expect("few intervals"));
        let claims = claims.into_inner();
        assert!(
            (ROUNDS..=allowed).contains(&claims),
            "{claims} of {allowed}"
        );
    }

    #[test]
    fn deltas_inside_the_frame_interval_mark_the_frame_dirty() {
        let host = test_host();
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let out: LiveSink = Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes))));
        *host.screen.live_out.lock().expect("output lock") = Some(out);
        let written = || {
            String::from_utf8_lossy(&std::mem::take(&mut *bytes.lock().expect("bytes")))
                .into_owned()
        };
        let set_last = |at: Option<std::time::Instant>| {
            *host.screen.last_frame.lock().expect("last frame") = at;
        };
        host.emit(Event::TextDelta {
            delta: "first".to_owned(),
        });
        let first = written();
        assert!(first.contains("first"), "{first:?}");
        assert!(
            first.starts_with(rune_term::inline::BEGIN_SYNC),
            "{first:?}"
        );
        // Holds the interval open however slowly this test runs.
        set_last(std::time::Instant::now().checked_add(std::time::Duration::from_secs(60)));
        host.emit(Event::TextDelta {
            delta: " second".to_owned(),
        });
        assert_eq!(written(), "");
        assert!(
            host.screen
                .frame_dirty
                .load(std::sync::atomic::Ordering::Relaxed)
        );
        host.flush_frame();
        assert_eq!(written(), "");
        set_last(std::time::Instant::now().checked_sub(FRAME_INTERVAL));
        host.flush_frame();
        let flushed = written();
        assert!(flushed.contains("first second"), "{flushed:?}");
        assert_eq!(flushed.matches(rune_term::inline::BEGIN_SYNC).count(), 1);
        assert!(
            !host
                .screen
                .frame_dirty
                .load(std::sync::atomic::Ordering::Relaxed)
        );
        set_last(std::time::Instant::now().checked_sub(FRAME_INTERVAL));
        host.flush_frame();
        assert_eq!(written(), "");
        // A key draws at once, inside the interval, and clears a pending frame.
        set_last(std::time::Instant::now().checked_add(std::time::Duration::from_secs(60)));
        host.emit(Event::TextDelta {
            delta: " third".to_owned(),
        });
        host.draw_stream_with("Z", 1);
        let keyed = written();
        assert!(keyed.contains("first second third"), "{keyed:?}");
        assert!(keyed.contains("> Z"), "{keyed:?}");
        assert!(
            !host
                .screen
                .frame_dirty
                .load(std::sync::atomic::Ordering::Relaxed)
        );
    }

    #[test]
    fn an_idle_choice_redraw_that_changes_nothing_writes_nothing() {
        let host = test_host();
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let out: LiveSink = Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes))));
        *host.screen.live_out.lock().expect("output lock") = Some(out);
        let written = || std::mem::take(&mut *bytes.lock().expect("bytes"));
        let mut picker = rune_term::picker::Picker::new(
            "permission required",
            vec!["run once".to_owned(), "deny".to_owned()],
            2,
        );
        draw_choice(
            &host,
            picker.title(),
            &picker.rows(&host.theme(), host.depth),
            &["shell ls".to_owned()],
            false,
        )
        .expect("drawn");
        assert!(String::from_utf8_lossy(&written()).contains("permission required"));
        // The settled lines scrolled the region, so the first redraw repaints it.
        draw_choice(
            &host,
            picker.title(),
            &picker.rows(&host.theme(), host.depth),
            &[],
            true,
        )
        .expect("drawn");
        assert!(!written().is_empty());
        for _ in 0..3 {
            draw_choice(
                &host,
                picker.title(),
                &picker.rows(&host.theme(), host.depth),
                &[],
                true,
            )
            .expect("drawn");
            assert!(written().is_empty());
        }
        assert!(picker.to(1));
        draw_choice(
            &host,
            picker.title(),
            &picker.rows(&host.theme(), host.depth),
            &[],
            true,
        )
        .expect("drawn");
        assert!(!written().is_empty());
    }

    #[test]
    fn accessible_frames_append_settled_lines_and_ignore_live_regions() {
        let mut host = test_host();
        host.accessible = true;
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let out: LiveSink = Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes))));
        *host.screen.live_out.lock().expect("output lock") = Some(out);
        let rows = vec!["live answer".to_owned()];
        for _ in 0..10 {
            host.emit(Event::TextDelta {
                delta: "streamed ".to_owned(),
            });
            assert!(
                host.paint_with_menu(&[], None, &rows, &rows, &rows, (2, 5), false)
                    .expect("paint")
                    .is_empty()
            );
        }
        assert!(bytes.lock().expect("bytes").is_empty());
        let lines = render_entries(&[Entry::assistant("finished\nnext line")], &host);
        assert_eq!(
            host.paint(&lines, None, &[], &[], (0, 0)).expect("paint"),
            b"Assistant: finished\nAssistant: next line\n"
        );
        assert!(host.clear_region().expect("clear").is_empty());
        assert!(!rune_term::input::KeyReader::line_mode().is_active());
    }

    #[test]
    fn a_long_draft_stays_visible_as_a_turn_streams_and_closes() {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let out: LiveSink = Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes))));
        let host = test_host();
        *host.screen.live_out.lock().expect("lock") = Some(Arc::clone(&out));
        let mut reader = rune_term::input::KeyReader::new();
        reader.replace(&("a".repeat(160) + "TAIL-END"));
        let mut grid = rune_term::Grid::new(80, 24).expect("grid");
        let check = |grid: &mut rune_term::Grid| {
            let drawn = std::mem::take(&mut *bytes.lock().expect("lock"));
            assert!(last_caret_column(&drawn).expect("caret") <= 80);
            grid.feed(&drawn).expect("feed");
            assert!(grid.text().contains("  aaaaTAIL-END"), "{}", grid.text());
            // 168 characters wrap to 78 + 78 + 12 columns after the prompt.
            assert_eq!(grid.cursor().col, 14);
        };
        host.draw_stream_with(reader.line(), reader.column());
        check(&mut grid);
        end_frame_interval(&host);
        host.emit(Event::TextDelta {
            delta: "answer".to_owned(),
        });
        check(&mut grid);
        host.draw_notice("still working");
        check(&mut grid);
        let mut sink = LockedSink { stream: out };
        close_turn(
            &host,
            &mut sink,
            &mut reader,
            &["answer".to_owned()],
            None,
            &[],
            false,
        )
        .expect("closed");
        check(&mut grid);
        assert_eq!(reader.line(), "a".repeat(160) + "TAIL-END");
    }

    #[test]
    fn multiline_caret_survives_streaming_notices_and_turn_close() {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let out: LiveSink = Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes))));
        let host = test_host();
        *host.screen.live_out.lock().expect("lock") = Some(Arc::clone(&out));
        let mut reader = rune_term::input::KeyReader::new();
        reader.paste("first 界\nsecond e\u{301}\nthird 👩‍💻");
        let mut grid = rune_term::Grid::new(80, 24).expect("grid");
        let check = |grid: &mut rune_term::Grid, edited_row: u16| {
            let drawn = std::mem::take(&mut *bytes.lock().expect("lock"));
            grid.feed(&drawn).expect("feed");
            let caret = grid.cursor();
            let first = caret.row.saturating_sub(edited_row);
            assert_eq!(grid.row_text(first), "> first 界");
            assert_eq!(grid.row_text(first + 1), "  second e\u{301}");
            assert_eq!(grid.row_text(first + 2), "  third 👩‍💻");
            assert_eq!(caret.col, 10);
        };
        let column =
            rune_term::width::str_width(&rune_term::editor::displayed("first 界\nsecond e\u{301}"));
        host.draw_stream_with(reader.line(), column);
        check(&mut grid, 1);
        host.emit(Event::TextDelta {
            delta: "answer".to_owned(),
        });
        check(&mut grid, 1);
        host.draw_notice("still working");
        check(&mut grid, 1);
        let mut sink = LockedSink { stream: out };
        close_turn(
            &host,
            &mut sink,
            &mut reader,
            &["answer".to_owned()],
            None,
            &[],
            false,
        )
        .expect("closed");
        check(&mut grid, 2);
        draw_prompt(&mut reader, &host, &sink.stream, &[], "> ", None).expect("idle prompt");
        check(&mut grid, 2);
        reader.clear();
        draw_prompt(&mut reader, &host, &sink.stream, &[], "> ", None).expect("cleared");
        grid.feed(&std::mem::take(&mut *bytes.lock().expect("lock")))
            .expect("feed");
        assert!(!grid.text().contains("second"), "{}", grid.text());
        assert!(!grid.text().contains("third"), "{}", grid.text());
    }

    #[test]
    fn a_delta_keeps_the_caret_where_the_reader_left_it() {
        // The caret is placed at the reader's display column. The character
        // count of the line is wrong for a caret moved back into the line or
        // after a wide character, and the caret would jump on every token.
        let sink: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let host = test_host();
        if let Ok(mut slot) = host.screen.live_out.lock() {
            *slot = Some(Arc::new(Mutex::new(SharedSink(Arc::clone(&sink)))));
        }
        let marker = rune_term::width::str_width(rune_term::shell::prompt());

        for (line, column) in [("abcd", 1), ("書書", 4)] {
            host.draw_stream_with(line, column);
            sink.lock().expect("lock").clear();
            end_frame_interval(&host);
            host.emit(Event::TextDelta {
                delta: "token ".to_owned(),
            });
            let drawn = sink.lock().expect("lock").clone();
            assert_eq!(
                last_caret_column(&drawn),
                Some(marker + column + 1),
                "the caret moved for {line:?}: {:?}",
                String::from_utf8_lossy(&drawn)
            );
        }
    }

    #[test]
    fn clearing_the_line_before_anything_streams_takes_it_off_the_screen() {
        // With nothing streamed yet and no notice, the frame for an emptied
        // line still has to be painted, or the cleared text stays on screen.
        let sink: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let host = test_host();
        if let Ok(mut slot) = host.screen.live_out.lock() {
            *slot = Some(Arc::new(Mutex::new(SharedSink(Arc::clone(&sink)))));
        }
        host.draw_stream_with("half a correction", 17);
        host.draw_stream_with("", 0);

        let mut grid = rune_term::Grid::new(80, 24).expect("grid");
        grid.feed(&sink.lock().expect("lock")).expect("feed");
        let screen = grid.text();
        assert!(
            !screen.contains("half a correction"),
            "the cleared line is still on screen:\n{screen}"
        );
    }

    #[test]
    fn the_prompt_and_its_cursor_are_drawn_where_the_caret_is() {
        // This is the whole point of the composer: the caret sits inside what
        // was typed, rather than wherever the terminal would have left it.
        let host = test_host();
        let row = vec!["> hel".to_owned()];
        let bytes = host.paint(&[], None, &row, &[], (0, 5)).expect("painted");
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert!(text.contains("> hel"), "{text:?}");
        // A one-based column, so a caret after five columns is column six.
        assert!(
            text.contains("\u{1b}[6G"),
            "the caret was not placed at the end of the line: {text:?}"
        );
    }

    #[test]
    fn every_frame_hides_the_cursor_while_it_writes() {
        // A cursor visible mid-frame is seen jumping between rows.
        let host = test_host();
        let bytes = host.paint(&[], None, &[], &[], (0, 0)).expect("painted");
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert!(text.contains(rune_term::inline::HIDE_CURSOR), "{text:?}");
        assert!(text.contains(rune_term::inline::SHOW_CURSOR), "{text:?}");
    }

    #[test]
    fn leaving_removes_the_live_region() {
        let host = test_host();
        host.paint(&[], None, &[], &[], (0, 0)).expect("painted");
        let cleared = host.clear_region().expect("cleared");
        assert!(!cleared.is_empty(), "the region was left on the screen");
    }

    #[test]
    fn the_width_comes_from_the_terminal_rather_than_a_constant() {
        // A width that disagrees with the real one makes every row wrap or
        // leave a gap, and both put later content in the wrong place.
        let host = test_host();
        let before = host.width();
        host.screen
            .width
            .store(132, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(host.width(), 132);
        assert_ne!(before, 132, "the test did not change the width");
        // The status line is measured against the width it now reports.
        let line = host.status_line(usize::from(host.width()));
        assert!(!line.is_empty());
    }

    #[test]
    fn turns_are_separated_by_one_blank_row() {
        let host = test_host();
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let out: LiveSink = Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes))));
        *host.screen.live_out.lock().expect("output lock") = Some(out);
        host.commit(&[Entry::user("first question")]);
        host.commit(&[Entry::assistant("looking")]);
        host.commit_as(RowKind::Tool, &["  tool one".to_owned()]);
        host.commit_as(RowKind::Tool, &["  tool two".to_owned()]);
        host.commit(&[Entry::assistant("the answer")]);
        host.commit_as(RowKind::Summary, &["  summary".to_owned()]);
        host.commit(&[Entry::user("second question")]);
        let mut grid = rune_term::Grid::new(80, 40).expect("grid");
        grid.feed(&bytes.lock().expect("bytes")).expect("replay");
        let rows: Vec<String> = (0..12).map(|row| grid.row_text(row)).collect();
        assert_eq!(
            rows,
            [
                "",
                "\u{258c} first question",
                "",
                "looking",
                "",
                "  tool one",
                "  tool two",
                "",
                "the answer",
                "  summary",
                "",
                "\u{258c} second question",
            ],
            "{rows:#?}"
        );
    }

    #[test]
    fn a_long_prompt_is_echoed_in_full() {
        let host = test_host();
        let first = "word ".repeat(50);
        let second = "tail ".repeat(10);
        let text = format!("{}\n{}END", first.trim_end(), second);
        assert!(text.len() >= 300);
        let rows = host.echo_rows(&text);
        assert_eq!(rows.first().map(String::as_str), Some(""), "{rows:#?}");
        let body = &rows[1..];
        assert!((4..=5).contains(&body.len()), "{rows:#?}");
        assert!(body[0].starts_with("\u{258c} word"), "{rows:#?}");
        assert!(
            body[1..].iter().all(|row| row.starts_with("  ")),
            "{rows:#?}"
        );
        assert!(
            body.last().is_some_and(|row| row.ends_with("END")),
            "{rows:#?}"
        );
        let words: Vec<&str> = body
            .iter()
            .flat_map(|row| row.split_whitespace())
            .skip(1)
            .collect();
        assert_eq!(words, text.split_whitespace().collect::<Vec<_>>());
        assert!(
            body.iter()
                .all(|row| rune_term::width::str_width(row) <= 80)
        );
        // Each message is set apart from the one above by one blank row.
        let again = host.echo_rows("next");
        assert_eq!(again, ["", "\u{258c} next"]);
    }
}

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
use super::setup::draft_rows;
use super::text::{shorten, styled};
use super::{SessionHost, lock_value};

/// What is on the terminal, and what is still to be put there.
pub(super) struct Screen {
    /// Whether the terminal shows a progress indicator for the escape sent to it.
    progress_supported: bool,
    /// Whether the window title shows the session and its state.
    pub(super) title_enabled: bool,
    /// Whether the terminal answered that it shows what a program is doing.
    pub(super) program_status: bool,
    /// What it was last told of that.
    pub(super) program_status_sent: Mutex<String>,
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
    /// The rows of the card that is open, drawn above the status row of every
    /// frame, whichever thread draws it.
    pub(super) card: Mutex<Vec<String>>,
    /// What the last rows committed to scrollback were.
    pub(super) last_kind: Mutex<RowKind>,
    /// Whether what is reported next answers a command that was typed.
    answering: Mutex<Answering>,
    /// Whether the stream changed since the last frame was written.
    frame_dirty: std::sync::atomic::AtomicBool,
    /// When the last stream frame was written.
    pub(super) last_frame: Mutex<Option<std::time::Instant>>,
    /// The last notice of the turn, and when it was given.
    standing: Mutex<Option<(String, std::time::Instant)>>,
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
        program_status: bool,
    ) -> Self {
        Self {
            progress_supported,
            title_enabled,
            program_status,
            program_status_sent: Mutex::default(),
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
            card: Mutex::default(),
            last_kind: Mutex::new(RowKind::Start),
            answering: Mutex::default(),
            frame_dirty: std::sync::atomic::AtomicBool::new(false),
            last_frame: Mutex::new(None),
            standing: Mutex::default(),
            live_out: Arc::default(),
        }
    }

    /// A screen a test draws on, whatever terminal the test runs in.
    #[cfg(test)]
    pub(super) fn pinned(width: u16, height: u16) -> Self {
        Self {
            pinned_size: Some((width, height)),
            ..Self::new((width, height), false, false, false)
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

/// The command whose answer is being reported.
#[derive(Default)]
enum Answering {
    /// None: what is reported stands for itself.
    #[default]
    Nothing,
    /// This one, as it was typed, and nothing was said yet.
    Typed(String),
    /// One that stands above what was said already.
    Named,
}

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
    /// A command and what it answered.
    Answer,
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
        use RowKind::{Answer, Assistant, Notice, Reasoning, Start, Summary, Tool, User};
        match (self, next) {
            (_, Start) => false,
            (_, User | Answer) => true,
            (Start, _) => false,
            (_, Summary) => true,
            (User | Summary | Answer, _) => true,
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
        self.follow_background();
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
            #[cfg(windows)]
            if self.screen.pinned_size.is_none()
                && let Some(row) = rune_term::shell::cursor_row()
            {
                inline.find_again(row, rows);
            }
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
        // What stands under the input names the keys that work now.
        let ui = (!menu.is_empty()).then_some(UiState::Card);
        self.paint_in(ui, settled, activity, prompt, arriving, menu, caret, paced)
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
        // A card stands directly above the status row and says its keys itself.
        let card = lock_value(&self.screen.card).clone();
        let ui = if card.is_empty() {
            ui
        } else {
            Some(UiState::Card)
        };
        let arriving = &[arriving, card.as_slice()].concat();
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
    /// `notice` is drawn as the activity line, above the input, and stays there for
    /// [`NOTICE_STAYS`]: the next frame of a turn is a tenth of a second away. A
    /// `paced` frame writes nothing when nothing on screen would change.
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
        let notice = self.standing_notice(notice);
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
        let (prompt_rows, caret) = draft_rows(marker, line, column, width);
        let Ok(painted) = self.paint_with_menu(
            &[],
            notice.as_deref(),
            &prompt_rows,
            &rows,
            &[],
            caret,
            paced,
        ) else {
            return;
        };
        self.show(&painted);
    }

    /// The notice to draw: this one, or the last one while it still stands.
    fn standing_notice(&self, notice: Option<&str>) -> Option<String> {
        let mut standing = lock_value(&self.screen.standing);
        if let Some(notice) = notice {
            *standing = Some((notice.to_owned(), std::time::Instant::now()));
        } else if standing
            .as_ref()
            .is_some_and(|(_, since)| since.elapsed() >= NOTICE_STAYS)
        {
            *standing = None;
        }
        standing.as_ref().map(|(notice, _)| notice.clone())
    }

    /// Lets go of the last notice, which was about the turn that is over.
    pub(super) fn drop_notice(&self) {
        *lock_value(&self.screen.standing) = None;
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

    /// What is reported from here on answers this command, until something else is
    /// typed. `None` when what was typed is no command.
    pub(super) fn answers(&self, typed: Option<String>) {
        *lock_value(&self.screen.answering) = typed.map_or(Answering::Nothing, Answering::Typed);
    }

    /// The rows of finished lines. The answer of a command is set in under the
    /// command as it was typed, so that two answers do not run into each other.
    pub(super) fn told_rows(&self, lines: &[String]) -> Vec<String> {
        let mut answering = lock_value(&self.screen.answering);
        let indent = if matches!(*answering, Answering::Nothing) {
            ""
        } else {
            "  "
        };
        // The renderer expects display rows and clips anything wider. Captured
        // command output still holds logical lines, so it is wrapped here.
        let width = usize::from(self.width())
            .saturating_sub(indent.len())
            .max(1);
        let mut rows: Vec<String> = lines
            .iter()
            .flat_map(|line| rune_term::width::wrap(line, width))
            .map(|row| {
                if row.is_empty() {
                    row
                } else {
                    format!("{indent}{row}")
                }
            })
            .collect();
        match std::mem::take(&mut *answering) {
            Answering::Nothing => self.spaced(RowKind::Notice, &rows),
            Answering::Typed(typed) => {
                *answering = Answering::Named;
                let typed = shorten(&typed, usize::from(self.width()), self.ascii);
                let dim = self.theme().sgr(Slot::Dim, self.depth);
                rows.insert(0, styled(&dim, &typed));
                self.spaced(RowKind::Answer, &rows)
            }
            Answering::Named => {
                *answering = Answering::Named;
                // More of the same answer, unless something else came between.
                if *lock_value(&self.screen.last_kind) == RowKind::Answer {
                    rows
                } else {
                    self.spaced(RowKind::Answer, &rows)
                }
            }
        }
    }

    /// Returns the rows that keep a submitted message in scrollback, under the
    /// user's rail.
    pub(super) fn echo_rows(&self, text: &str) -> Vec<String> {
        self.entry_rows(&[Entry::user(text)])
    }

    /// Renders entries one by one, each spaced from what is above it.
    pub(super) fn entry_rows(&self, entries: &[Entry]) -> Vec<String> {
        entries
            .iter()
            .flat_map(|entry| {
                let short = (entry.speaker == transcript::Speaker::User && !self.accessible)
                    .then(|| shortened(&entry.text, self.ascii))
                    .flatten()
                    .map(Entry::user);
                let shown = short.as_ref().unwrap_or(entry);
                self.spaced(
                    RowKind::of(entry),
                    &render_entries(std::slice::from_ref(shown), self),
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
        let (prompt_rows, caret) = draft_rows(marker, &line, column, width);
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
        host.refresh_size();
        rendered = host.told_rows(lines);
        &rendered
    };
    flush_rows(host, sink, lines)
}

/// Leaves rows that are laid out already above the prompt.
pub(super) fn flush_rows(
    host: &SessionHost,
    sink: &mut LockedSink,
    lines: &[String],
) -> Result<()> {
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
pub(crate) fn supports_progress(lookup: impl Fn(&str) -> Option<String>) -> bool {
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

/// How long a notice stays above the prompt of a turn, so that it can be read.
const NOTICE_STAYS: std::time::Duration = std::time::Duration::from_secs(4);

/// How long a new terminal size must hold before the live region is laid out
/// for it.
const RESIZE_SETTLE: std::time::Duration = std::time::Duration::from_millis(50);

/// A message of the user that is longer than anybody reads again, such as a pasted
/// log, by its first and last lines: what was asked about it is often at the end.
/// `None` for one that is shown whole.
fn shortened(text: &str, ascii: bool) -> Option<String> {
    /// Lines of a message that is shown whole.
    const WHOLE: usize = 24;
    const EACH_END: usize = 5;
    let lines: Vec<&str> = text.lines().collect();
    let left_out = lines.len().checked_sub(EACH_END.saturating_mul(2))?;
    if lines.len() <= WHOLE {
        return None;
    }
    let dots = if ascii { "..." } else { "\u{2026}" };
    let mark = format!("[{dots} {left_out} more lines; ctrl-o shows them]");
    let end = lines.len().saturating_sub(EACH_END);
    let mut shown: Vec<&str> = lines.get(..EACH_END)?.to_vec();
    shown.push(&mark);
    shown.extend(lines.get(end..)?);
    Some(shown.join("\n"))
}

#[cfg(test)]
mod tests;

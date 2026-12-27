//! Inline rendering for an interactive session.
//!
//! The session writes into the terminal's normal flow rather than taking the
//! alternate screen. Finished lines are printed once and become part of the
//! terminal's own scrollback, which is what keeps a long conversation readable
//! with the terminal's search and copy. A small region at the bottom is
//! repainted in place for the prompt, the status line, and whatever the agent is
//! doing.
//!
//! Two rules follow from that, and both were broken before.
//!
//! Only one component may write to the terminal. A region painted at absolute
//! positions and a line printed in the flow disagree about where anything is,
//! because the printed line moves everything below it. Writing both means the
//! second overwrites rows the first placed by count, which eats characters and
//! leaves fragments of old frames on screen.
//!
//! The repainted region must be cleared before it is written. A row that gets
//! shorter would otherwise leave the tail of what it held before.
//!
//! Every move is relative to the cursor, which the renderer leaves inside its own
//! region. A relative move is unaffected by the screen scrolling, so a burst of
//! output that scrolls the terminal cannot desynchronise the renderer from it.

use std::fmt::Write as _;

use crate::width::{str_width, truncate_to_width};

/// Hides the cursor while a region is being rewritten.
pub const HIDE_CURSOR: &str = "\u{1b}[?25l";

/// Shows the cursor once the region is consistent.
pub const SHOW_CURSOR: &str = "\u{1b}[?25h";

/// Starts a synchronized update: the terminal shows the last frame until the end mark.
pub const BEGIN_SYNC: &str = "\u{1b}[?2026h";
/// Ends a synchronized update.
pub const END_SYNC: &str = "\u{1b}[?2026l";

/// Erases from the cursor to the end of the screen.
const ERASE_BELOW: &str = "\u{1b}[J";

/// Resets every attribute.
const RESET: &str = "\u{1b}[0m";

/// The rows one frame is made of, in the order they are drawn.
///
/// Grouped rather than passed as separate arguments, because the order is the
/// whole point and a caller that gets the argument order wrong would move the
/// status bar under the input without any of it failing to compile.
#[derive(Clone, Copy, Debug, Default)]
pub struct Frame<'a> {
    /// Lines that are finished and printed once above the region.
    pub settled: &'a [String],
    /// Text still being produced, drawn above the status rows.
    pub arriving: &'a [String],
    /// The activity line, when there is one.
    pub activity: Option<&'a str>,
    /// The status rows.
    pub footer: &'a [String],
    /// The line being typed.
    pub prompt: &'a [String],
    /// A list opened under the input, such as the completions for a command.
    pub menu: &'a [String],
    /// Where the caret belongs, as a row within `prompt` and a column.
    pub caret: (u16, u16),
    /// The style of the row that says arriving rows were left out above.
    pub overflow_style: &'a str,
}

/// The region repainted in place at the bottom of the screen.
///
/// Rows are supplied in display order, top first: the activity line, then the
/// prompt, then the status lines. The renderer owns no content; it turns rows
/// into the bytes that put them on the terminal and leaves the cursor where the
/// caller says the caret belongs.
#[derive(Clone, Debug)]
pub struct Inline {
    cols: u16,
    /// Tallest the region may grow.
    ///
    /// A region taller than the screen cannot be repainted in place: writing it
    /// scrolls the terminal, which moves the rows the renderer believes it owns
    /// and leaves a copy of the status block behind. Capping the region means
    /// every frame it draws is one it can also erase.
    max_rows: u16,
    /// Where the cursor was left inside the region, counted from its top.
    cursor_row: u16,
    /// The column the cursor was left at.
    cursor_col: u16,
    /// Whether each frame is wrapped in a synchronized update.
    synchronized: bool,
    /// Whether the region has been drawn at least once.
    drawn: bool,
    /// Rows of the region as the terminal last received them.
    ///
    /// Kept so a frame can rewrite only the rows that changed. A streamed answer
    /// adds a few characters per delta and touches one row, while redrawing the
    /// whole region per delta costs every visible row each time, which is what
    /// made a long response write hundreds of times the size of the answer.
    shown: Vec<String>,
    /// Visible width of each row of the region as last written.
    ///
    /// Kept apart from `shown`, which a repaint request clears while the rows
    /// are still on screen: a later width change still needs to know how the
    /// terminal rewrapped them.
    shown_widths: Vec<usize>,
    /// Rows of the region that were settled into the flow when last drawn.
    shown_settled: usize,
    /// Rows the region takes below the cursor since the width changed, until the next
    /// frame.
    below: Option<usize>,
}

impl Inline {
    /// Builds a renderer for a terminal `cols` columns wide.
    #[must_use]
    pub const fn new(cols: u16) -> Self {
        Self {
            cols,
            max_rows: u16::MAX,
            cursor_row: 0,
            cursor_col: 0,
            synchronized: true,
            drawn: false,
            shown: Vec::new(),
            shown_widths: Vec::new(),
            shown_settled: 0,
            below: None,
        }
    }

    /// Turns the synchronized-update marks around each frame on or off.
    pub const fn set_synchronized(&mut self, on: bool) {
        self.synchronized = on;
    }

    /// Changes the width.
    ///
    /// A terminal that reflows its lines rewraps the region when it narrows,
    /// so a row wider than the new width now takes more than one screen row
    /// and the region's top is further up than the row count says. The cursor
    /// row is moved to where the rewrapped region puts it, and the next frame
    /// walks up to the region's top, erases it and paints it whole.
    pub fn set_width(&mut self, cols: u16) {
        let cols = cols.max(1);
        if cols == self.cols {
            return;
        }
        if self.drawn {
            let wide = usize::from(cols);
            let above = self
                .shown_widths
                .iter()
                .take(usize::from(self.cursor_row))
                .map(|width| width.div_ceil(wide).max(1))
                .sum::<usize>()
                // A row whose width is no longer known still takes one row.
                .saturating_add(
                    usize::from(self.cursor_row).saturating_sub(self.shown_widths.len()),
                );
            let reflowed = above.saturating_add(
                usize::from(self.cursor_col)
                    .checked_div(wide)
                    .unwrap_or_default(),
            );
            self.below = Some(self.rows_below(wide));
            self.cursor_row = u16::try_from(reflowed).unwrap_or(u16::MAX);
            self.cursor_col = self.cursor_col.checked_rem(cols).unwrap_or_default();
            self.shown.clear();
            self.shown_widths.clear();
            self.shown_settled = 0;
        }
        self.cols = cols;
    }

    /// The rows the region takes below the cursor in a terminal this wide.
    fn rows_below(&self, wide: usize) -> usize {
        self.shown_widths
            .iter()
            .skip(usize::from(self.cursor_row).saturating_add(1))
            .map(|width| width.div_ceil(wide).max(1))
            .sum()
    }

    /// Finds the region again after a change of the size, from the row of the window the
    /// cursor is on, where a terminal tells it for nothing.
    ///
    /// The console of newer Windows terminals pushes rows out at the top when they no
    /// longer fit and leaves the cursor where it was, which is then in the middle of the
    /// list under the prompt. That is seen from the rows below it: they would not fit.
    pub fn find_again(&mut self, cursor: u16, height: u16) {
        if !self.drawn {
            return;
        }
        let below = self.below.take();
        let below = below.unwrap_or_else(|| self.rows_below(usize::from(self.cols.max(1))));
        let moved = usize::from(cursor)
            .saturating_add(1)
            .saturating_add(below)
            .saturating_sub(usize::from(height));
        let moved = u16::try_from(moved).unwrap_or(u16::MAX);
        self.cursor_row = self.cursor_row.saturating_add(moved);
    }

    /// Changes how many rows the region may occupy.
    ///
    /// A terminal that reports its height should be told to the renderer, so a
    /// region that would fill the screen is trimmed rather than scrolled. A
    /// limit of zero would leave nothing drawable, so it is raised to one.
    pub fn set_max_rows(&mut self, rows: u16) {
        let limit = rows.max(1);
        if limit == self.max_rows {
            return;
        }
        self.max_rows = limit;
        // The rows that were drawn are no longer the rows this renderer would
        // draw, so the next frame must repaint rather than diff against a
        // region of a different size. The region is still on screen, though, so
        // where it is stays known: the next frame walks up to its top and
        // erases it before painting, rather than leaving it above the new one.
        self.shown.clear();
        self.shown_settled = 0;
    }

    /// Forgets what was drawn, so the next frame repaints every row: used when
    /// the colours change and no row on screen may keep the old ones.
    pub fn invalidate(&mut self) {
        self.shown.clear();
        self.shown_settled = 0;
    }

    /// Returns the width.
    #[must_use]
    pub const fn width(&self) -> u16 {
        self.cols
    }

    /// Returns whether the region has been drawn.
    #[must_use]
    pub const fn is_drawn(&self) -> bool {
        self.drawn
    }

    /// Renders one frame.
    ///
    /// `settled` holds lines that are finished and are printed once above the
    /// region, in order. `arriving` is text still being produced, `footer` is
    /// the status rows, `prompt` is the line being typed, and `menu` is a list
    /// opened under the input such as the completions for a command. `caret` is
    /// the column the cursor belongs at within the prompt row.
    ///
    /// The order is deliberate and is what a reader expects:
    ///
    /// ```text
    ///   an answer still arriving
    ///   the activity line
    ///   the status rows
    ///   the line being typed
    ///   a list opened under it
    /// ```
    ///
    /// The answer grows upward from directly under the question it answers, so
    /// the status and the input never move while text arrives. A list opened by
    /// typing sits under the line being typed, where a reader looks for it and
    /// where it does not push the answer around.
    ///
    /// Returns the bytes to write. Nothing here reads the terminal, so the same
    /// inputs always produce the same bytes.
    pub fn frame(&mut self, frame: &Frame<'_>) -> Vec<u8> {
        // After a resume nothing on screen can be trusted, so repaint it all.
        if crate::modes::take_redraw() {
            self.invalidate();
        }
        let body = self.render(frame, false);
        self.wrap(body)
    }

    /// Renders one frame, or nothing when it would change nothing on screen.
    ///
    /// Like [`Inline::frame`], except that an unchanged frame whose caret is
    /// already where the last frame left it returns no bytes at all.
    pub fn frame_if_changed(&mut self, frame: &Frame<'_>) -> Vec<u8> {
        // After a resume nothing on screen can be trusted, so repaint it all.
        if crate::modes::take_redraw() {
            self.invalidate();
        }
        let body = self.render(frame, true);
        self.wrap(body)
    }

    /// Puts a frame's bytes inside one synchronized update, when enabled.
    fn wrap(&self, body: String) -> Vec<u8> {
        if body.is_empty() || !self.synchronized {
            return body.into_bytes();
        }
        let mut out = String::with_capacity(
            body.len()
                .saturating_add(BEGIN_SYNC.len())
                .saturating_add(END_SYNC.len()),
        );
        out.push_str(BEGIN_SYNC);
        out.push_str(&body);
        out.push_str(END_SYNC);
        out.into_bytes()
    }

    /// Builds the bytes of one frame; `skip_unchanged` drops a caret move that
    /// would leave the caret where it already is.
    fn render(&mut self, frame: &Frame<'_>, skip_unchanged: bool) -> String {
        let Frame {
            settled,
            arriving,
            activity,
            footer,
            prompt,
            menu,
            caret,
            overflow_style,
        } = *frame;
        // The input row is always present, even when nothing is being typed.
        // Without it the caret has no home of its own and falls back onto the
        // status row, which is what made the two overlap until streaming
        // happened to supply a prompt row.
        let prompt: &[String] = if prompt.is_empty() {
            &[String::new()]
        } else {
            prompt
        };

        // A pasted draft may be taller than the terminal. Window its logical
        // rows around the caret before reserving room for menus and streaming
        // text, so every rendered row can still be repainted and erased.
        let prompt_room = usize::from(self.max_rows)
            .saturating_sub(usize::from(activity.is_some()))
            .saturating_sub(footer.len())
            .max(1);
        let within = usize::from(caret.0).min(prompt.len().saturating_sub(1));
        let prompt_offset = within.saturating_sub(prompt_room.saturating_sub(1));
        let prompt_end = prompt_offset.saturating_add(prompt_room).min(prompt.len());
        let prompt = &prompt[prompt_offset..prompt_end];
        let caret = (
            u16::try_from(within.saturating_sub(prompt_offset)).unwrap_or(u16::MAX),
            caret.1,
        );

        let capacity = usize::from(activity.is_some())
            .saturating_add(footer.len())
            .saturating_add(prompt.len())
            .saturating_add(arriving.len())
            .saturating_add(menu.len());
        let mut rows: Vec<String> = Vec::with_capacity(capacity);

        // The rows still arriving sit directly above the status block, so the
        // transcript reads in the order it happened: what was asked, then what
        // came back, with the line being typed pinned underneath both.
        //
        // Putting them below the input instead made the input rise as an answer
        // grew, because the region is anchored at the bottom of the screen:
        // every extra row of answer moved the status and the input upward. And
        // it put the answer after the prompt rather than after the question it
        // was answering.
        //
        // Menus share the height budget with the input and status. Callers
        // window their choices to keep the highlight visible; this final cap
        // prevents an oversized menu from scrolling its own anchor away.
        let reserved = usize::from(activity.is_some())
            .saturating_add(footer.len())
            .saturating_add(prompt.len());
        let menu_room = usize::from(self.max_rows).saturating_sub(reserved);
        let menu = &menu[..menu.len().min(menu_room)];
        let room = menu_room.saturating_sub(menu.len());
        if arriving.len() > room && room > 0 {
            // The newest rows are shown under one row that counts the rest.
            let shown = room.saturating_sub(1);
            let hidden = arriving.len().saturating_sub(shown);
            let reset = if overflow_style.is_empty() {
                ""
            } else {
                crate::engine::Style::RESET
            };
            rows.push(self.clip(&format!(
                "{overflow_style}... {hidden} more lines above (ctrl-o shows everything){reset}"
            )));
            let tail = arriving.get(arriving.len().saturating_sub(shown)..);
            rows.extend(tail.unwrap_or_default().iter().map(|row| self.clip(row)));
        } else if arriving.len() <= room {
            rows.extend(arriving.iter().map(|row| self.clip(row)));
        }

        if let Some(activity) = activity {
            rows.push(self.clip(activity));
        }
        // The status rows sit above the input, which is where a reader looks
        // for them and where they do not move as an answer arrives.
        rows.extend(footer.iter().map(|row| self.clip(row)));
        let prompt_start = rows.len();
        rows.extend(prompt.iter().map(|row| self.clip(row)));
        // A list opened by typing goes under the line being typed, which is
        // where a reader looks for it and where it does not disturb the answer.
        rows.extend(menu.iter().map(|row| self.clip(row)));
        // A tab moves the cursor by the terminal's own stops, so a row holding
        // one no longer occupies the columns it was measured at.
        debug_assert!(
            rows.iter().all(|row| !row.contains('\t')),
            "a live row holds a tab"
        );
        // A row wider than the terminal or holding a line break takes more
        // than one screen row, and every move back to the region's top would
        // then land short of it.
        #[cfg(debug_assertions)]
        for (index, row) in rows.iter().enumerate() {
            let width = str_width(row);
            let cols = self.cols;
            debug_assert!(
                width <= usize::from(cols) && !row.contains(['\n', '\r']),
                "live row {index} is {width} columns wide or holds a line break at {cols} columns: {row:?}"
            );
        }
        let live_rows = u16::try_from(rows.len()).unwrap_or(u16::MAX).max(1);

        // Where the caret sits, as an offset from the top of the region. The
        // input row always exists by this point, so the caret is always placed
        // inside it and never on a row that belongs to something else.
        let within = caret
            .0
            .min(u16::try_from(prompt.len()).unwrap_or(1).saturating_sub(1));
        let caret_row = u16::try_from(prompt_start)
            .unwrap_or(0)
            .saturating_add(within);
        let caret_row = caret_row.min(live_rows.saturating_sub(1));

        // A frame that changes nothing still has to leave the cursor where the
        // caller wants it, but it does not have to rewrite the region. Only the
        // caret move is emitted in that case, which is what makes an idle
        // interface free to keep up to date.
        let unchanged = self.drawn
            && self.shown == rows
            && self.shown_settled == settled.len()
            && settled.is_empty();
        if unchanged {
            if skip_unchanged && caret_row == self.cursor_row && caret.1 == self.cursor_col {
                return String::new();
            }
            let mut out = String::new();
            out.push_str(HIDE_CURSOR);
            // Move directly between input rows. Walking past the region and
            // back can be clamped at the screen's bottom and lose a row.
            if caret_row < self.cursor_row {
                up(&mut out, self.cursor_row.saturating_sub(caret_row));
            } else {
                down(&mut out, caret_row.saturating_sub(self.cursor_row));
            }
            out.push('\r');
            column(&mut out, caret.1);
            out.push_str(SHOW_CURSOR);
            self.cursor_row = caret_row;
            self.cursor_col = caret.1;
            return out;
        }

        // The region only grows at the bottom while text streams in and the
        // input row is fixed, so the rows above the change keep their identity.
        // Rewriting only from the first row that differs is what keeps a delta's
        // cost proportional to what it changed rather than to the whole region.
        // A partial repaint is only sound while the region has not moved. A
        // frame that prints settled lines above the region scrolls it, so the
        // rows that look unchanged by index are no longer where they were.
        // Those frames repaint the region whole.
        let scrolled = !settled.is_empty();
        let first_changed = if self.drawn && self.shown_settled == settled.len() && !scrolled {
            self.shown
                .iter()
                .zip(rows.iter())
                .position(|(was, now)| was != now)
                .unwrap_or_else(|| self.shown.len().min(rows.len()))
        } else {
            0
        };

        let mut out = String::new();
        out.push_str(HIDE_CURSOR);
        out.push('\r');

        if self.drawn {
            // Back to the top of the region that is on screen, so a write can
            // begin from a known row. A frame that repaints everything clears
            // the region first, because it may be shorter than what is there.
            up(&mut out, self.cursor_row);
            if first_changed == 0 {
                out.push_str(ERASE_BELOW);
            }
        }

        // A settled line is written whole: the terminal wraps a long one, so
        // copying it from scrollback gives the line as it was written.
        for line in settled {
            out.push_str(line);
            out.push_str("\r\n");
        }

        // The region starts where the settled lines ended. Writing it may
        // scroll, which is what keeps the newest row against the input.
        //
        // Rows before the change were left in place, so the cursor steps down
        // to the first row that has to be written rather than rewriting them.
        // Without this step the write lands at the region's top and overwrites
        // the rows it was meant to leave alone.
        //
        // A first change past the rows on screen is a row the region gains. A
        // cursor move stops at the screen's bottom, so that row is reached with
        // a newline, which scrolls instead of landing on the last row shown.
        if first_changed > 0 {
            let on_screen = first_changed.min(self.shown.len().saturating_sub(1));
            down(&mut out, u16::try_from(on_screen).unwrap_or(u16::MAX));
            for _ in on_screen..first_changed {
                out.push_str("\r\n");
            }
        }

        for (index, row) in rows.iter().enumerate().skip(first_changed) {
            if index > first_changed {
                out.push_str("\r\n");
            }
            out.push_str(row);
            // A row is padded rather than left short, so the caret column below
            // is reachable when the row itself is empty.
            if str_width(row) < usize::from(self.cols) {
                out.push_str("\u{1b}[K");
                out.push_str(RESET);
            } else {
                out.push_str(RESET);
            }
        }

        // Rows that were shown but are gone have to be removed, or a shrinking
        // region leaves its tail on the screen. The region is always the
        // bottom-most thing drawn, so everything below the last row written is
        // stale and is erased in one sequence. Walking down row by row would
        // write a newline at the bottom of the screen, which scrolls, pushing
        // the rows just written off the top.
        if self.drawn && self.shown.len() > rows.len().max(first_changed) {
            out.push_str(ERASE_BELOW);
        }

        // The walk back includes the first erased row when a menu disappeared
        // and every remaining row stayed unchanged: in that case no row was
        // written, and the cursor is just below the shortened region.
        let last_written = rows.len().saturating_sub(1).max(first_changed);
        let from_bottom = last_written.saturating_sub(usize::from(caret_row));
        up(&mut out, u16::try_from(from_bottom).unwrap_or(u16::MAX));
        column(&mut out, caret.1);
        out.push_str(SHOW_CURSOR);

        self.shown_widths = rows.iter().map(|row| str_width(row)).collect();
        self.below = None;
        self.shown = rows;
        self.shown_settled = settled.len();
        self.cursor_row = caret_row;
        self.cursor_col = caret.1;
        self.drawn = true;
        out
    }

    /// Clears the region, for a clean exit.
    ///
    /// Returns the bytes that remove what the session drew, leaving the cursor
    /// where the region began so the shell that started the session continues
    /// underneath it.
    pub fn clear(&mut self) -> Vec<u8> {
        if !self.drawn {
            return Vec::new();
        }
        let mut out = String::new();
        out.push_str(HIDE_CURSOR);
        out.push('\r');
        up(&mut out, self.cursor_row);
        out.push_str(ERASE_BELOW);
        out.push_str(SHOW_CURSOR);
        self.drawn = false;
        self.cursor_row = 0;
        self.cursor_col = 0;
        self.shown.clear();
        self.shown_widths.clear();
        self.shown_settled = 0;
        self.wrap(out)
    }

    /// Cuts a row to the terminal width.
    fn clip(&self, line: &str) -> String {
        let (prefix, _) = truncate_to_width(line, usize::from(self.cols));
        prefix.to_owned()
    }
}

/// Appends a move of `rows` rows towards the top of the screen.
///
/// A move of zero is left out, because the sequence for it is noise and the
/// terminal may treat it as one row rather than none.
fn up(out: &mut String, rows: u16) {
    if rows > 0 {
        let _ = write!(out, "\u{1b}[{rows}A");
    }
}

/// Appends a move of `rows` rows towards the bottom of the screen.
fn down(out: &mut String, rows: u16) {
    if rows > 0 {
        let _ = write!(out, "\u{1b}[{rows}B");
    }
}

/// Appends a move to a zero-based column of the current row.
fn column(out: &mut String, col: u16) {
    let _ = write!(out, "\u{1b}[{}G", col.saturating_add(1));
}

/// Writes frames to standard output, one system call per write on Unix.
///
/// The standard library's handle is line buffered and would split a frame at
/// every line break, so a frame passed to `write_all` would reach the terminal
/// in pieces.
///
/// On Windows the standard library writes to a console as UTF-16, so the
/// console code page never changes what Rune's own output shows.
#[derive(Clone, Copy, Debug, Default)]
pub struct TerminalOutput;

impl std::io::Write for TerminalOutput {
    #[cfg(unix)]
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        // Whoever puts the terminal back for good holds this lock from then on.
        let _turn = std::io::stdout().lock();
        rustix::io::write(rustix::stdio::stdout(), buf).map_err(std::io::Error::from)
    }

    #[cfg(not(unix))]
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut out = std::io::stdout().lock();
        out.write_all(buf)?;
        out.flush()?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tall_drafts_window_around_the_caret_and_clear_after_shrinking() {
        let mut inline = Inline::new(20);
        inline.set_max_rows(5);
        let mut grid = crate::Grid::new(20, 6).expect("grid");
        let prompt: Vec<String> = (0..20).map(|i| format!("  line-{i:02}")).collect();
        let footer = vec!["status".to_owned()];
        grid.feed(&inline.frame(&Frame {
            settled: &[],
            arriving: &["streaming answer".to_owned()],
            activity: Some("working"),
            footer: &footer,
            prompt: &prompt,
            menu: &["choice".to_owned()],
            caret: (19, 9),
            overflow_style: "",
        }))
        .expect("feed");
        assert_eq!(inline.shown.len(), 5);
        assert_eq!(grid.row_text(grid.cursor().row), "  line-19");
        for row in [19, 0, 10, 19] {
            let bytes = frame_with_menu(&mut inline, &footer, &prompt, &[], (row, 9));
            grid.feed(&bytes).expect("feed");
            assert_eq!(grid.row_text(grid.cursor().row), format!("  line-{row:02}"));
            assert_eq!(grid.cursor().col, 9);
            assert_eq!(grid.text().matches("status").count(), 1, "{}", grid.text());
            assert!(inline.shown.len() <= 5);
        }
        grid.feed(&frame_with_menu(
            &mut inline,
            &footer,
            &["> ".to_owned()],
            &[],
            (0, 2),
        ))
        .expect("feed");
        assert!(!grid.text().contains("line-"), "{}", grid.text());
        assert_eq!(grid.row_text(grid.cursor().row), ">");
    }

    #[test]
    fn moving_between_unchanged_draft_rows_at_screen_bottom_keeps_the_caret_exact() {
        let mut inline = Inline::new(20);
        inline.set_max_rows(5);
        let mut grid = crate::Grid::new(20, 6).expect("grid");
        grid.feed(b"\r\n\r\n\r\n\r\n\r\n").expect("bottom");
        let prompt = vec![
            "> first".to_owned(),
            "  second".to_owned(),
            "  third".to_owned(),
        ];
        let footer = vec!["status".to_owned()];
        grid.feed(&frame_with_menu(&mut inline, &footer, &prompt, &[], (2, 7)))
            .expect("feed");
        for row in [0, 2, 1, 2, 0] {
            let bytes = frame_with_menu(&mut inline, &footer, &prompt, &[], (row, 2));
            grid.feed(&bytes).expect("feed");
            assert_eq!(grid.row_text(grid.cursor().row), prompt[usize::from(row)]);
            assert_eq!(grid.cursor().col, 2);
        }
    }

    #[test]
    fn a_draft_row_added_at_screen_bottom_scrolls_rather_than_overwriting() {
        let mut inline = Inline::new(20);
        let mut grid = crate::Grid::new(20, 6).expect("grid");
        grid.feed(b"\r\n\r\n\r\n\r\n\r\n").expect("bottom");
        let footer = vec!["status".to_owned()];
        let first = rows(&["> first"]);
        grid.feed(&frame_with_menu(&mut inline, &footer, &first, &[], (0, 7)))
            .expect("feed");
        let grown = rows(&["> first", "  "]);
        grid.feed(&frame_with_menu(&mut inline, &footer, &grown, &[], (1, 2)))
            .expect("feed");
        let caret = grid.cursor();
        assert_eq!((caret.row, caret.col), (5, 2), "{}", grid.text());
        assert_eq!(grid.row_text(4), "> first", "{}", grid.text());
        assert_eq!(grid.row_text(3), "status", "{}", grid.text());
        let typed = rows(&["> first", "  second"]);
        grid.feed(&frame_with_menu(&mut inline, &footer, &typed, &[], (1, 8)))
            .expect("feed");
        assert_eq!(grid.row_text(4), "> first", "{}", grid.text());
        assert_eq!(grid.row_text(5), "  second", "{}", grid.text());
    }

    /// Every control sequence in a byte string, in order.
    ///
    /// Lets a test assert on the moves a frame makes without matching the text.
    fn escapes(bytes: &[u8]) -> Vec<String> {
        let text = String::from_utf8_lossy(bytes).into_owned();
        let mut out = Vec::new();
        let mut chars = text.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch != '\u{1b}' {
                continue;
            }
            let mut seq = String::from("\u{1b}");
            if chars.peek() == Some(&'[') {
                seq.push(chars.next().unwrap_or(' '));
                for ch in chars.by_ref() {
                    seq.push(ch);
                    if ch.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            out.push(seq);
        }
        out
    }

    /// One frame with no list under the input, which is what most tests mean.
    fn frame(
        inline: &mut Inline,
        settled: &[String],
        activity: Option<&str>,
        footer: &[String],
        prompt: &[String],
        arriving: &[String],
        caret: (u16, u16),
    ) -> Vec<u8> {
        inline.frame(&Frame {
            settled,
            arriving,
            activity,
            footer,
            prompt,
            menu: &[],
            caret,
            overflow_style: "",
        })
    }

    /// One frame with a list under the input.
    fn frame_with_menu(
        inline: &mut Inline,
        footer: &[String],
        prompt: &[String],
        menu: &[String],
        caret: (u16, u16),
    ) -> Vec<u8> {
        inline.frame(&Frame {
            settled: &[],
            arriving: &[],
            activity: None,
            footer,
            prompt,
            menu,
            caret,
            overflow_style: "",
        })
    }

    fn rows(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn a_settled_line_is_printed_once_and_kept_in_the_flow() {
        let mut inline = Inline::new(40);
        let bytes = frame(
            &mut inline,
            &rows(&["first line"]),
            None,
            &rows(&["status"]),
            &rows(&["> "]),
            &[],
            (0, 2),
        );
        let text = String::from_utf8(bytes).expect("utf8");
        // The line is written in the flow, on its own row, not positioned
        // absolutely, so the terminal scrolls it into its own scrollback.
        assert!(text.contains("first line\r\n"), "{text:?}");
        assert!(text.contains("> "), "{text:?}");
        assert!(text.contains("status"), "{text:?}");
    }

    #[test]
    fn a_long_settled_line_is_written_whole_and_wraps_in_the_terminal() {
        let mut inline = Inline::new(10);
        let long = format!("{}END", "x".repeat(14));
        let bytes = frame(
            &mut inline,
            &rows(&[long.as_str()]),
            None,
            &rows(&["status"]),
            &rows(&["> "]),
            &[],
            (0, 2),
        );
        let text = String::from_utf8(bytes).expect("utf8");
        assert!(text.contains(&format!("{long}\r\n")), "{text:?}");
        let mut grid = crate::Grid::new(10, 6).expect("grid");
        grid.feed(text.as_bytes()).expect("replay");
        assert_eq!(grid.row_text(0), "xxxxxxxxxx");
        assert_eq!(grid.row_text(1), "xxxxEND");
        assert_eq!(grid.row_text(2), "status");
    }

    #[test]
    fn the_cursor_is_hidden_while_a_frame_is_written_and_shown_after() {
        // A cursor visible mid-frame would be seen jumping between rows.
        let mut inline = Inline::new(40);
        let bytes = frame(
            &mut inline,
            &[],
            None,
            &rows(&["s"]),
            &rows(&["> "]),
            &[],
            (0, 2),
        );
        let text = String::from_utf8(bytes).expect("utf8");
        let hide = text.find(HIDE_CURSOR).expect("hidden");
        let show = text.find(SHOW_CURSOR).expect("shown");
        assert!(hide < show, "{text:?}");
        assert_eq!(text.matches(SHOW_CURSOR).count(), 1, "{text:?}");
    }

    #[test]
    fn the_second_frame_clears_the_region_before_writing_it() {
        // Without the clear, a row that shrinks leaves the tail of the row it
        // replaced, which is what makes an interface look like it is smearing.
        let mut inline = Inline::new(40);
        let _ = frame(
            &mut inline,
            &[],
            None,
            &rows(&["a long status line"]),
            &rows(&["> "]),
            &[],
            (0, 2),
        );
        let bytes = frame(
            &mut inline,
            &[],
            None,
            &rows(&["short"]),
            &rows(&["> "]),
            &[],
            (0, 2),
        );
        let seq = escapes(&bytes);
        let erase = seq.iter().position(|s| s == ERASE_BELOW);
        assert!(erase.is_some(), "the region was not cleared: {seq:?}");
        // The clear happens before any text of the new frame.
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert!(
            text.find(ERASE_BELOW).unwrap() < text.find("short").unwrap(),
            "{text:?}"
        );
    }

    #[test]
    fn the_move_back_to_the_region_counts_the_rows_that_were_drawn() {
        // The region had three rows, so the next frame must walk back up three
        // from wherever the caret was left inside it. The first row changes, so
        // the frame repaints rather than only placing the caret.
        let mut inline = Inline::new(40);
        let _ = frame(
            &mut inline,
            &[],
            Some("working"),
            &rows(&["s"]),
            &rows(&["> "]),
            &[],
            (0, 0),
        );
        let bytes = frame(
            &mut inline,
            &[],
            Some("still working"),
            &rows(&["s"]),
            &rows(&["> "]),
            &[],
            (0, 0),
        );
        let seq = escapes(&bytes);
        assert!(
            seq.iter()
                .any(|s| s == "\u{1b}[0A" || s == "\u{1b}[1A" || s == "\u{1b}[2A"),
            "no move back to the region: {seq:?}"
        );
    }

    #[test]
    fn the_caret_has_a_row_of_its_own_below_the_status_rows() {
        // With no prompt row the caret fell back to the last row of the region,
        // which is a status row, so the two overlapped until something supplied
        // a prompt. The input row is now always present, which pushes the caret
        // onto a row of its own below the status.
        let mut inline = Inline::new(40);
        let bytes = frame(
            &mut inline,
            &[],
            None,
            &rows(&["status one", "status two"]),
            &[],
            &[],
            (0, 0),
        );
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert!(text.contains("status one"), "{text:?}");
        assert!(text.contains("status two"), "{text:?}");

        // Two status rows and the input row, so the write ends three rows below
        // where it started and the caret needs no move back: it is already on
        // the input row.
        let written = text.matches("\r\n").count();
        assert_eq!(written, 2, "the input row was not drawn: {text:?}");
        let seq = escapes(&bytes);
        assert!(
            !seq.iter().any(|s| s.ends_with('A')),
            "the caret was walked back onto a status row: {seq:?}"
        );
    }

    #[test]
    fn the_caret_stays_on_the_input_row_while_an_answer_arrives() {
        // The arriving text sits above the status block, so the input never
        // moves as the answer grows. The caret is placed on that row, which is
        // the last row of the region.
        let mut inline = Inline::new(40);
        let bytes = frame(
            &mut inline,
            &[],
            None,
            &rows(&["status"]),
            &rows(&["> hi"]),
            &rows(&["an answer"]),
            (0, 2),
        );
        let text = String::from_utf8_lossy(&bytes).into_owned();
        // The transcript reads in the order it happened: the answer above, the
        // status, then the line being typed underneath both.
        let answer = text.find("an answer").expect("the answer");
        let status = text.find("status").expect("the status");
        let input = text.find("> hi").expect("the input row");
        assert!(answer < status, "the answer was drawn below the status");
        assert!(status < input, "the input is not at the bottom");

        // The caret is on the input row, which is below the answer, so it is
        // reached by walking back up from the bottom of the region.
        let mut grid = crate::engine::Grid::new(40, 10).expect("grid");
        grid.feed(&bytes).expect("feed");
        let screen = grid.text();
        assert_eq!(
            Some(grid.cursor().row as usize),
            screen
                .lines()
                .collect::<Vec<&str>>()
                .iter()
                .rposition(|line| !line.trim().is_empty()),
            "the caret is not on the input row:\n{screen}"
        );
    }

    #[test]
    fn the_caret_is_placed_where_the_caller_asked_within_the_prompt() {
        let mut inline = Inline::new(40);
        let bytes = frame(
            &mut inline,
            &[],
            None,
            &rows(&["s"]),
            &rows(&["> hello"]),
            &[],
            (0, 7),
        );
        let seq = escapes(&bytes);
        // A one-based column, so seven columns in is column eight.
        assert!(seq.iter().any(|s| s == "\u{1b}[8G"), "{seq:?}");
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "a live row holds a tab")]
    fn debug_check_rejects_a_tab() {
        let mut inline = Inline::new(20);
        let footer = rows(&["status"]);
        let prompt = rows(&["a\tb"]);
        let _ = inline.frame(&Frame {
            footer: &footer,
            prompt: &prompt,
            ..Frame::default()
        });
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "holds a line break at 20 columns")]
    fn debug_check_rejects_a_row_with_a_line_break() {
        let mut inline = Inline::new(20);
        let footer = rows(&["status"]);
        let prompt = rows(&["a\nb"]);
        let _ = inline.frame(&Frame {
            footer: &footer,
            prompt: &prompt,
            ..Frame::default()
        });
    }

    #[test]
    fn a_width_change_repaints_the_region_whole() {
        let mut inline = Inline::new(80);
        let footer = rows(&["status"]);
        let prompt = rows(&["> "]);
        let answer = rows(&["one", "two"]);
        let _ = frame(&mut inline, &[], None, &footer, &prompt, &answer, (0, 2));
        inline.set_width(60);
        let bytes = frame(&mut inline, &[], None, &footer, &prompt, &answer, (0, 2));
        let text = String::from_utf8(bytes.clone()).expect("utf-8");
        assert!(text.contains(ERASE_BELOW), "{text:?}");
        for row in ["one", "two", "status", "> "] {
            assert!(text.contains(row), "{row} was not repainted: {text:?}");
        }
        let mut grid = crate::engine::Grid::new(60, 10).expect("grid");
        grid.feed(&bytes).expect("feed");
        assert_eq!(grid.row_text(3), ">");
    }

    #[test]
    fn shrinking_counts_reflowed_rows_when_walking_up() {
        // Five rows sit above the caret's row and one of them is 70 columns
        // wide. At 40 columns a reflowing terminal shows that one as two rows,
        // so the region's top is six rows up, not five.
        let mut inline = Inline::new(80);
        let footer = rows(&["status"]);
        let prompt = rows(&["> "]);
        let wide = "x".repeat(70);
        let answer = rows(&[wide.as_str(), "a", "b", "c"]);
        let _ = frame(&mut inline, &[], None, &footer, &prompt, &answer, (0, 2));
        inline.set_width(40);
        let bytes = frame(&mut inline, &[], None, &footer, &prompt, &answer, (0, 2));
        let seq = escapes(&bytes);
        let walk = seq
            .iter()
            .position(|s| s == "\u{1b}[6A")
            .unwrap_or_else(|| panic!("no walk over the reflowed rows: {seq:?}"));
        assert_eq!(
            seq.get(walk.saturating_add(1)).map(String::as_str),
            Some(ERASE_BELOW),
            "{seq:?}"
        );
    }

    /// A list was open under the prompt when the window got narrower, and a part of it
    /// stayed above the new one for good.
    #[test]
    fn a_cursor_the_console_left_too_low_is_found_again() {
        let walks = |cursor: u16, height: u16| {
            let mut inline = Inline::new(80);
            let footer = rows(&["status"]);
            let prompt = rows(&["> /"]);
            let wide = "x".repeat(70);
            let menu = rows(&[wide.as_str(), "a", wide.as_str(), "b"]);
            let _ = frame_with_menu(&mut inline, &footer, &prompt, &menu, (0, 3));
            inline.set_width(40);
            inline.set_max_rows(height - 2);
            inline.find_again(cursor, height);
            let bytes = frame_with_menu(&mut inline, &footer, &prompt, &[], (0, 3));
            let seq = escapes(&bytes);
            seq.into_iter().find(|step| step.ends_with('A'))
        };
        // Six rows are below the cursor now, so in ten rows it stands on the fourth at
        // most. On the eighth it is four too low.
        assert_eq!(walks(3, 10).as_deref(), Some("\u{1b}[1A"));
        assert_eq!(walks(7, 10).as_deref(), Some("\u{1b}[5A"));
        // Where the rows below it fit, it is where it should be.
        assert_eq!(walks(7, 30).as_deref(), Some("\u{1b}[1A"));
    }

    #[test]
    fn growing_walks_up_the_rows_that_were_drawn() {
        // No row was wider than the old width, so nothing reflowed.
        let mut inline = Inline::new(40);
        let footer = rows(&["status"]);
        let prompt = rows(&["> "]);
        let answer = rows(&["one", "two"]);
        let _ = frame(&mut inline, &[], None, &footer, &prompt, &answer, (0, 2));
        inline.set_width(100);
        let seq = escapes(&frame(
            &mut inline,
            &[],
            None,
            &footer,
            &prompt,
            &answer,
            (0, 2),
        ));
        assert!(seq.iter().any(|s| s == "\u{1b}[3A"), "{seq:?}");
        assert!(seq.iter().any(|s| s == ERASE_BELOW), "{seq:?}");
    }

    #[test]
    fn a_long_row_is_cut_to_the_terminal_width() {
        // A row that wrapped would push the region down and break the count the
        // next frame relies on.
        let mut inline = Inline::new(10);
        let long = "x".repeat(50);
        let bytes = frame(
            &mut inline,
            &[],
            None,
            &rows(&[long.as_str()]),
            &rows(&["> "]),
            &[],
            (0, 2),
        );
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert!(!text.contains(&"x".repeat(11)), "{text:?}");
    }

    #[test]
    fn a_frame_with_no_settled_lines_still_draws_the_region() {
        let mut inline = Inline::new(30);
        let bytes = frame(
            &mut inline,
            &[],
            None,
            &rows(&["status"]),
            &rows(&["> "]),
            &[],
            (0, 2),
        );
        assert!(!bytes.is_empty());
        assert!(String::from_utf8_lossy(&bytes).contains("status"));
    }

    #[test]
    fn an_activity_row_sits_above_the_prompt() {
        let mut inline = Inline::new(40);
        let bytes = frame(
            &mut inline,
            &[],
            Some("running a command"),
            &rows(&["s"]),
            &rows(&["> "]),
            &[],
            (0, 0),
        );
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let activity = text.find("running a command").expect("activity");
        let prompt = text.find("> ").expect("prompt");
        assert!(activity < prompt, "{text:?}");
    }

    #[test]
    fn the_first_frame_erases_nothing() {
        // The screen holds whatever the shell that started the session left.
        // Clearing from an unknown position would erase the user's own prompt.
        let mut inline = Inline::new(40);
        let bytes = frame(
            &mut inline,
            &[],
            None,
            &rows(&["s"]),
            &rows(&["> "]),
            &[],
            (0, 2),
        );
        let seq = escapes(&bytes);
        assert!(!seq.iter().any(|s| s == ERASE_BELOW), "{seq:?}");
    }

    #[test]
    fn a_frame_that_changes_one_row_writes_only_that_row() {
        // The whole point of tracking what was shown: a streamed answer appends
        // characters to its last row, and rewriting the entire region per delta
        // cost hundreds of times the size of the answer.
        //
        // What is rewritten is the row that grew plus the rows under it, which
        // is a constant number. The rest of the answer, however long it has
        // become, is left alone.
        let mut inline = Inline::new(40);
        let footer = rows(&["status"]);
        let mut answer = rows(&["one", "two", "three", "four"]);
        let _ = frame(
            &mut inline,
            &[],
            None,
            &footer,
            &rows(&["> "]),
            &answer,
            (0, 2),
        );

        let last = answer.len().saturating_sub(1);
        answer[last] = "four and more".to_owned();
        let bytes = frame(
            &mut inline,
            &[],
            None,
            &footer,
            &rows(&["> "]),
            &answer,
            (0, 2),
        );
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert!(
            text.contains("and more"),
            "the row was not redrawn: {text:?}"
        );
        // Every answer row above the one that grew is untouched.
        for earlier in ["one", "two", "three"] {
            assert!(
                !text.contains(earlier),
                "an answer row above the change was rewritten: {text:?}"
            );
        }
    }

    #[test]
    fn a_long_answer_costs_the_same_per_delta_however_long_it_grows() {
        // The cost of a delta must not grow with the answer. Before this was
        // tracked, every delta re-wrapped and rewrote the whole region, which is
        // quadratic in the length of the response.
        let footer = rows(&["status"]);
        let mut costs = Vec::new();
        for length in [4_usize, 40] {
            let mut inline = Inline::new(40);
            let mut answer: Vec<String> = (0..length).map(|i| format!("row {i}")).collect();
            let _ = frame(
                &mut inline,
                &[],
                None,
                &footer,
                &rows(&["> "]),
                &answer,
                (0, 2),
            );
            let last = answer.len().saturating_sub(1);
            answer[last] = format!("row {last} plus");
            costs.push(
                frame(
                    &mut inline,
                    &[],
                    None,
                    &footer,
                    &rows(&["> "]),
                    &answer,
                    (0, 2),
                )
                .len(),
            );
        }
        // A delta costs the row that grew plus the rows under it, so the cost is
        // bounded by a constant. Before this was tracked, every delta rewrote
        // the whole region, which is quadratic in the length of the response.
        let growth = costs[1].saturating_sub(costs[0]);
        assert!(growth < 32, "a delta grows with the answer: {costs:?}");
        assert!(
            costs[1] < 200,
            "a delta on a long answer is not bounded: {costs:?}"
        );
    }

    #[test]
    fn a_new_row_pushes_the_status_and_input_down_without_redrawing_them() {
        // A row added above the status moves everything under it down by one, so
        // the frame steps down before writing rather than rewriting the rows it
        // moved over.
        let mut inline = Inline::new(40);
        let footer = rows(&["status"]);
        let first = frame(
            &mut inline,
            &[],
            None,
            &footer,
            &rows(&["> "]),
            &rows(&["first"]),
            (0, 2),
        );
        let second = frame(
            &mut inline,
            &[],
            None,
            &footer,
            &rows(&["> "]),
            &rows(&["first", "second"]),
            (0, 2),
        );

        let mut grid = crate::engine::Grid::new(40, 10).expect("grid");
        grid.feed(&first).expect("feed");
        grid.feed(&second).expect("feed");
        let screen = grid.text();
        // The reader sees the answer, then the status, then the input beneath.
        let answer = screen.find("second").expect("the answer row");
        let status = screen.find("status").expect("the status row");
        let input = screen.find('>').expect("the input row");
        assert!(answer < status, "the answer is below the status:\n{screen}");
        assert!(status < input, "the input is not at the bottom:\n{screen}");
    }

    #[test]
    fn an_identical_frame_writes_only_a_caret_move() {
        let mut inline = Inline::new(40);
        let footer = rows(&["status"]);
        let _ = frame(
            &mut inline,
            &[],
            None,
            &footer,
            &rows(&["> "]),
            &rows(&["x"]),
            (0, 2),
        );
        let bytes = frame(
            &mut inline,
            &[],
            None,
            &footer,
            &rows(&["> "]),
            &rows(&["x"]),
            (0, 2),
        );
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert!(
            !text.contains("status"),
            "the region was rewritten: {text:?}"
        );
        assert!(
            text.contains("\u{1b}[3G"),
            "the caret did not move: {text:?}"
        );
    }

    #[test]
    fn a_frame_with_settled_lines_paints_the_region_whole() {
        // Printing a settled line above the region scrolls it, so the rows that
        // look unchanged by index have moved. Skipping them left stale rows on
        // the screen, which is what a partial repaint must never do across a
        // scroll.
        let mut inline = Inline::new(40);
        let footer = rows(&["status"]);
        let _ = frame(
            &mut inline,
            &[],
            None,
            &footer,
            &rows(&["> "]),
            &rows(&["body"]),
            (0, 2),
        );
        let bytes = frame(
            &mut inline,
            &rows(&["a finished line"]),
            None,
            &footer,
            &rows(&["> "]),
            &rows(&["body"]),
            (0, 2),
        );
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert!(text.contains("a finished line"), "{text:?}");
        assert!(
            text.contains("status"),
            "the region was not repainted after scrolling: {text:?}"
        );
    }

    #[test]
    fn a_shrinking_region_clears_the_rows_it_lost() {
        // Asserted against the screen rather than the escapes: the point is that
        // the gone rows are not left behind, not which sequence erased them.
        let mut inline = Inline::new(40);
        let footer = rows(&["status"]);
        let first = frame(
            &mut inline,
            &[],
            None,
            &footer,
            &rows(&["> "]),
            &rows(&["one", "two", "three"]),
            (0, 2),
        );
        let mut grid = crate::engine::Grid::new(40, 10).expect("grid");
        grid.feed(&first).expect("feed");
        assert!(grid.text().contains("three"), "{}", grid.text());

        let second = frame(
            &mut inline,
            &[],
            None,
            &footer,
            &rows(&["> "]),
            &rows(&["one"]),
            (0, 2),
        );
        grid.feed(&second).expect("feed");
        let screen = grid.text();
        assert!(screen.contains("one"), "{screen}");
        assert!(
            !screen.contains("three"),
            "a row that is gone was left on the screen:\n{screen}"
        );
    }

    #[test]
    fn a_partial_repaint_reproduces_the_same_screen_as_a_full_one() {
        // The rendered result must not depend on how it was reached. This is the
        // property the byte-saving depends on, so it is asserted directly.
        let footer = rows(&["status line"]);

        let mut diffed = Inline::new(40);
        let mut replay = crate::engine::Grid::new(40, 8).expect("grid");
        // The first frame is captured once and fed, because the renderer keeps
        // what it drew: asking it for the same frame twice returns only a caret
        // move on the second call.
        let first = frame(
            &mut diffed,
            &[],
            None,
            &footer,
            &rows(&["> "]),
            &rows(&["a"]),
            (0, 2),
        );
        replay.feed(&first).expect("feed");
        let step = frame(
            &mut diffed,
            &[],
            None,
            &footer,
            &rows(&["> "]),
            &rows(&["a", "b", "c"]),
            (0, 2),
        );
        replay.feed(&step).expect("feed");

        let mut fresh = Inline::new(40);
        let whole = frame(
            &mut fresh,
            &[],
            None,
            &footer,
            &rows(&["> "]),
            &rows(&["a", "b", "c"]),
            (0, 2),
        );
        let mut expected = crate::engine::Grid::new(40, 8).expect("grid");
        expected.feed(&whole).expect("feed");

        assert_eq!(
            replay.text(),
            expected.text(),
            "the incremental screen differs from the one-pass screen"
        );
    }

    #[test]
    fn the_cursor_lands_on_the_input_row_and_stays_there() {
        // The cursor belongs on the row being typed, which is below the status
        // rows. A frame that changes nothing still has to leave it there: moving
        // to the top of the region instead puts it on a status row, which is
        // what makes the cursor jump upward on a key that does not edit the
        // line.
        let mut inline = Inline::new(40);
        let draw = |inline: &mut Inline| {
            frame(
                inline,
                &[],
                None,
                &rows(&["hint", "status"]),
                &rows(&["> "]),
                &[],
                (0, 2),
            )
        };
        let first = draw(&mut inline);
        let mut grid = crate::engine::Grid::new(40, 10).expect("grid");
        grid.feed(&first).expect("feed");
        let after_first = grid.cursor();

        // A second identical frame takes the path that only moves the cursor.
        let second = draw(&mut inline);
        grid.feed(&second).expect("feed");
        assert_eq!(
            grid.cursor(),
            after_first,
            "the cursor moved on a frame that changed nothing:\n{}",
            grid.text()
        );
        // And it is on the input row, which is the last row with content.
        let screen = grid.text();
        let lines: Vec<&str> = screen.lines().collect();
        let input_row = lines
            .iter()
            .rposition(|line| !line.trim().is_empty())
            .unwrap_or(0) as u16;
        assert_eq!(
            grid.cursor().row,
            input_row,
            "the cursor is not on the input row:\n{screen}"
        );
        assert!(
            lines[input_row as usize].starts_with('>'),
            "the input row is missing:\n{screen}"
        );
    }

    #[test]
    fn a_menu_is_drawn_under_the_input_and_moves_nothing_above_it() {
        // A list opened by typing belongs under the line being typed, which is
        // where a reader looks for it. Drawing it above the input put two rows
        // between the command and the list it described.
        let mut inline = Inline::new(40);
        let mut grid = crate::engine::Grid::new(40, 20).expect("grid");

        // An answer arriving, with no list open.
        let without = inline.frame(&Frame {
            settled: &[],
            arriving: &rows(&["an answer"]),
            activity: None,
            footer: &rows(&["status"]),
            prompt: &rows(&["> /mod"]),
            menu: &[],
            caret: (0, 6),
            overflow_style: "",
        });
        grid.feed(&without).expect("feed");
        let before = grid.text();

        // The same, with the completions open.
        let with = inline.frame(&Frame {
            settled: &[],
            arriving: &rows(&["an answer"]),
            activity: None,
            footer: &rows(&["status"]),
            prompt: &rows(&["> /mod"]),
            menu: &rows(&["  /model", "  /models"]),
            caret: (0, 6),
            overflow_style: "",
        });
        grid.feed(&with).expect("feed");
        let after = grid.text();

        // The answer and the status are where they were: opening a list under
        // the input must not shift what is above it.
        assert_eq!(
            before.find("an answer"),
            after.find("an answer"),
            "the answer moved:\n{after}"
        );
        assert_eq!(
            before.find("status"),
            after.find("status"),
            "the status moved:\n{after}"
        );

        // The order a reader sees: the answer, the status, the line being typed,
        // then the list under it.
        let answer = after.find("an answer").expect("the answer");
        let status = after.find("status").expect("the status");
        let prompt = after.find("> /mod").expect("the input row");
        let menu = after.find("/model").expect("the menu");
        assert!(answer < status, "the status is above the answer:\n{after}");
        assert!(
            status < prompt,
            "the input is not under the status:\n{after}"
        );
        assert!(prompt < menu, "the menu is not under the input:\n{after}");
    }

    #[test]
    fn a_menu_does_not_move_the_line_being_typed() {
        // The input is what a reader is looking at while a list is open, so it
        // stays where it is when the list appears and disappears.
        let mut inline = Inline::new(40);
        let mut grid = crate::engine::Grid::new(40, 20).expect("grid");
        // The first frame of this renderer is the one that draws the region; a
        // second identical frame would only move the caret.
        let plain = inline.frame(&Frame {
            settled: &[],
            arriving: &[],
            activity: None,
            footer: &rows(&["status"]),
            prompt: &rows(&["> "]),
            menu: &[],
            caret: (0, 2),
            overflow_style: "",
        });
        grid.feed(&plain).expect("feed");
        assert!(grid.text().contains('>'), "{}", grid.text());

        let opened = frame_with_menu(
            &mut inline,
            &rows(&["status"]),
            &rows(&["> "]),
            &rows(&["  /model", "  /models"]),
            (0, 2),
        );
        grid.feed(&opened).expect("feed");
        // The caret is on the input row, which is the row carrying the marker,
        // not on the first row of the list that opened under it.
        let screen = grid.text();
        let lines: Vec<&str> = screen.lines().collect();
        let marker = lines
            .iter()
            .position(|line| line.starts_with('>'))
            .unwrap_or_else(|| panic!("no input row in:\n{screen}"));
        assert_eq!(
            grid.cursor().row as usize,
            marker,
            "the caret is not on the input row:\n{screen}"
        );
    }

    #[test]
    fn clearing_removes_the_region_and_stops_the_next_frame_erasing() {
        let mut inline = Inline::new(40);
        let _ = frame(
            &mut inline,
            &[],
            None,
            &rows(&["s"]),
            &rows(&["> "]),
            &[],
            (0, 2),
        );
        let cleared = inline.clear();
        assert!(String::from_utf8_lossy(&cleared).contains(ERASE_BELOW));
        assert!(!inline.is_drawn());
        // Nothing left to clear, so a second clear writes nothing.
        assert!(inline.clear().is_empty());
    }

    /// Feeds frames into a grid the size of a real terminal and returns the
    /// screen, which is what a reader would see.
    fn screen_of(rows_high: u16, cols: u16, frames: &[Vec<u8>]) -> String {
        let mut grid = crate::engine::Grid::new(cols, rows_high).expect("grid");
        for frame in frames {
            grid.feed(frame).expect("feed");
        }
        grid.text()
    }

    #[test]
    fn a_region_taller_than_the_terminal_does_not_leave_a_stale_copy_behind() {
        // A live region that fills the screen scrolls the terminal as it is
        // written, which moves the rows the renderer believes it owns. Tracking
        // the cursor by row offset then lands on rows belonging to the previous
        // frame, so the status block is drawn twice and the output is written
        // over in the middle.
        const HEIGHT: u16 = 10;
        let footer = rows(&["status", "prompt"]);
        let answer = rows(&[
            "one", "two", "three", "four", "five", "six", "seven", "eight",
        ]);

        let mut inline = Inline::new(40);
        // The session tells the renderer how tall the terminal is, which is what
        // lets it keep the region inside the screen.
        inline.set_max_rows(HEIGHT.saturating_sub(1));
        let frames = vec![
            frame(
                &mut inline,
                &[],
                None,
                &footer,
                &rows(&["> "]),
                &answer[..4],
                (0, 2),
            ),
            frame(
                &mut inline,
                &[],
                None,
                &footer,
                &rows(&["> "]),
                &answer[..6],
                (0, 2),
            ),
            frame(
                &mut inline,
                &[],
                None,
                &footer,
                &rows(&["> "]),
                &answer,
                (0, 2),
            ),
        ];
        let screen = screen_of(HEIGHT, 40, &frames);

        assert_eq!(
            screen.matches("status").count(),
            1,
            "the status block was drawn more than once:\n{screen}"
        );
        // The newest rows are the ones kept, because that is where a reader is
        // looking while text arrives.
        for line in ["five", "six", "seven", "eight"] {
            assert!(
                screen.contains(line),
                "row {line:?} is missing from the screen:\n{screen}"
            );
        }
    }

    #[test]
    fn moving_the_caret_on_the_bottom_row_keeps_it_on_the_input_row() {
        // At the bottom of the screen a downward move is clamped, so a caret
        // move that goes down and back up leaves the cursor one row too high,
        // and the next edit is written over the status row.
        const HEIGHT: u16 = 10;
        let mut inline = Inline::new(40);
        inline.set_max_rows(HEIGHT.saturating_sub(1));
        let mut grid = crate::engine::Grid::new(40, HEIGHT).expect("grid");
        let footer = rows(&["status"]);
        let history: Vec<String> = (0..12).map(|i| format!("line {i}")).collect();

        // Enough settled lines to push the region against the bottom.
        let first = frame(
            &mut inline,
            &history,
            None,
            &footer,
            &rows(&["> abc"]),
            &[],
            (0, 5),
        );
        grid.feed(&first).expect("feed");
        // The idle redraw that follows, as the session draws between keys.
        let idle = frame(
            &mut inline,
            &[],
            None,
            &footer,
            &rows(&["> abc"]),
            &[],
            (0, 5),
        );
        grid.feed(&idle).expect("feed");
        let bottom = HEIGHT.saturating_sub(1);
        assert_eq!(grid.cursor().row, bottom, "{}", grid.text());

        // Left: nothing on screen changes, only the caret column.
        let left = frame(
            &mut inline,
            &[],
            None,
            &footer,
            &rows(&["> abc"]),
            &[],
            (0, 4),
        );
        grid.feed(&left).expect("feed");
        assert_eq!(
            grid.cursor().row,
            bottom,
            "the caret left the input row:\n{}",
            grid.text()
        );
        assert_eq!(grid.cursor().col, 4);

        // Typing at the caret rewrites the input row, and only the input row.
        let typed = frame(
            &mut inline,
            &[],
            None,
            &footer,
            &rows(&["> abXc"]),
            &[],
            (0, 5),
        );
        grid.feed(&typed).expect("feed");
        let screen = grid.text();
        let lines: Vec<&str> = screen.lines().collect();
        assert_eq!(
            lines[usize::from(bottom)].trim_end(),
            "> abXc",
            "the edit did not land on the input row:\n{screen}"
        );
        assert_eq!(
            lines[usize::from(bottom.saturating_sub(1))].trim_end(),
            "status",
            "the status row was written over:\n{screen}"
        );
        assert_eq!(grid.cursor().row, bottom, "{screen}");
    }

    #[test]
    fn a_height_change_erases_the_region_before_drawing_it_again() {
        // The region is still on screen when the height changes. A frame drawn
        // from the caret down as if nothing were there leaves a whole copy of
        // the region above the new one.
        let mut inline = Inline::new(40);
        inline.set_max_rows(19);
        let mut grid = crate::engine::Grid::new(40, 20).expect("grid");
        let footer = rows(&["status"]);
        let answer = rows(&["one", "two", "three", "four"]);

        let first = frame(
            &mut inline,
            &[],
            None,
            &footer,
            &rows(&["> "]),
            &answer,
            (0, 2),
        );
        grid.feed(&first).expect("feed");

        inline.set_max_rows(14);
        let second = frame(
            &mut inline,
            &[],
            None,
            &footer,
            &rows(&["> "]),
            &answer,
            (0, 2),
        );
        grid.feed(&second).expect("feed");

        let screen = grid.text();
        assert_eq!(
            screen.matches("status").count(),
            1,
            "a stale copy of the region was left on screen:\n{screen}"
        );
        assert_eq!(screen.matches("one").count(), 1, "{screen}");
        let lines: Vec<&str> = screen.lines().collect();
        assert!(
            lines[usize::from(grid.cursor().row)].starts_with('>'),
            "the caret is not on the input row:\n{screen}"
        );
    }

    #[test]
    fn a_region_is_kept_inside_the_terminal_it_is_drawn_in() {
        // Whatever the caller passes, the region never exceeds the height the
        // renderer was told, because a taller one cannot be repainted in place.
        let mut inline = Inline::new(40);
        inline.set_max_rows(4);
        let many: Vec<String> = (0..40).map(|i| format!("row {i}")).collect();
        let bytes = frame(
            &mut inline,
            &[],
            None,
            &rows(&["s"]),
            &rows(&["> "]),
            &many,
            (0, 2),
        );
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let drawn = text.matches("\r\n").count().saturating_add(1);
        assert!(drawn <= 4, "the region drew {drawn} rows:\n{text}");
    }

    #[test]
    fn menus_share_the_height_limit_with_the_prompt_and_arriving_text() {
        for menu_rows in [4, 20] {
            let mut inline = Inline::new(32);
            inline.set_max_rows(7);
            let mut grid = crate::engine::Grid::new(32, 8).expect("grid");
            let footer = rows(&["hints", "status"]);
            let prompt = rows(&["> "]);
            let menu: Vec<String> = (0..menu_rows).map(|i| format!("choice {i}")).collect();
            let bytes = inline.frame(&Frame {
                arriving: &rows(&["arriving one", "arriving two"]),
                footer: &footer,
                prompt: &prompt,
                menu: &menu,
                caret: (0, 2),
                ..Frame::default()
            });
            let drawn = String::from_utf8_lossy(&bytes)
                .matches("\r\n")
                .count()
                .saturating_add(1);
            assert!(drawn <= 7, "the region drew {drawn} rows");
            grid.feed(&bytes).expect("feed");
            assert!(grid.text().contains("status"), "{}", grid.text());
            assert_eq!(grid.cursor().row, 2, "{}", grid.text());

            grid.feed(&frame_with_menu(&mut inline, &footer, &prompt, &[], (0, 2)))
                .expect("close menu");
            assert_eq!(grid.cursor().row, 2, "{}", grid.text());
            grid.feed(&frame_with_menu(&mut inline, &footer, &prompt, &[], (0, 2)))
                .expect("idle redraw");
            let screen = grid.text();
            assert!(!screen.contains("choice"), "{screen}");
            assert_eq!(screen.matches("status").count(), 1, "{screen}");
        }
    }

    #[test]
    fn arriving_rows_that_do_not_fit_are_marked_above() {
        let mut inline = Inline::new(80);
        inline.set_max_rows(10);
        let mut grid = crate::engine::Grid::new(80, 12).expect("grid");
        let arriving: Vec<String> = (1..=30).map(|i| format!("line {i}")).collect();
        let footer = rows(&["hints", "status"]);
        let prompt = rows(&["> "]);
        let bytes = inline.frame(&Frame {
            arriving: &arriving,
            footer: &footer,
            prompt: &prompt,
            caret: (0, 2),
            ..Frame::default()
        });
        grid.feed(&bytes).expect("feed");
        assert_eq!(
            grid.row_text(0),
            "... 24 more lines above (ctrl-o shows everything)"
        );
        assert_eq!(grid.row_text(1), "line 25");
        assert_eq!(grid.row_text(6), "line 30");
        assert_eq!(grid.row_text(7), "hints");
        assert_eq!(grid.row_text(9), ">");

        // With a style, the marker row is drawn in it and reset after.
        let styled = String::from_utf8_lossy(&inline.frame(&Frame {
            arriving: &arriving,
            footer: &footer,
            prompt: &prompt,
            caret: (0, 2),
            overflow_style: "\u{1b}[2m",
            ..Frame::default()
        }))
        .into_owned();
        assert!(
            styled.contains("\u{1b}[2m... 24 more lines above (ctrl-o shows everything)\u{1b}[0m"),
            "{styled:?}"
        );

        // Room for one row shows only the marker.
        let mut tight = Inline::new(80);
        tight.set_max_rows(4);
        let mut grid = crate::engine::Grid::new(80, 6).expect("grid");
        grid.feed(&tight.frame(&Frame {
            arriving: &arriving,
            footer: &footer,
            prompt: &prompt,
            caret: (0, 2),
            ..Frame::default()
        }))
        .expect("feed");
        assert_eq!(
            grid.row_text(0),
            "... 30 more lines above (ctrl-o shows everything)"
        );
        assert_eq!(grid.row_text(1), "hints");
    }

    #[test]
    fn a_shrinking_region_never_scrolls_the_screen() {
        // Erasing rows that are gone must not write a newline past the region's
        // last row: at the bottom of the screen that scrolls, which pushes the
        // rows just written off the top and leaves the region untracked.
        let mut inline = Inline::new(40);
        // The same height the session would report for an eight-row terminal.
        inline.set_max_rows(7);
        let tall: Vec<String> = (0..10).map(|i| format!("row {i}")).collect();
        let first = frame(
            &mut inline,
            &[],
            None,
            &rows(&["s"]),
            &rows(&["> "]),
            &tall,
            (0, 2),
        );
        let mut grid = crate::engine::Grid::new(40, 8).expect("grid");
        grid.feed(&first).expect("feed");
        let before = grid.text();
        assert!(
            before.contains('>'),
            "the prompt is not on screen:\n{before}"
        );

        let second = frame(
            &mut inline,
            &[],
            None,
            &rows(&["s"]),
            &rows(&["> "]),
            &tall[..2],
            (0, 2),
        );
        grid.feed(&second).expect("feed");
        // The prompt is below the region's rows and must still be on screen.
        assert!(
            grid.text().contains('>'),
            "erasing the region's tail scrolled the prompt off:\nbefore:\n{before}\nafter:\n{}",
            grid.text()
        );
    }

    /// Asserts a frame is one synchronized update: one begin mark first and
    /// one end mark last.
    fn assert_wrapped(bytes: &[u8], what: &str) {
        let text = String::from_utf8_lossy(bytes);
        assert!(text.starts_with(BEGIN_SYNC), "{what}: {text:?}");
        assert!(text.ends_with(END_SYNC), "{what}: {text:?}");
        assert_eq!(text.matches(BEGIN_SYNC).count(), 1, "{what}: {text:?}");
        assert_eq!(text.matches(END_SYNC).count(), 1, "{what}: {text:?}");
    }

    #[test]
    fn every_frame_and_clear_are_wrapped_in_synchronized_output() {
        let mut inline = Inline::new(40);
        let footer = rows(&["status"]);
        let prompt = rows(&["> "]);
        let first = frame(
            &mut inline,
            &[],
            None,
            &footer,
            &prompt,
            &rows(&["a"]),
            (0, 2),
        );
        assert_wrapped(&first, "first frame");
        let partial = frame(
            &mut inline,
            &[],
            None,
            &footer,
            &prompt,
            &rows(&["a", "b"]),
            (0, 2),
        );
        assert!(!String::from_utf8_lossy(&partial).contains(ERASE_BELOW));
        assert_wrapped(&partial, "partial repaint");
        let caret = frame(
            &mut inline,
            &[],
            None,
            &footer,
            &prompt,
            &rows(&["a", "b"]),
            (0, 2),
        );
        assert!(!String::from_utf8_lossy(&caret).contains("status"));
        assert_wrapped(&caret, "caret-only frame");
        let full = frame(
            &mut inline,
            &rows(&["settled"]),
            None,
            &footer,
            &prompt,
            &rows(&["a", "b"]),
            (0, 2),
        );
        assert!(String::from_utf8_lossy(&full).contains(ERASE_BELOW));
        assert_wrapped(&full, "full repaint");
        let cleared = inline.clear();
        assert_wrapped(&cleared, "clear");
        assert!(inline.clear().is_empty());
    }

    #[test]
    fn synchronized_output_can_be_turned_off() {
        let mut inline = Inline::new(40);
        inline.set_synchronized(false);
        let footer = rows(&["status"]);
        let prompt = rows(&["> "]);
        let mut written = frame(
            &mut inline,
            &rows(&["settled"]),
            None,
            &footer,
            &prompt,
            &[],
            (0, 2),
        );
        written.extend(frame(&mut inline, &[], None, &footer, &prompt, &[], (0, 2)));
        written.extend(inline.clear());
        let text = String::from_utf8_lossy(&written);
        assert!(text.contains("status"), "{text:?}");
        assert!(!text.contains("?2026"), "{text:?}");
    }

    #[test]
    fn a_paced_frame_that_changes_nothing_writes_nothing() {
        let mut inline = Inline::new(40);
        let footer = rows(&["status"]);
        let draw = |inline: &mut Inline, caret: (u16, u16)| {
            inline.frame_if_changed(&Frame {
                settled: &[],
                arriving: &[],
                activity: None,
                footer: &footer,
                prompt: &rows(&["> abc"]),
                menu: &[],
                caret,
                overflow_style: "",
            })
        };
        let first = draw(&mut inline, (0, 2));
        assert!(String::from_utf8_lossy(&first).contains("status"));
        assert_wrapped(&first, "first paced frame");
        assert!(draw(&mut inline, (0, 2)).is_empty());
        let moved = draw(&mut inline, (0, 4));
        let text = String::from_utf8_lossy(&moved).into_owned();
        assert!(!text.contains("status"), "{text:?}");
        assert!(escapes(&moved).iter().any(|s| s == "\u{1b}[5G"), "{text:?}");
        assert_wrapped(&moved, "caret move");
        assert!(draw(&mut inline, (0, 4)).is_empty());
        // The immediate path still places the caret for an unchanged frame.
        let immediate = frame(
            &mut inline,
            &[],
            None,
            &footer,
            &rows(&["> abc"]),
            &[],
            (0, 4),
        );
        assert!(String::from_utf8_lossy(&immediate).contains(SHOW_CURSOR));
    }
}

//! The full screen view of the transcript, of a subagent's work or of a long
//! text.

use std::fmt::Write as _;
use std::sync::Arc;

use rune_core::error::Result;
use rune_core::secrets::hidden_while_typed;
use rune_term::footer::{self, UiState};
use rune_term::theme::Slot;
use rune_term::transcript::{self, Display, Entry};

use super::calls::edit_hunks;
use super::saved::event_entries;
use super::text::styled;
use super::{SessionHost, lock_value};

/// Restores the main terminal even when rendering fails or unwinds.
pub(super) struct TranscriptScreen<'a>(pub(super) &'a SessionHost);

impl<'a> TranscriptScreen<'a> {
    /// Opens the alternate screen, over which nothing else draws meanwhile.
    pub(super) fn open(host: &'a SessionHost) -> Self {
        let _frame = host
            .screen
            .frame
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        host.screen
            .transcript_open
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let screen = Self(host);
        host.show(b"\x1b[?1049h\x1b[0m\x1b[2J\x1b[H\x1b[?25l");
        rune_term::modes::mark(|modes| modes.alternate_screen = true);
        screen
    }
}

impl Drop for TranscriptScreen<'_> {
    fn drop(&mut self) {
        {
            let _frame = self
                .0
                .screen
                .frame
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.0.show(b"\x1b[0m\x1b[?1049l\x1b[?25h");
            rune_term::modes::mark(|modes| modes.alternate_screen = false);
            self.0
                .screen
                .transcript_open
                .store(false, std::sync::atomic::Ordering::Relaxed);
        }
        self.0.release_withheld();
    }
}

/// What the viewer reads keys for.
enum ViewerMode {
    /// Scrolling, selecting and expanding.
    Browse,
    /// Typing a search query.
    Search(String),
}

/// The entries the viewer shows: the recorded conversation, the running
/// turn's events and the answer streaming now.
fn viewer_entries(host: &SessionHost) -> Vec<Entry> {
    let mut entries = lock_value(&host.transcript).clone();
    entries.extend(event_entries(host));
    let partial = host.partial_answer();
    if !partial.is_empty() {
        entries.push(Entry::assistant(partial));
    }
    entries
}

/// Changes when anything the viewer shows may have changed.
fn viewer_signature(host: &SessionHost) -> (usize, usize, usize) {
    (
        lock_value(&host.transcript).len(),
        host.events.lock().map_or(0, |events| events.len()),
        host.partial_answer().len(),
    )
}

/// The row saying output arrived below while the viewer is not following.
fn follow_row(new_rows: usize, following: bool) -> Option<String> {
    (!following && new_rows > 0).then(|| format!("{new_rows} new lines below, G to follow"))
}

/// The most bytes of a stored result the viewer reads for one entry.
const VIEWER_RESULT_BYTES: usize = 1024 * 1024;

/// The last retained result handle a tool text names: `result-` and 24
/// lowercase hex characters.
fn result_handle(text: &str) -> Option<rune_tools::result_store::Handle> {
    const DIGITS: usize = 24;
    let mut found = None;
    for (at, _) in text.match_indices("result-") {
        let start = at.saturating_add("result-".len());
        let digits = text.get(start..start.saturating_add(DIGITS));
        let bounded = |byte: Option<&u8>| byte.is_none_or(|byte| !byte.is_ascii_alphanumeric());
        let whole = bounded(
            at.checked_sub(1)
                .and_then(|before| text.as_bytes().get(before)),
        ) && bounded(text.as_bytes().get(start.saturating_add(DIGITS)));
        if whole
            && digits.is_some_and(|digits| {
                digits
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            })
            && let Ok(handle) =
                rune_tools::result_store::Handle::parse(&text[at..start.saturating_add(DIGITS)])
        {
            found = Some(handle);
        }
    }
    found
}

/// Up to [`VIEWER_RESULT_BYTES`] of a stored result, with a row naming how
/// much more the store holds. `None` when the store no longer has it.
fn stored_result(
    store: &rune_tools::result_store::Store,
    handle: &rune_tools::result_store::Handle,
) -> Option<String> {
    let (_, total, _) = store.describe(handle)?;
    let total = usize::try_from(total).unwrap_or(usize::MAX);
    let mut body = String::new();
    while body.len() < total.min(VIEWER_RESULT_BYTES) {
        let want = VIEWER_RESULT_BYTES
            .saturating_sub(body.len())
            .min(rune_tools::result_store::MAX_READ_BYTES);
        let read = store.read(handle, body.len(), want).ok()?;
        if read.text.is_empty() {
            break;
        }
        body.push_str(&read.text);
    }
    let more = total.saturating_sub(body.len());
    if more > 0 {
        if !body.ends_with('\n') {
            body.push('\n');
        }
        let _ = write!(body, "[{more} more bytes in {handle}]");
    }
    Some(body)
}

/// The diff an `edit_file` or `apply_patch` call entry stands for.
fn call_diff(
    text: &str,
    style: &rune_term::diff::DiffStyle,
    width: usize,
    ascii: bool,
) -> Option<Vec<String>> {
    use rune_term::diff::{DiffLine, Hunk, Op};
    let (name, arguments) = text.split_once(' ')?;
    let arguments: serde_json::Value = serde_json::from_str(arguments).ok()?;
    let render = |hunks: &[Hunk<'_>]| {
        (!hunks.is_empty()).then(|| rune_term::diff::render(hunks, style, None, width, ascii))
    };
    match name {
        "edit_file" => {
            let pairs = rune_tools::preview::edit_pairs(&arguments);
            if pairs
                .iter()
                .all(|(old, new)| old.is_empty() && new.is_empty())
            {
                return None;
            }
            render(&edit_hunks(&pairs, None))
        }
        "apply_patch" => {
            let input = arguments.get("input")?.as_str()?;
            let mut hunks = vec![Hunk { lines: Vec::new() }];
            for line in input.lines() {
                let (op, rest) = match line.split_at_checked(1) {
                    Some(("+", rest)) => (Op::Added, rest),
                    Some(("-", rest)) => (Op::Removed, rest),
                    Some((" ", rest)) => (Op::Context, rest),
                    _ => {
                        if hunks.last().is_some_and(|hunk| !hunk.lines.is_empty()) {
                            hunks.push(Hunk { lines: Vec::new() });
                        }
                        continue;
                    }
                };
                if let Some(hunk) = hunks.last_mut() {
                    hunk.lines.push(DiffLine {
                        op,
                        old: None,
                        new: None,
                        text: rest,
                    });
                }
            }
            hunks.retain(|hunk| !hunk.lines.is_empty());
            render(&hunks)
        }
        _ => None,
    }
}

/// What an expanded tool entry shows: its diff, its stored result, or the
/// recorded text.
fn tool_expansion(
    entry: &Entry,
    store: Option<&rune_tools::result_store::Store>,
    style: &rune_term::diff::DiffStyle,
    width: usize,
    ascii: bool,
) -> transcript::Expansion {
    if let Some(rows) = call_diff(&entry.text, style, width, ascii) {
        return transcript::Expansion::Rows(rows);
    }
    let Some(handle) = result_handle(&entry.text) else {
        return transcript::Expansion::Recorded;
    };
    match store.and_then(|store| stored_result(store, &handle)) {
        Some(body) => transcript::Expansion::Text(body),
        None => transcript::Expansion::Text(format!(
            "{}\n[full output no longer stored]",
            entry.text.trim_end()
        )),
    }
}

/// Supplies an expansion for every expanded tool entry that has none yet.
fn fill_expansions(
    details: &mut transcript::ToolDetails,
    store: Option<&rune_tools::result_store::Store>,
    style: &rune_term::diff::DiffStyle,
    width: usize,
    ascii: bool,
) {
    for index in details.pending() {
        let expansion = tool_expansion(&details.entries()[index], store, style, width, ascii);
        details.set_expansion(index, expansion);
    }
}

/// The whole transcript as plain text at 100 columns, everything expanded.
fn pager_text(
    entries: Vec<Entry>,
    store: Option<&rune_tools::result_store::Store>,
    ascii: bool,
) -> String {
    const WIDTH: usize = 100;
    let mut details = transcript::ToolDetails::new(entries);
    details.toggle_all();
    let style = rune_term::diff::DiffStyle::plain();
    fill_expansions(&mut details, store, &style, WIDTH, ascii);
    let rows = details
        .expanded_rows(Display {
            width: WIDTH,
            ascii,
            ..Display::default()
        })
        .rows;
    let mut text = String::new();
    for row in rows {
        text.push_str(transcript::sanitize(&row).trim_end());
        text.push('\n');
    }
    text
}

/// Shows the conversation on the alternate screen and keeps it current while
/// a turn streams. The reader's composer is never replaced, so its caret,
/// recall state and kill buffer survive intact.
pub(super) fn view_transcript(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
) -> Result<()> {
    host.hint_used(crate::hints::Hint::Transcript);
    view_with(reader, host, &ViewerSource::Session)
}

/// Opens a page laid out in two columns, at the heading `at` or at its top.
pub(super) fn view_page(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    text: String,
    at: Option<&'static str>,
) -> Result<()> {
    view_with(
        reader,
        host,
        &ViewerSource::Page(vec![Entry::page(text)], at),
    )
}

/// A row of a page: a heading, or a key or command and dim what it does.
fn page_row(row: String, heading: &str, dim: &str) -> String {
    /// From here on a row only goes on with what an earlier one says.
    const SECOND: usize = 12;
    let text = row.trim_start();
    let indent = row.len().saturating_sub(text.len());
    if text.is_empty() {
        return row;
    }
    if indent == 0 {
        return styled(heading, &row);
    }
    if indent >= SECOND {
        return styled(dim, &row);
    }
    match text.find("  ") {
        Some(gap) => {
            let (left, right) = row.split_at(indent.saturating_add(gap));
            format!("{left}{}", styled(dim, right))
        }
        None => row,
    }
}

/// Opens one subagent's transcript, read only, kept current while it works.
pub(super) fn view_agent(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    board: &crate::agent_board::Board,
    seq: u64,
) -> Result<()> {
    view_with(reader, host, &ViewerSource::Agent(board, seq))
}

/// What the viewer shows.
enum ViewerSource<'a> {
    /// The live session.
    Session,
    /// A page in two columns, opened at one of its headings.
    Page(Vec<Entry>, Option<&'static str>),
    /// One subagent's transcript, by its ordinal on the board.
    Agent(&'a crate::agent_board::Board, u64),
}

impl ViewerSource<'_> {
    /// Changes when anything the source shows may have changed.
    fn signature(&self, host: &SessionHost) -> (usize, usize, usize) {
        match self {
            Self::Session => viewer_signature(host),
            Self::Page(..) => (0, 0, 0),
            Self::Agent(board, seq) => board.version(*seq).map_or((0, 0, 0), |(version, state)| {
                (
                    usize::try_from(version).unwrap_or(usize::MAX),
                    usize::from(state.is_live()),
                    0,
                )
            }),
        }
    }

    /// The entries as they stand.
    fn entries(&self, host: &SessionHost) -> Vec<Entry> {
        match self {
            Self::Session => viewer_entries(host),
            Self::Page(entries, _) => entries.clone(),
            Self::Agent(board, seq) => board.transcript(*seq),
        }
    }
}

/// The viewer over the live session, a subagent, or fixed entries.
fn view_with(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    source: &ViewerSource<'_>,
) -> Result<()> {
    use rune_term::input::TranscriptAction;

    host.refresh_size();
    let mut size = (
        host.width(),
        host.screen
            .height
            .load(std::sync::atomic::Ordering::Relaxed),
    );
    let mut signature = source.signature(host);
    let live = !matches!(source, ViewerSource::Page(..));
    let mut details = match source {
        ViewerSource::Session => transcript::ToolDetails::new(viewer_entries(host))
            .with_cache(Arc::clone(&host.viewer_cache)),
        other => transcript::ToolDetails::new(other.entries(host)),
    };
    let style = host.diff_style();
    let display = |width: u16| Display {
        width: usize::from(width),
        ascii: host.ascii,
        ..Display::default()
    };
    let expand = |details: &mut transcript::ToolDetails, width: u16| {
        let store = lock_value(&host.results);
        fill_expansions(
            details,
            store.as_ref(),
            &style,
            usize::from(width),
            host.ascii,
        );
    };
    // The rows of a page have their colours put on here: what is searched is their text.
    let theme = host.theme();
    let heading = format!("\u{1b}[1m{}", theme.sgr(Slot::Heading, host.depth));
    let quiet = theme.sgr(Slot::Dim, host.depth);
    let painted = |rows: Vec<String>| -> Vec<String> {
        if live {
            return rows;
        }
        rows.into_iter()
            .map(|row| page_row(row, &heading, &quiet))
            .collect()
    };
    let mut built = details.rows(display(size.0));
    let first = match source {
        ViewerSource::Page(_, at) => {
            at.and_then(|at| built.rows.iter().position(|row| row.trim_end() == at))
        }
        _ => None,
    };
    let mut view = rune_term::screen::Transcript::new(painted(std::mem::take(&mut built.rows)));
    if let Some(first) = first.or(live.then_some(usize::MAX)) {
        view.jump(first, view.body(size.1.saturating_sub(1)));
    }
    let mut starts = built.starts;
    let mut mode = ViewerMode::Browse;
    let mut following = live;
    let mut new_rows = 0_usize;
    let mut notice: Option<String> = None;
    let mut surface = rune_term::frame::FrameSurface::new(size.0, size.1)?;
    let _screen = TranscriptScreen::open(host);
    // Rebuilds the rows, keeping the top row and the search unless `top` says
    // where the view goes.
    let rebuild =
        |view: &mut rune_term::screen::Transcript, rows: Vec<String>, top: usize, height: usize| {
            let query = view.query().map(str::to_owned);
            *view = rune_term::screen::Transcript::new(rows);
            if let Some(query) = query {
                view.search(&query, height);
            }
            view.jump(top, height);
        };

    let mut redraw = true;
    loop {
        host.refresh_size();
        let next_size = (
            host.width(),
            host.screen
                .height
                .load(std::sync::atomic::Ordering::Relaxed),
        );
        let resized = next_size != size;
        let next_signature = if live {
            source.signature(host)
        } else {
            signature
        };
        let grown = next_signature != signature;
        if resized || grown {
            size = next_size;
            if grown {
                signature = next_signature;
                details.replace(source.entries(host));
            }
            if resized {
                // Expansions drawn as rows were cut to the old width.
                details.forget_expansions();
                surface = rune_term::frame::FrameSurface::new(size.0, size.1)?;
                // Resizing can leave stale cells anywhere on the alternate screen.
                host.show(b"\x1b[2J");
            }
            expand(&mut details, size.0);
            let height = view.body(size.1.saturating_sub(1));
            let before = view.len();
            let built = details.rows(display(size.0));
            starts = built.starts;
            let top = if following { usize::MAX } else { view.top() };
            rebuild(&mut view, painted(built.rows), top, height);
            if !following {
                new_rows = new_rows.saturating_add(view.len().saturating_sub(before));
            }
            redraw = true;
        }
        let height = view.body(size.1.saturating_sub(1));
        if redraw {
            let mut lines = Vec::with_capacity(size.1.into());
            if let Some(header) = view.header() {
                lines.push(header);
            }
            lines.extend(view.visible(height).iter().cloned());
            lines.resize(usize::from(size.1.saturating_sub(1)), String::new());
            let below = view.len().saturating_sub(view.top().saturating_add(height));
            let dim = |text: &str| {
                let theme = host.theme();
                format!(
                    "{}{text}{}",
                    theme.sgr(Slot::Dim, host.depth),
                    rune_term::engine::Style::RESET
                )
            };
            let width = usize::from(size.0);
            let footer = match &mode {
                ViewerMode::Search(query) => {
                    format!("/{}", hidden_while_typed(query).as_deref().unwrap_or(query))
                }
                ViewerMode::Browse => notice
                    .clone()
                    .or_else(|| follow_row(new_rows.min(below), following).map(|row| dim(&row)))
                    .unwrap_or_else(|| dim(&footer::fitted_hints(UiState::Viewer, width))),
            };
            let target = rune_term::frame::compose(
                &rune_term::frame::Regions::new(&lines, &[footer]),
                size.0,
                size.1,
            )?;
            let painted = surface.commit(&target)?;
            host.show(&painted.bytes);
        }
        let typing = matches!(mode, ViewerMode::Search(_));
        let action = reader.poll_transcript(std::time::Duration::from_millis(50), typing);
        redraw = !matches!(action, Some(TranscriptAction::Ignored) | None);
        let Some(action) = action else {
            continue;
        };
        if redraw {
            notice = None;
        }
        if let ViewerMode::Search(query) = &mut mode {
            match action {
                TranscriptAction::Char(c) => query.push(c),
                TranscriptAction::Pasted => query.push_str(&reader.take_pasted()),
                TranscriptAction::Backspace => {
                    query.pop();
                }
                TranscriptAction::Enter => {
                    let query = std::mem::take(query);
                    mode = ViewerMode::Browse;
                    if !view
                        .search(&query, view.body(size.1.saturating_sub(1)))
                        .is_empty()
                    {
                        following = false;
                    }
                }
                TranscriptAction::Close => mode = ViewerMode::Browse,
                _ => {}
            }
            continue;
        }
        match action {
            TranscriptAction::Close => break,
            TranscriptAction::Up => {
                view.scroll_up(1);
                following = false;
            }
            TranscriptAction::Down => view.scroll_down(1, height),
            TranscriptAction::PageUp => {
                view.page_up(height);
                following = false;
            }
            TranscriptAction::PageDown => view.page_down(height),
            TranscriptAction::Top => {
                view.jump(0, height);
                following = false;
            }
            TranscriptAction::Bottom => {
                view.jump(usize::MAX, height);
                following = true;
                new_rows = 0;
            }
            TranscriptAction::Search => mode = ViewerMode::Search(String::new()),
            TranscriptAction::NextMatch | TranscriptAction::PreviousMatch => {
                if !view.matches().is_empty() {
                    if action == TranscriptAction::NextMatch {
                        view.next_match(height);
                    } else {
                        view.previous_match(height);
                    }
                    following = false;
                }
            }
            TranscriptAction::Pager => {
                let text = pager_text(
                    details.entries().to_vec(),
                    lock_value(&host.results).as_ref(),
                    host.ascii,
                );
                if let Err(error) = reader.page(&text) {
                    notice = Some(format!("could not open a pager: {error}"));
                }
                host.show(b"\x1b[0m\x1b[2J\x1b[H\x1b[?25l");
                surface = rune_term::frame::FrameSurface::new(size.0, size.1)?;
            }
            TranscriptAction::NextTool
            | TranscriptAction::PreviousTool
            | TranscriptAction::ToggleTool
            | TranscriptAction::Expand
            | TranscriptAction::ExpandAll => {
                match action {
                    TranscriptAction::NextTool => details.select(false),
                    TranscriptAction::PreviousTool => details.select(true),
                    TranscriptAction::ExpandAll => details.toggle_all(),
                    _ => {
                        if details.selected().is_none() {
                            details.select_from_row(view.top(), &starts);
                        }
                        details.toggle();
                    }
                }
                expand(&mut details, size.0);
                let built = details.rows(display(size.0));
                starts = built.starts;
                let top = if action == TranscriptAction::ExpandAll {
                    if following { usize::MAX } else { view.top() }
                } else {
                    following = false;
                    built.selected.unwrap_or(view.top())
                };
                rebuild(&mut view, painted(built.rows), top, height);
            }
            TranscriptAction::Char(_)
            | TranscriptAction::Backspace
            | TranscriptAction::Enter
            | TranscriptAction::Pasted
            | TranscriptAction::Ignored => {}
        }
    }
    Ok(())
}

/// The viewer's rows for entries nobody has expanded or selected yet.
#[cfg(test)]
pub(super) fn full_transcript_rows(entries: &[Entry], cols: u16, ascii: bool) -> Vec<String> {
    transcript::ToolDetails::new(entries.to_vec())
        .rows(Display {
            width: usize::from(cols),
            ascii,
            ..Display::default()
        })
        .rows
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use rune_agent::Host;
    use rune_agent::turn::Event;

    use super::*;
    use crate::session::saved::history_entries;
    use crate::session::screen::LiveSink;
    use crate::session::test_support::{SharedSink, test_host};

    #[test]
    fn transcript_ownership_suppresses_streaming_frames_and_restores_after_drop() {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let host = test_host();
        *host.screen.live_out.lock().expect("lock") =
            Some(Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes)))));
        host.screen
            .transcript_open
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let screen = TranscriptScreen(&host);
        host.emit(Event::TextDelta {
            delta: String::from("LIVE-ANSWER"),
        });
        assert!(
            bytes.lock().expect("lock").is_empty(),
            "stream painted over the viewer"
        );
        assert_eq!(host.partial_answer(), "LIVE-ANSWER");
        drop(screen);
        assert!(
            !host
                .screen
                .transcript_open
                .load(std::sync::atomic::Ordering::Relaxed)
        );
        assert!(String::from_utf8_lossy(&bytes.lock().expect("lock")).contains("\x1b[?1049l"));
        bytes.lock().expect("lock").clear();
        host.draw_stream_with("saved draft", 3);
        let written = String::from_utf8_lossy(&bytes.lock().expect("lock")).into_owned();
        assert!(written.contains("LIVE-ANSWER"), "{written:?}");
        assert!(written.contains("saved draft"), "{written:?}");
    }

    #[test]
    fn full_transcript_keeps_recorded_calls_replies_and_every_tool_row() {
        use rune_agent::history::Turn;
        use rune_core::id::ToolCallId;
        use rune_net::message::{ContentPart, Role};

        let mut content = String::new();
        for row in 1..=40 {
            writeln!(content, "TOOL-{row:02}").expect("tool row");
        }
        let turns = vec![
            Turn::user(1, "inspect"),
            Turn::assistant(
                2,
                vec![ContentPart::ToolCall {
                    id: ToolCallId::new("read").expect("tool id"),
                    name: String::from("read_file"),
                    arguments: String::from("{\"path\":\"fixture\"}"),
                }],
            ),
            Turn::new(
                3,
                Role::Tool,
                vec![ContentPart::ToolResult {
                    id: ToolCallId::new("read").expect("tool id"),
                    name: String::from("read_file"),
                    content,
                    is_error: false,
                }],
            ),
            Turn::assistant(
                4,
                vec![ContentPart::Text {
                    text: String::from("REPLY-END\x1b[2J"),
                }],
            ),
        ];
        let entries = history_entries(&turns);
        let rows = full_transcript_rows(&entries, 80, false);
        let rendered = rows.join("\n");
        assert!(rendered.starts_with("\u{258c} inspect"));
        assert!(rendered.contains("read_file {\"path\":\"fixture\"}"));
        for row in 1..=40 {
            assert!(
                rendered.contains(&format!("TOOL-{row:02}")),
                "missing row {row}"
            );
        }
        assert!(rendered.ends_with("REPLY-END"));
        assert!(!rendered.contains("more line(s)"));
        assert!(!rendered.contains("\x1b[2J"));
        let mut view = rune_term::screen::Transcript::new(rows);
        assert!(view.visible(8).iter().any(|row| row.contains("inspect")));
        view.page_down(8);
        assert!(view.visible(8).iter().any(|row| row.contains("TOOL-10")));
        view.jump(usize::MAX, 8);
        assert!(view.visible(8).iter().any(|row| row.contains("REPLY-END")));
    }

    #[test]
    fn rows_committed_while_the_viewer_is_open_reach_scrollback_after() {
        let host = test_host();
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let out: LiveSink = Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes))));
        *host.screen.live_out.lock().expect("output lock") = Some(out);
        let written = || {
            String::from_utf8_lossy(&std::mem::take(&mut *bytes.lock().expect("bytes")))
                .into_owned()
        };
        let screen = TranscriptScreen(&host);
        host.screen
            .transcript_open
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = written();
        host.commit_lines(&["SEALED-WHILE-VIEWING".to_owned()]);
        assert!(!written().contains("SEALED-WHILE-VIEWING"));
        drop(screen);
        assert!(written().contains("SEALED-WHILE-VIEWING"));
        assert!(lock_value(&host.screen.withheld).is_empty());
    }

    mod viewer {
        use super::super::*;

        #[test]
        fn result_handles_are_found_in_tool_text() {
            let handle = "result-0123456789abcdef01234567";
            let text = format!(
                "read_file:\nhead\n\n[70000 bytes retained; read more with read_tool_result and handle {handle}]"
            );
            assert_eq!(
                result_handle(&text).map(|found| found.as_str().to_owned()),
                Some(handle.to_owned())
            );
            let later = format!("`{handle}` then result-ffffffffffffffffffffffff.");
            assert_eq!(
                result_handle(&later).map(|found| found.as_str().to_owned()),
                Some("result-ffffffffffffffffffffffff".to_owned())
            );
            for text in [
                "result-0123456789ABCDEF01234567",
                "result-0123456789abcdef0123456",
                "result-0123456789abcdef012345678",
                "xresult-0123456789abcdef01234567",
                "no handle here",
            ] {
                assert!(result_handle(text).is_none(), "{text}");
            }
        }

        #[test]
        fn new_rows_below_are_counted_when_not_following() {
            assert_eq!(follow_row(0, false), None);
            assert_eq!(follow_row(12, true), None);
            assert_eq!(
                follow_row(12, false).as_deref(),
                Some("12 new lines below, G to follow")
            );
        }

        #[test]
        fn viewer_expands_stored_results_and_marks_missing_ones() {
            let mut store = rune_tools::result_store::Store::new("session");
            let mut body = String::new();
            for row in 0..30_000 {
                let _ = writeln!(body, "row {row:05} {}", "y".repeat(40));
            }
            assert!(body.len() > VIEWER_RESULT_BYTES);
            let preview = store
                .spill("read_file", "call", body.clone(), false, 1024)
                .expect("spill");
            let entry = Entry::tool(format!("read_file:\n{}", preview.render()));
            let style = rune_term::diff::DiffStyle::plain();
            let transcript::Expansion::Text(text) =
                tool_expansion(&entry, Some(&store), &style, 80, false)
            else {
                panic!("a stored result expands to text");
            };
            assert!(text.starts_with(&body[..VIEWER_RESULT_BYTES - 1]));
            assert!(text.ends_with(&format!(
                "[{} more bytes in {}]",
                body.len() - VIEWER_RESULT_BYTES,
                preview.handle
            )));
            let empty = rune_tools::result_store::Store::new("session");
            let transcript::Expansion::Text(missing) =
                tool_expansion(&entry, Some(&empty), &style, 80, false)
            else {
                panic!("a missing result keeps its inline copy");
            };
            assert!(missing.starts_with("read_file:\n"));
            assert!(missing.ends_with("[full output no longer stored]"));
            assert_eq!(
                tool_expansion(&Entry::tool("shell: ok"), None, &style, 80, false),
                transcript::Expansion::Recorded
            );
        }

        #[test]
        fn viewer_expands_edits_to_their_diff() {
            let style = rune_term::diff::DiffStyle::plain();
            let edit = Entry::tool(
                r#"edit_file {"path":"a.rs","old_string":"one\ntwo","new_string":"one\nTWO"}"#,
            );
            let transcript::Expansion::Rows(rows) = tool_expansion(&edit, None, &style, 80, true)
            else {
                panic!("an edit expands to its diff");
            };
            let rows = rows.join("\n");
            assert!(rows.contains("- two") || rows.contains("-two"), "{rows}");
            assert!(rows.contains("TWO"), "{rows}");
            let patch = Entry::tool(
                r#"apply_patch {"input":"*** Begin Patch\n*** Update File: a.rs\n@@\n keep\n-old line\n+new line\n*** End Patch"}"#,
            );
            let transcript::Expansion::Rows(rows) = tool_expansion(&patch, None, &style, 80, true)
            else {
                panic!("a patch expands to its diff");
            };
            let rows = rows.join("\n");
            assert!(
                rows.contains("old line") && rows.contains("new line"),
                "{rows}"
            );
            assert!(!rows.contains("Begin Patch"), "{rows}");
        }

        #[test]
        fn viewer_pager_text_is_plain_and_fully_expanded() {
            let entries = vec![
                Entry::user("question"),
                Entry::reasoning("first thought\nsecond thought"),
                Entry::tool(format!("shell:\n{}", "z".repeat(150))),
                Entry::assistant("**answer**"),
            ];
            let text = pager_text(entries, None, false);
            assert!(text.contains("second thought"), "{text}");
            assert!(!text.contains('\u{1b}'), "{text:?}");
            assert!(text.lines().all(|line| line.chars().count() <= 100));
            assert!(!text.contains("tool 3"), "no viewer headers: {text}");
            assert!(text.contains("answer"));
        }
    }
}

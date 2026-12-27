//! Choosing a saved session to resume.
//!
//! The list is drawn by the caller through a closure, so the same picker runs
//! before a session starts, with a renderer of its own, and inside a session,
//! through the session's renderer.
//!
//! While it is open the list keeps up with what the sessions do. Each look
//! reads only their small records; a log is read again when its session
//! changed state.

use std::cell::OnceCell;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use camino::{Utf8Path, Utf8PathBuf};
use rune_core::SortedSet;
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::paths::Paths;
use rune_core::secrets::hidden_while_typed;
use rune_session::event::SessionEvent;
use rune_session::live::{Glance, State};
use rune_session::store::{SessionState, load_read_only};
use rune_term::input::{KeyAction, KeyReader};
use rune_term::picker::{DEFAULT_WINDOW, Picker};
use rune_term::theme::{ColorDepth, Slot, Theme};
use rune_term::width::str_width;

use crate::overview::{self, age_of, fit, log_size, note_of, now_ms, title_of};
use crate::session_folder::Other;
use crate::session_log::{self, Summary};

/// Shown when the workspace has no saved session.
const EMPTY: &str = "no saved sessions here; tab shows every workspace";

/// Shown from the moment a run is asked to stop until it has.
const STOPPING: &str = "stopping it";

/// Closes a styled row.
const RESET: &str = "\u{1b}[0m";

/// Rows the frame needs besides the list: the title, the query, the
/// preview, the range row, the keys and the status rows of a session.
const FRAME_ROWS: usize = 11;

/// Narrowest terminal that also shows turns and the model.
const WIDE: usize = 60;

/// How often an open list looks at the sessions again.
const REFRESH: Duration = Duration::from_secs(1);

/// Looks between two counts of the sessions waiting in other folders.
const ELSEWHERE_EVERY: u32 = 5;

/// Largest log read again each second to preview a session that is working.
const FOLLOWED_LOG: u64 = 8 * 1024 * 1024;

/// Draws the picker's rows, with the caret as a row within them and a column.
pub type Draw<'a> = dyn FnMut(&[String], (u16, u16)) -> Result<()> + 'a;

/// One saved session as the picker lists it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ResumeRow {
    /// The listing row.
    pub summary: Summary,
    /// Read from the whole log when the row is first highlighted.
    preview: OnceCell<[String; 3]>,
    /// Size of the log when the row was made.
    logged: u64,
}

impl ResumeRow {
    fn new(summary: Summary) -> Self {
        Self {
            logged: log_size(&summary.dir),
            preview: OnceCell::new(),
            summary,
        }
    }

    /// The last exchange: the user's line, then two lines of the reply.
    fn preview(&self) -> &[String; 3] {
        self.preview.get_or_init(|| {
            load_read_only(&self.summary.dir)
                .map(|state| preview(&state))
                .unwrap_or_default()
        })
    }

    /// Looks at the session again.
    ///
    /// Its log is read again when its state changed, and while it grows for a
    /// `watched` row, whose preview is shown, and for one still without a title.
    fn refresh(&mut self, watched: bool) {
        let glance = Glance::at(&self.summary.dir);
        let untitled = self.summary.title.is_none() && self.summary.first_prompt.is_none();
        let grown = (watched || untitled) && {
            let size = log_size(&self.summary.dir);
            size != self.logged && size <= FOLLOWED_LOG
        };
        let same = match glance.live() {
            Some(status) => status.state == self.summary.status.state,
            None => glance == self.summary.glance,
        };
        if grown || !same {
            if let Some(summary) = Summary::read(&self.summary.dir) {
                *self = Self::new(summary);
            }
        } else if let Some(status) = glance.live() {
            // Another question, perhaps.
            self.summary.status = status;
            self.summary.glance = glance;
        }
    }
}

/// The thread that reads the older sessions, and where it leaves them.
type Older = (std::thread::JoinHandle<()>, Arc<Mutex<Vec<Summary>>>);

/// The sessions on screen, kept current.
///
/// The ones used last are there at once. The older ones come from a thread of
/// their own, since reading thousands can take seconds.
struct Listed {
    rows: Vec<ResumeRow>,
    /// The sessions of the whole scope, while they are being read.
    older: Option<Older>,
    /// Every stored session when the rows were read, to notice a new one.
    known: SortedSet<Utf8PathBuf>,
    /// Sessions waiting for the user in other folders.
    elsewhere: usize,
    looks: u32,
}

impl Listed {
    fn read(paths: &Paths, scope: Option<&Utf8Path>) -> Self {
        let rows = rows(paths, scope);
        // A list that is not full has them all.
        let older = (rows.len() >= session_log::LIST_LIMIT)
            .then(|| read_older(paths, scope))
            .flatten();
        Self {
            known: overview::session_dirs(paths),
            rows,
            older,
            elsewhere: scope.map_or(0, |here| overview::waiting_elsewhere(paths, here)),
            looks: 0,
        }
    }

    /// Takes in the older sessions once they are read. Returns whether they came.
    fn take_older(&mut self) -> bool {
        let Some((_, all)) = self.older.take_if(|(thread, _)| thread.is_finished()) else {
            return false;
        };
        let all = std::mem::take(&mut *all.lock().unwrap_or_else(PoisonError::into_inner));
        self.add(all.into_iter().map(ResumeRow::new).collect());
        true
    }

    /// Adds the rows that are not in the list.
    fn add(&mut self, rows: Vec<ResumeRow>) {
        // Those there are the newest, and few.
        let there = self.rows.len();
        for row in rows {
            let known = self.rows.get(..there).unwrap_or_default();
            if !known.iter().any(|known| known.summary.id == row.summary.id) {
                self.rows.push(row);
            }
        }
        sort(&mut self.rows);
    }

    /// How many older sessions are still being looked through.
    fn looking_through(&self) -> Option<usize> {
        self.older
            .is_some()
            .then(|| self.known.len().saturating_sub(self.rows.len()))
    }

    /// Looks at the sessions again. `watched` is the one whose preview shows. The
    /// others looked at are those that may be at work: what is older is at rest, and
    /// thousands of files a second would be read for it.
    fn refresh(&mut self, paths: &Paths, scope: Option<&Utf8Path>, watched: Option<&str>) {
        let known = overview::session_dirs(paths);
        if known != self.known {
            let mut before = std::mem::take(&mut self.rows);
            before.retain(|row| known.contains(&row.summary.dir));
            let older = self.older.take();
            self.known = known;
            self.rows = rows(paths, scope);
            self.add(before);
            self.older = older;
            return;
        }
        for (at, row) in self.rows.iter_mut().enumerate() {
            let watched = watched == Some(row.summary.id.as_str());
            if watched || at < session_log::LIST_LIMIT || row.summary.status.state.is_live() {
                row.refresh(watched);
            }
        }
        sort(&mut self.rows);
        self.looks = self.looks.wrapping_add(1);
        if self.looks.is_multiple_of(ELSEWHERE_EVERY)
            && let Some(here) = scope
        {
            self.elsewhere = overview::waiting_elsewhere(paths, here);
        }
    }
}

/// Reads every session of `scope` on a thread of its own.
fn read_older(paths: &Paths, scope: Option<&Utf8Path>) -> Option<Older> {
    let older = Arc::<Mutex<Vec<Summary>>>::default();
    let (paths, scope, put) = (paths.clone(), scope.map(Utf8Path::to_owned), older.clone());
    let work = move || {
        let all = session_log::list_every(&paths, scope.as_deref());
        *put.lock().unwrap_or_else(PoisonError::into_inner) = all;
    };
    let thread = crate::on_thread("rune-older-sessions", Box::new(work)).ok()?;
    Some((thread, older))
}

/// Puts what waits for the user first, then what works, each newest first.
fn sort(rows: &mut [ResumeRow]) {
    rune_core::sort::by_key(rows, |row| {
        (
            overview::rank(row.summary.status.state),
            std::cmp::Reverse(row.summary.updated_at_ms()),
        )
    });
}

/// Lists saved sessions, in this workspace or in every workspace.
#[must_use]
pub fn rows(paths: &Paths, workspace: Option<&Utf8Path>) -> Vec<ResumeRow> {
    let mut rows: Vec<ResumeRow> = session_log::list_scoped(paths, workspace)
        .into_iter()
        .map(ResumeRow::new)
        .collect();
    sort(&mut rows);
    rows
}

/// The state of a session where it says something: that it waits, works or ended
/// badly. Nearly all are done, and one that is new has not begun.
fn telling_state(row: &ResumeRow) -> Option<&'static str> {
    let state = row.summary.status.state;
    (!matches!(state, State::Done | State::New)).then(|| state.label())
}

/// Renders one row: state, where the list has `states`, title and age, then the
/// folder when the list is of every folder, or turns and model where there is room.
#[must_use]
pub fn row_text(
    row: &ResumeRow,
    (states, everywhere): (bool, bool),
    now_ms: u64,
    width: usize,
) -> String {
    let summary = &row.summary;
    let head = if states {
        format!("{:7}  ", telling_state(row).unwrap_or_default())
    } else {
        String::new()
    };
    let mut tail = format!("  {}", age_of(summary, now_ms));
    if !everywhere && width >= WIDE {
        let _ = write!(
            tail,
            "  {} {}  {}",
            summary.turns,
            if summary.turns == 1 { "turn" } else { "turns" },
            summary.model.as_deref().unwrap_or("-"),
        );
    }
    let room = width
        .saturating_sub(str_width(&head))
        .saturating_sub(str_width(&tail));
    let title = overview::title_and_folder(summary, everywhere, room);
    format!("{head}{title}{tail}")
}

/// Renders a session as an argument menu row: its title and age, and what it
/// is doing when that is not over.
#[must_use]
pub fn value_label(summary: &Summary) -> String {
    let state = summary.status.state;
    let doing = if state.is_live() || matches!(state, State::Failed | State::Damaged) {
        format!("  {}", state.label())
    } else {
        String::new()
    };
    format!(
        "{}  {}{doing}",
        title_of(summary),
        age_of(summary, now_ms())
    )
}

/// The rows under the list for the highlighted session: what it asks or why
/// it ended, then its last exchange.
fn details(row: &ResumeRow) -> [String; 3] {
    let [user, reply, more] = row.preview().clone();
    match note_of(&row.summary) {
        Some(note) => [note, user, reply],
        None => [user, reply, more],
    }
}

/// Returns the last exchange of a session.
///
/// Row 0 is the first line of the last user message, rows 1 and 2 the first
/// two non-empty lines of the last reply. A missing part is an empty row.
#[must_use]
pub fn preview(state: &SessionState) -> [String; 3] {
    let mut user = None;
    let mut reply = None;
    for frame in rune_session::replay::replay_events(&state.events) {
        match &frame.event {
            SessionEvent::UserMessage { text } => user = Some(text.clone()),
            SessionEvent::AssistantMessage { text, .. } if !text.trim().is_empty() => {
                reply = Some(text.clone());
            }
            _ => {}
        }
    }
    let clean = |line: &str| rune_term::transcript::sanitize(line.trim());
    let mut out: [String; 3] = Default::default();
    if let Some(user) = user {
        out[0] = format!("> {}", clean(user.lines().next().unwrap_or("")));
    }
    if let Some(reply) = reply {
        for (slot, line) in out[1..]
            .iter_mut()
            .zip(reply.lines().filter(|line| !line.trim().is_empty()))
        {
            *slot = clean(line);
        }
    }
    out
}

/// Builds the picker for one scope.
fn picker_for(listed: &Listed, everywhere: bool, width: usize) -> Picker {
    let title = match (everywhere, listed.elsewhere) {
        (true, _) => "sessions in every workspace".to_owned(),
        (false, 0) => "sessions in this workspace".to_owned(),
        (false, count) => {
            format!("sessions in this workspace; {count} waiting in others")
        }
    };
    let listed = &listed.rows;
    let now = now_ms();
    let states = listed.iter().any(|row| telling_state(row).is_some());
    // The picker draws a two-column marker before each item.
    let items: Vec<String> = listed
        .iter()
        .map(|row| row_text(row, (states, everywhere), now, width.saturating_sub(2)))
        .collect();
    let haystack = items
        .iter()
        .zip(listed)
        .map(|(item, row)| {
            format!(
                "{item}\u{0}{}",
                row.summary.first_prompt.as_deref().unwrap_or("")
            )
        })
        .collect();
    let mut picker = Picker::new(fit(&title, width), items, DEFAULT_WINDOW);
    picker.set_haystack(haystack);
    picker
}

/// Wraps `text` in a style, leaving it bare when the theme has none.
fn styled(open: &str, text: &str) -> String {
    if open.is_empty() {
        return text.to_owned();
    }
    format!("{open}{text}{RESET}")
}

/// Refuses a session recorded in another workspace.
fn refuse_elsewhere(summary: &Summary, workspace: &Utf8Path) -> Result<()> {
    let other = Other::than(workspace, summary.workspace.as_deref());
    // One whose folder is gone goes on here.
    match other.filter(|other| !other.gone) {
        Some(there) => Err(RuneError::new(
            ErrorCode::InvalidConfiguration,
            format!("session {} belongs to {}", summary.id, there.folder),
        )
        .with_hint(format!("run `rune --resume {}` in that folder", summary.id))),
        None => Ok(()),
    }
}

/// Runs the picker and returns the chosen session's id.
///
/// Typing narrows the list by title and first prompt, Tab switches between
/// this workspace and every workspace, Enter accepts, and Escape, Ctrl-C or
/// Ctrl-D leave without a choice.
pub fn pick(
    reader: &mut KeyReader,
    draw: &mut Draw<'_>,
    paths: &Paths,
    workspace: &Utf8Path,
    ascii: bool,
) -> Result<Option<String>> {
    let depth = rune_term::theme::detect_depth(
        "auto",
        std::io::IsTerminal::is_terminal(&std::io::stdout()),
        |key| std::env::var(key).ok(),
    );
    pick_styled(
        reader,
        draw,
        paths,
        workspace,
        "",
        (&Theme::dark(), depth, ascii),
    )
}

/// Runs the picker with the colours of a running session, searching for `query`.
pub fn pick_styled(
    reader: &mut KeyReader,
    draw: &mut Draw<'_>,
    paths: &Paths,
    workspace: &Utf8Path,
    query: &str,
    (theme, depth, ascii): (&Theme, ColorDepth, bool),
) -> Result<Option<String>> {
    // A reader that sees no keys would leave this loop waiting forever.
    if !reader.is_active() {
        return Ok(None);
    }
    let draft = reader.line().to_owned();
    reader.replace(query);
    let dim = theme.sgr(Slot::Dim, depth);
    let open = theme.sgr(Slot::Accent, depth);
    let (mut cols, _) = rune_term::shell::terminal_size().unwrap_or((80, 24));
    let mut everywhere = false;
    let mut listed = Listed::read(paths, Some(workspace));
    let mut picker = picker_for(&listed, everywhere, usize::from(cols));
    picker.set_query(query);
    let mut looked = Instant::now();
    // Said under the list until the next key.
    let mut said: Option<String> = None;

    let chosen = loop {
        let (width, height) = rune_term::shell::terminal_size().unwrap_or((80, 24));
        if width != cols {
            cols = width;
            picker = picker_for(&listed, everywhere, usize::from(cols));
            picker.set_query(reader.line());
        }
        picker.set_window(DEFAULT_WINDOW.min(usize::from(height).saturating_sub(FRAME_ROWS)));
        let mut frame = vec![
            format!(
                "{}{}",
                styled(&open, "> "),
                hidden_while_typed(reader.line())
                    .as_deref()
                    .unwrap_or(reader.line())
            ),
            picker.title().to_owned(),
        ];
        if listed.rows.is_empty() {
            frame.push(styled(&dim, &format!("  {EMPTY}")));
        } else if let Some(count) = listed.looking_through().filter(|_| !picker.has_matches()) {
            let line = format!("  looking through {count} older sessions...");
            frame.push(styled(&dim, &line));
        } else {
            frame.extend(picker.rows(theme, depth));
        }
        let selected = highlighted(&picker, &listed);
        let mut shown = selected.map(details).unwrap_or_default();
        if let Some(said) = &said {
            shown[0].clone_from(said);
        }
        let room = usize::from(cols).saturating_sub(4);
        frame.extend(
            shown
                .iter()
                .map(|line| styled(&dim, &format!("    {}", fit(line, room)))),
        );
        let mut more = vec![if everywhere {
            "tab this workspace"
        } else {
            "tab all workspaces"
        }];
        if selected.is_some_and(|row| crate::background::can_stop(&row.summary.glance)) {
            more.push("ctrl-x stop");
        }
        more.push("type to search");
        let width = usize::from(cols).saturating_sub(1);
        frame.push(styled(
            &dim,
            &rune_term::footer::list_keys("enter open", &more, "esc back", width, ascii),
        ));
        let column = u16::try_from(reader.column().saturating_add(2)).unwrap_or(u16::MAX);
        draw(&frame, (0, column))?;

        // The draft's keys, and the one that stops what runs.
        reader.set_context(rune_term::keys::Context::Turn);
        let key = next_key(reader, looked, listed.older.is_some());
        reader.set_context(rune_term::keys::Context::Editor);
        let Some(key) = key else {
            // The highlight stays on its session wherever that moves to.
            let id = selected.map(|row| row.summary.id.clone());
            if looked.elapsed() >= REFRESH {
                listed.refresh(paths, (!everywhere).then_some(workspace), id.as_deref());
                looked = Instant::now();
            } else if !listed.take_older() {
                continue;
            }
            picker = picker_for(&listed, everywhere, usize::from(cols));
            picker.set_query(reader.line());
            let position = picker.matches().iter().position(|index| {
                listed.rows.get(*index).map(|row| &row.summary.id) == id.as_ref()
            });
            if let Some(position) = position {
                picker.to(position);
            }
            let stopping = said.as_deref() == Some(STOPPING);
            let live =
                highlighted(&picker, &listed).is_some_and(|row| row.summary.status.state.is_live());
            if said.is_some() && !(stopping && live) {
                said = highlighted(&picker, &listed)
                    .and_then(|row| overview::open_elsewhere(&row.summary));
            }
            continue;
        };
        said = None;
        match key {
            KeyAction::Suspend => rune_term::modes::suspend(),
            KeyAction::Submit => {
                if let Some(row) = highlighted(&picker, &listed) {
                    said = overview::open_elsewhere(&row.summary);
                    if said.is_some() {
                        continue;
                    }
                    if let Err(err) = refuse_elsewhere(&row.summary, workspace) {
                        reader.replace(&draft);
                        return Err(err);
                    }
                    break Some(row.summary.id.clone());
                }
            }
            KeyAction::Interrupt | KeyAction::Cancel | KeyAction::Escape => break None,
            // The key that shows what runs inside a session stops a run here.
            KeyAction::Agents => {
                if let Some(row) = highlighted(&picker, &listed)
                    .filter(|row| crate::background::can_stop(&row.summary.glance))
                {
                    said = Some(match crate::background::request_stop(&row.summary) {
                        Ok(()) => STOPPING.to_owned(),
                        Err(err) => format!("not stopped: {}", err.message()),
                    });
                }
            }
            KeyAction::Up => {
                picker.up();
            }
            KeyAction::Down => {
                picker.down();
            }
            // Tab holds a draft back while a turn runs; here it is one key.
            KeyAction::Complete | KeyAction::Queue => {
                everywhere = !everywhere;
                listed = Listed::read(paths, (!everywhere).then_some(workspace));
                picker = picker_for(&listed, everywhere, usize::from(cols));
                picker.set_query(reader.line());
            }
            KeyAction::Transcript
            | KeyAction::ExternalEditor
            | KeyAction::HistorySearch
            | KeyAction::CycleReasoning
            | KeyAction::ModeCycle
            | KeyAction::TogglePlan
            | KeyAction::EffortCycle
            | KeyAction::ModelCycle
            | KeyAction::Help
            | KeyAction::PasteImage
            | KeyAction::ExpandChip
            | KeyAction::PullQueued => {}
            KeyAction::Ignored => picker.set_query(reader.line()),
        }
    };
    reader.replace(&draft);
    Ok(chosen)
}

/// The session under the highlight, when the list shows any.
fn highlighted<'a>(picker: &Picker, listed: &'a Listed) -> Option<&'a ResumeRow> {
    picker.selected()?;
    listed.rows.get(picker.cursor())
}

/// Waits for a key, or returns `None` once it is time to look at the sessions
/// again, or at whether the `older` ones have been read.
fn next_key(reader: &mut KeyReader, looked: Instant, older: bool) -> Option<KeyAction> {
    // Short, so a resumed process redraws without waiting for a key.
    const WAIT: Duration = Duration::from_millis(100);
    loop {
        if rune_term::modes::redraw_pending() {
            return Some(KeyAction::Ignored);
        }
        let left = REFRESH.saturating_sub(looked.elapsed());
        if left.is_zero() {
            return None;
        }
        if let Some(key) = reader.poll_key(left.min(WAIT)) {
            return Some(key);
        }
        if older {
            return None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune_core::id::{EventSeq, SessionId};
    use rune_session::event::EventFrame;

    #[test]
    fn a_word_late_in_a_long_first_message_finds_the_session() {
        let text = format!("{} zanzibar", "word ".repeat(300));
        let (_dir, paths, _) = stored(vec![SessionEvent::UserMessage { text }]);
        let listed = Listed::read(&paths, None);
        let mut picker = picker_for(&listed, true, 100);
        for (typed, found) in [("zanzibar", true), ("madagascar", false)] {
            picker.set_query(typed);
            assert_eq!(picker.selected().is_some(), found, "{typed}");
        }
    }

    #[test]
    fn older_sessions_than_the_newest_are_found_too() {
        let (_dir, paths, first) = stored(vec![SessionEvent::UserMessage {
            text: "the invoice rounding problem".to_owned(),
        }]);
        for number in 0..=session_log::LIST_LIMIT {
            let id = SessionId::generate();
            drop(rune_session::store::SessionStore::create(&paths, &id).expect("create"));
            let frame = EventFrame::new(
                EventSeq(1),
                2_000,
                SessionEvent::UserMessage {
                    text: format!("something else {number}"),
                },
            );
            rune_session::store::write_log_atomic(&paths.session_dir(&id), &[frame]).expect("log");
        }
        let mut listed = Listed::read(&paths, None);
        assert_eq!(listed.rows.len(), session_log::LIST_LIMIT);
        assert_eq!(listed.looking_through(), Some(2));
        while !listed.take_older() {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(listed.looking_through(), None);
        assert_eq!(listed.rows.len(), session_log::LIST_LIMIT + 2);
        let mut picker = picker_for(&listed, true, 100);
        picker.set_query("invoice");
        let found = highlighted(&picker, &listed).expect("the old one");
        assert_eq!(found.summary.id, first.to_string());
        // One that is removed leaves the list, and the older ones stay in it.
        std::fs::remove_dir_all(&listed.rows[0].summary.dir).expect("removed");
        listed.refresh(&paths, None, None);
        assert_eq!(listed.rows.len(), session_log::LIST_LIMIT + 1);
    }

    /// Writes one session holding `events` and returns its directory's owner.
    fn stored(events: Vec<SessionEvent>) -> (tempfile::TempDir, Paths, SessionId) {
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let paths = Paths {
            state_root: root.join("state"),
            config_root: root.join("config"),
            data_root: root.join("data"),
        };
        let id: SessionId = "sessionrrrrr".parse().expect("id");
        drop(rune_session::store::SessionStore::create(&paths, &id).expect("create"));
        let frames: Vec<EventFrame> = events
            .into_iter()
            .enumerate()
            .map(|(index, event)| {
                EventFrame::new(
                    EventSeq(u64::try_from(index).expect("index").saturating_add(1)),
                    1_000,
                    event,
                )
            })
            .collect();
        rune_session::store::write_log_atomic(&paths.session_dir(&id), &frames).expect("log");
        (dir, paths, id)
    }

    fn row(title: Option<&str>, first_prompt: Option<&str>) -> ResumeRow {
        let mut events = Vec::new();
        if let Some(title) = title {
            events.push(SessionEvent::TitleSet {
                title: title.to_owned(),
            });
        }
        if let Some(prompt) = first_prompt {
            events.push(SessionEvent::UserMessage {
                text: prompt.to_owned(),
            });
        }
        events.push(SessionEvent::ModelSet(rune_session::event::Choice {
            model: "fixture-model".to_owned(),
            effort: rune_core::config::Effort::Max,
            provider: None,
            mode: None,
            planning: false,
            spend_limit: None,
        }));
        let (_dir, paths, _) = stored(events);
        let mut listed = session_log::list_all(&paths);
        assert_eq!(listed.len(), 1);
        ResumeRow::new(listed.remove(0))
    }

    #[test]
    fn row_text_formats_age_and_turns() {
        let row = row(Some("parser work"), None);
        let then = row.summary.updated_at_ms();
        let minute = 60_000;
        let hour = 60 * minute;
        assert_eq!(
            row_text(&row, (false, false), then + 5_000, 80),
            "parser work  now  0 turns  fixture-model"
        );
        assert!(row_text(&row, (false, false), then + 7 * minute, 80).contains("  7m  "));
        assert!(row_text(&row, (false, false), then + 47 * hour, 80).contains("  47h  "));
        assert!(row_text(&row, (false, false), then + 72 * hour, 80).contains("  3d  "));

        let mut unnamed = row.clone();
        unnamed.summary.model = None;
        assert!(row_text(&unnamed, (false, false), then, 80).ends_with("0 turns  -"));

        let mut long = row.clone();
        long.summary.title = Some("x".repeat(100));
        let text = row_text(&long, (false, false), then, 40);
        assert_eq!(str_width(&text), 40, "{text}");
        assert!(text.contains("x…  now"), "{text}");
    }

    #[test]
    fn preview_takes_the_last_exchange() {
        let (_dir, paths, id) = stored(vec![
            SessionEvent::UserMessage {
                text: "first prompt".to_owned(),
            },
            SessionEvent::AssistantMessage {
                turn: 1,
                text: "first reply".to_owned(),
            },
            SessionEvent::UserMessage {
                text: "second prompt\nmore detail".to_owned(),
            },
            SessionEvent::AssistantMessage {
                turn: 2,
                text: "\nreply line one\n\n  reply line two\nreply line three".to_owned(),
            },
        ]);
        let state = session_log::inspect(&paths, &id).expect("state");
        assert_eq!(
            preview(&state),
            ["> second prompt", "reply line one", "reply line two"]
        );
        let listed = rows(&paths, None);
        assert_eq!(*listed[0].preview(), preview(&state));

        let (_dir, paths, id) = stored(vec![SessionEvent::TitleSet {
            title: "nothing yet".to_owned(),
        }]);
        let state = session_log::inspect(&paths, &id).expect("state");
        assert_eq!(preview(&state), ["", "", ""]);
    }

    #[test]
    fn untitled_sessions_use_the_first_prompt() {
        let untitled = row(None, Some("fix the lexer\nwith detail"));
        let then = untitled.summary.updated_at_ms();
        let text = row_text(&untitled, (false, false), then, 80);
        assert!(text.starts_with("fix the lexer  now"), "{text}");
        let titled = row(Some("renamed"), Some("fix the lexer"));
        assert!(row_text(&titled, (false, false), then, 80).starts_with("renamed  now"));
        let bare = row(None, None);
        assert!(row_text(&bare, (false, false), then, 80).starts_with("untitled  now"));
    }
}

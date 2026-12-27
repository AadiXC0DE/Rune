//! Every session at a glance: which one waits for the user, which one works,
//! and how the others ended.
//!
//! `rune sessions` prints it once; the list of `/resume` shows the same words
//! and keeps them current. What a session is doing comes from
//! [`rune_session::live`].

use std::fmt::Write as _;

use camino::{Utf8Path, Utf8PathBuf};
use rune_core::SortedSet;
use rune_core::paths::Paths;
use rune_session::event::for_each_session;
use rune_session::live::{Glance, State, Status};
use rune_session::store::read_metadata;
use rune_term::width::{str_width, truncate_to_width};

use crate::session_log::{Summary, derive_title};

/// Columns of the longest state word.
const STATE_WIDTH: usize = 7;

/// Fewest columns left for a title beside a folder.
const TITLE_ROOM: usize = 16;

/// Puts the sessions that wait for the user first and the working ones next,
/// leaving the rest, and each group, in the order they came.
pub fn waiting_first(rows: &mut [Summary]) {
    rune_core::sort::by_key(rows, |row| rank(row.status.state));
}

/// Where a state stands in a list: only what is under way is moved up.
pub const fn rank(state: State) -> u8 {
    match state {
        State::Waiting => 0,
        State::Working | State::WaitingForLimit => 1,
        State::Failed | State::Stopped | State::Done | State::New | State::Damaged => 2,
    }
}

/// The title a row shows: the stored one, or one derived from the first
/// prompt, in one line.
#[must_use]
pub fn title_of(summary: &Summary) -> String {
    let title = match (&summary.title, &summary.first_prompt) {
        (Some(title), _) => title.clone(),
        (None, Some(prompt)) => derive_title(prompt),
        (None, None) => "untitled".to_owned(),
    };
    rune_term::transcript::sanitize(&title).replace('\n', " ")
}

/// How long the session has been as it is: since it began to wait or work, or
/// since it was last used.
#[must_use]
pub fn age_of(summary: &Summary, now_ms: u64) -> String {
    let then = summary
        .status
        .since_ms
        .filter(|_| summary.status.state.is_live())
        .unwrap_or_else(|| summary.updated_at_ms());
    age(now_ms, then)
}

/// The same in a sentence: `2h ago`.
#[must_use]
pub fn ago(summary: &Summary, now_ms: u64) -> String {
    match age_of(summary, now_ms).as_str() {
        "now" => "just now".to_owned(),
        age => format!("{age} ago"),
    }
}

/// Formats how long ago a moment was.
fn age(now_ms: u64, then_ms: u64) -> String {
    let seconds = now_ms.saturating_sub(then_ms) / 1000;
    let minutes = seconds / 60;
    let hours = minutes / 60;
    if seconds < 60 {
        "now".to_owned()
    } else if minutes < 60 {
        format!("{minutes}m")
    } else if hours < 48 {
        format!("{hours}h")
    } else {
        format!("{}d", hours / 24)
    }
}

/// What a session asks, or why it ended as it did, when there is more to say
/// than its state.
#[must_use]
pub fn note_of(summary: &Summary) -> Option<String> {
    note_of_status(&summary.status)
}

/// [`note_of`] for a session whose status is all that is known.
#[must_use]
pub fn note_of_status(status: &Status) -> Option<String> {
    if let Some(until) = status.until_ms {
        let until = crate::when::clock(crate::when::from_millis(until));
        return Some(format!("waiting until {until} for a limit to reset"));
    }
    let note = rune_term::transcript::sanitize(status.note.as_deref()?);
    Some(match status.state {
        State::Waiting => format!("asks: {note}"),
        _ => note,
    })
}

/// The folder a session ran in, as a person writes it.
#[must_use]
pub fn folder_of(summary: &Summary) -> Option<String> {
    let folder = rune_core::paths::display_path(summary.workspace.as_deref()?);
    let home = rune_core::paths::home_directory();
    Some(
        home.and_then(|home| {
            let rest = Utf8Path::new(&folder).strip_prefix(&home).ok()?;
            Some(Utf8Path::new("~").join(rest).to_string())
        })
        .unwrap_or(folder),
    )
}

/// Cuts `text` to `width` columns, marking a cut with an ellipsis.
#[must_use]
pub fn fit(text: &str, width: usize) -> String {
    if str_width(text) <= width {
        return text.to_owned();
    }
    let (kept, _) = truncate_to_width(text, width.saturating_sub(1));
    format!("{kept}…")
}

/// Keeps the last `width` columns of a path, where its own name is.
fn fit_end(text: &str, width: usize) -> String {
    let mut kept = String::new();
    for ch in text.chars().rev() {
        if str_width(&kept).saturating_add(4) > width {
            return format!("...{}", kept.chars().rev().collect::<String>());
        }
        kept.push(ch);
    }
    text.to_owned()
}

/// A title and, when asked for, the folder after it, in at most `room` columns.
pub fn title_and_folder(summary: &Summary, folder: bool, room: usize) -> String {
    let title = title_of(summary);
    let place = folder
        .then(|| folder_of(summary))
        .flatten()
        .filter(|_| room >= TITLE_ROOM.saturating_mul(2));
    let Some(place) = place else {
        return fit(&title, room);
    };
    // A short title leaves the folder what it does not use.
    let half = room.saturating_sub(2) / 2;
    let for_title = str_width(&title).min(room.saturating_sub(2).saturating_sub(half));
    let place = fit_end(&place, room.saturating_sub(for_title).saturating_sub(2));
    let title = fit(
        &title,
        room.saturating_sub(str_width(&place)).saturating_sub(2),
    );
    format!("{title}  {place}")
}

/// Renders the list as text, one line for each session and a second for what
/// it asks or why it ended.
///
/// `width` is that of the terminal; without one nothing is cut, as a program
/// or a screen reader wants it.
#[must_use]
pub fn render(rows: &[Summary], folders: bool, width: Option<usize>, now_ms: u64) -> String {
    if rows.is_empty() {
        return "no sessions stored".to_owned();
    }
    let width = width.unwrap_or(usize::MAX);
    let mut out = String::new();
    for row in rows {
        let head = format!(
            "{}  {:STATE_WIDTH$}  {:>3}  ",
            row.id,
            row.status.state.label(),
            age_of(row, now_ms),
        );
        let room = width.saturating_sub(str_width(&head));
        let _ = writeln!(out, "{head}{}", title_and_folder(row, folders, room));
        if let Some(note) = note_of(row) {
            let _ = writeln!(out, "    {}", fit(&note, width.saturating_sub(4)));
        }
    }
    out.trim_end().to_owned()
}

/// One session as `--json` reports it.
#[must_use]
pub fn json(row: &Summary) -> serde_json::Value {
    let note = |wanted: bool| row.status.note.as_ref().filter(|_| wanted);
    let waiting = row.status.state == State::Waiting;
    serde_json::json!({
        "id": row.id,
        "state": row.status.state,
        "asks": note(waiting),
        "reason": note(!waiting),
        "since": row.status.since_ms.and_then(crate::session_log::timestamp),
        "until": row.status.until_ms.and_then(crate::session_log::timestamp),
        "open_in": row.glance.place(),
        "pid": row.glance.pid(),
        "folder": row.workspace.as_deref().map(rune_core::paths::display_path),
        "turns": row.turns,
        "events": row.events,
        "updated_at": row.updated_at,
        "title": row.title,
    })
}

/// How many sessions wait for the user outside this workspace.
///
/// Only the small records are read, and what is saved of the logs of those that wait.
#[must_use]
pub fn waiting_elsewhere(paths: &Paths, workspace: &Utf8Path) -> usize {
    let here = rune_policy::trust::canonical_workspace(workspace);
    let waits = |dir: &Utf8Path| {
        Glance::at(dir)
            .live()
            .is_some_and(|status| status.state == State::Waiting)
            && read_metadata(dir).is_ok_and(|log| {
                log.parent.is_none()
                    && log
                        .workspace
                        .is_some_and(|there| !rune_policy::trust::is_folder(&there, &here))
            })
    };
    for_each_session(&all_dirs(paths), waits)
        .into_iter()
        .filter(|waits| *waits)
        .count()
}

/// Says that sessions wait in other folders, when some do.
#[must_use]
pub fn elsewhere_line(count: usize) -> Option<String> {
    match count {
        0 => None,
        1 => Some("1 session in another folder waits for you".to_owned()),
        more => Some(format!("{more} sessions in other folders wait for you")),
    }
}

/// The directories of every stored session that has said something: the first
/// thing in a log is the folder it belongs to.
#[must_use]
pub fn session_dirs(paths: &Paths) -> SortedSet<Utf8PathBuf> {
    let dirs = all_dirs(paths).into_iter();
    dirs.filter(|dir| log_size(dir) > 0).collect()
}

/// The directories of every stored session.
pub fn all_dirs(paths: &Paths) -> Vec<Utf8PathBuf> {
    let entries = std::fs::read_dir(paths.sessions_dir()).into_iter();
    entries
        .flatten()
        .flatten()
        .filter_map(|entry| Utf8PathBuf::from_path_buf(entry.path()).ok())
        .collect()
}

/// The size of a session's log, zero when it cannot be told.
#[must_use]
pub fn log_size(dir: &Utf8Path) -> u64 {
    std::fs::metadata(dir.join(rune_session::EVENTS_FILE)).map_or(0, |meta| meta.len())
}

/// Says where a session is open, for a user who picked it here.
///
/// `None` when no other process has it.
#[must_use]
pub fn open_elsewhere(summary: &Summary) -> Option<String> {
    let glance = Glance::at(&summary.dir);
    glance.pid().filter(|pid| *pid != std::process::id())?;
    let place = match glance.place() {
        Some("terminal") => "another terminal",
        Some("editor") => "an editor",
        Some("ask") => "`rune ask`",
        Some("review") => "`rune review`",
        _ => "another program",
    };
    let next = match glance.live().map(|status| status.state) {
        Some(State::Waiting) => "answer there",
        Some(_) => "still working",
        None => "close it there first",
    };
    Some(format!("open in {place}: {next}"))
}

/// The current time in milliseconds since the epoch.
#[must_use]
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune_core::id::SessionId;
    use rune_session::event::SessionEvent;
    use rune_session::store::SessionStore;

    /// A session in `folder` whose turn has just begun.
    fn working(paths: &Paths, title: &str, folder: &str) -> SessionStore {
        let store = SessionStore::create(paths, &SessionId::generate()).expect("create");
        store
            .append_all([
                SessionEvent::WorkspaceSet {
                    workspace: folder.to_owned(),
                },
                SessionEvent::TitleSet {
                    title: title.to_owned(),
                },
                SessionEvent::UserMessage {
                    text: title.to_owned(),
                },
                SessionEvent::TurnStarted { turn: 1 },
            ])
            .expect("append");
        store
    }

    fn fixture() -> (tempfile::TempDir, Paths) {
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let paths = Paths {
            state_root: root.join("state"),
            config_root: root.join("config"),
            data_root: root.join("data"),
        };
        (dir, paths)
    }

    #[test]
    fn the_list_puts_what_needs_the_user_first_and_fits_any_width() {
        let (_dir, paths) = fixture();
        let asks = working(&paths, "publish the crate", "/work/rune");
        let question = asks.activity().waiting("run cargo publish?", &[]);
        let done = working(&paths, "tidy the docs", "/work/docs");
        done.append(SessionEvent::TurnFinished { turn: 1 })
            .expect("append");
        let failed = working(&paths, "port the lexer", "/work/a/very/long/way/down/lexer");
        failed
            .append(SessionEvent::TurnFailed {
                turn: 1,
                code: rune_core::error::ErrorCode::TransportFailure,
                message: "the key was refused".to_owned(),
            })
            .expect("append");
        let busy = working(&paths, "add tests", "/work/rune");

        let mut rows = crate::session_log::list_scoped(&paths, None);
        waiting_first(&mut rows);
        let states: Vec<State> = rows.iter().map(|row| row.status.state).collect();
        assert_eq!(states[..2], [State::Waiting, State::Working]);
        let text = render(&rows, true, None, now_ms());
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[0],
            format!("{}  waiting  now  publish the crate  /work/rune", asks.id())
        );
        assert_eq!(lines[1], "    asks: run cargo publish?");
        assert!(text.contains("\n    the key was refused"), "{text}");
        for width in [20, 40, 60, 80] {
            for line in render(&rows, true, Some(width), now_ms()).lines() {
                assert!(str_width(line) <= width.max(29), "{width}: {line}");
            }
        }
        let narrow = render(&rows, true, Some(70), now_ms());
        assert!(
            narrow.contains("...") && narrow.contains("lexer"),
            "{narrow}"
        );

        let value = json(&rows[0]);
        assert_eq!(value["state"], "waiting");
        assert_eq!(value["asks"], "run cargo publish?");
        assert_eq!(value["pid"], std::process::id());
        assert_eq!(value["folder"], "/work/rune");
        drop((question, busy));
    }

    #[test]
    fn a_session_waiting_in_another_folder_is_counted() {
        let (dir, paths) = fixture();
        let here = Utf8Path::from_path(dir.path()).expect("utf8");
        let asks = working(&paths, "publish", "/work/rune");
        assert_eq!(waiting_elsewhere(&paths, here), 0);
        let question = asks.activity().waiting("run it?", &[]);
        assert_eq!(waiting_elsewhere(&paths, here), 1);
        let canonical = rune_policy::trust::canonical_workspace(here).to_string();
        asks.append(SessionEvent::WorkspaceSet {
            workspace: canonical,
        })
        .expect("append");
        assert_eq!(waiting_elsewhere(&paths, here), 0);
        drop(question);
    }

    #[test]
    fn a_waiting_session_stays_listed_however_many_came_after_it() {
        let (_dir, paths) = fixture();
        let asks = working(&paths, "publish", "/work/rune");
        let question = asks.activity().waiting("run it?", &[]);
        std::thread::sleep(std::time::Duration::from_millis(2));
        for _ in 0..=crate::session_log::LIST_LIMIT {
            let store = working(&paths, "later", "/work/rune");
            store
                .append(SessionEvent::TurnFinished { turn: 1 })
                .expect("append");
        }
        let rows = crate::session_log::list_scoped(&paths, None);
        assert!(rows.iter().any(|row| row.id == asks.id().to_string()));
        assert_eq!(rows.len(), crate::session_log::LIST_LIMIT + 1);
        drop(question);
    }
}

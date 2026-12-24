//! `/diff`: what the session changed, in the order worth reading, with comments
//! on its lines that end up in the next message.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::hash::{Hash as _, Hasher as _};
use std::time::Duration;

use camino::{Utf8Component, Utf8Path, Utf8PathBuf};
use rune_core::error::Result;
use rune_term::diff::{self, DiffLine, DiffStyle, Hunk, Op};
use rune_term::footer::{self, UiState};
use rune_term::input::{KeyReader, TranscriptAction};
use rune_term::theme::Slot;
use rune_term::transcript::{Entry, sanitize};
use rune_term::width::{str_width, truncate_to_width, wrap};

use super::text::shorten_middle;
use super::viewer::TranscriptScreen;
use super::{SessionHost, lock_value};
use crate::review_order::{Rank, rank};

/// Largest file whose text is compared.
const LARGEST: usize = 1024 * 1024;

/// Most files a review shows.
const MOST_FILES: usize = 1000;

/// Longest a review waits for the snapshot at the end of the last turn.
const SNAPSHOT_WAIT: Duration = Duration::from_secs(3);

/// Files the user closed, by path, each with the state it was closed in.
pub(super) type Closed = BTreeMap<Utf8PathBuf, u64>;

/// What a file held or holds.
enum Held {
    Absent,
    Text(String),
    /// Why there is no text to compare.
    Other(String),
}

impl Held {
    fn from_bytes(bytes: Vec<u8>) -> Self {
        if bytes.contains(&0) {
            return Self::Other("binary".to_owned());
        }
        String::from_utf8(bytes)
            .map_or_else(|_| Self::Other("not UTF-8 text".to_owned()), Self::Text)
    }

    fn too_large(bytes: usize) -> Self {
        Self::Other(format!("too large to show, {bytes} bytes"))
    }

    /// The file as it is now.
    fn now(path: &Utf8Path) -> Self {
        // A link is not followed: what it leads to is not what changed.
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return Self::Absent;
        };
        if !meta.is_file() {
            return Self::Other("not a regular file".to_owned());
        }
        match usize::try_from(meta.len()) {
            Ok(bytes) if bytes <= LARGEST => {
                std::fs::read(path).map_or(Self::Absent, Self::from_bytes)
            }
            bytes => Self::too_large(bytes.unwrap_or(usize::MAX)),
        }
    }

    const fn is_absent(&self) -> bool {
        matches!(self, Self::Absent)
    }

    fn text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            _ => None,
        }
    }

    fn mark(&self) -> u64 {
        let mut hasher = std::hash::DefaultHasher::new();
        match self {
            Self::Absent => {}
            Self::Text(text) | Self::Other(text) => text.hash(&mut hasher),
        }
        hasher.finish()
    }
}

/// A line of a change, kept for as long as the review is open.
struct Line {
    op: Op,
    old: Option<usize>,
    new: Option<usize>,
    text: String,
}

/// One changed file.
struct Change {
    path: Utf8PathBuf,
    /// The path as it is shown, relative to the workspace where it is inside.
    shown: String,
    rank: Rank,
    created: bool,
    deleted: bool,
    lines: Vec<Line>,
    /// Where in the lines each hunk begins.
    starts: Vec<usize>,
    /// Shown instead of lines, such as that the file is binary.
    note: Option<String>,
    added: usize,
    removed: usize,
    /// Tells one state of the file from another.
    mark: u64,
}

impl Change {
    /// The change from what a file held to what it holds, if there is one.
    fn between(path: Utf8PathBuf, shown: String, old: &Held, new: &Held) -> Option<Self> {
        let (created, deleted) = (old.is_absent(), new.is_absent());
        let (mut lines, mut starts) = (Vec::new(), Vec::new());
        let note = match (old, new) {
            (Held::Absent, Held::Absent) => return None,
            (Held::Other(why), _) | (_, Held::Other(why)) => Some(why.clone()),
            _ => {
                let (before, after) = (
                    old.text().unwrap_or_default(),
                    new.text().unwrap_or_default(),
                );
                if !created && !deleted && before == after {
                    return None;
                }
                for hunk in diff::hunks(before, after, 1) {
                    starts.push(lines.len());
                    lines.extend(hunk.lines.iter().map(|line| Line {
                        op: line.op,
                        old: line.old,
                        new: line.new,
                        text: line.text.to_owned(),
                    }));
                }
                lines.is_empty().then(|| {
                    if created || deleted {
                        "empty file".to_owned()
                    } else {
                        "only line endings changed".to_owned()
                    }
                })
            }
        };
        let count = |op: Op| lines.iter().filter(|line: &&Line| line.op == op).count();
        Some(Self {
            rank: rank(&shown, old.text(), new.text()),
            created,
            deleted,
            note,
            added: count(Op::Added),
            removed: count(Op::Removed),
            mark: new.mark(),
            path,
            shown,
            lines,
            starts,
        })
    }

    /// The lines of each hunk.
    fn hunks(&self) -> impl Iterator<Item = &[Line]> {
        self.starts.iter().enumerate().map(|(index, start)| {
            let end = self.starts.get(index.saturating_add(1));
            let end = end.copied().unwrap_or(self.lines.len());
            self.lines.get(*start..end).unwrap_or_default()
        })
    }

    /// The rows of the change: one for each line, and one between two hunks.
    fn body(&self, style: &DiffStyle, width: usize, ascii: bool) -> Vec<String> {
        if let Some(note) = &self.note {
            return vec![format!("    {}{note}{}", style.dim, style.reset)];
        }
        let hunks: Vec<Hunk<'_>> = self
            .hunks()
            .map(|lines| Hunk {
                lines: lines
                    .iter()
                    .map(|line| DiffLine {
                        op: line.op,
                        old: line.old,
                        new: line.new,
                        text: &line.text,
                    })
                    .collect(),
            })
            .collect();
        diff::render(&hunks, style, None, width, ascii)
    }

    /// `new`, `deleted` or the counted lines, then why the file comes where it
    /// does.
    fn facts(&self) -> String {
        let mut facts = match (self.created, self.deleted) {
            (true, _) if self.added == 1 => "new, 1 line".to_owned(),
            (true, _) => format!("new, {} lines", self.added),
            (_, true) => "deleted".to_owned(),
            _ if self.note.is_some() => String::new(),
            _ => format!("+{} -{}", self.added, self.removed),
        };
        let why = self.rank.why();
        if !facts.is_empty() && !why.is_empty() {
            facts.push_str("  ");
        }
        facts.push_str(why);
        facts
    }
}

/// A path of a tool call or a snapshot, starting from the workspace unless it is
/// absolute. Part by part, since the long form of a path on Windows knows no `/`.
fn inside(workspace: &Utf8Path, path: &Utf8Path) -> Utf8PathBuf {
    if path.is_absolute() {
        return path.to_owned();
    }
    path.components()
        .filter(|part| *part != Utf8Component::CurDir)
        .fold(workspace.to_owned(), |path, part| path.join(part))
}

/// What the session changed at or under `under`, in the order worth reading.
///
/// With checkpoints that is whatever its turns changed, commands included, also
/// before the session was resumed. Without them only its file tools are known.
fn changes(
    host: &SessionHost,
    under: Option<&str>,
    running: bool,
) -> std::result::Result<Vec<Change>, String> {
    let workspace = host.context.workspace().to_owned();
    let limit = under.map(|path| {
        let path = Utf8Path::new(path.trim_end_matches('/'));
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            workspace.join(path)
        }
    });
    let wanted = |path: &Utf8Path| limit.as_ref().is_none_or(|limit| path.starts_with(limit));
    let shown = |path: &Utf8Path| {
        path.strip_prefix(&workspace).map_or_else(
            |_| path.to_string(),
            |relative| relative.as_str().replace('\\', "/"),
        )
    };
    let between = |path: &Utf8Path, old: &Held| {
        Change::between(path.to_owned(), shown(path), old, &Held::now(path))
    };
    let mut found: BTreeMap<Utf8PathBuf, Change> = BTreeMap::new();
    if let Some(checkpoints) = &host.undo.checkpoints {
        let changed = checkpoints
            .changed_files(running, LARGEST, SNAPSHOT_WAIT)
            .map_err(|error| format!("could not read the checkpoints: {}", error.message()))?;
        for (name, held) in changed {
            let path = inside(&workspace, Utf8Path::new(&name));
            if !wanted(&path) {
                continue;
            }
            let old = match held {
                None => Held::Absent,
                Some(Ok(bytes)) => Held::from_bytes(bytes),
                Some(Err(bytes)) => Held::too_large(bytes),
            };
            if let Some(change) = between(&path, &old) {
                found.insert(path, change);
            }
        }
    }
    // What no checkpoint holds, such as a file git ignores or one elsewhere.
    for (path, original) in &*lock_value(&host.undo.before) {
        // As the call named it, so often from the workspace on.
        let path = &inside(&workspace, path);
        if !wanted(path) || found.contains_key(path) {
            continue;
        }
        let old = match original {
            None => Held::Absent,
            Some(bytes) if bytes.len() > LARGEST => Held::too_large(bytes.len()),
            Some(bytes) => Held::from_bytes(bytes.clone()),
        };
        if let Some(change) = between(path, &old) {
            found.insert(path.clone(), change);
        }
    }
    if found.is_empty() {
        return Err(under.map_or_else(
            || "no changes in this session".to_owned(),
            |path| format!("no changes under {path}"),
        ));
    }
    let mut changes: Vec<Change> = found.into_values().collect();
    changes.sort_by(|a, b| (a.rank, &a.shown).cmp(&(b.rank, &b.shown)));
    changes.truncate(MOST_FILES);
    Ok(changes)
}

/// Said where only the file tools are known.
const COMMANDS_NOT_LISTED: &str = "without checkpoints, what commands changed is not listed here";

/// The changes as text, one entry for each file: `--- a/{path}` and
/// `+++ b/{path}`, or `/dev/null`, then the hunks with line numbers.
pub(super) fn diff_entries(
    host: &SessionHost,
    under: Option<&str>,
    running: bool,
) -> std::result::Result<Vec<Entry>, String> {
    let changes = changes(host, under, running)?;
    let mut entries: Vec<Entry> = changes
        .iter()
        .map(|change| {
            let label = |absent: bool, side: &str| {
                if absent {
                    "/dev/null".to_owned()
                } else {
                    format!("{side}/{}", change.shown)
                }
            };
            let why = change.rank.why();
            let why = if why.is_empty() {
                String::new()
            } else {
                format!("  ({why})")
            };
            Entry::notice(format!(
                "--- {}\n+++ {}{why}\n{}",
                label(change.created, "a"),
                label(change.deleted, "b"),
                change
                    .body(&DiffStyle::plain(), usize::from(host.width()), host.ascii)
                    .join("\n")
            ))
        })
        .collect();
    if host.undo.checkpoints.is_none() {
        entries.push(Entry::notice(COMMANDS_NOT_LISTED));
    }
    Ok(entries)
}

/// A place a comment can be made on: a file, or one of its lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Spot {
    file: usize,
    /// Counted over all hunks of the file; absent for the file itself.
    line: Option<usize>,
}

/// A row of the review and the place it stands for. The row between two hunks
/// and a comment stand for none.
struct Row {
    spot: Option<Spot>,
    text: String,
}

/// The colours of a review.
struct Paint {
    accent: String,
    dim: String,
    reset: &'static str,
    diff: DiffStyle,
    ascii: bool,
}

/// An open review: what is unfolded, where the reader is and what they said.
struct Review {
    changes: Vec<Change>,
    open: Vec<bool>,
    /// Whether a file changed after the user had closed it.
    again: Vec<bool>,
    comments: BTreeMap<Spot, String>,
    at: Spot,
    query: String,
    /// Whether commands may have changed more than is listed.
    partial: bool,
    /// The rows of each file at one width, which never change.
    bodies: BTreeMap<usize, Vec<String>>,
}

impl Review {
    /// A review with generated files closed, and those the user closed before
    /// that are still the same.
    fn new(changes: Vec<Change>, closed: &Closed) -> Self {
        let open = changes
            .iter()
            .map(|change| {
                change.rank != Rank::Generated && closed.get(&change.path) != Some(&change.mark)
            })
            .collect();
        let again = changes
            .iter()
            .map(|change| {
                closed
                    .get(&change.path)
                    .is_some_and(|mark| *mark != change.mark)
            })
            .collect();
        Self {
            changes,
            open,
            again,
            comments: BTreeMap::new(),
            at: Spot {
                file: 0,
                line: None,
            },
            query: String::new(),
            partial: false,
            bodies: BTreeMap::new(),
        }
    }

    /// Notes which files are closed, in the state they were read in.
    fn close(&self, closed: &mut Closed) {
        for (change, open) in self.changes.iter().zip(&self.open) {
            if *open {
                closed.remove(&change.path);
            } else if change.rank != Rank::Generated {
                closed.insert(change.path.clone(), change.mark);
            }
        }
    }

    /// The places the reader can go to, from top to bottom.
    fn spots(&self) -> Vec<Spot> {
        let mut spots = Vec::new();
        for (file, change) in self.changes.iter().enumerate() {
            spots.push(Spot { file, line: None });
            if self.open.get(file) == Some(&true) {
                spots.extend((0..change.lines.len()).map(|line| Spot {
                    file,
                    line: Some(line),
                }));
            }
        }
        spots
    }

    /// Goes `by` places down, or up when negative.
    fn step(&mut self, by: isize) {
        let spots = self.spots();
        let now = spots.iter().position(|spot| *spot == self.at).unwrap_or(0);
        let last = spots.len().saturating_sub(1);
        if let Some(spot) = spots.get(now.saturating_add_signed(by).min(last)) {
            self.at = *spot;
        }
    }

    /// Goes to the next place `wanted` accepts, or to the one before, and begins
    /// again at the other end. Returns whether there is one.
    fn seek(&mut self, back: bool, wanted: impl Fn(&Self, Spot) -> bool) -> bool {
        let spots = self.spots();
        let now = spots.iter().position(|spot| *spot == self.at).unwrap_or(0);
        let (before, after) = spots.split_at(now);
        let after = after.get(1..).unwrap_or_default();
        let found = if back {
            let round = before.iter().rev().chain(after.iter().rev());
            round.copied().find(|spot| wanted(self, *spot))
        } else {
            let round = after.iter().chain(before);
            round.copied().find(|spot| wanted(self, *spot))
        };
        if let Some(spot) = found {
            self.at = spot;
        }
        found.is_some()
    }

    fn text_at(&self, spot: Spot) -> &str {
        self.changes.get(spot.file).map_or("", |change| {
            spot.line.map_or(change.shown.as_str(), |line| {
                change.lines.get(line).map_or("", |line| line.text.as_str())
            })
        })
    }

    /// Whether a place is the first line of a hunk.
    fn starts_hunk(&self, spot: Spot) -> bool {
        let change = self.changes.get(spot.file);
        change
            .zip(spot.line)
            .is_some_and(|(change, line)| change.starts.binary_search(&line).is_ok())
    }

    /// Goes to the next match of the search, or without one to the next change.
    fn next(&mut self, back: bool) -> bool {
        if self.query.is_empty() {
            return self.seek(back, Self::starts_hunk);
        }
        let query = self.query.to_lowercase();
        self.seek(back, |review, spot| {
            review.text_at(spot).to_lowercase().contains(&query)
        })
    }

    /// Opens or closes the file the reader is in. After closing one they are on
    /// the next, since a file is closed when it has been read.
    fn toggle(&mut self) {
        let file = self.at.file;
        let Some(open) = self.open.get_mut(file) else {
            return;
        };
        *open = !*open;
        self.at.line = None;
        if !*open && file.saturating_add(1) < self.changes.len() {
            self.at.file = file.saturating_add(1);
        }
    }

    /// Closes every file, or opens them all when all are closed.
    fn toggle_all(&mut self) {
        let open = !self.open.contains(&true);
        self.open.fill(open);
        self.at.line = None;
    }

    /// The rows at `width` columns, and which of them the reader is on.
    fn rows(&mut self, width: usize, paint: &Paint) -> (Vec<Row>, usize) {
        let mut rows: Vec<Row> = Vec::new();
        if self.partial {
            rows.push(Row {
                spot: None,
                text: format!("  {}{COMMANDS_NOT_LISTED}{}", paint.dim, paint.reset),
            });
        }
        let mut here = 0;
        for (file, change) in self.changes.iter().enumerate() {
            let open = self.open.get(file) == Some(&true);
            let head = Spot { file, line: None };
            let mut place = |rows: &mut Vec<Row>, spot: Spot, text: &str| {
                let at = spot == self.at;
                let text = if at {
                    here = rows.len();
                    format!("{}> {}{text}", paint.accent, paint.reset)
                } else {
                    format!("  {text}")
                };
                rows.push(Row {
                    spot: Some(spot),
                    text,
                });
                let Some(comment) = self.comments.get(&spot) else {
                    return;
                };
                let bar = if paint.ascii { "|" } else { "\u{2502}" };
                for line in wrap(comment, width.saturating_sub(8).max(8)) {
                    rows.push(Row {
                        spot: None,
                        text: format!("      {}{bar} {line}{}", paint.accent, paint.reset),
                    });
                }
            };
            let sign = match (open, paint.ascii) {
                (true, false) => "\u{25be}",
                (false, false) => "\u{25b8}",
                (true, true) => "-",
                (false, true) => "+",
            };
            let mut facts = change.facts();
            if self.again.get(file) == Some(&true) {
                facts.push_str("  changed since you closed it");
            }
            let room = width.saturating_sub(str_width(&facts).saturating_add(6));
            let name = sanitize(&change.shown);
            let name = shorten_middle(&name, room.max(12), paint.ascii);
            let text = format!("{sign} {name}  {}{facts}", paint.dim);
            let text = truncate_to_width(&text, width.saturating_sub(2)).0;
            place(&mut rows, head, &format!("{text}{}", paint.reset));
            if !open {
                continue;
            }
            let body = self
                .bodies
                .entry(file)
                .or_insert_with(|| change.body(&paint.diff, width, paint.ascii));
            // One row for each line, and one between two hunks.
            let mut body = body.iter();
            let mut line = 0_usize;
            for (index, hunk) in change.hunks().enumerate() {
                if index > 0
                    && let Some(gap) = body.next()
                {
                    rows.push(Row {
                        spot: None,
                        text: gap.clone(),
                    });
                }
                for text in body.by_ref().take(hunk.len()) {
                    let spot = Spot {
                        file,
                        line: Some(line),
                    };
                    place(&mut rows, spot, text.strip_prefix("  ").unwrap_or(text));
                    line = line.saturating_add(1);
                }
            }
            rows.extend(body.map(|text| Row {
                spot: None,
                text: text.clone(),
            }));
        }
        (rows, here)
    }

    /// Names a place the way it is named to the agent.
    fn name(&self, spot: Spot) -> String {
        let Some(change) = self.changes.get(spot.file) else {
            return String::new();
        };
        match spot.line.and_then(|line| change.lines.get(line)) {
            None => change.shown.clone(),
            Some(Line { new: Some(new), .. }) => format!("{}:{new}", change.shown),
            Some(line) => format!(
                "{}, line {} before the change",
                change.shown,
                line.old.unwrap_or_default()
            ),
        }
    }

    /// Every change in full, for a pager.
    fn plain_text(&self) -> String {
        /// A line is only cut where nobody reads on.
        const WIDTH: usize = 1000;
        let mut text = String::new();
        for change in &self.changes {
            let _ = writeln!(text, "{}  {}", sanitize(&change.shown), change.facts());
            for row in change.body(&DiffStyle::plain(), WIDTH, true) {
                let _ = writeln!(text, "{}", row.trim_end());
            }
            text.push('\n');
        }
        text
    }

    /// The comments as a message, absent when there are none.
    fn message(&self) -> Option<String> {
        /// Longest part of a line quoted beside a comment.
        const QUOTED: usize = 160;
        if self.comments.is_empty() {
            return None;
        }
        let mut text = "Comments on the changes:\n".to_owned();
        for (spot, comment) in &self.comments {
            let _ = write!(text, "\n{}\n", sanitize(&self.name(*spot)));
            if spot.line.is_some() {
                let line = sanitize(self.text_at(*spot));
                let _ = writeln!(text, "> {}", truncate_to_width(line.trim(), QUOTED).0);
            }
            let _ = writeln!(text, "{comment}");
        }
        text.truncate(text.trim_end().len());
        Some(text)
    }
}

/// What the review reads keys for.
enum Mode {
    Browse,
    Search(String),
    Comment(String),
}

/// `/diff` in a terminal. Closing it puts the comments made into the draft,
/// where they can still be changed before they are sent.
pub(super) fn review(
    reader: &mut KeyReader,
    host: &SessionHost,
    under: Option<&str>,
    running: bool,
) -> std::result::Result<(), String> {
    let changes = changes(host, under, running)?;
    let mut review = Review::new(changes, &lock_value(&host.undo.closed));
    review.partial = host.undo.checkpoints.is_none();
    show(reader, host, review).map_err(|error| error.message().to_owned())
}

fn show(reader: &mut KeyReader, host: &SessionHost, mut review: Review) -> Result<()> {
    let size = || {
        host.refresh_size();
        let height = &host.screen.height;
        (
            host.width(),
            height.load(std::sync::atomic::Ordering::Relaxed),
        )
    };
    let theme = host.theme();
    let paint = Paint {
        accent: theme.sgr(Slot::Accent, host.depth),
        dim: theme.sgr(Slot::Dim, host.depth),
        reset: rune_term::engine::Style::RESET,
        diff: host.diff_style(),
        ascii: host.ascii,
    };
    let mut drawn = size();
    let mut surface = rune_term::frame::FrameSurface::new(drawn.0, drawn.1)?;
    let screen = TranscriptScreen::open(host);
    let mut mode = Mode::Browse;
    let mut notice: Option<String> = None;
    let mut top = 0_usize;
    let mut redraw = true;
    loop {
        let now = size();
        if now != drawn {
            drawn = now;
            surface = rune_term::frame::FrameSurface::new(drawn.0, drawn.1)?;
            review.bodies.clear();
            host.show(b"\x1b[2J");
            redraw = true;
        }
        let width = usize::from(drawn.0);
        let height = usize::from(drawn.1.saturating_sub(1)).max(1);
        if redraw {
            let (rows, here) = review.rows(width, &paint);
            // The comment under the line the reader is on is seen too.
            let below = rows
                .iter()
                .skip(here.saturating_add(1))
                .take_while(|row| row.spot.is_none())
                .count()
                .min(height / 2);
            top = top
                .max(
                    here.saturating_add(below)
                        .saturating_add(1)
                        .saturating_sub(height),
                )
                .min(here);
            let mut lines: Vec<String> = rows
                .into_iter()
                .skip(top)
                .take(height)
                .map(|row| row.text)
                .collect();
            lines.resize(height, String::new());
            let typed = |before: &str, text: &str| {
                // The end is what is being typed.
                let mut text = text;
                while str_width(before).saturating_add(str_width(text)) >= width.saturating_sub(1) {
                    let mut rest = text.chars();
                    if rest.next().is_none() {
                        break;
                    }
                    text = rest.as_str();
                }
                format!("{before}{text}\x1b[7m \x1b[0m")
            };
            let footer = match &mode {
                Mode::Search(query) => typed("/", query),
                Mode::Comment(text) => typed("comment: ", text),
                Mode::Browse => {
                    let text = notice
                        .clone()
                        .unwrap_or_else(|| match review.comments.len() {
                            0 => footer::fitted_hints(UiState::Review, width),
                            count => format!(
                                "{count} comment{}   q puts {} in your message",
                                if count == 1 { "" } else { "s" },
                                if count == 1 { "it" } else { "them" }
                            ),
                        });
                    format!("{}{text}{}", paint.dim, paint.reset)
                }
            };
            let target = rune_term::frame::compose(
                &rune_term::frame::Regions::new(&lines, &[footer]),
                drawn.0,
                drawn.1,
            )?;
            host.show(&surface.commit(&target)?.bytes);
        }
        let typing = !matches!(mode, Mode::Browse);
        let Some(action) = reader.poll_transcript(Duration::from_millis(50), typing) else {
            redraw = false;
            continue;
        };
        redraw = action != TranscriptAction::Ignored;
        if redraw {
            notice = None;
        }
        if let Mode::Search(text) | Mode::Comment(text) = &mut mode {
            match action {
                TranscriptAction::Char(c) => text.push(c),
                TranscriptAction::Backspace => {
                    text.pop();
                }
                TranscriptAction::Close => mode = Mode::Browse,
                TranscriptAction::Enter => match std::mem::replace(&mut mode, Mode::Browse) {
                    Mode::Search(query) => {
                        review.query = query;
                        if !review.query.is_empty() && !review.next(false) {
                            notice = Some(format!("no other line has `{}`", review.query));
                        }
                    }
                    Mode::Comment(text) if text.trim().is_empty() => {
                        review.comments.remove(&review.at);
                    }
                    Mode::Comment(text) => {
                        review.comments.insert(review.at, text.trim().to_owned());
                    }
                    Mode::Browse => {}
                },
                _ => {}
            }
            continue;
        }
        let page = isize::try_from(height.saturating_sub(2).max(1)).unwrap_or(1);
        match action {
            TranscriptAction::Close => break,
            TranscriptAction::Up => review.step(-1),
            TranscriptAction::Down => review.step(1),
            TranscriptAction::PageUp => review.step(page.saturating_neg()),
            TranscriptAction::PageDown => review.step(page),
            TranscriptAction::Top => review.step(isize::MIN),
            TranscriptAction::Bottom => review.step(isize::MAX),
            TranscriptAction::NextTool | TranscriptAction::PreviousTool => {
                let back = action == TranscriptAction::PreviousTool;
                review.seek(back, |_, spot| spot.line.is_none());
            }
            TranscriptAction::NextMatch => {
                review.next(false);
            }
            TranscriptAction::PreviousMatch => {
                review.next(true);
            }
            TranscriptAction::Enter | TranscriptAction::ToggleTool | TranscriptAction::Expand => {
                review.toggle();
            }
            TranscriptAction::ExpandAll => review.toggle_all(),
            TranscriptAction::Search => mode = Mode::Search(String::new()),
            TranscriptAction::Char('c') => {
                let before = review.comments.get(&review.at).cloned();
                mode = Mode::Comment(before.unwrap_or_default());
            }
            TranscriptAction::Pager => {
                let text = review.plain_text();
                if let Err(error) = reader.page(&text) {
                    notice = Some(format!("could not open a pager: {error}"));
                }
                host.show(b"\x1b[0m\x1b[2J\x1b[H\x1b[?25l");
                surface = rune_term::frame::FrameSurface::new(drawn.0, drawn.1)?;
            }
            TranscriptAction::Char(_) | TranscriptAction::Backspace | TranscriptAction::Ignored => {
            }
        }
    }
    drop(screen);
    review.close(&mut lock_value(&host.undo.closed));
    if let Some(message) = review.message() {
        reader.replace(&message);
    }
    Ok(())
}

#[cfg(test)]
mod tests;

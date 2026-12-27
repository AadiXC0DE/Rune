//! Files named in a prompt: the menu for `@`, paths completed with Tab, and the
//! lines a mention attaches.

use std::fmt::Write as _;

use camino::Utf8Path;
use rune_agent::turn;
use rune_term::input::KeyAction;
use rune_term::shell::Input;
use rune_term::theme::Slot;
use rune_tools::contract::ExecutionContext;

use super::completing::{
    COMPLETION_WINDOW, CommandCandidate, KEYS_FROM, MenuLook, completion_matches,
    completion_window, menu_window, room_for_list,
};
use super::text::{shorten_middle, styled};
use super::{SessionHost, lock_value};

impl SessionHost {
    /// Records a path for `@` ranking, when it lies in the workspace.
    pub(super) fn touch(&self, raw: &str) {
        if let Some(path) = workspace_relative(self.context.workspace(), raw) {
            lock_value(&self.touched).insert(path);
        }
    }

    /// Reads the names of the files again in the background, after they
    /// changed; returns whether a walk follows.
    pub(super) fn index_files(&self) -> bool {
        self.files.refresh(&lock_value(&self.touched))
    }

    /// Records the paths a finished file tool named.
    pub(super) fn touch_tool_paths(&self, call: &turn::PreparedCall) {
        let arguments: serde_json::Value =
            serde_json::from_str(&call.arguments).unwrap_or_default();
        let paths = match call.name.as_str() {
            "read_file" | "edit_file" | "write_file" => arguments
                .get("path")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .into_iter()
                .collect(),
            "apply_patch" => arguments
                .get("input")
                .and_then(serde_json::Value::as_str)
                .map(rune_tools::apply_patch::paths)
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        for path in paths {
            self.touch(&path);
        }
    }
}

/// Returns true when a prompt names a path or a file, such as `src/x` or
/// `notes.md`, without an `@` mention.
pub(super) fn names_a_file_without_a_mention(text: &str) -> bool {
    if text.contains('@') {
        return false;
    }
    text.split_whitespace().any(|token| {
        let token = token
            .trim_matches(|ch: char| matches!(ch, ',' | ';' | ':' | '(' | ')' | '"' | '\'' | '`'));
        token.contains('/')
            || token.rsplit_once('.').is_some_and(|(stem, extension)| {
                !stem.is_empty()
                    && (1..=6).contains(&extension.len())
                    && extension.chars().all(|ch| ch.is_ascii_alphanumeric())
                    && extension.chars().any(|ch| ch.is_ascii_alphabetic())
            })
    })
}

/// A filesystem menu is opened only by Tab and discarded when the draft changes.
#[allow(clippy::too_many_arguments)]
pub(super) fn path_key(
    commands: &[CommandCandidate<'_>],
    key: KeyAction,
    reader: &mut rune_term::input::KeyReader,
    paths: &mut Option<crate::path_completion::Paths>,
    selected: &mut usize,
    context: &ExecutionContext,
    limits: &rune_tools::workspace::FileLimits,
    files: &crate::file_index::SharedIndex,
) -> bool {
    if let Some(open) = paths {
        match key {
            KeyAction::Submit | KeyAction::Complete => {
                if let Some(chosen) = open.matches.get(*selected) {
                    reader.complete_path(open.range.clone(), chosen);
                }
                *paths = None;
                *selected = 0;
                return true;
            }
            KeyAction::Up | KeyAction::Down => {
                *selected = if key == KeyAction::Up {
                    selected.saturating_sub(1)
                } else {
                    selected
                        .saturating_add(1)
                        .min(open.matches.len().saturating_sub(1))
                };
                return true;
            }
            KeyAction::Escape => {
                *paths = None;
                *selected = 0;
                return true;
            }
            _ => *paths = None,
        }
    }
    if key != KeyAction::Complete
        || completion_matches(commands, reader.line()) > 0
        || matches!(Input::parse(reader.line()), Input::Command { .. })
    {
        return false;
    }
    let snapshot = files.snapshot_since();
    let choices = crate::path_completion::Paths::collect_since(
        reader.line(),
        reader.cursor_byte(),
        context,
        limits,
        snapshot
            .as_ref()
            .map(|(paths, started)| (paths.as_slice(), Some(*started))),
    );
    *selected = 0;
    if choices.matches.len() == 1 {
        if let Some(chosen) = choices.matches.first() {
            reader.complete_path(choices.range, chosen);
        }
    } else if !choices.matches.is_empty() {
        *paths = Some(choices);
    }
    true
}

pub(super) fn path_completion_rows(
    paths: &crate::path_completion::Paths,
    selected: usize,
    look: &MenuLook,
    room: usize,
) -> Vec<String> {
    let (theme, depth) = (&look.theme, look.depth);
    let (all_rows, room) = (room, room_for_list(room));
    let count = paths.matches.len();
    let window = completion_window(count, selected, menu_window(count, COMPLETION_WINDOW, room));
    let accent = theme.sgr(Slot::Accent, depth);
    let dim = theme.sgr(Slot::Dim, depth);
    let mut rows: Vec<_> = window
        .clone()
        .filter_map(|index| {
            paths.matches.get(index).map(|path| {
                let path = shorten_middle(path, look.width.saturating_sub(3), look.ascii);
                if index == selected {
                    styled(&accent, &format!("> {path}"))
                } else {
                    format!("  {path}")
                }
            })
        })
        .collect();
    if count > window.len() && rows.len() < room {
        rows.push(styled(
            &dim,
            &format!(
                "  {}-{} of {count}",
                window.start.saturating_add(1),
                window.end
            ),
        ));
    }
    if all_rows >= KEYS_FROM {
        rows.push(look.keys("enter take", &[]));
    }
    rows
}

/// Paths a menu ranks for one `@` mention.
const MENTION_LIMIT: usize = 50;

/// How often an open `@` menu looks for an index build it waits for.
pub(super) const INDEX_POLL: std::time::Duration = std::time::Duration::from_millis(100);

/// The `@` token ending at the caret: its range and the query typed after `@`.
///
/// The `@` must start the line or follow whitespace, so an email address
/// stays text.
fn mention_at(line: &str, caret: usize) -> Option<(std::ops::Range<usize>, &str)> {
    let head = line.get(..caret)?;
    let start = head
        .char_indices()
        .rev()
        .find(|(_, ch)| ch.is_whitespace())
        .map_or(0, |(at, ch)| at.saturating_add(ch.len_utf8()));
    let query = head.get(start..)?.strip_prefix('@')?;
    let end = line
        .get(caret..)?
        .find(char::is_whitespace)
        .map_or(line.len(), |offset| caret.saturating_add(offset));
    Some((start..end, query))
}

/// The open `@` menu.
#[derive(Debug)]
pub(super) struct Mentions {
    range: std::ops::Range<usize>,
    query: String,
    /// The paths that were ranked, to rank them once for each query.
    paths: Option<std::sync::Arc<Vec<String>>>,
    /// `None` until the first index build finishes.
    matches: Option<Vec<String>>,
    truncated: bool,
    /// Nothing matches, and the folder is being read once more.
    looking: bool,
    /// It was read once more for this menu.
    looked: bool,
    /// The folder is being read again, which may change what matches.
    reading: bool,
}

impl Mentions {
    #[cfg(test)]
    fn at(host: &SessionHost, line: &str, caret: usize) -> Option<Self> {
        Self::follow(None, host, line, caret)
    }

    /// The menu for the `@` token at the caret, `before` being the one drawn
    /// last. The index is read again, never waited for, when the menu opens, unless
    /// that takes long and it is not old, and once for each menu when nothing in it matches: the file
    /// may have been made a moment ago.
    pub(super) fn follow(
        before: Option<Self>,
        host: &SessionHost,
        line: &str,
        caret: usize,
    ) -> Option<Self> {
        let (range, query) = mention_at(line, caret)?;
        if before.is_none() {
            host.files.refresh_if_stale(&lock_value(&host.touched));
        }
        // Asked before the paths are read, so a build that lands in between is
        // seen by the next look.
        let building = host.files.building();
        let paths = host.files.snapshot();
        let same = |menu: &Self| match (&menu.paths, &paths) {
            (Some(old), Some(new)) => menu.query == query && std::sync::Arc::ptr_eq(old, new),
            _ => false,
        };
        let looked = before.as_ref().is_some_and(|menu| menu.looked);
        let matches = match before {
            Some(menu) if same(&menu) => menu.matches,
            _ => paths.as_ref().map(|paths| {
                let touched = lock_value(&host.touched);
                crate::file_index::rank(paths, query, &touched, MENTION_LIMIT)
            }),
        };
        let empty = matches.as_ref().is_some_and(Vec::is_empty);
        // The walk asked for here may end before the next line runs, and what is
        // shown is from before it: the menu looks once more either way.
        let walks = empty && !looked && host.index_files();
        Some(Self {
            range,
            query: query.to_owned(),
            paths,
            looking: walks || (empty && building),
            looked: looked || empty,
            reading: building,
            matches,
            truncated: host.files.truncated(),
        })
    }

    /// Whether what is shown may change without a key.
    pub(super) const fn waits(&self) -> bool {
        self.matches.is_none() || self.looking || self.reading
    }
}

pub(super) fn mention_rows(
    menu: &Mentions,
    selected: usize,
    look: &MenuLook,
    room: usize,
) -> Vec<String> {
    let Some(matches) = &menu.matches else {
        return vec![look.dim("  indexing files...")];
    };
    if matches.is_empty() {
        let text = if menu.looking {
            format!("  looking for new files that match @{}...", menu.query)
        } else if menu.truncated {
            // One beyond them may well be there.
            format!(
                "  no file matches @{} among the first {}",
                menu.query,
                crate::file_index::INDEX_CAP
            )
        } else {
            format!("  no file matches @{}", menu.query)
        };
        return vec![look.dim(&text)];
    }
    let paths = crate::path_completion::Paths {
        range: menu.range.clone(),
        matches: matches.clone(),
    };
    let mut rows = path_completion_rows(&paths, selected, look, room);
    if menu.truncated && rows.len() < room {
        // Above the keys, where there is a row of them.
        let at = rows.len().saturating_sub(usize::from(room >= KEYS_FROM));
        let note = format!("  index stopped at {} files", crate::file_index::INDEX_CAP);
        rows.insert(at, look.dim(&note));
    }
    rows
}

/// The text a chosen path becomes. A directory keeps the menu open on its
/// children, so no space follows it.
fn mention_text(path: &str) -> String {
    let body = if path.contains(' ') {
        format!("'{}'", path.replace('\'', "'\\''"))
    } else {
        path.to_owned()
    };
    if path.ends_with('/') {
        format!("@{body}")
    } else {
        format!("@{body} ")
    }
}

/// Keys while the `@` menu is open; returns whether the key was used.
///
/// Escape closes the menu over the draft it was pressed on, which is kept.
pub(super) fn mention_key(
    key: KeyAction,
    reader: &mut rune_term::input::KeyReader,
    menu: &Mentions,
    selected: &mut usize,
    dismissed: &mut Option<String>,
) -> bool {
    let count = menu.matches.as_ref().map_or(0, Vec::len);
    match key {
        KeyAction::Up => {
            *selected = selected.saturating_sub(1);
            true
        }
        KeyAction::Down => {
            *selected = selected.saturating_add(1).min(count.saturating_sub(1));
            true
        }
        KeyAction::Submit | KeyAction::Complete => {
            let Some(chosen) = menu.matches.as_ref().and_then(|paths| paths.get(*selected)) else {
                // Enter with nothing to choose sends the draft as typed.
                return key == KeyAction::Complete;
            };
            reader.complete_path(menu.range.clone(), &mention_text(chosen));
            *selected = 0;
            true
        }
        KeyAction::Escape => {
            *dismissed = Some(reader.line().to_owned());
            *selected = 0;
            true
        }
        _ => false,
    }
}

/// Lines of one file a mention may attach.
const MAX_MENTION_LINES: usize = 400;

/// Bytes of one file a mention reads to find its lines.
const MAX_MENTION_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// Splits `path#12`, `path#12-40` or `path#12-` into the path and its line
/// range, first line and optional last line, counted from one. A suffix that
/// is not a range is part of the path.
pub(super) fn split_line_range(mention: &str) -> (&str, Option<(usize, Option<usize>)>) {
    let Some((path, suffix)) = mention.rsplit_once('#') else {
        return (mention, None);
    };
    let (first, last) = match suffix.split_once('-') {
        Some((first, "")) => (first, None),
        Some((first, last)) => (first, Some(last)),
        None => (suffix, Some(suffix)),
    };
    let parse = |text: &str| text.parse::<usize>().ok().filter(|line| *line > 0);
    match (parse(first), last.map(parse)) {
        (Some(first), None) => (path, Some((first, None))),
        (Some(first), Some(Some(last))) if last >= first => (path, Some((first, Some(last)))),
        _ => (mention, None),
    }
}

/// The lines a mention names, as a block that rides on the next prompt, or
/// `None` when the path is outside the workspace, unreadable or the range is
/// past its end.
pub(super) fn line_range_block(
    workspace: &Utf8Path,
    path: &str,
    (first, last): (usize, Option<usize>),
) -> Option<String> {
    use std::io::Read as _;
    let relative = Utf8Path::new(path);
    if relative.is_absolute()
        || relative
            .components()
            .any(|part| matches!(part, camino::Utf8Component::ParentDir))
    {
        return None;
    }
    let mut bytes = Vec::new();
    std::fs::File::open(workspace.join(relative))
        .ok()?
        .take(MAX_MENTION_FILE_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    if first > lines.len() {
        return None;
    }
    let end = last.unwrap_or(lines.len()).min(lines.len());
    let shown_end = end.min(first.saturating_add(MAX_MENTION_LINES).saturating_sub(1));
    let mut block = format!("The user attached lines {first} to {shown_end} of {path}:\n```\n");
    for (number, line) in lines
        .iter()
        .enumerate()
        .take(shown_end)
        .skip(first.saturating_sub(1))
    {
        let _ = writeln!(block, "{:>5}  {line}", number.saturating_add(1));
    }
    block.push_str("```");
    if shown_end < end {
        let _ = write!(
            block,
            "\n(lines {} to {end} were left out; read the file for them)",
            shown_end.saturating_add(1)
        );
    }
    Some(block)
}

/// Every path mentioned with `@` at a word start, unquoted.
pub(super) fn mentions(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut rest = text;
    let mut at_start = true;
    while let Some(ch) = rest.chars().next() {
        let width = ch.len_utf8();
        if ch == '@' && at_start {
            let token = rest.get(width..).unwrap_or_default();
            let (path, used) = if let Some(quoted) = token.strip_prefix('\'') {
                let close = quoted.find('\'').unwrap_or(quoted.len());
                (
                    quoted.get(..close).unwrap_or_default(),
                    close.saturating_add(2),
                )
            } else {
                let end = token.find(char::is_whitespace).unwrap_or(token.len());
                (token.get(..end).unwrap_or_default(), end)
            };
            if !path.is_empty() {
                found.push(path.to_owned());
            }
            rest = token.get(used.min(token.len())..).unwrap_or_default();
            at_start = false;
            continue;
        }
        at_start = ch.is_whitespace();
        rest = rest.get(width..).unwrap_or_default();
    }
    found
}

/// The workspace-relative form of a path a tool or a mention named.
fn workspace_relative(workspace: &Utf8Path, raw: &str) -> Option<String> {
    let path = Utf8Path::new(raw);
    let relative = if path.is_absolute() {
        path.strip_prefix(workspace).ok()?
    } else {
        path
    };
    let mut parts = Vec::new();
    for component in relative.components() {
        match component {
            camino::Utf8Component::Normal(part) => parts.push(part),
            camino::Utf8Component::CurDir => {}
            _ => return None,
        }
    }
    if parts.is_empty() {
        return None;
    }
    let mut joined = parts.join("/");
    if raw.ends_with('/') {
        joined.push('/');
    }
    Some(joined)
}

#[cfg(test)]
mod tests {
    use camino::Utf8PathBuf;

    use super::*;
    use crate::session::completing::command_candidates;
    use crate::session::test_support::{capture_output, test_host};

    #[test]
    fn a_prompt_naming_a_file_offers_the_mention_hint() {
        assert!(names_a_file_without_a_mention("look at src/main.rs please"));
        assert!(names_a_file_without_a_mention("fix notes.md"));
        assert!(names_a_file_without_a_mention("edit (Cargo.toml)"));
        assert!(!names_a_file_without_a_mention("look at @src/main.rs"));
        assert!(!names_a_file_without_a_mention("version 1.2 is out."));
        assert!(!names_a_file_without_a_mention("hello there."));
        let host = test_host();
        let bytes = capture_output(&host);
        host.offer_hint(crate::hints::Hint::Mention);
        host.offer_hint(crate::hints::Hint::Transcript);
        let written = String::from_utf8_lossy(&bytes.lock().expect("bytes")).into_owned();
        // One hint per turn.
        assert!(written.contains("tip: @ mentions a file"), "{written}");
        assert!(!written.contains("ctrl-o opens"), "{written}");
    }

    #[test]
    fn path_menus_scroll_with_the_selection_and_keep_within_available_rows() {
        let paths = crate::path_completion::Paths {
            range: 5..7,
            matches: (0..15)
                .map(|index| format!("'fixture {index:02}.txt'"))
                .collect(),
        };
        for selected in 0..paths.matches.len() {
            for room in 1..=8 {
                let rows = path_completion_rows(&paths, selected, &MenuLook::plain(), room);
                assert!(rows.len() <= room);
                assert!(
                    rows.contains(&format!("> {}", paths.matches[selected])),
                    "{rows:?}"
                );
                assert!(rows.iter().all(|row| !row.contains('\u{1b}')));
            }
        }
        assert!(path_completion_rows(&paths, 0, &MenuLook::plain(), 0).is_empty());
    }

    #[test]
    fn tab_completes_one_match_without_opening_a_menu_or_changing_slash_commands() {
        let commands = command_candidates(&[]);
        let temp = tempfile::tempdir().expect("workspace");
        let root = Utf8PathBuf::from_path_buf(temp.path().to_owned()).expect("UTF-8");
        std::fs::write(root.join("fixture space.txt"), "fixture").expect("file");
        let context = ExecutionContext::new(root);
        let limits = rune_tools::workspace::FileLimits::default();
        let mut reader = rune_term::input::KeyReader::new();
        let mut paths = None;
        let mut selected = 0;
        reader.replace("read ./fi");
        assert!(path_key(
            &commands,
            KeyAction::Complete,
            &mut reader,
            &mut paths,
            &mut selected,
            &context,
            &limits,
            &crate::file_index::SharedIndex::default(),
        ));
        assert_eq!(reader.line(), "read './fixture space.txt'");
        assert!(paths.is_none());
        for line in ["/mod", "/help fixture", "/zzz"] {
            reader.replace(line);
            assert!(!path_key(
                &commands,
                KeyAction::Complete,
                &mut reader,
                &mut paths,
                &mut selected,
                &context,
                &limits,
                &crate::file_index::SharedIndex::default(),
            ));
            assert_eq!(reader.line(), line);
        }
    }

    #[test]
    fn mention_needs_a_word_start() {
        assert_eq!(mention_at("@mai", 4), Some((0..4, "mai")));
        assert_eq!(mention_at("look at @mai", 12), Some((8..12, "mai")));
        assert_eq!(mention_at("look at @", 9), Some((8..9, "")));
        assert_eq!(mention_at("look\t@src/ma", 12), Some((5..12, "src/ma")));
        assert_eq!(mention_at("@src/main.rs next", 4), Some((0..12, "src")));
        assert_eq!(mention_at("mail a@b", 8), None);
        assert_eq!(mention_at("@src/main.rs ", 13), None);
        assert_eq!(mention_at("look", 4), None);
        assert_eq!(
            mentions("read @src/main.rs, a@b.c and @'my file.txt' @"),
            ["src/main.rs,", "my file.txt"]
        );
        assert_eq!(mention_text("src/main.rs"), "@src/main.rs ");
        assert_eq!(mention_text("my file.txt"), "@'my file.txt' ");
        assert_eq!(mention_text("src/"), "@src/");
    }

    #[test]
    fn choosing_a_directory_keeps_the_menu_open() {
        let mut host = test_host();
        host.files = crate::file_index::SharedIndex::from_paths(
            [
                "docs/",
                "docs/guide.md",
                "src/",
                "src/lib.rs",
                "src/main.rs",
            ]
            .map(str::to_owned)
            .to_vec(),
        );
        let mut reader = rune_term::input::KeyReader::line_mode();
        let mut selected = 0;
        let mut dismissed = None;
        reader.replace("look at @sr");
        let menu = Mentions::at(&host, reader.line(), reader.cursor_byte()).expect("menu");
        assert_eq!(
            menu.matches.as_deref(),
            Some(&["src/", "src/lib.rs", "src/main.rs"].map(str::to_owned)[..])
        );
        assert!(mention_key(
            KeyAction::Submit,
            &mut reader,
            &menu,
            &mut selected,
            &mut dismissed
        ));
        assert_eq!(reader.line(), "look at @src/");
        let menu = Mentions::at(&host, reader.line(), reader.cursor_byte()).expect("still open");
        assert_eq!(
            menu.matches.as_deref(),
            Some(&["src/lib.rs", "src/main.rs"].map(str::to_owned)[..])
        );
        assert!(mention_key(
            KeyAction::Down,
            &mut reader,
            &menu,
            &mut selected,
            &mut dismissed
        ));
        assert!(mention_key(
            KeyAction::Complete,
            &mut reader,
            &menu,
            &mut selected,
            &mut dismissed
        ));
        assert_eq!(reader.line(), "look at @src/main.rs ");
        assert!(Mentions::at(&host, reader.line(), reader.cursor_byte()).is_none());

        reader.replace("look at @zz");
        let menu = Mentions::at(&host, reader.line(), reader.cursor_byte()).expect("menu");
        assert_eq!(
            mention_rows(&menu, 0, &MenuLook::plain(), 8),
            ["  no file matches @zz"]
        );
        assert!(!mention_key(
            KeyAction::Submit,
            &mut reader,
            &menu,
            &mut selected,
            &mut dismissed
        ));
        assert!(mention_key(
            KeyAction::Escape,
            &mut reader,
            &menu,
            &mut selected,
            &mut dismissed
        ));
        assert_eq!(reader.line(), "look at @zz");
        assert_eq!(dismissed.as_deref(), Some("look at @zz"));

        host.files = crate::file_index::SharedIndex::default();
        let menu = Mentions::at(&host, "@a", 2).expect("menu");
        assert!(menu.waits());
        assert_eq!(
            mention_rows(&menu, 0, &MenuLook::plain(), 8),
            ["  indexing files..."]
        );
    }

    #[test]
    fn a_file_made_a_moment_ago_is_looked_for_once() {
        let temp = tempfile::tempdir().expect("fixture");
        let root = Utf8PathBuf::from_path_buf(temp.path().to_owned()).expect("UTF-8");
        std::fs::write(root.join("app.py"), "").expect("file");
        let mut host = test_host();
        host.files = crate::file_index::SharedIndex::start(root.clone());
        host.files.wait();

        // Without the row of its keys.
        let rows = |menu: &Mentions| mention_rows(menu, 0, &MenuLook::plain(), KEYS_FROM - 1);
        let follow = |before, line: &str| Mentions::follow(before, &host, line, line.len());
        // A name that is there is shown at once. The folder is read beside it, for
        // others that match.
        let menu = follow(None, "@app").expect("menu");
        assert!(!menu.looked);
        assert_eq!(rows(&menu), ["> app.py"]);
        host.files.wait();
        std::fs::write(root.join("later.txt"), "").expect("file");
        let menu = follow(Some(menu), "@lat").expect("menu");
        assert!(menu.waits() && menu.looked, "{menu:?}");
        assert_eq!(rows(&menu), ["  looking for new files that match @lat..."]);
        host.files.wait();
        let menu = follow(Some(menu), "@lat").expect("menu");
        assert_eq!(rows(&menu), ["> later.txt"]);

        // Once for a menu: what is typed on does not walk again.
        let menu = follow(Some(menu), "@lazz").expect("menu");
        assert!(!menu.waits() && !host.files.building(), "{menu:?}");
        assert_eq!(rows(&menu), ["  no file matches @lazz"]);
        let mut menu = follow(None, "@lazz").expect("menu");
        assert!(menu.waits());
        (menu.looking, menu.truncated) = (false, true);
        assert_eq!(
            rows(&menu),
            ["  no file matches @lazz among the first 50000"]
        );
    }

    #[test]
    fn finished_file_tools_and_mentions_are_touched() {
        let host = test_host();
        for (name, arguments) in [
            ("read_file", r#"{"path":"/tmp/src/main.rs"}"#),
            ("edit_file", r#"{"path":"./docs/guide.md"}"#),
            ("grep_files", r#"{"path":"ignored.rs"}"#),
            ("write_file", r#"{"path":"/elsewhere/x.rs"}"#),
            (
                "apply_patch",
                r#"{"input":"*** Begin Patch\n*** Add File: notes.txt\n+hi\n*** End Patch\n"}"#,
            ),
        ] {
            host.touch_tool_paths(&turn::PreparedCall {
                id: "call".to_owned(),
                name: name.to_owned(),
                arguments: arguments.to_owned(),
            });
        }
        host.touch("../outside.rs");
        host.touch("src/");
        // `/tmp/src/main.rs` is inside the `/tmp` workspace only where a path
        // starting with `/` is absolute.
        let mut expected: rune_core::SortedSet<String> = ["docs/guide.md", "notes.txt", "src/"]
            .map(str::to_owned)
            .into_iter()
            .collect();
        if cfg!(unix) {
            expected.insert("src/main.rs".to_owned());
        }
        assert_eq!(*lock_value(&host.touched), expected);
    }

    #[test]
    fn a_mention_suffix_names_a_line_range() {
        assert_eq!(
            split_line_range("src/a.rs#12"),
            ("src/a.rs", Some((12, Some(12))))
        );
        assert_eq!(
            split_line_range("src/a.rs#12-40"),
            ("src/a.rs", Some((12, Some(40))))
        );
        assert_eq!(
            split_line_range("src/a.rs#12-"),
            ("src/a.rs", Some((12, None)))
        );
        // Anything else is part of the path.
        for plain in ["src/a.rs", "notes#draft", "a#0", "a#5-2", "a#-3", "a#x-y"] {
            assert_eq!(split_line_range(plain), (plain, None), "{plain}");
        }
    }

    #[test]
    fn a_line_range_attaches_numbered_lines_from_the_workspace() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_owned()).expect("utf8");
        std::fs::create_dir(root.join("src")).expect("dir");
        let body = (1..=10).fold(String::new(), |mut text, n| {
            let _ = writeln!(text, "line {n}");
            text
        });
        std::fs::write(root.join("src/a.rs"), body).expect("file");

        let block = line_range_block(&root, "src/a.rs", (3, Some(4))).expect("block");
        assert_eq!(
            block,
            "The user attached lines 3 to 4 of src/a.rs:\n```\n    3  line 3\n    4  line 4\n```"
        );
        let open = line_range_block(&root, "src/a.rs", (9, None)).expect("to the end");
        assert!(
            open.contains("    9  line 9\n   10  line 10\n```"),
            "{open}"
        );
        let clamped = line_range_block(&root, "src/a.rs", (8, Some(99))).expect("clamped");
        assert!(
            clamped.starts_with("The user attached lines 8 to 10 of"),
            "{clamped}"
        );

        // Past the end, outside the workspace, or missing: nothing is attached.
        assert_eq!(line_range_block(&root, "src/a.rs", (11, None)), None);
        assert_eq!(line_range_block(&root, "../a.rs", (1, None)), None);
        assert_eq!(line_range_block(&root, "missing.rs", (1, None)), None);

        // A long range is cut, and the block says how to get the rest.
        let long = (1..=1_000).fold(String::new(), |mut text, n| {
            let _ = writeln!(text, "l{n}");
            text
        });
        std::fs::write(root.join("long.txt"), long).expect("long");
        let cut = line_range_block(&root, "long.txt", (1, None)).expect("cut");
        assert!(
            cut.starts_with("The user attached lines 1 to 400 of long.txt"),
            "{cut}"
        );
        assert!(
            cut.ends_with("(lines 401 to 1000 were left out; read the file for them)"),
            "{cut}"
        );
    }
}

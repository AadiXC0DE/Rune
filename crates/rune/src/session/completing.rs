//! Completing a slash command and its values while they are typed.

use camino::Utf8PathBuf;
use rune_core::config::PermissionMode;
use rune_core::paths::Paths;
use rune_term::input::KeyAction;
use rune_term::theme::{ColorDepth, Slot, Theme};
use rune_term::transcript;

use super::models::accepted_efforts;
use super::text::{shorten, styled};
use super::theme::theme_names;
use super::{SessionHost, lock_value};
use crate::session_log;

/// Returns the command the dropdown is offering, when it is open.
///
/// The rows are already rendered, so the count comes from the table rather than
/// from the text of a row: a row carries styling and a description, and parsing
/// either back out would be the wrong way round.
pub(super) fn open_completion<'a>(
    commands: &[CommandCandidate<'a>],
    line: &str,
    rows: &[String],
    selected: usize,
) -> Option<CommandCandidate<'a>> {
    if rows.is_empty() {
        return None;
    }
    let matches = matching_commands(commands, line);
    matches.get(selected).copied()
}

/// How many completions are shown at once.
///
/// A short window keeps the list from swallowing the screen: a bare slash
/// matches every command, and drawing all of them would push the transcript
/// away for a list a reader only ever takes the top few rows of.
pub const COMPLETION_WINDOW: usize = 8;

/// Returns the range of matches on screen for a selection.
///
/// The window scrolls only once the selection reaches its edge and then follows
/// the selection, so growing the selection moves the highlight down a fixed
/// screen until the window has to move, rather than the list jumping on every
/// key.
#[must_use]
pub fn completion_window(count: usize, selected: usize, window: usize) -> std::ops::Range<usize> {
    if window == 0 {
        return 0..0;
    }
    if count <= window {
        return 0..count;
    }
    // The last screenful is the floor, so the list can scroll to its end.
    let last_start = count.saturating_sub(window);
    let selected = selected.min(count.saturating_sub(1));
    // Start far enough back that the selection sits on the last row of the
    // window once it has moved past the first screenful.
    let start = selected
        .saturating_add(1)
        .saturating_sub(window)
        .min(last_start);
    start..start.saturating_add(window)
}

/// Leaves a row for the position indicator whenever a long list has room.
pub(super) fn menu_window(count: usize, maximum: usize, room: usize) -> usize {
    let window = maximum.min(room);
    let position_row = usize::from(count > window && room > 1);
    window.min(room.saturating_sub(position_row))
}

/// How a menu is drawn.
pub(super) struct MenuLook {
    pub(super) theme: Theme,
    pub(super) depth: ColorDepth,
    /// Columns of the terminal.
    pub(super) width: usize,
    pub(super) ascii: bool,
}

impl SessionHost {
    /// How menus are drawn in this session.
    pub(super) fn menu_look(&self) -> MenuLook {
        MenuLook {
            theme: self.theme(),
            depth: self.depth,
            width: usize::from(self.width()),
            ascii: self.ascii,
        }
    }
}

impl MenuLook {
    /// 80 columns without colours.
    #[cfg(test)]
    pub(super) fn plain() -> Self {
        Self {
            theme: Theme::no_color(),
            depth: ColorDepth::None,
            width: 80,
            ascii: false,
        }
    }

    /// This text in the grey of keys and notes.
    pub(super) fn dim(&self, text: &str) -> String {
        styled(&self.theme.sgr(Slot::Dim, self.depth), text)
    }

    /// The row of keys under a list, dim.
    pub(super) fn keys(&self, enter: &str, more: &[&str]) -> String {
        let width = self.width.saturating_sub(1);
        let keys = rune_term::footer::list_keys(enter, more, "esc back", width, self.ascii);
        self.dim(&keys)
    }
}

/// Rows a list needs before its keys get one of them.
pub(super) const KEYS_FROM: usize = 4;

/// Takes the row of the keys from the room of a list, where it is there.
pub(super) fn room_for_list(max_rows: usize) -> usize {
    max_rows.saturating_sub(usize::from(max_rows >= KEYS_FROM))
}

/// A borrowed view of a builtin or discovered command for the idle menu.
#[derive(Clone, Copy, Debug)]
pub(super) struct CommandCandidate<'a> {
    pub(super) name: &'a str,
    arguments: &'a str,
    summary: &'a str,
    /// The command this is another name of. It is offered once more is typed than
    /// both names begin with.
    alias_of: Option<&'a str>,
}

/// Keeps builtin order and appends discovered commands in discovery order.
/// Builtins take precedence in the dispatcher, so do not offer their names twice.
pub(super) fn command_candidates(
    custom: &[rune_context::commands::Command],
) -> Vec<CommandCandidate<'_>> {
    rune_term::commands::BUILTINS
        .iter()
        .map(|command| CommandCandidate {
            name: command.name,
            arguments: command.arguments,
            summary: command.summary,
            alias_of: None,
        })
        .chain(
            custom
                .iter()
                .filter(|command| rune_term::commands::find(&command.name).is_none())
                .map(|command| CommandCandidate {
                    name: &command.name,
                    arguments: command.argument_hint.as_deref().unwrap_or_default(),
                    summary: &command.description,
                    alias_of: None,
                }),
        )
        .chain(
            rune_term::commands::ALIASES
                .iter()
                .filter(|(alias, _)| !custom.iter().any(|command| command.name == *alias))
                .filter_map(|(alias, target)| {
                    let command = rune_term::commands::find(target)?;
                    Some(CommandCandidate {
                        name: alias,
                        arguments: command.arguments,
                        summary: command.summary,
                        alias_of: Some(target),
                    })
                }),
        )
        .collect()
}

/// Rendering, navigation and acceptance all use the same matches: prefix
/// matches first, then names holding the typed characters in order.
fn matching_commands<'a>(
    commands: &[CommandCandidate<'a>],
    line: &str,
) -> Vec<CommandCandidate<'a>> {
    let Some(word) = slash_word(line) else {
        return Vec::new();
    };
    let names: Vec<&str> = commands.iter().map(|command| command.name).collect();
    rune_term::commands::fuzzy_rank(word, &names)
        .into_iter()
        .filter_map(|index| commands.get(index).copied())
        .filter(|command| {
            command
                .alias_of
                .is_none_or(|target| command.name.starts_with(word) && !target.starts_with(word))
        })
        .collect()
}

/// Returns the rows showing what can be typed next.
///
/// Drawn while a slash command is being typed, from the builtins and discovered
/// commands also used by help and the dispatcher.
/// The row under the cursor is marked and coloured; every row carries the line
/// that describes the command, which is what makes the list usable without
/// trying each name.
///
/// Only a window of the matches is drawn, and a row saying how far through the
/// list the window is sits under it, so a reader can tell a short list from the
/// top of a long one.
///
/// Returns an empty list when the line is not a command being typed, so a
/// caller can pass every keystroke without checking first.
pub(super) fn completion_rows(
    commands: &[CommandCandidate<'_>],
    line: &str,
    selected: usize,
    look: &MenuLook,
    max_rows: usize,
) -> Vec<String> {
    if max_rows == 0 {
        return Vec::new();
    }
    let matches = matching_commands(commands, line);
    if matches.is_empty() {
        return Vec::new();
    }
    let (all_rows, max_rows) = (max_rows, room_for_list(max_rows));

    let accent = look.theme.sgr(Slot::Accent, look.depth);
    let dim = look.theme.sgr(Slot::Dim, look.depth);
    // Wide enough for every match rather than only the visible ones, so the
    // descriptions do not shift sideways as the window scrolls.
    let columns = rune_term::width::str_width;
    let width = matches
        .iter()
        .map(|entry| columns(entry.name).saturating_add(1))
        .max()
        .unwrap_or(0);
    // Beside the mark, the name and the space between the two columns.
    let room = look.width.saturating_sub(width).saturating_sub(5);

    let window = completion_window(
        matches.len(),
        selected,
        menu_window(matches.len(), COMPLETION_WINDOW, max_rows),
    );
    let mut rows: Vec<String> = Vec::with_capacity(window.len().saturating_add(1));
    for index in window.clone() {
        let Some(entry) = matches.get(index) else {
            continue;
        };
        let left = format!("/{}", entry.name);
        let gap = " ".repeat(width.saturating_sub(columns(&left)));
        let summary = if room < 8 {
            String::new()
        } else {
            shorten(entry.summary, room, look.ascii)
        };
        if index == selected {
            let row = format!("> {left}{gap}  {summary}");
            rows.push(styled(&accent, row.trim_end()));
        } else {
            let row = format!("  {left}{gap}  {}", styled(&dim, &summary));
            rows.push(row.trim_end().to_owned());
        }
    }
    // What can follow a name is worth knowing once the name stands there.
    let whole = matches
        .iter()
        .find(|entry| Some(entry.name) == slash_word(line) && !entry.arguments.is_empty());
    if let Some(entry) = whole
        && rows.len() < max_rows
    {
        let usage = format!("    /{} {}", entry.name, entry.arguments);
        rows.push(styled(
            &dim,
            &shorten(&usage, look.width.saturating_sub(1), look.ascii),
        ));
    }

    // How far through the list this window is, so a reader can tell a list that
    // ends here from one that continues. Shown only when there is more to see.
    if matches.len() > window.len() && rows.len() < max_rows {
        let first = window.start.saturating_add(1);
        let last = window.end;
        rows.push(styled(
            &dim,
            &format!("  {first}-{last} of {}", matches.len()),
        ));
    }
    if all_rows >= KEYS_FROM {
        // A whole name runs; Enter writes the rest of any other first.
        let whole = matches.get(selected).map(|entry| entry.name) == slash_word(line);
        rows.push(look.keys(if whole { "enter run" } else { "enter take" }, &[]));
    }
    rows
}

/// Returns how many completions the line offers.
///
/// Counted from the table rather than from the rendered rows, because the rows
/// carry a position line that is not a command.
#[must_use]
pub(super) fn completion_matches(commands: &[CommandCandidate<'_>], line: &str) -> usize {
    matching_commands(commands, line).len()
}

/// Places a custom command's expansion in the draft for review and returns
/// the note saying so. Without a terminal there is no draft, so the note
/// carries the expansion itself.
pub(super) fn expand_into_draft(
    reader: &mut rune_term::input::KeyReader,
    active: bool,
    name: &str,
    text: &str,
    model: Option<&str>,
) -> String {
    let uses = model
        .map(|model| format!("; the turn uses model {model}"))
        .unwrap_or_default();
    if active {
        reader.replace(text);
        format!("/{name} expanded into the draft{uses}; edit it, then press enter")
    } else {
        format!("/{name} expanded{uses}:\n{text}")
    }
}

/// One value a command's argument menu offers: the row it shows and the text
/// choosing it inserts.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) struct CommandValue {
    /// What the row shows.
    label: String,
    /// What replaces the partial word.
    value: String,
}

impl CommandValue {
    /// A value shown as itself.
    fn plain(value: impl Into<String>) -> Self {
        let value = value.into();
        Self {
            label: value.clone(),
            value,
        }
    }
}

/// The closed set of values a command takes, and the one in force.
pub(super) type CommandValues = (Vec<CommandValue>, Option<String>);

/// Returns the values `/{name}` takes and the current one, for the commands
/// whose argument is one of a known set.
pub(super) fn command_values(host: &SessionHost, name: &str) -> Option<CommandValues> {
    match name {
        "model" | "models" => Some((
            lock_value(&host.model_ids)
                .iter()
                .map(CommandValue::plain)
                .collect(),
            Some(host.model_name()),
        )),
        "agent" => {
            let paths = Paths::from_process();
            let workspace = host.context.workspace();
            let found = crate::agent_profiles::discover(&paths, workspace);
            Some((
                found
                    .profiles
                    .iter()
                    .map(|profile| CommandValue {
                        label: format!("{}  {}", profile.name, profile.description),
                        value: profile.name.clone(),
                    })
                    .collect(),
                lock_value(&host.agent)
                    .as_ref()
                    .map(|profile| profile.name.clone()),
            ))
        }
        "effort" => Some((
            accepted_efforts(host)
                .iter()
                .map(|effort| CommandValue::plain(effort.as_str()))
                .collect(),
            Some(host.effective_effort().1.as_str().to_owned()),
        )),
        "permissions" => Some((
            [
                PermissionMode::Ask,
                PermissionMode::Auto,
                PermissionMode::FullAccess,
            ]
            .iter()
            .map(|mode| CommandValue::plain(mode.as_str()))
            .collect(),
            Some(host.mode().as_str().to_owned()),
        )),
        "theme" => Some((
            theme_names(&Paths::from_process())
                .into_iter()
                .map(CommandValue::plain)
                .collect(),
            Some(lock_value(&host.theme_name).clone()),
        )),
        "statusline" => Some((
            rune_core::config::STATUSLINE_FIELDS
                .iter()
                .map(|field| CommandValue::plain(*field))
                .collect(),
            None,
        )),
        "resume" => {
            let workspace = Utf8PathBuf::from(host.workspace.as_str());
            let current = host.session_id_name();
            let mut rows = session_log::list_scoped(&Paths::from_process(), Some(&workspace));
            crate::overview::waiting_first(&mut rows);
            Some((
                rows.iter()
                    .map(|summary| CommandValue {
                        label: crate::resume_picker::value_label(summary),
                        value: summary.id.clone(),
                    })
                    .collect(),
                Some(current),
            ))
        }
        _ => None,
    }
}

/// Splits a line being given a command's argument into the command name, the
/// partial word and the byte where that word starts. A line with a second
/// word is past the point a value menu helps.
pub(super) fn value_query(line: &str) -> Option<(&str, &str, usize)> {
    let rest = line.strip_prefix('/')?;
    let (name, partial) = rest.split_once(' ')?;
    if name.is_empty() || partial.chars().any(char::is_whitespace) {
        return None;
    }
    Some((name, partial, line.len().saturating_sub(partial.len())))
}

/// The values a command's menu offers for one line, best match first.
pub(super) fn matching_values<'a>(
    values: &'a CommandValues,
    partial: &str,
) -> Vec<&'a CommandValue> {
    let labels: Vec<&str> = values.0.iter().map(|value| value.label.as_str()).collect();
    rune_term::commands::fuzzy_rank(partial, &labels)
        .into_iter()
        .filter_map(|index| values.0.get(index))
        .collect()
}

/// Draws a command's value menu like the command menu: the selected row in
/// Accent, the rest Dim, the current value marked.
pub(super) fn value_rows(
    matches: &[&CommandValue],
    current: Option<&str>,
    selected: usize,
    look: &MenuLook,
    max_rows: usize,
) -> Vec<String> {
    if max_rows == 0 || matches.is_empty() {
        return Vec::new();
    }
    let (all_rows, max_rows) = (max_rows, room_for_list(max_rows));
    let accent = look.theme.sgr(Slot::Accent, look.depth);
    let dim = look.theme.sgr(Slot::Dim, look.depth);
    let window = completion_window(
        matches.len(),
        selected,
        menu_window(matches.len(), COMPLETION_WINDOW, max_rows),
    );
    let mut rows: Vec<String> = Vec::with_capacity(window.len().saturating_add(1));
    for index in window.clone() {
        let Some(entry) = matches.get(index) else {
            continue;
        };
        let mark = if current == Some(entry.value.as_str()) {
            " (current)"
        } else {
            ""
        };
        let room = look.width.saturating_sub(mark.len()).saturating_sub(3);
        let label = shorten(&transcript::sanitize(&entry.label), room, look.ascii);
        if index == selected {
            rows.push(styled(&accent, &format!("> {label}{mark}")));
        } else {
            rows.push(format!("  {label}{}", styled(&dim, mark)));
        }
    }
    if matches.len() > window.len() && rows.len() < max_rows {
        rows.push(styled(
            &dim,
            &format!(
                "  {}-{} of {}",
                window.start.saturating_add(1),
                window.end,
                matches.len()
            ),
        ));
    }
    if all_rows >= KEYS_FROM {
        rows.push(look.keys("enter take", &[]));
    }
    rows
}

/// Handles a key while a command's value menu is open. Returns true when the
/// key was used: the arrows move, Tab inserts the chosen value, and Enter
/// inserts it unless the word is already a complete value, which runs.
pub(super) fn value_key(
    key: KeyAction,
    reader: &mut rune_term::input::KeyReader,
    values: &CommandValues,
    selected: &mut usize,
) -> bool {
    let line = reader.line().to_owned();
    let Some((_, partial, start)) = value_query(&line) else {
        return false;
    };
    let matches = matching_values(values, partial);
    if matches.is_empty() {
        return false;
    }
    match key {
        KeyAction::Up => {
            *selected = selected.saturating_sub(1);
            true
        }
        KeyAction::Down => {
            *selected = selected
                .saturating_add(1)
                .min(matches.len().saturating_sub(1));
            true
        }
        KeyAction::Submit if values.0.iter().any(|value| value.value == partial) => false,
        KeyAction::Complete | KeyAction::Submit => {
            if let Some(chosen) = matches.get(*selected) {
                let prefix = line.get(..start).unwrap_or_default();
                reader.replace(&format!("{prefix}{}", chosen.value));
            }
            *selected = 0;
            true
        }
        _ => false,
    }
}

/// Returns the word after a leading slash, when the line is one.
///
/// A line with a space in it is a command already being given its arguments, so
/// there is nothing left to complete.
fn slash_word(line: &str) -> Option<&str> {
    let rest = line.strip_prefix('/')?;
    if rest.chars().any(char::is_whitespace) {
        return None;
    }
    Some(rest)
}

#[cfg(test)]
mod tests;

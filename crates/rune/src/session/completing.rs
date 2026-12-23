//! Completing a slash command and its values while they are typed.

use camino::Utf8PathBuf;
use rune_core::config::PermissionMode;
use rune_core::paths::Paths;
use rune_term::input::KeyAction;
use rune_term::theme::{ColorDepth, Slot, Theme};
use rune_term::transcript;

use super::models::accepted_efforts;
use super::text::styled;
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
pub const COMPLETION_WINDOW: usize = 6;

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

/// A borrowed view of a builtin or discovered command for the idle menu.
#[derive(Clone, Copy, Debug)]
pub(super) struct CommandCandidate<'a> {
    pub(super) name: &'a str,
    arguments: &'a str,
    summary: &'a str,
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
        })
        .chain(
            custom
                .iter()
                .filter(|command| rune_term::commands::find(&command.name).is_none())
                .map(|command| CommandCandidate {
                    name: &command.name,
                    arguments: command.argument_hint.as_deref().unwrap_or_default(),
                    summary: &command.description,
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
    theme: &Theme,
    depth: ColorDepth,
    max_rows: usize,
) -> Vec<String> {
    if max_rows == 0 {
        return Vec::new();
    }
    let matches = matching_commands(commands, line);
    if matches.is_empty() {
        return Vec::new();
    }

    let accent = theme.sgr(Slot::Accent, depth);
    let dim = theme.sgr(Slot::Dim, depth);
    // Wide enough for every match rather than only the visible ones, so the
    // descriptions do not shift sideways as the window scrolls.
    let width = matches
        .iter()
        .map(|entry| {
            entry
                .name
                .len()
                .saturating_add(entry.arguments.len())
                .saturating_add(if entry.arguments.is_empty() { 1 } else { 2 })
        })
        .max()
        .unwrap_or(0);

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
        let left = if entry.arguments.is_empty() {
            format!("/{}", entry.name)
        } else {
            format!("/{} {}", entry.name, entry.arguments)
        };
        let body = format!("{left:<width$}  {}", entry.summary);
        if index == selected {
            rows.push(styled(&accent, &format!("> {body}")));
        } else {
            rows.push(styled(&dim, &format!("  {body}")));
        }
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
    theme: &Theme,
    depth: ColorDepth,
    max_rows: usize,
) -> Vec<String> {
    if max_rows == 0 || matches.is_empty() {
        return Vec::new();
    }
    let accent = theme.sgr(Slot::Accent, depth);
    let dim = theme.sgr(Slot::Dim, depth);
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
        let body = format!("{}{mark}", transcript::sanitize(&entry.label));
        if index == selected {
            rows.push(styled(&accent, &format!("> {body}")));
        } else {
            rows.push(styled(&dim, &format!("  {body}")));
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
mod tests {
    use camino::Utf8Path;
    use rune_term::shell::Input;
    use rune_tools::contract::ExecutionContext;

    use super::*;
    use crate::session::commands::{Handled, handle_command};
    use crate::session::composer::{Idle, IdleGestures, idle_key};
    use crate::session::mentions::path_key;
    use crate::session::pickers::picker_menu;
    use crate::session::test_support::{test_host, test_info};

    #[test]
    fn the_dropdown_offers_a_command_being_typed() {
        let commands = command_candidates(&[]);
        let theme = Theme::no_color();
        let rows = completion_rows(
            &commands,
            "/mod",
            0,
            &theme,
            ColorDepth::Ansi256,
            usize::MAX,
        );
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert!(rows[0].starts_with("> /model"), "{rows:?}");
        assert!(rows[1].starts_with("  /models"), "{rows:?}");
        // Each row carries what the command does, which is what makes the list
        // usable without trying every name.
        assert!(rows[0].contains("choose a model"), "{rows:?}");
        assert!(rows[1].contains("same as"), "{rows:?}");
    }

    #[test]
    fn discovered_custom_command_completes_and_expands_for_review() {
        let temp = tempfile::tempdir().expect("workspace");
        let root = Utf8PathBuf::from_path_buf(temp.path().to_owned()).expect("UTF-8");
        std::fs::create_dir_all(root.join(".rune/commands")).expect("commands directory");
        std::fs::write(
            root.join(".rune/commands/audit-command.md"),
            "Describe audit command files.",
        )
        .expect("command file");
        let discovery = rune_context::commands::discover(&root, &root.join("config"))
            .expect("discover commands");
        assert!(discovery.warnings.is_empty());
        let commands = command_candidates(&discovery.commands);
        let theme = Theme::no_color();
        let context = ExecutionContext::new(root.clone());
        let limits = rune_tools::workspace::FileLimits::default();

        for key in [KeyAction::Complete, KeyAction::Submit] {
            let mut reader = rune_term::input::KeyReader::new();
            reader.replace("/audit");
            let mut selected = 0;
            let rows = completion_rows(
                &commands,
                reader.line(),
                selected,
                &theme,
                ColorDepth::Ansi256,
                8,
            );
            assert_eq!(rows, ["> /audit-command  Describe audit command files."]);
            assert_eq!(completion_matches(&commands, reader.line()), 1);
            assert!(!path_key(
                &commands,
                key,
                &mut reader,
                &mut None,
                &mut selected,
                &context,
                &limits,
                &crate::file_index::SharedIndex::default(),
            ));
            assert!(matches!(
                idle_key(
                    &commands,
                    key,
                    &mut reader,
                    &mut selected,
                    &rows,
                    &[],
                    &mut IdleGestures::default()
                ),
                Idle::Stay
            ));
            assert_eq!(reader.line(), "/audit-command");

            let rows = completion_rows(
                &commands,
                reader.line(),
                selected,
                &theme,
                ColorDepth::Ansi256,
                8,
            );
            let Idle::Submit(Input::Command { name, arguments }) = idle_key(
                &commands,
                KeyAction::Submit,
                &mut reader,
                &mut selected,
                &rows,
                &[],
                &mut IdleGestures::default(),
            ) else {
                panic!("a complete custom command must submit");
            };
            assert_eq!(name, "audit-command");
            assert!(arguments.is_empty());
            let result = handle_command(
                &name,
                &arguments,
                &discovery,
                None,
                &root,
                &test_info(),
                &mut Vec::new(),
            )
            .expect("expand command");
            assert_eq!(
                result,
                Handled::Expand {
                    text: "Describe audit command files.".to_owned(),
                    model: None,
                }
            );
        }
    }

    #[test]
    fn custom_completion_navigation_includes_project_and_user_commands() {
        let temp = tempfile::tempdir().expect("workspace");
        let root = Utf8PathBuf::from_path_buf(temp.path().to_owned()).expect("UTF-8");
        std::fs::create_dir_all(root.join(".rune/commands")).expect("project commands");
        std::fs::create_dir_all(root.join("config/commands")).expect("user commands");
        for index in 0..8 {
            std::fs::write(
                root.join(format!(".rune/commands/audit-{index}.md")),
                "Audit the workspace.",
            )
            .expect("project command");
        }
        std::fs::write(root.join(".rune/commands/model.md"), "Shadow the builtin.")
            .expect("conflicting builtin name");
        std::fs::write(
            root.join("config/commands/model-notes.md"),
            "---\ndescription: Describe a model\nargument-hint: <id>\n---\nDescribe $1.",
        )
        .expect("user command");
        let discovery = rune_context::commands::discover(&root, &root.join("config"))
            .expect("discover commands");
        let commands = command_candidates(&discovery.commands);
        assert_eq!(commands.len(), rune_term::commands::BUILTINS.len() + 9);
        let theme = Theme::no_color();
        let rows = completion_rows(&commands, "/mod", 2, &theme, ColorDepth::Ansi256, 8);
        assert_eq!(rows.len(), 3);
        assert!(rows[0].starts_with("  /model [id]"));
        assert!(rows[1].starts_with("  /models"));
        assert!(rows[2].starts_with("> /model-notes <id>"));
        assert!(rows[2].contains("Describe a model"));
        assert_eq!(
            open_completion(&commands, "/mod", &rows, 2)
                .expect("user candidate")
                .name,
            "model-notes"
        );
        for line in ["/model-notes arg", "/audit-0 ", "/unknown", "prompt"] {
            assert!(completion_rows(&commands, line, 0, &theme, ColorDepth::Ansi256, 8).is_empty());
            assert_eq!(completion_matches(&commands, line), 0);
        }

        // Arrows reach every candidate even when only one menu row fits.
        for prefix in ["/", "/audit"] {
            let matches = matching_commands(&commands, prefix);
            for room in [1, 2, 8] {
                let mut reader = rune_term::input::KeyReader::new();
                reader.replace(prefix);
                let mut selected = 0;
                for expected in &matches {
                    let rows = completion_rows(
                        &commands,
                        prefix,
                        selected,
                        &theme,
                        ColorDepth::Ansi256,
                        room,
                    );
                    assert!(rows.len() <= room);
                    assert!(
                        rows.iter()
                            .any(|row| row.starts_with(&format!("> /{}", expected.name)))
                    );
                    assert_eq!(
                        open_completion(&commands, prefix, &rows, selected)
                            .expect("selected candidate")
                            .name,
                        expected.name
                    );
                    assert!(matches!(
                        idle_key(
                            &commands,
                            KeyAction::Down,
                            &mut reader,
                            &mut selected,
                            &rows,
                            &[],
                            &mut IdleGestures::default()
                        ),
                        Idle::Stay
                    ));
                    assert_eq!(reader.line(), prefix);
                }
                assert_eq!(selected, matches.len() - 1);
                let rows = completion_rows(
                    &commands,
                    prefix,
                    selected,
                    &theme,
                    ColorDepth::Ansi256,
                    room,
                );
                assert!(matches!(
                    idle_key(
                        &commands,
                        KeyAction::Up,
                        &mut reader,
                        &mut selected,
                        &rows,
                        &[],
                        &mut IdleGestures::default()
                    ),
                    Idle::Stay
                ));
                assert_eq!(selected, matches.len() - 2);
                let rows = completion_rows(
                    &commands,
                    prefix,
                    selected,
                    &theme,
                    ColorDepth::Ansi256,
                    room,
                );
                let expected = matches[selected].name;
                assert!(matches!(
                    idle_key(
                        &commands,
                        KeyAction::Complete,
                        &mut reader,
                        &mut selected,
                        &rows,
                        &[],
                        &mut IdleGestures::default()
                    ),
                    Idle::Stay
                ));
                assert_eq!(reader.line(), format!("/{expected}"));
                assert_eq!(selected, 0);
            }
        }
    }

    #[test]
    fn a_bare_slash_offers_a_window_and_says_how_many_there_are() {
        let commands = command_candidates(&[]);
        // Every command matches a bare slash. Drawing all of them would swallow
        // the screen for a list a reader only ever takes the top few rows of, so
        // a window is shown with a row saying how far through it is.
        let theme = Theme::no_color();
        let rows = completion_rows(&commands, "/", 0, &theme, ColorDepth::Ansi256, usize::MAX);
        let total = rune_term::commands::BUILTINS.len();
        assert_eq!(rows.len(), COMPLETION_WINDOW.saturating_add(1), "{rows:?}");
        assert!(rows[0].starts_with("> /model"), "{rows:?}");
        assert!(
            rows.last().is_some_and(|r| r.contains("1-6 of")),
            "{rows:?}"
        );
        assert!(
            rows.last().is_some_and(|r| r.contains(&total.to_string())),
            "{rows:?}"
        );
    }

    #[test]
    fn a_list_that_fits_carries_no_position_row() {
        let commands = command_candidates(&[]);
        let theme = Theme::no_color();
        let rows = completion_rows(
            &commands,
            "/mod",
            0,
            &theme,
            ColorDepth::Ansi256,
            usize::MAX,
        );
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert!(!rows.iter().any(|r| r.contains(" of ")), "{rows:?}");
    }

    #[test]
    fn the_window_follows_the_selection_without_the_input_moving() {
        // The highlight moves down a fixed screen until it reaches the last row,
        // and only then does the window scroll. That is what keeps the list from
        // jumping on every key.
        let count = rune_term::commands::BUILTINS.len();
        // Inside the first screenful the window does not move.
        assert_eq!(
            completion_window(count, 0, COMPLETION_WINDOW),
            0..COMPLETION_WINDOW
        );
        assert_eq!(
            completion_window(count, COMPLETION_WINDOW - 1, COMPLETION_WINDOW),
            0..COMPLETION_WINDOW
        );
        // Past it, the selection stays on the last visible row.
        let scrolled = completion_window(count, COMPLETION_WINDOW, COMPLETION_WINDOW);
        assert_eq!(scrolled, 1..COMPLETION_WINDOW.saturating_add(1));
        // And the end of the list is reachable rather than cut off.
        let last = completion_window(count, count.saturating_sub(1), COMPLETION_WINDOW);
        assert_eq!(last.end, count);
    }

    #[test]
    fn a_window_never_looks_past_the_end_of_a_short_list() {
        assert_eq!(completion_window(2, 0, COMPLETION_WINDOW), 0..2);
        assert_eq!(completion_window(0, 0, COMPLETION_WINDOW), 0..0);
        // A selection past the end is clamped rather than panicking.
        let count = rune_term::commands::BUILTINS.len();
        assert!(completion_window(count, 999, COMPLETION_WINDOW).end <= count);
    }

    #[test]
    fn the_highlight_is_always_inside_the_window() {
        let commands = command_candidates(&[]);
        // A highlight scrolled out of view would make the list unusable: the
        // user is moving something they cannot see.
        let theme = Theme::no_color();
        let count = rune_term::commands::BUILTINS.len();
        for selected in 0..count {
            let rows = completion_rows(
                &commands,
                "/",
                selected,
                &theme,
                ColorDepth::Ansi256,
                usize::MAX,
            );
            let marked = rows.iter().filter(|r| r.starts_with('>')).count();
            assert_eq!(marked, 1, "selection {selected} marked {marked} rows");
        }
    }

    #[test]
    fn short_completion_menus_keep_every_command_visible_and_selectable() {
        let commands = command_candidates(&[]);
        let theme = Theme::no_color();
        let count = rune_term::commands::BUILTINS.len();
        for room in 1..=8 {
            for selected in 0..count {
                let rows =
                    completion_rows(&commands, "/", selected, &theme, ColorDepth::Ansi256, room);
                assert!(rows.len() <= room, "{rows:?}");
                let chosen = open_completion(&commands, "/", &rows, selected).expect("completion");
                assert!(
                    rows.iter()
                        .any(|row| row.starts_with(&format!("> /{}", chosen.name))),
                    "selection {selected} is hidden: {rows:?}"
                );
            }
        }
        assert!(completion_rows(&commands, "/", 0, &theme, ColorDepth::Ansi256, 0).is_empty());
    }

    #[test]
    fn model_menus_keep_the_selection_visible_after_resizing_and_narrowing() {
        let theme = Theme::no_color();
        let mut picker = rune_term::picker::Picker::new(
            "models from fixture",
            (1..=15).map(|index| format!("model-{index:02}")).collect(),
            rune_term::picker::DEFAULT_WINDOW,
        );
        picker.to(14);
        for room in [16, 4, 3, 2, 1, 16] {
            let menu = picker_menu(&mut picker, &theme, ColorDepth::Ansi256, room);
            assert!(menu.len() <= room, "{menu:?}");
            assert_eq!(picker.selected(), Some("model-15"));
            assert!(menu.iter().any(|row| row == "> model-15"), "{menu:?}");
        }
        assert!(picker_menu(&mut picker, &theme, ColorDepth::Ansi256, 0).is_empty());
        picker.set_query("model-03");
        let menu = picker_menu(&mut picker, &theme, ColorDepth::Ansi256, 4);
        assert!(menu.iter().any(|row| row == "> model-03"), "{menu:?}");
        assert!(!menu.iter().any(|row| row.contains(" of ")), "{menu:?}");
        picker.set_query("missing");
        let menu = picker_menu(&mut picker, &theme, ColorDepth::Ansi256, 1);
        assert_eq!(menu.len(), 1);
        assert!(menu[0].contains("no match"), "{menu:?}");
    }

    #[test]
    fn accepting_uses_the_selection_the_window_is_showing() {
        let commands = command_candidates(&[]);
        // The position row must not be mistaken for a command.
        let theme = Theme::no_color();
        let rows = completion_rows(&commands, "/", 0, &theme, ColorDepth::Ansi256, usize::MAX);
        let chosen = open_completion(&commands, "/", &rows, 0).expect("a completion");
        assert_eq!(chosen.name, "model");
        // Every command is reachable, including the ones past the first window:
        // clamping on the drawn rows instead of the matches left the tail of the
        // list unselectable.
        let last = rune_term::commands::BUILTINS.len().saturating_sub(1);
        let rows = completion_rows(
            &commands,
            "/",
            last,
            &theme,
            ColorDepth::Ansi256,
            usize::MAX,
        );
        assert!(rows.iter().any(|r| r.starts_with('>')), "{rows:?}");
        let chosen = open_completion(&commands, "/", &rows, last).expect("a completion");
        assert_eq!(chosen.name, "quit");
    }

    #[test]
    fn the_dropdown_is_absent_unless_a_command_is_being_typed() {
        let commands = command_candidates(&[]);
        let theme = Theme::no_color();
        for line in ["", "hello", "/help me", "/model x", "a/b", "/zzz"] {
            assert!(
                completion_rows(&commands, line, 0, &theme, ColorDepth::Ansi256, usize::MAX)
                    .is_empty(),
                "{line:?} offered rows"
            );
        }
        // A whole command name is still offered, so the row does not vanish as
        // the last letter is typed.
        assert!(
            !completion_rows(
                &commands,
                "/help",
                0,
                &theme,
                ColorDepth::Ansi256,
                usize::MAX
            )
            .is_empty()
        );
    }

    #[test]
    fn the_highlighted_row_is_the_one_the_arrows_moved_to() {
        let commands = command_candidates(&[]);
        let theme = Theme::no_color();
        let first = completion_rows(
            &commands,
            "/mod",
            0,
            &theme,
            ColorDepth::Ansi256,
            usize::MAX,
        );
        assert!(first[0].starts_with('>'), "{first:?}");
        let second = completion_rows(
            &commands,
            "/mod",
            1,
            &theme,
            ColorDepth::Ansi256,
            usize::MAX,
        );
        assert!(second[1].starts_with('>'), "{second:?}");
        assert!(second[0].starts_with("  "), "{second:?}");
    }

    #[test]
    fn the_rows_line_up_their_descriptions() {
        let commands = command_candidates(&[]);
        let theme = Theme::no_color();
        let rows = completion_rows(
            &commands,
            "/mod",
            0,
            &theme,
            ColorDepth::Ansi256,
            usize::MAX,
        );
        let summaries = rune_term::commands::matching("mod");
        let columns: Vec<usize> = rows
            .iter()
            .zip(summaries.iter())
            .map(|(row, entry)| {
                row.find(entry.summary)
                    .unwrap_or_else(|| panic!("no summary in {row:?}"))
            })
            .collect();
        assert_eq!(columns.len(), rows.len(), "{rows:?}");
        for column in &columns {
            assert_eq!(*column, columns[0], "the rows are ragged: {rows:?}");
        }
    }

    #[test]
    fn accepting_the_highlighted_row_names_it() {
        let commands = command_candidates(&[]);
        // Tab completes to the highlighted command, and Enter takes it too when
        // the name is not yet whole, so a half-typed command is never run.
        let theme = Theme::no_color();
        let rows = completion_rows(
            &commands,
            "/mod",
            0,
            &theme,
            ColorDepth::Ansi256,
            usize::MAX,
        );
        let chosen = open_completion(&commands, "/mod", &rows, 0).expect("a completion");
        assert_eq!(chosen.name, "model");
        let rows = completion_rows(
            &commands,
            "/mod",
            1,
            &theme,
            ColorDepth::Ansi256,
            usize::MAX,
        );
        let chosen = open_completion(&commands, "/mod", &rows, 1).expect("a completion");
        assert_eq!(chosen.name, "models");
        // With no dropdown there is nothing to accept.
        assert!(open_completion(&commands, "hello", &[], 0).is_none());
    }

    #[test]
    fn a_colorless_theme_emits_no_escapes_in_the_dropdown() {
        let commands = command_candidates(&[]);
        let theme = Theme::no_color();
        let plain = completion_rows(
            &commands,
            "/mod",
            0,
            &theme,
            ColorDepth::Ansi256,
            usize::MAX,
        );
        assert!(!plain.is_empty(), "nothing matched");
        for row in plain {
            assert!(!row.contains('\u{1b}'), "{row:?}");
        }
        // A colored theme does style them.
        let styled_rows = completion_rows(
            &commands,
            "/mod",
            0,
            &Theme::dark(),
            ColorDepth::TrueColor,
            usize::MAX,
        );
        assert!(
            styled_rows.iter().any(|r| r.contains('\u{1b}')),
            "{styled_rows:?}"
        );
    }

    #[test]
    fn custom_expansion_fills_the_draft() {
        let mut discovery = rune_context::commands::Discovery::default();
        discovery.commands.push(rune_context::commands::Command {
            name: "greet".to_owned(),
            description: "Greet".to_owned(),
            argument_hint: Some("<name>".to_owned()),
            body: "say hello to $1".to_owned(),
            model: None,
            ignored: Vec::new(),
            origin: rune_context::commands::Origin::Project,
            source: None,
        });
        let handled = handle_command(
            "greet",
            "Ana",
            &discovery,
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut Vec::new(),
        )
        .expect("handled");
        let Handled::Expand { text, model } = handled else {
            panic!("not an expansion: {handled:?}");
        };
        let mut reader = rune_term::input::KeyReader::new();
        let note = expand_into_draft(&mut reader, true, "greet", &text, model.as_deref());
        assert_eq!(reader.line(), "say hello to Ana");
        assert_eq!(
            note,
            "/greet expanded into the draft; edit it, then press enter"
        );
        assert!(!note.contains("say hello"), "{note}");

        let mut piped = rune_term::input::KeyReader::new();
        let shown = expand_into_draft(&mut piped, false, "greet", &text, Some("m1"));
        assert_eq!(
            shown,
            "/greet expanded; the turn uses model m1:\nsay hello to Ana"
        );
        let candidates = command_candidates(&discovery.commands);
        let theme = Theme::no_color();
        let rows = completion_rows(&candidates, "/gree", 0, &theme, ColorDepth::Ansi256, 8);
        assert!(rows[0].starts_with("> /greet <name>"), "{rows:?}");
    }

    #[test]
    fn values_mark_the_current_permission_mode() {
        let mut host = test_host();
        *host.mode.get_mut().expect("mode") = PermissionMode::Auto;
        let values = command_values(&host, "permissions").expect("permissions values");
        let names: Vec<&str> = values.0.iter().map(|value| value.value.as_str()).collect();
        assert_eq!(names, ["ask", "auto", "full_access"]);
        let theme = Theme::no_color();
        let rows = value_rows(
            &matching_values(&values, ""),
            values.1.as_deref(),
            0,
            &theme,
            ColorDepth::Ansi256,
            8,
        );
        assert_eq!(rows, ["> ask", "  auto (current)", "  full_access"]);
        let narrowed = matching_values(&values, "fa");
        assert_eq!(narrowed.len(), 1);
        assert_eq!(narrowed[0].value, "full_access");
        assert!(command_values(&host, "compact").is_none());

        assert_eq!(value_query("/permissions "), Some(("permissions", "", 13)));
        assert_eq!(
            value_query("/permissions au"),
            Some(("permissions", "au", 13))
        );
        assert_eq!(value_query("/permissions a b"), None);
        assert_eq!(value_query("/permissions"), None);

        let mut reader = rune_term::input::KeyReader::new();
        reader.replace("/permissions ");
        let mut selected = 0;
        assert!(value_key(
            KeyAction::Down,
            &mut reader,
            &values,
            &mut selected
        ));
        assert_eq!(selected, 1);
        assert!(value_key(
            KeyAction::Complete,
            &mut reader,
            &values,
            &mut selected
        ));
        assert_eq!(reader.line(), "/permissions auto");
        // A complete value runs on Enter rather than being replaced.
        assert!(!value_key(
            KeyAction::Submit,
            &mut reader,
            &values,
            &mut selected
        ));
        reader.replace("/permissions fu");
        assert!(value_key(
            KeyAction::Submit,
            &mut reader,
            &values,
            &mut selected
        ));
        assert_eq!(reader.line(), "/permissions full_access");
    }
}

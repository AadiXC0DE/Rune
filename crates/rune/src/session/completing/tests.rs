use camino::Utf8Path;
use rune_term::shell::Input;
use rune_tools::contract::ExecutionContext;

use super::*;
use crate::session::commands::{Handled, handle_command};
use crate::session::composer::{Idle, IdleGestures, idle_key};
use crate::session::mentions::path_key;
use crate::session::pickers::picker_menu;
use crate::session::test_support::{test_host, test_info};

/// A menu of 80 columns.
fn look(theme: &Theme) -> MenuLook {
    MenuLook {
        theme: theme.clone(),
        depth: ColorDepth::Ansi256,
        width: 80,
        ascii: false,
    }
}

#[test]
fn a_row_of_the_dropdown_fits_and_says_where_it_was_cut() {
    let commands = command_candidates(&[]);
    for width in [80, 60, 50, 40, 24] {
        let look = MenuLook {
            width,
            ..look(&Theme::no_color())
        };
        let rows = completion_rows(&commands, "/", 0, &look, usize::MAX);
        assert_eq!(rows.len(), COMPLETION_WINDOW + 2, "{rows:?}");
        for row in &rows {
            assert!(rune_term::width::str_width(row) < width, "{width}: {row:?}");
            assert!(
                !row.contains('['),
                "the arguments are not there yet: {row:?}"
            );
        }
        let undo = rows.iter().find(|row| row.contains("/undo")).expect("undo");
        let whole = undo.ends_with("take back the file changes of the last turn");
        assert!(
            whole || width < 80 && undo.ends_with('\u{2026}') || width == 24,
            "{undo:?}"
        );
    }
    // Once the name stands there, what can follow it does too.
    let rows = completion_rows(&commands, "/mcp", 0, &look(&Theme::no_color()), usize::MAX);
    assert_eq!(rows[1], "    /mcp [reconnect|login|disable <server>]");
    assert_eq!(completion_matches(&commands, "/mcp"), 1);
    // Its keys are the last row, and say that Enter runs what is whole.
    assert_eq!(
        rows.last().map(String::as_str),
        Some("\u{2191}\u{2193} choose   enter run   esc back")
    );
}

#[test]
fn another_name_of_a_command_is_offered_once_it_is_typed() {
    let commands = command_candidates(&[]);
    let names = |line: &str| -> Vec<&str> {
        let found = matching_commands(&commands, line);
        found.iter().map(|command| command.name).collect()
    };
    assert_eq!(names("/mode"), ["model"]);
    assert_eq!(names("/models"), ["models"]);
    assert_eq!(names("/exi"), ["exit"]);
    assert!(!names("/").contains(&"exit"));
}

#[test]
fn the_dropdown_offers_a_command_being_typed() {
    let commands = command_candidates(&[]);
    let theme = Theme::no_color();
    let rows = completion_rows(&commands, "/stat", 0, &look(&theme), usize::MAX);
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert!(rows[0].starts_with("> /status "), "{rows:?}");
    assert!(rows[1].starts_with("  /statusline "), "{rows:?}");
    // Each row carries what the command does, which is what makes the list
    // usable without trying every name.
    assert!(rows[0].contains("the model, the folder"), "{rows:?}");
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
    let discovery =
        rune_context::commands::discover(&root, &root.join("config")).expect("discover commands");
    assert!(discovery.warnings.is_empty());
    let commands = command_candidates(&discovery.commands);
    let theme = Theme::no_color();
    let context = ExecutionContext::new(root.clone());
    let limits = rune_tools::workspace::FileLimits::default();

    for key in [KeyAction::Complete, KeyAction::Submit] {
        let mut reader = rune_term::input::KeyReader::new();
        reader.replace("/audit");
        let mut selected = 0;
        let rows = completion_rows(&commands, reader.line(), selected, &look(&theme), 8);
        assert_eq!(
            rows[..1],
            ["> /audit-command  Describe audit command files."]
        );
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

        let rows = completion_rows(&commands, reader.line(), selected, &look(&theme), 8);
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
    let discovery =
        rune_context::commands::discover(&root, &root.join("config")).expect("discover commands");
    let commands = command_candidates(&discovery.commands);
    assert_eq!(
        commands.len(),
        rune_term::commands::BUILTINS.len() + rune_term::commands::ALIASES.len() + 9
    );
    let theme = Theme::no_color();
    let rows = completion_rows(&commands, "/mod", 1, &look(&theme), 8);
    assert_eq!(rows.len(), 3);
    assert!(rows[0].starts_with("  /model "));
    assert!(rows[1].starts_with("> /model-notes  Describe a model"));
    assert_eq!(
        open_completion(&commands, "/mod", &rows, 1)
            .expect("user candidate")
            .name,
        "model-notes"
    );
    for line in ["/model-notes arg", "/audit-0 ", "/unknown", "prompt"] {
        assert!(completion_rows(&commands, line, 0, &look(&theme), 8).is_empty());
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
                let rows = completion_rows(&commands, prefix, selected, &look(&theme), room);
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
            let rows = completion_rows(&commands, prefix, selected, &look(&theme), room);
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
            let rows = completion_rows(&commands, prefix, selected, &look(&theme), room);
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
    let rows = completion_rows(&commands, "/", 0, &look(&theme), usize::MAX);
    let total = rune_term::commands::BUILTINS.len();
    assert_eq!(rows.len(), COMPLETION_WINDOW.saturating_add(2), "{rows:?}");
    assert!(rows[0].starts_with("> /model"), "{rows:?}");
    assert!(
        rows.iter()
            .rev()
            .nth(1)
            .is_some_and(|r| r.contains("1-8 of")),
        "{rows:?}"
    );
    assert!(
        rows.iter()
            .rev()
            .nth(1)
            .is_some_and(|r| r.contains(&total.to_string())),
        "{rows:?}"
    );
}

#[test]
fn a_list_that_fits_carries_no_position_row() {
    let commands = command_candidates(&[]);
    let theme = Theme::no_color();
    let rows = completion_rows(&commands, "/stat", 0, &look(&theme), usize::MAX);
    assert_eq!(rows.len(), 3, "{rows:?}");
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
        let rows = completion_rows(&commands, "/", selected, &look(&theme), usize::MAX);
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
            let rows = completion_rows(&commands, "/", selected, &look(&theme), room);
            assert!(rows.len() <= room, "{rows:?}");
            let chosen = open_completion(&commands, "/", &rows, selected).expect("completion");
            assert!(
                rows.iter()
                    .any(|row| row.starts_with(&format!("> /{}", chosen.name))),
                "selection {selected} is hidden: {rows:?}"
            );
        }
    }
    assert!(completion_rows(&commands, "/", 0, &look(&theme), 0).is_empty());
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
        let menu = picker_menu(&mut picker, "enter use", &look(&theme), room);
        assert!(menu.len() <= room, "{menu:?}");
        assert_eq!(picker.selected(), Some("model-15"));
        assert!(menu.iter().any(|row| row == "> model-15"), "{menu:?}");
    }
    assert!(picker_menu(&mut picker, "enter use", &look(&theme), 0).is_empty());
    picker.set_query("model-03");
    let menu = picker_menu(&mut picker, "enter use", &look(&theme), 4);
    assert!(menu.iter().any(|row| row == "> model-03"), "{menu:?}");
    assert!(!menu.iter().any(|row| row.contains(" of ")), "{menu:?}");
    picker.set_query("missing");
    let menu = picker_menu(&mut picker, "enter use", &look(&theme), 1);
    assert_eq!(menu.len(), 1);
    assert!(menu[0].contains("no match"), "{menu:?}");
}

#[test]
fn accepting_uses_the_selection_the_window_is_showing() {
    let commands = command_candidates(&[]);
    // The position row must not be mistaken for a command.
    let theme = Theme::no_color();
    let rows = completion_rows(&commands, "/", 0, &look(&theme), usize::MAX);
    let chosen = open_completion(&commands, "/", &rows, 0).expect("a completion");
    assert_eq!(chosen.name, "model");
    // Every command is reachable, including the ones past the first window:
    // clamping on the drawn rows instead of the matches left the tail of the
    // list unselectable.
    let last = rune_term::commands::BUILTINS.len().saturating_sub(1);
    let rows = completion_rows(&commands, "/", last, &look(&theme), usize::MAX);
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
            completion_rows(&commands, line, 0, &look(&theme), usize::MAX).is_empty(),
            "{line:?} offered rows"
        );
    }
    // A whole command name is still offered, so the row does not vanish as
    // the last letter is typed.
    assert!(!completion_rows(&commands, "/help", 0, &look(&theme), usize::MAX).is_empty());
}

#[test]
fn the_highlighted_row_is_the_one_the_arrows_moved_to() {
    let commands = command_candidates(&[]);
    let theme = Theme::no_color();
    let first = completion_rows(&commands, "/stat", 0, &look(&theme), usize::MAX);
    assert!(first[0].starts_with('>'), "{first:?}");
    let second = completion_rows(&commands, "/stat", 1, &look(&theme), usize::MAX);
    assert!(second[1].starts_with('>'), "{second:?}");
    assert!(second[0].starts_with("  "), "{second:?}");
}

#[test]
fn the_rows_line_up_their_descriptions() {
    let commands = command_candidates(&[]);
    let theme = Theme::no_color();
    let rows = completion_rows(&commands, "/stat", 0, &look(&theme), usize::MAX);
    let summaries = rune_term::commands::matching("stat");
    let columns: Vec<usize> = rows
        .iter()
        .zip(summaries.iter())
        .map(|(row, entry)| {
            row.find(entry.summary)
                .unwrap_or_else(|| panic!("no summary in {row:?}"))
        })
        .collect();
    assert_eq!(columns.len(), rows.len() - 1, "{rows:?}");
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
    let rows = completion_rows(&commands, "/stat", 0, &look(&theme), usize::MAX);
    let chosen = open_completion(&commands, "/stat", &rows, 0).expect("a completion");
    assert_eq!(chosen.name, "status");
    let rows = completion_rows(&commands, "/stat", 1, &look(&theme), usize::MAX);
    let chosen = open_completion(&commands, "/stat", &rows, 1).expect("a completion");
    assert_eq!(chosen.name, "statusline");
    // With no dropdown there is nothing to accept.
    assert!(open_completion(&commands, "hello", &[], 0).is_none());
}

#[test]
fn a_colorless_theme_emits_no_escapes_in_the_dropdown() {
    let commands = command_candidates(&[]);
    let theme = Theme::no_color();
    let plain = completion_rows(&commands, "/stat", 0, &look(&theme), usize::MAX);
    assert!(!plain.is_empty(), "nothing matched");
    for row in plain {
        assert!(!row.contains('\u{1b}'), "{row:?}");
    }
    // A colored theme does style them.
    let styled_rows = completion_rows(&commands, "/stat", 0, &look(&Theme::dark()), usize::MAX);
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
    let rows = completion_rows(&candidates, "/greet", 0, &look(&theme), 8);
    assert_eq!(rows[1], "    /greet <name>");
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
        &look(&theme),
        8,
    );
    assert_eq!(rows[..3], ["> ask", "  auto (current)", "  full_access"]);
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

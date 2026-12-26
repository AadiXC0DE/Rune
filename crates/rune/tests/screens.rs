//! What the rows of a session say and where they stand, on the screen of a real
//! terminal.

#![allow(clippy::expect_used, clippy::panic)]

mod support;

use rune_testkit::scripted::Turn;
use support::terminal::Place;

/// The row of a screen that holds this, without the spaces around it.
fn row<'a>(screen: &'a str, what: &str) -> &'a str {
    screen
        .lines()
        .find(|row| row.contains(what))
        .unwrap_or_else(|| panic!("no row with {what:?}:\n{screen}"))
        .trim()
}

#[test]
fn going_back_to_a_session_is_told_in_whole_lines() {
    let place = Place::new(vec![Turn::text("Hello.")]);
    let output = place.run(&["ask", "why is the build slow?"], "");
    assert!(output.status.success(), "{output:?}");
    let sessions = std::fs::read_dir(place.root.path().join("state/sessions")).expect("sessions");
    let names = sessions.map(|entry| entry.expect("a session").file_name());
    let id = names.last().expect("one").to_string_lossy().into_owned();
    for columns in [80, 50] {
        let mut session = place.start(&[], columns, 30);
        session.see("/ commands");
        session.submit(&format!("/resume {id}"));
        let screen = session.see("goes back");
        let said = screen.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            said.contains(" resumed \"why is the build slow?\" with scripted, auto /resume "),
            "{screen}"
        );
        let back = row(&screen, "goes back");
        assert!(
            back.starts_with("/resume ") && back.ends_with(" goes back"),
            "{screen}"
        );
        session.submit("/quit");
        session.ended();
    }
}

#[test]
fn each_answer_of_a_command_stands_under_the_command() {
    let place = Place::new(vec![Turn::text("Hello.")]);
    for (columns, rows) in [(80, 40), (50, 60)] {
        let mut session = place.start(&["--permission-mode", "ask"], columns, rows);
        session.see("/ commands");
        session.submit("/tasks");
        session.see("no commands are running");
        session.submit("/undo");
        session.see("nothing to undo");
        session.submit("/permissions");
        let screen = session.see("permission mode: ask");
        let lines: Vec<&str> = screen.lines().map(str::trim_end).collect();
        for (command, answer) in [
            ("/tasks", "  no commands are running"),
            ("/undo", "  nothing to undo"),
            ("/permissions", "  permission mode: ask"),
        ] {
            let at = lines
                .iter()
                .position(|line| *line == command)
                .unwrap_or_else(|| panic!("no row {command:?}:\n{screen}"));
            assert_eq!(lines[at - 1], "", "{screen}");
            assert!(lines[at + 1].starts_with(answer), "{screen}");
        }
        // Whatever wraps is set in as well.
        let from = lines.iter().position(|line| *line == "/tasks");
        let answers = lines.iter().skip(from.expect("found"));
        for line in answers.take_while(|line| !line.contains("/ commands")) {
            let set_in = line.is_empty() || line.starts_with('/') || line.starts_with("  ");
            assert!(set_in, "{line:?} in\n{screen}");
        }
        session.submit("/quit");
        session.ended();
    }
}

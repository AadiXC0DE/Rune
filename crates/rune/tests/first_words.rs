//! The words of the first screens: the opening, the first question about a
//! command and the help.

#![allow(clippy::expect_used, clippy::panic)]

mod support;

use rune_testkit::scripted::Turn;
use support::terminal::Place;

/// The first row that holds `what`, by its number.
fn row_of(screen: &str, what: &str) -> usize {
    screen
        .lines()
        .position(|row| row.contains(what))
        .unwrap_or_else(|| panic!("no {what:?} in:\n{screen}"))
}

#[test]
fn the_opening_says_what_runs_where_before_the_session_id() {
    let place = Place::new(Vec::new());
    let mut session = place.start(&[], 100, 30);
    let screen = session.until("the prompt", |screen| {
        screen.contains("session ") && screen.contains("/ commands")
    });
    assert!(
        screen
            .lines()
            .next()
            .is_some_and(|row| row.starts_with("rune ")),
        "{screen}"
    );
    assert!(row_of(&screen, "session ") > 0, "{screen}");
    assert!(!screen.contains("counts as the project"), "{screen}");
    let status = screen
        .lines()
        .find(|row| row.contains("scripted | auto"))
        .unwrap_or_else(|| panic!("no status row in:\n{screen}"));
    assert!(status.contains("| ctx "), "{status}");
    for never in ["(", "unsandboxed", "request bytes", "left"] {
        assert!(!status.contains(never), "{never} in {status}");
    }
    #[cfg(windows)]
    {
        assert!(status.contains("| no sandbox |"), "{status}");
        session.submit("/status");
        session.see("sandbox        none: commands run as you");
    }
}

#[test]
fn a_home_folder_is_said_to_be_the_whole_project() {
    let place = Place::new(Vec::new());
    let home = place.root.path().to_path_buf();
    let mut session = place.start_in(&home, &[], 120, 30);
    session.see("[this is your home folder: everything in it counts as the project;");
}

/// Asks about `command` at 100 columns and returns the screen with the question.
fn asked(command: &str) -> (Place, support::terminal::Terminal, String) {
    let arguments = serde_json::json!({ "action": "run", "command": command });
    let place = Place::new(vec![
        Turn::call("c1", "shell", &arguments.to_string()),
        Turn::text("I left it."),
    ]);
    std::fs::write(place.project().join("old.txt"), "words\n").expect("file");
    let mut session = place.start(&["--permission-mode", "ask"], 100, 40);
    session.see("session ");
    session.submit("go on");
    let screen = session.see("deny and say what to do instead");
    (place, session, screen)
}

#[test]
fn a_question_about_a_command_is_in_words_a_person_understands() {
    // The path of the command is as it was written, and the folder of the
    // project goes without saying.
    let (_place, mut session, screen) = asked(r"echo 'C:\Users\me\new app'");
    assert!(screen.contains(r"  echo 'C:\Users\me\new app'"), "{screen}");
    assert!(!screen.contains("  in "), "{screen}");
    // That it is asked about needs no reason in a mode that asks about all.
    assert!(!screen.contains("why:"), "{screen}");
    assert!(screen.contains("y  run once"), "{screen}");
    assert!(!screen.contains("then enter)"), "{screen}");
    std::thread::sleep(std::time::Duration::from_millis(1000));
    session.press("n");
    let screen = session.see("I left it.");
    // The user knows what they just did.
    assert!(screen.lines().any(|row| row.trim() == "denied"), "{screen}");
    for never in ["refused shell", "the user denied"] {
        assert!(!screen.contains(never), "{never} in:\n{screen}");
    }
}

#[test]
fn what_cannot_be_undone_says_why_and_how_to_run_it() {
    let place = Place::new(vec![
        Turn::call("c1", "shell", r#"{"action":"run","command":"rm old.txt"}"#),
        Turn::call("c2", "shell", r#"{"action":"run","command":"git push"}"#),
        Turn::text("I left both."),
    ]);
    std::fs::write(place.project().join("old.txt"), "words\n").expect("file");
    let mut session = place.start(&["--permission-mode", "auto"], 100, 40);
    session.see("session ");
    session.submit("go on");
    let screen = session.see("deny and say what to do instead");
    assert!(
        screen.contains("why: cannot be undone here: this folder is not a git repository"),
        "{screen}"
    );
    assert!(screen.contains("  y  run once (then enter)"), "{screen}");
    std::thread::sleep(std::time::Duration::from_millis(1000));
    session.press("y");
    session.see("> y  run once (then enter)");
    session.press("n");
    session.see("denied");
    let screen = session.see("  git push");
    assert!(screen.contains("why: publishes your commits"), "{screen}");
    assert!(!screen.contains("needs a person"), "{screen}");
    std::thread::sleep(std::time::Duration::from_millis(1000));
    session.press("n");
    session.see("I left both.");
    // What the model is told is as it was.
    let told = place
        .provider
        .requests()
        .last()
        .expect("a request")
        .body
        .clone();
    assert!(
        told.contains("needs a person's approval: this session has no checkpoints; the user denied this command"),
        "{told}"
    );
}

#[test]
fn the_help_begins_with_six_steps_and_holds_its_columns() {
    let place = Place::new(Vec::new());
    for cols in [100, 60] {
        let mut session = place.start(&[], cols, 40);
        session.see("/ commands");
        session.submit("/help");
        let screen = session.see("Every command:");
        let steps = ["any text", "esc", "/undo", "/model", "shift-tab", "/quit"];
        let first = row_of(&screen, "any text");
        for (at, step) in steps.iter().enumerate() {
            let row = screen
                .lines()
                .skip(first)
                .find(|row| row.starts_with(step))
                .unwrap_or_else(|| panic!("no {step:?} after {at} in:\n{screen}"));
            // Two columns, with room for the second at 60 columns too.
            assert!(
                row.get(24..).is_some_and(|text| !text.starts_with(' ')),
                "{row:?}"
            );
        }
        assert!(
            first < row_of(&screen, "Every command:"),
            "the steps come first:\n{screen}"
        );
        for row in screen.lines() {
            assert!(!row.starts_with('['), "a bracket at {cols}: {row:?}");
        }
        // What does not fit goes on under its own column.
        for row in screen.lines().skip(first).take_while(|row| !row.is_empty()) {
            let indent = row.len() - row.trim_start().len();
            assert!(indent == 0 || indent == 24, "{row:?} at {cols}");
        }
    }
}

//! A saved session belongs to a folder. What happens when it is opened in another one,
//! and when its own is gone.

#![allow(clippy::expect_used, clippy::panic)]

mod support;

use std::path::{Path, PathBuf};
use std::process::Output;

use rune_testkit::scripted::Turn;
use support::terminal::{Place, Terminal};

/// Runs the binary in `folder`, where nobody can answer a question.
fn run_in(place: &Place, folder: &Path, arguments: &[&str]) -> Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_rune"))
        .env_clear()
        .envs(place.environment())
        .current_dir(folder)
        .args(arguments)
        .stdin(std::process::Stdio::null())
        .output()
        .expect("rune")
}

fn errors(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Asks something in the project and returns the session's identifier.
fn begun(place: &Place) -> String {
    let output = run_in(place, &place.project(), &["ask", "--json", "fix the sum"]);
    assert!(output.status.success(), "{output:?}");
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).expect("JSON");
    result["session_id"].as_str().expect("id").to_owned()
}

/// The screen once it shows this, however its rows are wrapped.
fn see_words(session: &mut Terminal, words: &str) -> String {
    session.until(words, |screen| {
        let screen: Vec<&str> = screen.split_whitespace().collect();
        screen.join(" ").contains(words)
    })
}

fn folder(place: &Place, name: &str) -> PathBuf {
    let folder = place.root.path().join(name);
    std::fs::create_dir(&folder).expect("folder");
    folder
}

#[test]
fn a_run_goes_on_with_a_session_of_another_folder_only_when_told_to() {
    let place = Place::new(vec![Turn::text("ONE"), Turn::text("TWO")]);
    let id = begun(&place);
    let other = folder(&place, "other");
    let refused = run_in(&place, &other, &["ask", "--resume", &id, "more"]);
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    let said = errors(&refused);
    assert!(
        said.contains(&format!("session {id} belongs to ")),
        "{said}"
    );
    assert!(said.contains("project"), "{said}");
    assert!(said.contains("--here"), "{said}");
    // As JSON where that was asked for, and before a run in the background begins.
    let refused = run_in(&place, &other, &["ask", "--json", "--resume", &id, "more"]);
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    let result: serde_json::Value = serde_json::from_slice(&refused.stdout).expect("JSON");
    let why = result["error"].to_string();
    assert!(why.contains("belongs to"), "{result}");
    let refused = run_in(
        &place,
        &other,
        &["ask", "--background", "--resume", &id, "more"],
    );
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    assert_eq!(place.provider.request_count(), 1);

    let output = run_in(&place, &other, &["ask", "--resume", &id, "--here", "more"]);
    assert!(output.status.success(), "{output:?}");
    let said = errors(&output);
    assert!(said.contains("it belongs to this folder now"), "{said}");
    let sent = place.provider.requests();
    assert!(
        sent[1]
            .body
            .contains("The session goes on in another folder"),
        "{}",
        sent[1].body
    );
    // It is listed where it is now, and no longer where it was.
    let listed = |folder: &Path| {
        String::from_utf8(run_in(&place, folder, &["sessions"]).stdout).expect("utf8")
    };
    assert!(listed(&other).contains("fix the sum"), "{}", listed(&other));
    let before = listed(&place.project());
    assert!(!before.contains("fix the sum"), "{before}");
}

#[test]
fn a_session_moves_along_with_a_project_that_was_renamed() {
    let place = Place::new(vec![
        Turn::text("ONE"),
        Turn::text("TWO"),
        Turn::text("THREE"),
    ]);
    let id = begun(&place);
    let moved = place.root.path().join("renamed");
    std::fs::rename(place.project(), &moved).expect("renamed");
    let refused = run_in(&place, &moved, &["ask", "-c", "more"]);
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    let said = errors(&refused);
    assert!(said.contains("which is gone"), "{said}");
    assert!(said.contains(&format!("--resume {id}")), "{said}");

    let output = run_in(&place, &moved, &["ask", "--resume", &id, "more"]);
    assert!(output.status.success(), "{output:?}");
    let said = errors(&output);
    assert!(
        said.contains("which is gone; it belongs to this folder now"),
        "{said}"
    );
    // From now on it is the last one here, and nothing is said of a move.
    let output = run_in(&place, &moved, &["ask", "-c", "again"]);
    assert!(output.status.success(), "{output:?}");
    assert!(!errors(&output).contains("belongs to"), "{output:?}");
    let sent = place.provider.requests();
    assert_eq!(
        sent[2]
            .body
            .matches("The session goes on in another folder")
            .count(),
        1
    );
}

#[test]
fn a_terminal_asks_where_a_session_of_another_folder_goes_on() {
    let place = Place::new(vec![Turn::text("ONE")]);
    let id = begun(&place);
    let other = folder(&place, "other");
    let mut session = place.start_in(&other, &["resume", &id], 110, 30);
    session.see("go on [t]here or [h]ere? enter cancels:");
    session.press("\r");
    assert_eq!(session.ended(), Some(0));

    let mut session = place.start_in(&other, &["resume", &id], 110, 30);
    session.see("enter cancels:");
    session.press("t\r");
    let screen = session.see("/ commands");
    assert!(!screen.contains("belongs to this folder now"), "{screen}");
    session.see("project");
    session.submit("/exit");
    assert_eq!(session.ended(), Some(0));

    let mut session = place.start_in(&other, &["resume", &id], 110, 30);
    session.see("enter cancels:");
    session.press("h\r");
    see_words(&mut session, "it belongs to this folder now");
}

#[test]
fn a_terminal_offers_the_session_of_a_folder_that_moved() {
    let place = Place::new(vec![Turn::text("ONE")]);
    begun(&place);
    let moved = place.root.path().join("renamed");
    std::fs::rename(place.project(), &moved).expect("renamed");
    let mut session = place.start_in(&moved, &["-c"], 110, 30);
    session.see("go on with it here? [y/N]");
    session.press("y\r");
    let screen = see_words(&mut session, "it belongs to this folder now");
    assert!(screen.contains("fix the sum"), "{screen}");
}

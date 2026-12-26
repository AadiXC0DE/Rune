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
    let listed = place.run(&["sessions", "--json"], "");
    let listed: serde_json::Value = serde_json::from_slice(&listed.stdout).expect("JSON");
    let id = listed[0]["id"].as_str().expect("an id").to_owned();
    for columns in [80, 50] {
        let mut session = place.start(&[], columns, 30);
        session.see("/ commands");
        session.submit(&format!("/resume {id}"));
        let screen = session.see("goes back");
        assert_eq!(
            row(&screen, "resumed"),
            "resumed \"why is the build slow?\" with scripted, auto",
            "{screen}"
        );
        let back = row(&screen, "goes back");
        assert!(
            back.starts_with("/resume ") && back.ends_with(" goes back"),
            "{screen}"
        );
        session.press("/quit\r");
        session.ended();
    }
}

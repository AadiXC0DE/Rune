//! What Rune asks of the person, on the screen of a real terminal: a question of
//! the model, and a finished plan.

#![allow(clippy::expect_used, clippy::panic)]

mod support;

use std::time::Duration;

use rune_testkit::scripted::Turn;
use support::terminal::Place;

/// Longer than a card waits before it takes a key as an answer.
fn settle() {
    std::thread::sleep(Duration::from_millis(1_000));
}

fn edit() -> Turn {
    let change = serde_json::json!({
        "path": "app.txt", "old_string": "one", "new_string": "two",
    });
    Turn::call("e1", "edit_file", &change.to_string())
}

/// A place with a plan to answer, and what the model does once it is answered.
fn planned(then: Vec<Turn>) -> Place {
    let mut turns = vec![Turn::text("1. Change one to two.")];
    turns.extend(then);
    let place = Place::new(turns);
    std::fs::write(place.project().join("app.txt"), "one\n").expect("file");
    place
}

fn app(place: &Place) -> String {
    std::fs::read_to_string(place.project().join("app.txt")).expect("app.txt")
}

#[test]
fn a_question_is_asked_at_once_and_its_answer_stays() {
    let asked = serde_json::json!({"questions": [{
        "question": "Which database should the cache use?",
        "options": [
            {"label": "SQLite", "description": "One file, no server."},
            {"label": "Postgres", "description": "Needs a server."},
        ],
    }]});
    let place = Place::new(vec![
        Turn::call("q1", "ask_user_question", &asked.to_string()),
        Turn::text("Noted."),
    ]);
    // The mode that asks about everything does not ask whether it may ask.
    let mut session = place.start(&["--permission-mode", "ask"], 80, 30);
    session.see("/ commands");
    session.submit("which one?");
    let screen = session.see("> SQLite     One file, no server.");
    assert!(!screen.contains("ask_user_question"), "{screen}");
    // What an answer means stands there once.
    assert_eq!(screen.matches("Needs a server.").count(), 1, "{screen}");
    settle();
    session.press("\u{1b}[B");
    session.see("> Postgres   Needs a server.");
    session.press("\r");
    let screen = session.see("Noted.");
    assert!(
        screen.contains("  ? Which database should the cache use?  Postgres"),
        "{screen}"
    );
    for gone in ["ask_user_question", "SQLite", "enter answer"] {
        assert!(!screen.contains(gone), "{gone}: {screen}");
    }
}

#[test]
fn a_finished_plan_is_carried_out_with_one_key() {
    let place = planned(vec![edit(), Turn::text("Changed."), Turn::text("Checked.")]);
    let mut session = place.start(&["--permission-mode", "auto"], 80, 40);
    session.see("/ commands");
    // The task goes with the command, and is sent at once.
    session.submit("/plan change it");
    let screen = session.see("Carry out this plan?");
    assert!(screen.contains("> enter          yes, in auto"), "{screen}");
    assert_eq!(app(&place), "one\n");
    settle();
    session.press("\r");
    let screen = session.see("Changed.");
    assert_eq!(app(&place), "two\n", "{screen}");
    assert!(!screen.contains("Carry out this plan?"), "{screen}");
    let requests = place.provider.requests();
    let body: serde_json::Value = serde_json::from_str(&requests[1].body).expect("JSON");
    let messages = body["messages"].as_array().expect("messages");
    let last = messages.last().expect("a message")["content"].to_string();
    assert!(last.contains("Carry out the plan."), "{last}");
    assert!(!last.contains("<plan_mode>"), "{last}");
}

#[test]
fn a_plan_can_be_answered_with_a_remark_and_with_no() {
    let place = planned(vec![
        Turn::text("2. And say so."),
        Turn::text("Nothing left."),
    ]);
    let mut session = place.start(&["--permission-mode", "auto"], 80, 40);
    session.see("/ commands");
    session.submit("/plan change it");
    session.see("Carry out this plan?");
    settle();
    // A remark that begins with the letter of an answer is a remark.
    session.submit("also say so");
    session.see("2. And say so.");
    session.see("> enter          yes, in auto");
    settle();
    session.press("\u{1b}");
    session.see("- not carried out; still planning");
    // Enter means nothing any more, and the session goes on planning.
    session.press("\r");
    session.submit("what else?");
    session.until("the prompt of plan mode", |screen| {
        screen.contains("Nothing left.") && screen.contains("plan >")
    });
    assert_eq!(app(&place), "one\n");
    for request in place.provider.requests() {
        assert!(!request.body.contains("Carry out"), "{}", request.body);
    }
}

#[test]
fn a_plan_is_put_to_a_session_of_lines_in_words() {
    for (answer, changed) in [("y", true), ("also say so", false)] {
        let place = planned(vec![edit(), Turn::text("Changed."), Turn::text("Checked.")]);
        let mut session = place.start(&["--accessible", "--permission-mode", "auto"], 120, 60);
        session.see("Input: enter a prompt");
        session.press("/plan change it\r");
        let screen = session.see("or say what should be different");
        assert!(screen.contains("Notice: Carry out this plan?"), "{screen}");
        assert!(screen.contains("type y for yes, in auto"), "{screen}");
        session.press(&format!("{answer}\r"));
        session.until("the end of the turn", |_| {
            place.provider.request_count() >= 3
        });
        assert_eq!(app(&place) == "two\n", changed, "{answer}");
    }
}

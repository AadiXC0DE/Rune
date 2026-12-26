//! What is typed while the program starts, waits or works is never lost, and what
//! happens while nobody types is shown all the same.

#![allow(clippy::expect_used, clippy::panic)]

mod support;

use std::path::Path;
use std::time::Duration;

use rune_testkit::scripted::Turn;
use support::terminal::{Place, Terminal};

/// Types as a person does, one key after the other.
fn type_on(session: &mut Terminal, keys: &str) {
    for key in keys.chars() {
        session.press(&key.to_string());
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The words of a command that waits this long and then makes the file `done`.
fn slow(seconds: u32, done: &Path) -> Vec<String> {
    let done = done.display();
    let words: [String; 3] = if cfg!(windows) {
        [
            "powershell".to_owned(),
            "-NoProfile".to_owned(),
            format!("Start-Sleep {seconds}; Set-Content -Path '{done}' -Value done"),
        ]
    } else {
        [
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            format!("sleep {seconds}; echo done > '{done}'"),
        ]
    };
    words.to_vec()
}

/// Has a hook run at `event`.
fn with_hook(place: &Place, event: &str, words: &[String]) {
    let words = serde_json::to_string(words).expect("words");
    std::fs::write(
        place.root.path().join("config/rune/config.toml"),
        format!(
            "auto_upgrade = false\n[[hooks]]\nevent = \"{event}\"\nname = \"slow\"\n\
             timeout_ms = 30000\nargv = {words}\n"
        ),
    )
    .expect("config");
}

#[test]
fn a_message_typed_while_it_starts_is_sent() {
    let place = Place::new(vec![Turn::text("FIXED")]);
    let mut session = place.start(&[], 100, 30);
    type_on(&mut session, "fix it\r");
    session.see("FIXED");
    let sent = place.provider.requests();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].body.contains("fix it"), "{}", sent[0].body);
}

#[test]
fn the_prompt_is_alive_while_a_start_hook_runs_and_the_message_waits_for_it() {
    let place = Place::new(vec![Turn::text("ANSWERED")]);
    let done = place.root.path().join("done");
    with_hook(&place, "session_start", &slow(5, &done));
    let mut session = place.start(&[], 100, 30);
    session.see("/ commands");
    type_on(&mut session, "go on");
    session.see("> go on");
    assert!(!done.exists(), "it was shown only after the hook");
    std::thread::sleep(Duration::from_millis(300));
    session.press("\r");
    session.see("waits for the session_start hook");
    assert_eq!(place.provider.request_count(), 0);
    session.see("ANSWERED");
    assert!(done.exists(), "it was sent before the hook had ended");
    assert_eq!(place.provider.request_count(), 1);
}

/// It is over at once, whatever still runs at its start.
#[test]
fn leaving_does_not_wait_for_a_start_hook() {
    let place = Place::new(Vec::new());
    let done = place.root.path().join("done");
    with_hook(&place, "session_start", &slow(25, &done));
    let mut session = place.start(&[], 100, 30);
    session.see("/ commands");
    session.submit("/exit");
    assert_eq!(session.ended(), Some(0));
    assert!(!done.exists());
}

#[test]
fn a_message_typed_while_a_prompt_hook_runs_is_sent() {
    let place = Place::new(vec![Turn::text("FIRST"), Turn::text("SECOND")]);
    let done = place.root.path().join("done");
    with_hook(&place, "user_prompt", &slow(2, &done));
    let mut session = place.start(&[], 100, 30);
    session.see("/ commands");
    session.submit("one");
    type_on(&mut session, "and this\r");
    assert!(!done.exists(), "typed too late to say anything");
    session.until("both to be sent", |screen| {
        screen.contains("SECOND") || screen.contains("returned") || screen.contains("press Enter")
    });
    let sent = place.provider.requests();
    assert!(
        sent.last()
            .is_some_and(|last| last.body.contains("and this")),
        "{}",
        session.screen()
    );
}

/// A command the default shell of the tests understands on every system.
fn sleep(seconds: u32, word: &str) -> String {
    format!("sleep {seconds}; echo {word}")
}

#[test]
fn what_is_typed_during_a_command_of_ones_own_follows_it_by_itself() {
    let place = Place::new(vec![Turn::text("ANSWERED")]);
    let mut session = place.start(&["--permission-mode", "full-access"], 100, 40);
    session.see("/ commands");
    session.submit(&format!("!{}", sleep(4, "FIRST-OUT")));
    session.see("Running sleep 4");
    session.submit("!!echo SECOND-OUT");
    session.see("queued 1: !!echo SECOND-OUT");
    session.submit("next");
    session.see("queued 2: next");
    let screen = session.see("ANSWERED");
    assert!(screen.contains("echo SECOND-OUT"), "{screen}");
    let sent = place.provider.requests();
    assert_eq!(sent.len(), 1);
    // With what the first one printed; the second one is not for the model.
    assert!(sent[0].body.contains("FIRST-OUT"), "{}", sent[0].body);
    assert!(!sent[0].body.contains("SECOND-OUT"), "{}", sent[0].body);
}

#[test]
fn a_command_of_ones_own_typed_during_a_turn_is_no_correction() {
    let call = serde_json::json!({ "action": "run", "command": sleep(4, "SLOW") }).to_string();
    let place = Place::new(vec![
        Turn::call("s1", "shell", &call),
        Turn::text("TURN-DONE"),
    ]);
    let mut session = place.start(&["--permission-mode", "full-access"], 100, 40);
    session.see("/ commands");
    session.submit("run it");
    session.see("Running sleep 4");
    session.submit("!echo OWN-OUT");
    session.see("queued 1: !echo OWN-OUT");
    session.see("TURN-DONE");
    session.until("the command to run", |screen| {
        screen.lines().any(|row| row.trim() == "OWN-OUT")
    });
    let sent = place.provider.requests();
    assert_eq!(sent.len(), 2);
    assert!(!sent[1].body.contains("OWN-OUT"), "{}", sent[1].body);
}

#[test]
fn what_waits_for_a_stopped_command_comes_back_into_the_prompt() {
    let place = Place::new(Vec::new());
    let mut session = place.start(&["--permission-mode", "full-access"], 100, 40);
    session.see("/ commands");
    session.submit(&format!("!{}", sleep(30, "NEVER")));
    session.see("Running sleep 30");
    session.submit("next");
    session.see("queued 1: next");
    session.press("\u{1b}");
    session.until("the message in the prompt", |screen| {
        screen.lines().any(|row| row.trim_end() == "> next") && !screen.contains("queued 1")
    });
    assert_eq!(place.provider.request_count(), 0);
}

//! What a permission says before it is given, what it takes for an answer, and
//! what it covers afterwards, on the screen of a real terminal.

#![allow(clippy::expect_used, clippy::panic)]

mod support;

use std::path::Path;
use std::time::Duration;

use rune_testkit::scripted::Turn;
use serde_json::{Value, json};
use support::terminal::{Place, Terminal};

/// Longer than a card waits before it takes a key as an answer.
fn settle() {
    std::thread::sleep(Duration::from_millis(1_000));
}

/// A call of the shell.
fn runs(id: &str, command: &str) -> Turn {
    let call = json!({"action": "run", "command": command});
    Turn::call(id, "shell", &call.to_string())
}

/// A session that asks about everything, with the first message sent.
fn asked(place: &Place, cols: u16, rows: u16) -> Terminal {
    let mut session = place.start(&["--permission-mode", "ask"], cols, rows);
    session.see("/ commands");
    session.submit("go on");
    session
}

/// What the model was told of its calls, in the last request.
fn told(place: &Place) -> String {
    let requests = place.provider.requests();
    let last = requests.last().expect("a request");
    let body: Value = serde_json::from_str(&last.body).expect("JSON");
    let messages = body["messages"].as_array().expect("messages");
    messages
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| message["content"].to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The files under `folder` that hold `text`.
fn holding(folder: &Path, text: &str) -> Vec<String> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(folder).expect("folder").flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(holding(&path, text));
        } else if std::fs::read(&path)
            .is_ok_and(|bytes| String::from_utf8_lossy(&bytes).contains(text))
        {
            found.push(path.to_string_lossy().into_owned());
        }
    }
    found
}

/// The field asks for words, and a key among them is no secret of the model's.
#[test]
fn a_key_said_with_a_no_is_hidden_and_one_alone_is_not_sent() {
    let place = Place::new(vec![runs("r1", "make x"), Turn::text("Understood.")]);
    let mut session = asked(&place, 100, 30);
    session.see("Run this command?");
    settle();
    session.press("\t");
    session.see("say no, and send it");
    let secret = "k3Vx9Qm2Tz7Lp4Wb8Rn5".repeat(3);
    let key = format!("sk-ant-api03-{secret}");
    session.press(&key);
    session.see("(hidden, 73 characters)");
    settle();
    session.press("\r");
    let screen = session.see("that is an API key, so it was not sent or kept");
    assert!(!screen.contains(&secret), "it was drawn: {screen}");
    assert_eq!(place.provider.request_count(), 1);

    session.press(&format!("use this key {key}"));
    settle();
    session.press("\r");
    session.see("Understood.");
    let told = told(&place);
    assert!(told.contains("and said: use this key "), "{told}");
    assert!(!told.contains(&secret), "{told}");
    let kept = holding(place.root.path(), &secret);
    assert!(kept.is_empty(), "{kept:?}");
    assert!(!session.screen().contains(&secret));
}

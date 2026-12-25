//! With `plan_model` set, what is sent in plan mode goes to that model and the
//! rest to the one the session is on, all of it one conversation.

#![allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

#[path = "support/editor.rs"]
mod editor;
mod support;
use editor::Editor;
#[path = "support/two_providers.rs"]
mod two_providers;
use two_providers::Home;

use rune_testkit::routes::{Asked, Reply, RouteServer};
use serde_json::{Value, json};

/// A server that answers every prompt at once, with its name.
fn server(name: &'static str) -> RouteServer {
    RouteServer::start(move |asked| {
        if asked.path != "/v1/chat/completions" {
            return Reply::missing();
        }
        Reply::chat(
            &["Said by ", name],
            &json!({"prompt_tokens": 100, "completion_tokens": 10}),
        )
    })
}

fn chats(server: &RouteServer) -> Vec<Asked> {
    server
        .asked()
        .into_iter()
        .filter(|asked| asked.path == "/v1/chat/completions")
        .collect()
}

/// The model of each request, with the words the user typed last.
fn sent(server: &RouteServer) -> Vec<(String, String)> {
    chats(server)
        .iter()
        .map(|asked| {
            let body = asked.json();
            let last = body["messages"]
                .as_array()
                .and_then(|messages| messages.last())
                .map(|message| message["content"].to_string())
                .expect("a message");
            let word = ["one", "two", "three", "four", "five"]
                .into_iter()
                .rfind(|word| last.contains(word))
                .unwrap_or("?");
            (
                body["model"].as_str().expect("a model").to_owned(),
                word.to_owned(),
            )
        })
        .collect()
}

/// The requests `rune usage` books to `large` of the first provider and to `small`
/// of the second.
fn booked(home: &Home) -> [Value; 2] {
    let output = home
        .command()
        .args(["usage", "--json"])
        .output()
        .expect("rune usage");
    let usage: Value = serde_json::from_slice(&output.stdout).expect("JSON");
    [("first", "large"), ("second", "small")]
        .map(|(provider, model)| usage["by_provider"][provider][model]["requests"].clone())
}

fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
    expected
        .iter()
        .map(|(model, word)| ((*model).to_owned(), (*word).to_owned()))
        .collect()
}

#[test]
fn planning_goes_to_another_provider_and_the_work_comes_back() {
    let (first, second) = (server("first"), server("second"));
    let home = Home::new(&first, &second, "plan_model = 'second::small'");
    let shown = home.session("one\n/plan\ntwo\nthree\n/plan off\nfour\nfive\n/quit\n");
    assert_eq!(
        sent(&first),
        pairs(&[("large", "one"), ("large", "four"), ("large", "five")]),
        "{shown}"
    );
    assert_eq!(
        sent(&second),
        pairs(&[("small", "two"), ("small", "three")]),
        "{shown}"
    );
    for line in [
        "the next message goes to second::small",
        "planning on small on second",
        "back on large on first",
    ] {
        assert_eq!(shown.matches(line).count(), 1, "{line}: {shown}");
    }
    // One conversation: each reads what the other said, word for word.
    let there = &chats(&second)[0].json()["messages"];
    assert!(there.to_string().contains("Said by first"), "{there}");
    assert!(there.to_string().contains("<plan_mode>"), "{there}");
    let back = chats(&first)[1].json()["messages"].to_string();
    assert!(back.contains("Said by second"), "{back}");
    assert_eq!(booked(&home), [3, 2]);
    // The choice is this session's: the next one starts where this one did.
    let shown = home.session("one\n/quit\n");
    assert_eq!(chats(&second).len(), 2, "{shown}");
    assert_eq!(sent(&first).len(), 4, "{shown}");
}

#[test]
fn a_model_of_the_same_provider_can_plan() {
    let (first, second) = (server("first"), server("second"));
    let home = Home::new(&first, &second, "plan_model = 'planner'");
    let shown = home.session("one\n/plan\ntwo\n/plan off\nthree\n/quit\n");
    assert_eq!(
        sent(&first),
        pairs(&[("large", "one"), ("planner", "two"), ("large", "three")]),
        "{shown}"
    );
    assert_eq!(chats(&second).len(), 0, "{shown}");
}

#[test]
fn passing_through_plan_mode_moves_nothing() {
    let (first, second) = (server("first"), server("second"));
    let home = Home::new(&first, &second, "plan_model = 'second::small'");
    let shown = home.session("one\n/plan\n/plan off\ntwo\n/quit\n");
    assert_eq!(
        sent(&first),
        pairs(&[("large", "one"), ("large", "two")]),
        "{shown}"
    );
    assert_eq!(chats(&second).len(), 0, "{shown}");
    assert!(!shown.contains("planning on"), "{shown}");
    assert!(!shown.contains("back on"), "{shown}");
}

#[test]
fn a_model_chosen_by_hand_while_planning_stays() {
    let (first, second) = (server("first"), server("second"));
    let home = Home::new(&first, &second, "plan_model = 'planner'");
    let shown =
        home.session("/plan\none\n/model chosen\ntwo\n/plan off\nthree\n/plan\nfour\n/quit\n");
    assert_eq!(
        sent(&first),
        pairs(&[
            ("planner", "one"),
            ("chosen", "two"),
            ("chosen", "three"),
            ("planner", "four"),
        ]),
        "{shown}"
    );
}

#[test]
fn a_model_that_cannot_be_reached_is_said_once_and_the_message_is_sent() {
    let (first, second) = (server("first"), server("second"));
    let home = Home::new(&first, &second, "plan_model = 'anthropic::claude'");
    let shown = home.session("/plan\none\ntwo\n/plan off\nthree\n/quit\n");
    assert_eq!(
        sent(&first),
        pairs(&[("large", "one"), ("large", "two"), ("large", "three")]),
        "{shown}"
    );
    let line = "plan_model anthropic::claude cannot be used: anthropic is not connected";
    assert_eq!(shown.matches(line).count(), 1, "{shown}");
}

#[test]
fn the_model_of_plan_mode_can_be_chosen_to_carry_the_plan_out() {
    let (first, second) = (server("first"), server("second"));
    let home = Home::new(&first, &second, "plan_model = 'second::small'");
    let shown =
        home.session("/plan\none\n/plan off\n/model small\ntwo\n/model large\nthree\n/quit\n");
    assert_eq!(
        sent(&second),
        pairs(&[("small", "one"), ("small", "two")]),
        "{shown}"
    );
    assert_eq!(sent(&first), pairs(&[("large", "three")]), "{shown}");
}

#[test]
fn a_command_with_a_model_of_its_own_is_asked_of_the_session_s_provider() {
    let (first, second) = (server("first"), server("second"));
    let home = Home::new(&first, &second, "plan_model = 'second::small'");
    let folder = home.root.path().join("project/.rune/commands");
    std::fs::create_dir_all(&folder).expect("commands");
    std::fs::write(
        folder.join("quick.md"),
        "---\ndescription: d\nmodel: other\n---\nquick $ARGUMENTS\n",
    )
    .expect("command");
    let shown = home.session(
        "one\n/plan\ntwo\n/quick three\nquick three\n/plan off\n/quick four\nquick four\nfive\n/quit\n",
    );
    let elsewhere: Vec<String> = sent(&second).into_iter().map(|(model, _)| model).collect();
    assert!(
        !elsewhere.contains(&"other".to_owned()),
        "{elsewhere:?} {shown}"
    );
    let here = sent(&first);
    assert!(
        here.contains(&("other".to_owned(), "four".to_owned())),
        "{here:?} {shown}"
    );
    assert_eq!(here.last(), pairs(&[("large", "five")]).last(), "{shown}");
}

#[test]
fn a_model_its_provider_does_not_list_is_said_before_anything_is_sent() {
    let first = server("first");
    let second = RouteServer::start(|asked| {
        if asked.path.starts_with("/v1/models") {
            return Reply::json(&json!({"data": [{"id": "small"}]}));
        }
        Reply::chat(&["Said by second"], &json!({}))
    });
    let home = Home::new(&first, &second, "plan_model = 'second::smal'");
    let shown = home.session("/plan\none\n/quit\n");
    assert_eq!(sent(&first), pairs(&[("large", "one")]), "{shown}");
    assert_eq!(chats(&second).len(), 0, "{shown}");
    assert!(shown.contains("does not list a model `smal`"), "{shown}");
}

#[test]
fn an_editor_s_session_is_never_left_on_the_model_of_plan_mode() {
    let project = |home: &Home| home.root.path().join("project");
    let start = |home: &Home| {
        let mut command = home.command();
        command.arg("acp");
        Editor::over(command)
    };
    let planned = |home: &Home| {
        let mut editor = start(home);
        let session = editor.open(&project(home));
        editor.say(3, &session, "one");
        let params = json!({"sessionId": session, "modeId": "plan"});
        editor.call(4, "session/set_mode", &params);
        editor.say(5, &session, "two");
        (editor, session)
    };
    // The effort changed while planning, then the session was reopened.
    let (first, second) = (server("first"), server("second"));
    let home = Home::new(&first, &second, "plan_model = 'second::small'");
    let (mut editor, session) = planned(&home);
    let choice = json!({"sessionId": session, "configId": "effort", "value": "high"});
    editor.call(6, "session/set_config_option", &choice);
    drop(editor);
    let mut editor = start(&home);
    editor.load(&session, &project(&home));
    // It still plans, and goes back to its own model afterwards.
    editor.say(3, &session, "three");
    assert_eq!(
        sent(&second),
        pairs(&[("small", "two"), ("small", "three")])
    );
    let params = json!({"sessionId": session, "modeId": "auto"});
    editor.call(4, "session/set_mode", &params);
    editor.say(5, &session, "four");
    assert_eq!(sent(&first), pairs(&[("large", "one"), ("large", "four")]));
    drop(editor);

    // A copy plans as the session it was made of does.
    let (first, second) = (server("first"), server("second"));
    let home = Home::new(&first, &second, "plan_model = 'second::small'");
    let (mut editor, session) = planned(&home);
    let copy =
        editor.call(6, "_rune/session/fork", &json!({"sessionId": session}))["sessionId"].clone();
    editor.say(7, &copy, "three");
    editor.say(8, &session, "four");
    assert_eq!(sent(&first), pairs(&[("large", "one")]));
    let planned = [("small", "two"), ("small", "three"), ("small", "four")];
    assert_eq!(sent(&second), pairs(&planned));

    // Loaded again while it is open.
    editor.load(&session, &project(&home));
    editor.say(9, &session, "five");
    assert_eq!(sent(&second).last(), pairs(&[("small", "five")]).last());

    // Chosen to carry the plan out.
    editor.say(11, &session, "one");
    let params = json!({"sessionId": session, "modeId": "ask"});
    editor.call(12, "session/set_mode", &params);
    let choice = json!({"sessionId": session, "configId": "model", "value": "second::small"});
    editor.call(13, "session/set_config_option", &choice);
    editor.say(14, &session, "two");
    assert_eq!(sent(&second).last(), pairs(&[("small", "two")]).last());
}

#[test]
fn an_editor_plans_on_its_model_and_reopens_on_the_other() {
    let (first, second) = (server("first"), server("second"));
    let home = Home::new(&first, &second, "plan_model = 'second::small'");
    let project = home.root.path().join("project");
    let start = || {
        let mut command = home.command();
        command.arg("acp");
        Editor::over(command)
    };
    let mode = |editor: &mut Editor, id: u64, session: &Value, mode: &str| {
        let params = json!({"sessionId": session, "modeId": mode});
        editor.call(id, "session/set_mode", &params);
    };
    let shown_model = |editor: &Editor| {
        editor
            .updates
            .iter()
            .rfind(|update| update["sessionUpdate"] == "config_option_update")
            .and_then(|update| update["configOptions"].as_array())
            .and_then(|options| options.iter().find(|option| option["id"] == "model"))
            .map(|option| option["currentValue"].clone())
            .expect("the model")
    };
    let mut editor = start();
    let session = editor.open(&project);
    editor.say(3, &session, "one");
    mode(&mut editor, 4, &session, "plan");
    assert_eq!(shown_model(&editor), "first::large");
    editor.say(5, &session, "two");
    assert_eq!(shown_model(&editor), "second::small");
    mode(&mut editor, 6, &session, "ask");
    editor.say(7, &session, "three");
    assert_eq!(shown_model(&editor), "first::large");
    mode(&mut editor, 8, &session, "plan");
    editor.say(9, &session, "four");
    drop(editor);
    assert_eq!(sent(&first), pairs(&[("large", "one"), ("large", "three")]));
    assert_eq!(sent(&second), pairs(&[("small", "two"), ("small", "four")]));

    assert_eq!(booked(&home), [2, 2]);

    // A reopened session still plans, and is on its own model afterwards.
    let mut editor = start();
    editor.load(&session, &project);
    editor.say(3, &session, "five");
    assert_eq!(sent(&second).last(), pairs(&[("small", "five")]).last());
    mode(&mut editor, 4, &session, "ask");
    editor.say(5, &session, "one");
    assert_eq!(sent(&first).last(), pairs(&[("large", "one")]).last());
}

#[test]
fn an_editor_is_told_that_the_model_cannot_be_reached() {
    let (first, second) = (server("first"), server("second"));
    let home = Home::new(&first, &second, "plan_model = 'anthropic::claude'");
    let mut command = home.command();
    command.arg("acp");
    let mut editor = Editor::over(command);
    let session = editor.open(&home.root.path().join("project"));
    let params = json!({"sessionId": session, "modeId": "plan"});
    editor.call(3, "session/set_mode", &params);
    editor.say(4, &session, "one");
    editor.say(5, &session, "two");
    assert_eq!(sent(&first), pairs(&[("large", "one"), ("large", "two")]));
    let told = editor.text("agent_message_chunk");
    assert_eq!(
        told.matches("plan_model cannot be used: anthropic is not connected")
            .count(),
        1,
        "{told}"
    );
}

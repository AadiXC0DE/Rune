//! The words of the first screens: the opening, the first question about a
//! command and the help.

#![allow(clippy::expect_used, clippy::panic)]

mod support;

use rune_testkit::routes::{Reply, RouteServer};
use rune_testkit::scripted::Turn;
use support::terminal::{Place, Terminal};

/// The first row that holds `what`, by its number.
fn row_of(screen: &str, what: &str) -> usize {
    screen
        .lines()
        .position(|row| row.contains(what))
        .unwrap_or_else(|| panic!("no {what:?} in:\n{screen}"))
}

#[test]
fn the_opening_says_where_it_runs_and_what_one_can_do() {
    let place = Place::new(Vec::new());
    let mut session = place.start(&[], 100, 30);
    let screen = session.see("> say what to change, or ask about this project");
    assert!(
        screen
            .lines()
            .next()
            .is_some_and(|row| row.starts_with("rune ") && row.contains(" in ~")),
        "{screen}"
    );
    // Each fact stands there once, and an id nobody can use yet not at all.
    for once in ["scripted", "auto", "project"] {
        let found = screen
            .lines()
            .filter(|row| !row.starts_with('>') && row.contains(once))
            .count();
        assert_eq!(found, 1, "{once} in:\n{screen}");
    }
    assert!(!screen.contains("session "), "{screen}");
    assert!(!screen.contains("tip: "), "{screen}");
    assert!(!screen.contains("counts as the project"), "{screen}");
    let status = screen
        .lines()
        .find(|row| row.contains("auto · scripted"))
        .unwrap_or_else(|| panic!("no status row in:\n{screen}"));
    assert!(status.contains("· ctx "), "{status}");
    for never in ["(", "unsandboxed", "request bytes", "left"] {
        assert!(!status.contains(never), "{never} in {status}");
    }
    #[cfg(windows)]
    {
        assert!(status.contains("· no sandbox"), "{status}");
        session.submit("/status");
        session.see("sandbox        none: commands run as you");
    }
}

#[test]
fn a_home_folder_is_said_to_be_the_whole_project() {
    let place = Place::new(Vec::new());
    let home = place.root.path().to_path_buf();
    let mut session = place.start_in(&home, &[], 120, 30);
    session.see("  this is your home folder: everything in it counts as the project;");
}

/// Asks about `command` at 100 columns and returns the screen with the question.
fn asked(command: &str) -> (Place, Terminal, String) {
    let arguments = serde_json::json!({ "action": "run", "command": command });
    let place = Place::new(vec![
        Turn::call("c1", "shell", &arguments.to_string()),
        Turn::text("I left it."),
    ]);
    std::fs::write(place.project().join("old.txt"), "words\n").expect("file");
    let mut session = place.start(&["--permission-mode", "ask"], 100, 40);
    session.see("/ commands");
    session.submit("go on");
    let screen = session.see("do not, and say what to do instead");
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
    assert!(!screen.contains("No rule"), "{screen}");
    assert!(screen.contains("y     run it once"), "{screen}");
    assert!(!screen.contains("then enter"), "{screen}");
    std::thread::sleep(std::time::Duration::from_millis(1000));
    session.press("n");
    let screen = session.see("I left it.");
    // The user knows what they just did.
    let row = r"- not run: echo 'C:\Users\me\new app'";
    assert!(screen.lines().any(|line| line.trim() == row), "{screen}");
    for never in ["refused ", "the user denied"] {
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
    session.see("/ commands");
    session.submit("go on");
    let screen = session.see("do not, and say what to do instead");
    assert!(
        screen.contains("Run this? It deletes files and cannot be undone here")
            && screen.contains("Undo needs a git repository, and this folder is none"),
        "{screen}"
    );
    assert!(screen.contains("  y then enter   run it once"), "{screen}");
    std::thread::sleep(std::time::Duration::from_millis(1000));
    session.press("y");
    session.see("> enter          run it once");
    session.press("n");
    session.see("- not run: rm old.txt");
    let screen = session.see("  git push");
    assert!(
        screen.contains("It publishes your commits and cannot be undone here"),
        "{screen}"
    );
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
        let screen = session.see("This conversation");
        let steps = ["any text", "esc", "/undo", "/model", "shift-tab", "/quit"];
        let first = row_of(&screen, "any text");
        for (at, step) in steps.iter().enumerate() {
            let row = screen
                .lines()
                .skip(first)
                .find(|row| row.starts_with(&format!("  {step} ")))
                .unwrap_or_else(|| panic!("no {step:?} after {at} in:\n{screen}"));
            // Two columns, with room for the second at 60 columns too.
            assert!(
                row.get(24..).is_some_and(|text| !text.starts_with(' ')),
                "{row:?}"
            );
        }
        assert!(
            first < row_of(&screen, "This conversation"),
            "the steps come first:\n{screen}"
        );
        for row in screen.lines() {
            assert!(!row.starts_with('['), "a bracket at {cols}: {row:?}");
        }
        // What does not fit goes on under its own column.
        for row in screen.lines().skip(first).take_while(|row| !row.is_empty()) {
            let indent = row.len() - row.trim_start().len();
            assert!(indent == 2 || indent == 24, "{row:?} at {cols}");
        }
    }
}

/// A server that answers and will not list its models.
fn unlisted() -> RouteServer {
    RouteServer::start(|asked| {
        if asked.method == "GET" {
            Reply::error(403, &serde_json::json!({ "error": { "message": "no" } }))
        } else {
            Reply::chat(&["Hello to you."], &serde_json::Value::Null)
        }
    })
}

/// Starts a session that names a provider and a key and no model.
fn without_a_model(place: &Place, provider: &str, server: &RouteServer) -> Terminal {
    let mut variables = place.environment();
    variables
        .retain(|(name, _)| !matches!(*name, "RUNE_MODEL" | "RUNE_PROVIDER" | "RUNE_BASE_URL"));
    variables.push(("RUNE_PROVIDER", provider.to_owned()));
    variables.push(("RUNE_BASE_URL", server.address()));
    Terminal::start(&[], &variables, &place.project(), 100, 40)
}

#[test]
fn a_session_without_a_model_starts_on_the_default_and_keeps_the_first_words() {
    let model = rune_net::providers::lookup("deepseek")
        .and_then(|entry| entry.default_model)
        .expect("a default model");
    let (place, server) = (Place::new(Vec::new()), unlisted());
    let mut session = without_a_model(&place, "deepseek", &server);
    let screen = session.see("/model picks another");
    assert!(
        screen.contains("could not list models from deepseek: "),
        "{screen}"
    );
    session.submit("hello");
    session.see("Hello to you.");
    let asked = server.asked();
    let sent = asked
        .iter()
        .find(|asked| asked.method == "POST")
        .expect("a request");
    assert_eq!(sent.json()["model"], model);
    assert!(sent.body.contains("hello"), "{}", sent.body);
    // Nobody chose it, so it is not kept as if somebody had.
    let kept = std::fs::read_to_string(place.root.path().join("config/rune/config.toml"));
    assert_eq!(kept.expect("settings"), "auto_upgrade = false\n");
}

#[test]
fn a_name_nobody_listed_is_asked_about_before_it_is_the_model() {
    let (place, server) = (Place::new(Vec::new()), unlisted());
    let mut session = without_a_model(&place, "chat_completions", &server);
    session.see("type a model id");
    let ask = "> no model hello is listed; enter uses it anyway, esc goes back";
    session.press("hello");
    session.see("> use hello (not listed)");
    std::thread::sleep(std::time::Duration::from_millis(300));
    session.press("\r");
    session.see(ask);
    session.press("\u{1b}");
    session.see("> use hello (not listed)");
    // Another name is asked about anew.
    session.press("2");
    session.see("> use hello2 (not listed)");
    std::thread::sleep(std::time::Duration::from_millis(300));
    session.press("\r");
    session.see("> no model hello2 is listed");
    session.press("\r");
    session.see("model set to hello2");
}

#[test]
fn a_word_that_leaves_other_programs_leaves_this_one_too() {
    let place = Place::new(vec![Turn::text("Hello.")]);
    for word in ["exit", "quit", ":q"] {
        let mut session = place.start(&[], 100, 30);
        session.see("/ commands");
        session.submit(word);
        assert_eq!(session.ended(), Some(0), "{word}");
        for arguments in [&["--accessible"][..], &[]] {
            let output = place.run(arguments, &format!("{word}\nhello\n"));
            assert!(output.status.success(), "{word}: {output:?}");
        }
    }
    assert_eq!(place.provider.request_count(), 0);
    // With anything beside it, and outside a session, it is a message.
    let output = place.run(&["ask", "exit"], "");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(place.provider.request_count(), 1);
}

#[test]
fn a_queued_word_is_a_message_like_any_other() {
    let place = Place::new(vec![
        Turn::call(
            "s1",
            "shell",
            r#"{"action":"run","command":"echo SLOW; sleep 5"}"#,
        ),
        Turn::text("Ran it."),
        Turn::text("Exit what?"),
    ]);
    let mut session = place.start(&["--permission-mode", "full-access"], 100, 40);
    session.see("/ commands");
    session.submit("run it");
    session.see("running  echo SLOW");
    // Not told to the turn that runs either.
    session.submit("/plan_model");
    session.see("rune config set plan_model <value>");
    session.press("exit");
    session.see("> exit");
    // Right behind the letters it would be a part of what was pasted.
    std::thread::sleep(std::time::Duration::from_millis(300));
    session.press("\t");
    session.see("queued 1: exit");
    session.see("Exit what?");
    let sent = place.provider.requests();
    assert!(
        sent.iter()
            .all(|request| !request.body.contains("/plan_model"))
    );
    assert!(sent.iter().any(|request| request.body.contains("exit")));
}

#[test]
fn a_setting_typed_with_a_slash_is_not_sent() {
    let place = Place::new(vec![Turn::text("Never.")]);
    let mut session = place.start(&[], 100, 30);
    session.see("/ commands");
    session.submit("/plan_model");
    session.see("rune config set plan_model <value>");
    for arguments in [&["--accessible"][..], &[]] {
        let output = place.run(arguments, "/plan_model\n/temperature\n");
        let shown = String::from_utf8_lossy(&output.stdout);
        for name in ["plan_model", "temperature"] {
            let how = format!("rune config set {name} <value>");
            assert!(shown.contains(&how), "{shown}");
        }
    }
    assert_eq!(place.provider.request_count(), 0);
}

/// Starts it where no provider is connected and nothing can be reached.
fn unconnected(place: &Place, cols: u16, rows: u16) -> Terminal {
    let config = place.root.path().join("config/rune/config.toml");
    std::fs::write(config, "auto_upgrade = false\noffline = true\n").expect("config");
    let environment: Vec<_> = place
        .environment()
        .into_iter()
        .filter(|(name, _)| {
            ![
                "RUNE_PROVIDER",
                "RUNE_BASE_URL",
                "RUNE_MODEL",
                "RUNE_API_KEY_ENV",
            ]
            .contains(name)
        })
        .collect();
    Terminal::start(&[], &environment, &place.project(), cols, rows)
}

#[test]
fn the_list_of_providers_says_its_keys_once_and_marks_what_it_cuts() {
    let place = Place::new(Vec::new());
    let mut session = unconnected(&place, 50, 30);
    let screen = session.see("↑↓ choose   enter connect   esc not now");
    assert!(!screen.contains("up/down"), "{screen}");
    let plan = screen
        .lines()
        .find(|row| row.contains("ChatGPT"))
        .unwrap_or_else(|| panic!("no plan in:\n{screen}"));
    assert!(plan.trim_end().ends_with('\u{2026}'), "{plan:?}");

    // A list of names that Tab completes says so still.
    let mut session = place.start(&[], 100, 30);
    session.see("/ commands");
    session.press("/mod");
    session.see("↑↓ choose   enter take   esc back");
}

#[test]
fn what_ask_mode_asks_about_is_what_the_help_says() {
    let place = Place::new(vec![
        Turn::call(
            "e1",
            "edit_file",
            r#"{"path":"a.txt","old_string":"one","new_string":"two"}"#,
        ),
        Turn::text("Edited."),
        Turn::text("Nothing to run."),
    ]);
    let file = place.project().join("a.txt");
    std::fs::write(&file, "one\n").expect("file");
    let arguments = ["--accessible", "--permission-mode", "ask"];
    let output = place.run(&arguments, "/help\nchange it\n/quit\n");
    let shown = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        shown.contains("ask you before each command, work alone, or only plan"),
        "{shown}"
    );
    assert_eq!(std::fs::read_to_string(&file).expect("file"), "two\n");

    // The rules the reference gives to somebody who wants to be asked.
    let tools = ["edit_file", "write_file", "apply_patch", "rename_file"];
    let rules = tools.map(|tool| {
        format!(
            "[[permission.rules]]
tool = \"{tool}\"
match = \"*\"
decision = \"ask\"
"
        )
    });
    let config = place.root.path().join("config/rune/config.toml");
    std::fs::write(config, ["auto_upgrade = false\n", &rules.concat()].concat()).expect("config");
    for tool in tools {
        let action = format!("{tool}:src/a.py");
        let output = place.run(&["permissions", "--explain", &action, "--json"], "");
        let told: serde_json::Value = serde_json::from_slice(&output.stdout).expect("JSON");
        assert_eq!(told["outcome"], "ask", "{told}");
    }
}

#[test]
fn every_key_can_be_reached_on_a_small_screen() {
    let place = Place::new(Vec::new());
    let mut session = place.start(&[], 80, 24);
    session.see("/ commands");
    session.press("?");
    let screen = session.see("Keys while it works");
    let stop = screen
        .lines()
        .find(|row| row.contains("stop the running turn; with text, press twice"))
        .unwrap_or_else(|| panic!("no way to stop in:\n{screen}"));
    assert!(stop.trim_start().starts_with("esc "), "{stop:?}");
    assert!(!screen.contains('\u{2026}'), "{screen}");
    // End.
    session.press("\u{1b}[F");
    session.see("open the whole transcript in a pager");
    session.press("q");
    session.until("the prompt", |screen| {
        screen.contains("/ commands") && !screen.contains("in a pager")
    });
}

#[test]
fn a_model_with_no_room_for_rune_is_said_to_have_none() {
    let refusal = r#"{"error":{"message":"This model's maximum context length is 8192 tokens. However, your messages resulted in 9120 tokens.","code":"context_length_exceeded"}}"#;
    let refused = || Turn::http_error(400, refusal);
    let place = Place::new((0..8).map(|_| refused()).collect());
    let mut session = place.start(&[], 60, 30);
    session.see("/ commands");
    session.submit("hello");
    let screen = session.see("choose another with");
    let said = screen.split_whitespace().collect::<Vec<_>>().join(" ");
    let advice = "the window of scripted is too small for Rune's own instructions and tools; \
                  give the server a larger one, or choose another with /model";
    // No word is broken at the edge.
    assert!(said.contains(advice), "{screen}");
    for never in ["/compact", "start a new session"] {
        assert!(!said.contains(never), "{never} in:\n{screen}");
    }
}

#[test]
fn a_long_message_is_shown_by_its_ends() {
    let place = Place::new(vec![Turn::text("It is a log.")]);
    let log: Vec<String> = (0..60)
        .map(|line| format!("line {line} of a log"))
        .collect();
    let asked = format!("{}\nwhat is this?", log.join("\n"));
    let output = place.run(&["ask", &asked], "");
    assert!(output.status.success(), "{output:?}");
    let mut session = place.start(&["-c"], 100, 50);
    let screen = session.see("It is a log.");
    assert!(
        screen.contains(" more lines; ctrl-o shows them]"),
        "{screen}"
    );
    assert!(!screen.contains("line 30 of a log"), "{screen}");
    assert!(screen.contains("what is this?"), "{screen}");
}

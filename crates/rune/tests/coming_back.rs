//! Leaving a session and coming back to it: which one is opened, and that it
//! looks as it did.

#![allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

#[path = "support/editor.rs"]
mod editor;
mod support;

use editor::Editor;
use rune_testkit::scripted::Turn;
use serde_json::json;
use support::CommandExt as _;
use support::terminal::{Place, Terminal};

const EDIT: &str = r#"{"path":"app.py","old_string":"return a - b","new_string":"return a + b"}"#;

/// The rows of a screen from the first that holds `from` to the last that holds
/// `to`, without what depends on how long something took.
fn rows(screen: &str, from: &str, to: &str) -> Vec<String> {
    let lines: Vec<&str> = screen.lines().map(str::trim_end).collect();
    let first = lines.iter().position(|row| row.contains(from));
    let last = lines.iter().rposition(|row| row.contains(to));
    let (Some(first), Some(last)) = (first, last) else {
        panic!("no {from:?} to {to:?} in:\n{screen}");
    };
    lines[first..=last]
        .iter()
        // The line that closes a turn says what it cost and how long it took, and
        // what cannot be undone is said once for each start.
        .filter(|row| {
            let summary = row.strip_prefix("  ").is_some_and(|row| {
                row.starts_with(|first: char| first == '$' || first.is_ascii_digit())
            });
            !summary && !row.contains("verified: ") && !row.contains("(no git repository)")
        })
        .map(|row| {
            // A time at the end moves what stands before it.
            let time = |word: &str| {
                word.ends_with('s') && word.starts_with(|first: char| first.is_ascii_digit())
            };
            row.split(" \u{b7} ")
                .flat_map(str::split_whitespace)
                .filter(|word| !time(word))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|row| !row.is_empty())
        .collect()
}

#[test]
fn the_next_day_opens_the_work_and_it_looks_as_it_did() {
    let place = Place::new(vec![
        Turn::call("r1", "read_file", r#"{"path":"app.py"}"#),
        Turn::call("e1", "edit_file", EDIT),
        Turn::text("The sign was wrong."),
        // The answer to the note that nothing checked the change.
        Turn::text("There is nothing to run here."),
        Turn::call(
            "w1",
            "write_file",
            r#"{"path":"new.py","content":"first = 1\nsecond = 2\n"}"#,
        ),
        Turn::call("f1", "read_file", r#"{"path":"missing.py"}"#),
        Turn::text("Written."),
        Turn::text("Nothing to run for that either."),
    ]);
    std::fs::write(
        place.project().join("app.py"),
        "def add(a, b):\n    return a - b\n",
    )
    .expect("file");
    let arguments = ["--permission-mode", "full-access"];
    let mut evening = place.start(&arguments, 100, 60);
    evening.see("/ commands");
    evening.submit("fix the sum");
    evening.see("There is nothing to run here.");
    evening.until("the turn to end", |screen| {
        screen.contains("/ commands") && !screen.contains("esc stop")
    });
    evening.submit("now a new file");
    let screen = evening.see("Nothing to run for that either.");
    let seen = rows(&screen, "fix the sum", "Nothing to run for that either.");
    for part in [
        "- ",
        "return a - b",
        "return a + b",
        "not tested yet; Rune asked for a test run",
        "+ first = 1",
        "read missing.py",
    ] {
        assert!(
            seen.iter().any(|row| row.contains(part)),
            "no {part:?} in {seen:#?}"
        );
    }
    evening.until("the turn to end", |screen| {
        screen.contains("/ commands") && !screen.contains("esc stop")
    });
    evening.submit("/quit");
    evening.see("saved; rune -c goes on here");
    assert_eq!(evening.ended(), Some(0));

    // Somebody looks in and leaves again without a word.
    let mut look = place.start(&arguments, 100, 60);
    look.see("/ commands");
    look.submit("/quit");
    assert_eq!(look.ended(), Some(0));
    let screen = look.screen();
    assert!(!screen.contains("saved;"), "{screen}");

    let mut morning = place.start(&["-c", "--permission-mode", "full-access"], 100, 60);
    let screen = morning.see("Nothing to run for that either.");
    assert_eq!(
        rows(&screen, "fix the sum", "Nothing to run for that either."),
        seen
    );
    for never in ["harness_check", "old_string", "\"path\""] {
        assert!(!screen.contains(never), "{never} in:\n{screen}");
    }
    // Undo reaches the turns of the evening.
    morning.submit("/undo");
    morning.see("restored");
    assert!(!place.project().join("new.py").exists());
}

#[test]
fn a_change_that_was_undone_is_said_to_be_when_the_work_is_opened_again() {
    let git = std::process::Command::new("git").arg("--version").output();
    if !git.is_ok_and(|output| output.status.success()) {
        eprintln!("skipped: git is not installed");
        return;
    }
    let place = Place::new(vec![
        Turn::call("e1", "edit_file", EDIT),
        Turn::text("Fixed."),
        Turn::text("There is nothing to run here."),
    ]);
    std::fs::write(place.project().join("app.py"), "return a - b\n").expect("file");
    let mut run = std::process::Command::new("git");
    let made = run
        .args(["init", "-q"])
        .current_dir(place.project())
        .status();
    assert!(made.expect("git init").success());
    let lines = "fix the sum\n/undo\n/redo\n/undo\n/quit\n";
    let arguments = ["--accessible", "--permission-mode", "full-access"];
    let output = place.run(&arguments, lines);
    let shown = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        shown.contains("restored the workspace to before \"fix the sum\""),
        "{shown}"
    );

    let output = place.run(&["--accessible", "-c"], "/quit\n");
    let shown = String::from_utf8_lossy(&output.stdout).into_owned();
    let steps: Vec<&str> = shown
        .lines()
        .filter(|line| line.contains("edited app.py") || line.contains("done: the files"))
        .collect();
    let back = "Notice: undone: the files went back to before \"fix the sum\"";
    let forward = "Notice: redone: the files went forward to after \"fix the sum\"";
    assert_eq!(steps.len(), 4, "{shown}");
    assert_eq!(steps[1..], [back, forward, back], "{shown}");
}

#[test]
fn going_on_where_nothing_was_begun_says_so_and_begins() {
    let place = Place::new(vec![Turn::text("Hello."), Turn::text("Hello again.")]);
    let elsewhere = place.root.path().join("other");
    std::fs::create_dir(&elsewhere).expect("folder");
    let output = place.run(&["ask", "hi"], "");
    assert!(output.status.success(), "{output:?}");

    let mut session = place.start_in(&elsewhere, &["-c"], 100, 40);
    session.see("no session in this folder yet; this is a new one");
    session.submit("hi");
    session.see("Hello again.");
}

#[test]
fn a_session_nobody_said_anything_in_is_in_no_list() {
    let place = Place::new(vec![Turn::text("Hello.")]);
    let looked = |arguments: &[&str], input: &str| {
        let output = place.run(arguments, input);
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).expect("utf8")
    };
    looked(&["--accessible"], "/quit\n");
    assert_eq!(looked(&["sessions"], "").trim(), "no sessions stored");
    let said = looked(&["--accessible"], "hi there\n/quit\n");
    assert!(
        said.contains("Notice: saved; rune -c goes on here"),
        "{said}"
    );
    looked(&["--accessible"], "/quit\n");

    let list = looked(&["sessions"], "");
    assert_eq!(list.trim().lines().count(), 1, "{list}");
    assert!(list.contains("hi there"), "{list}");
    let list = looked(&["--accessible"], "/resume\n/quit\n");
    assert!(!list.contains("untitled"), "{list}");
    let last = looked(&["session", "last", "--json"], "");
    assert!(last.contains("hi there"), "{last}");

    // They are still there for who removes them.
    let all = ["sessions", "prune", "--older-than", "0", "--dry-run"];
    let removed = looked(&all, "");
    assert!(removed.lines().count() >= 4, "{removed}");

    // The clock was set back a little since: they are from a time still to come.
    for session in std::fs::read_dir(place.root.path().join("state/sessions")).expect("sessions") {
        let dir = session.expect("session").path();
        let log = dir.join("events.jsonl");
        let text = std::fs::read_to_string(&log).expect("log");
        let later = text.lines().map(|line| {
            let mut frame: serde_json::Value = serde_json::from_str(line).expect("frame");
            let at = frame["timestamp_ms"].as_u64().expect("time");
            frame["timestamp_ms"] = (at + 30_000).into();
            format!("{frame}\n")
        });
        let later: String = later.collect();
        std::fs::write(&log, later).expect("log");
        std::fs::remove_file(dir.join("session.json")).expect("summary");
    }
    assert_eq!(looked(&all, "").lines().count(), removed.lines().count());
    let old = looked(&["sessions", "prune", "--older-than", "1", "--dry-run"], "");
    assert!(old.starts_with("0 sessions"), "{old}");
}

#[test]
fn an_editor_lists_no_session_that_was_opened_and_left_without_a_word() {
    let place = Place::new(vec![Turn::text("Hello.")]);
    let project = place.project();
    let editor = || {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_rune"));
        command
            .isolated_env()
            .envs(place.environment())
            .current_dir(&project)
            .arg("acp");
        Editor::over(command)
    };
    let titles = |editor: &mut Editor, id: u64| {
        let listed = editor.call(id, "session/list", &json!({"cwd": project}));
        let sessions = listed["sessions"].as_array().expect("sessions").clone();
        let titles = sessions.iter().map(|session| session["title"].clone());
        titles.collect::<Vec<_>>()
    };
    let mut first = editor();
    for _ in 0..2 {
        first.open(&project);
    }
    let said = first.open(&project);
    first.say(5, &said, "hi there");
    // Those that are open may still be used.
    assert_eq!(titles(&mut first, 6).len(), 3);
    drop(first);
    assert_eq!(titles(&mut editor(), 7), [json!("hi there")]);
}

#[test]
fn a_command_typed_before_a_message_is_shown_as_it_was() {
    let place = Place::new(vec![Turn::text("I saw it.")]);
    let mut first = place.start(&["--permission-mode", "full-access"], 100, 50);
    first.see("/ commands");
    first.submit("! echo SEEN-BY-BOTH");
    first.until("the command to end", |screen| {
        screen.contains("✓ ran") && screen.contains("/ commands")
    });
    first.submit("what did it print?");
    let screen = first.see("I saw it.");
    let seen = rows(&screen, "! echo", "I saw it.");
    first.until("the turn to end", |screen| {
        screen.contains("/ commands") && !screen.contains("esc stop")
    });
    first.submit("/quit");
    first.see("saved; rune -c goes on here");
    first.ended();

    let mut again = place.start(&["-c"], 100, 50);
    let screen = again.see("I saw it.");
    assert_eq!(rows(&screen, "! echo", "I saw it."), seen);
    assert!(!screen.contains("The user ran a command"), "{screen}");
}

/// Waits until the turn on screen has ended.
fn turn_ends(session: &mut Terminal) {
    session.until("the turn to end", |screen| {
        screen.contains("/ commands") && !screen.contains("esc stop")
    });
}

#[test]
fn what_is_said_to_a_running_turn_stays_where_it_was_delivered() {
    let place = Place::new(vec![
        Turn::call(
            "s1",
            "shell",
            r#"{"action":"run","command":"echo SLOW; sleep 6"}"#,
        ),
        Turn::text("Tabs it is."),
        Turn::call(
            "s2",
            "shell",
            r#"{"action":"run","command":"echo AGAIN; sleep 60"}"#,
        ),
        Turn::text("Spaces it is."),
    ]);
    let arguments = ["--permission-mode", "full-access"];
    let mut first = place.start(&arguments, 100, 50);
    first.see("/ commands");
    first.submit("run it");
    first.see("running  echo SLOW");
    first.submit("use tabs please");
    first.see("steering: use tabs please");
    first.see("Tabs it is.");
    turn_ends(&mut first);
    let screen = first.screen();
    let seen = rows(&screen, "run it", "Tabs it is.");
    let at = |what: &str| {
        let found: Vec<usize> = (0..seen.len())
            .filter(|at| seen[*at].contains(what))
            .collect();
        assert_eq!(found.len(), 1, "{what:?} in {seen:#?}");
        found[0]
    };
    assert!(at("ran echo SLOW") < at("use tabs please"), "{seen:#?}");
    assert!(at("use tabs please") < at("Tabs it is."), "{seen:#?}");
    assert!(!screen.contains("applied 1"), "{screen}");

    // A turn that is stopped first gives the words back, and they are shown once
    // when they are sent after all.
    first.submit("go on");
    first.see("running  echo AGAIN");
    first.submit("use spaces please");
    first.see("steering: use spaces please");
    first.press("\u{1b}");
    let screen = first.until("the words back in the prompt", |screen| {
        screen.contains("  interrupted") && screen.contains("> use spaces please")
    });
    assert_eq!(
        screen.matches("use spaces please").count(),
        1,
        "only in the draft:\n{screen}"
    );
    first.press("\r");
    let screen = first.see("Spaces it is.");
    assert_eq!(screen.matches("use spaces please").count(), 1, "{screen}");
    turn_ends(&mut first);
    first.submit("/quit");
    first.see("saved; rune -c goes on here");
    first.ended();

    let mut again = place.start(&["-c"], 100, 50);
    let screen = again.see("Spaces it is.");
    assert_eq!(rows(&screen, "run it", "Tabs it is."), seen);
}

#[test]
fn a_line_typed_ahead_without_a_screen_is_shown_once() {
    for arguments in [&["--accessible"][..], &[]] {
        let place = Place::new(vec![Turn::text("Done."), Turn::text("Tabs it is.")]);
        let output = place.run(arguments, "run it\nuse tabs please\n/quit\n");
        let shown = String::from_utf8_lossy(&output.stdout);
        assert_eq!(shown.matches("use tabs please").count(), 1, "{shown}");
    }
}

#[test]
fn the_next_day_says_what_was_denied() {
    let place = Place::new(vec![
        Turn::call(
            "n1",
            "shell",
            r#"{"action":"run","command":"npm install left-pad"}"#,
        ),
        Turn::text("Not installed."),
    ]);
    let mut first = place.start(&["--permission-mode", "ask"], 100, 50);
    first.see("/ commands");
    first.submit("install it");
    first.see("do not, and say what to do instead");
    std::thread::sleep(std::time::Duration::from_millis(1000));
    first.press("\t");
    first.see("say no, and send it");
    first.press("use no packages");
    first.see("use no packages");
    std::thread::sleep(std::time::Duration::from_millis(300));
    first.press("\r");
    first.see("Not installed.");
    turn_ends(&mut first);
    first.submit("/quit");
    first.see("saved; rune -c goes on here");
    first.ended();

    let mut again = place.start(&["-c"], 100, 50);
    let screen = again.see("Not installed.");
    assert!(
        screen.contains("- not run: npm install left-pad. You said: use no packages"),
        "{screen}"
    );
}

#[test]
fn a_command_that_ended_with_its_session_is_not_said_to_run_the_next_day() {
    let wait = if cfg!(windows) {
        "Start-Sleep -Seconds 300"
    } else {
        "sleep 300"
    };
    let start = json!({"action": "run", "command": wait, "yield_time_ms": 200});
    let place = Place::new(vec![
        Turn::call("s1", "shell", &start.to_string()),
        Turn::text("It runs."),
        Turn::text("No, it ended."),
        Turn::text("Still not."),
    ]);
    let arguments = ["--accessible", "--permission-mode", "full-access"];
    let output = place.run(&arguments, "start it\n/quit\n");
    let shown = String::from_utf8_lossy(&output.stdout).into_owned();
    let stopped = format!("Notice: stopped: {wait}");
    let left: Vec<&str> = shown.lines().skip_while(|line| *line != stopped).collect();
    assert_eq!(
        left,
        [&stopped, "Notice: saved; rune -c goes on here"],
        "{shown}"
    );

    // Looking in tells the person, and the model hears of it with the next message, once.
    let ended = format!("Notice: ended when this session was closed: {wait}");
    let arguments = ["--accessible", "-c", "--permission-mode", "full-access"];
    let output = place.run(&arguments, "does it still run?\n/quit\n");
    let shown = String::from_utf8_lossy(&output.stdout).into_owned();
    assert_eq!(shown.matches(&ended).count(), 1, "{shown}");
    assert!(!shown.contains("stopped:"), "{shown}");
    let asked = |at: usize| -> serde_json::Value {
        serde_json::from_str(&place.provider.requests()[at].body).expect("a body")
    };
    let last = |body: &serde_json::Value| {
        let messages = body["messages"].as_array().expect("messages");
        messages.last().expect("a message")["content"].to_string()
    };
    let told = last(&asked(2));
    assert!(
        told.contains("ended when this conversation was closed"),
        "{told}"
    );
    let output = place.run(&["ask", "--resume", "last", "and now?"], "");
    assert!(output.status.success(), "{output:?}");
    let told = last(&asked(3));
    assert!(told.contains("and now?"), "{told}");
    assert!(!told.contains("conversation was closed"), "{told}");
}

#[test]
fn a_run_that_goes_on_with_a_session_hears_what_ended_with_it() {
    let wait = if cfg!(windows) {
        "Start-Sleep -Seconds 300"
    } else {
        "sleep 300"
    };
    let start = json!({"action": "run", "command": wait, "yield_time_ms": 200});
    let place = Place::new(vec![
        Turn::call("s1", "shell", &start.to_string()),
        Turn::text("It runs."),
        // The run says once that the command ends with it.
        Turn::text("Let it end."),
        Turn::text("No."),
    ]);
    let mode = ["--permission-mode", "full-access"];
    let output = place.run(&[&["ask", "start it"], &mode[..]].concat(), "");
    assert!(output.status.success(), "{output:?}");
    let more = ["ask", "--resume", "last", "does it run?"];
    let output = place.run(&[&more, &mode[..]].concat(), "");
    assert!(output.status.success(), "{output:?}");
    let body = &place.provider.requests()[3].body;
    assert!(
        body.contains("ended when this conversation was closed"),
        "{body}"
    );
}

#[test]
fn a_subfolder_names_the_project_it_is_in() {
    let place = Place::new(vec![Turn::text("Hello."), Turn::text("Hello again.")]);
    let output = place.run(&["ask", "hi"], "");
    assert!(output.status.success(), "{output:?}");
    let inside = place.project().join("src/deep");
    std::fs::create_dir_all(&inside).expect("folders");
    std::fs::create_dir(place.project().join(".git")).expect("a repository");
    std::fs::write(place.project().join(".rune.toml"), "").expect("settings");
    let run = |arguments: &[&str]| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_rune"))
            .env_clear()
            .envs(place.environment())
            .current_dir(&inside)
            .args(arguments)
            .stdin(std::process::Stdio::null())
            .output()
            .expect("rune");
        [output.stdout, output.stderr]
            .map(|shown| String::from_utf8_lossy(&shown).into_owned())
            .concat()
    };
    let above = "project above has 1: start rune there, or see rune sessions --all";
    let shown = run(&["sessions"]);
    assert!(shown.starts_with("no sessions stored\n"), "{shown}");
    assert!(shown.contains(above), "{shown}");
    let mut session = place.start_in(&inside, &["-c"], 160, 40);
    session.see("above has 1: start rune there");
    session.submit("/quit");
    assert_eq!(session.ended(), Some(0));

    let unread = "project; read only when rune is started there: .rune.toml";
    let shown = run(&["ask", "hi"]);
    assert!(shown.contains(unread), "{shown}");
    // In the project itself there is nothing to say.
    let output = place.run(&["sessions"], "");
    let shown = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(!shown.contains("above has"), "{shown}");
}

#[test]
fn words_after_resume_are_looked_for_in_the_list() {
    let place = Place::new(vec![Turn::text("Hello.")]);
    let output = place.run(&["ask", "the invoice problem"], "");
    assert!(output.status.success(), "{output:?}");
    let mut session = place.start(&[], 100, 30);
    session.see("/ commands");
    session.submit("/resume receipt");
    let screen = session.see("no match for `receipt`");
    assert!(screen.contains("sessions in this workspace"), "{screen}");
    // The search can go on from there.
    session.press("\u{15}invoice");
    session.see("the invoice problem");
}

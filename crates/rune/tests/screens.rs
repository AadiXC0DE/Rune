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
    // A tip is told once, so the narrow screen comes first.
    for (columns, rows) in [(50, 60), (80, 40)] {
        let mut session = place.start(&["--permission-mode", "ask"], columns, rows);
        session.see("/ commands");
        session.submit("/tasks");
        session.see("no commands are running");
        session.submit("/undo");
        session.see("nothing to undo");
        session.submit("/permissions");
        session.see("permission mode: ask");
        session.submit("/goal ship it");
        let told = if columns == 50 {
            "goal is met"
        } else {
            "goal: ship it"
        };
        let screen = session.see(told);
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

#[test]
fn the_menu_of_commands_explains_each_one_within_the_screen() {
    let place = Place::new(Vec::new());
    for columns in [80, 50] {
        let mut session = place.start(&[], columns, 30);
        session.see("/ commands");
        session.press("/");
        let screen = session.see("1-8 of ");
        let undo = row(&screen, "/undo");
        assert_eq!(
            undo.ends_with("take back the file changes of the last turn"),
            columns == 80,
            "{screen}"
        );
        assert!(columns == 80 || undo.ends_with('…'), "{screen}");
        assert!(!screen.contains("[preview|confirm]"), "{screen}");
        // What people do most comes first, and another name of it not at all.
        assert!(
            row(&screen, "choose a model").starts_with("> /model"),
            "{screen}"
        );
        assert!(!screen.contains("/models"), "{screen}");
        session.press("undo");
        session.see("/undo [preview|confirm]");
        session.press("\u{15}");
        session.submit("/quit");
        session.ended();
    }
}

#[test]
fn a_row_says_what_was_done_and_a_failure_says_why() {
    let command = "echo first-error; echo b; echo c; echo d; echo e; exit 3";
    let calls = |id: &str, name: &str, arguments: serde_json::Value| {
        Turn::call(id, name, &arguments.to_string())
    };
    let place = Place::new(vec![
        calls("r", "read_file", serde_json::json!({"path": "app.txt"})),
        calls(
            "s",
            "shell",
            serde_json::json!({"action": "run", "command": command}),
        ),
        calls(
            "e",
            "edit_file",
            serde_json::json!({"path": "app.txt", "old_string": "gone", "new_string": "two"}),
        ),
        calls(
            "w",
            "write_file",
            serde_json::json!({"path": "new.txt", "content": "x\n"}),
        ),
        calls("o", "read_file", serde_json::json!({"path": "../far.txt"})),
        Turn::text("All tried."),
    ]);
    std::fs::write(place.project().join("app.txt"), "one\n").expect("file");
    std::fs::write(place.root.path().join("far.txt"), "far\n").expect("file");
    let mut session = place.start(&["--permission-mode", "full-access"], 90, 50);
    session.see("/ commands");
    session.submit("go");
    let screen = session.until("the end of the turn", |screen| {
        screen.contains("All tried.") && screen.contains("/ commands")
    });
    assert!(
        row(&screen, "read ").starts_with("✓ read     app.txt"),
        "{screen}"
    );
    let ran = row(&screen, "ran ");
    assert!(ran.starts_with("✗ ran      echo first-error;"), "{screen}");
    assert!(ran.contains("   exit 3"), "{screen}");
    let below: Vec<&str> = screen
        .lines()
        .map(str::trim)
        .skip_while(|line| !line.contains("✗ ran"))
        .skip(1)
        .take(4)
        .collect();
    assert_eq!(
        below,
        ["first-error", "d", "e", "… 2 more lines, ctrl-o"],
        "{screen}"
    );
    assert!(
        row(&screen, "edited").starts_with("✗ edited   app.txt"),
        "{screen}"
    );
    assert!(
        screen.contains("    the text to replace is not in the file"),
        "{screen}"
    );
    assert!(
        row(&screen, "created").starts_with("✓ created  new.txt"),
        "{screen}"
    );
    // The reason is whole, and the folder of the test is not what it begins with.
    assert!(
        screen.contains("    outside this project; start Rune with --add-dir <folder> to allow it"),
        "{screen}"
    );
    for inner in [
        "read_file",
        "write_file",
        "edit_file",
        "old_string",
        "shell ",
        "[",
    ] {
        assert!(!screen.contains(inner), "{inner}: {screen}");
    }
}

#[test]
fn every_list_has_its_keys_under_it_and_they_do_what_they_say() {
    let mut slow = Turn::text("Done at last.");
    slow.delay_ms = 3_000;
    let place = Place::new(vec![Turn::text("Hello."), slow]);
    let output = place.run(&["ask", "the invoice problem"], "");
    assert!(output.status.success(), "{output:?}");
    let mut session = place.start(&[], 100, 40);
    session.see("/ commands");
    for (command, keys) in [
        (
            "/model",
            "↑↓ choose   enter use, also for new sessions   tab only here   esc back",
        ),
        (
            "/theme",
            "↑↓ choose   enter use   type to search   esc back",
        ),
        (
            "/resume",
            "↑↓ choose   enter open   tab all workspaces   type to search   esc back",
        ),
    ] {
        session.submit(command);
        let screen = session.see(keys);
        let last = screen.lines().rfind(|line| !line.trim().is_empty());
        assert_eq!(last.map(str::trim_end), Some(keys), "{screen}");
        assert!(!screen.contains("/ commands"), "{screen}");
        if command == "/resume" {
            session.press("\t");
            session.see("sessions in every workspace");
            session.see("tab this workspace");
        }
        session.press("\u{1b}");
        session.see("/ commands");
    }
    // While it works the row says how to stop, and Escape does.
    session.submit("wait for it");
    session.see("esc stop   enter tell it now   tab send later");
    session.press("\u{1b}");
    session.see("  interrupted");
}

#[test]
fn help_is_one_page_and_a_question_mark_opens_it_at_the_keys() {
    let place = Place::new(Vec::new());
    let mut session = place.start(&[], 80, 40);
    session.see("/ commands");
    session.submit("/help");
    let screen = session.see("This conversation");
    assert!(screen.starts_with("First steps"), "{screen}");
    assert!(screen.contains("\nFiles"), "{screen}");
    session.press("q");
    session.see("/ commands");
    session.press("?");
    let screen = session.see("Keys while it works");
    assert!(screen.starts_with("Keys"), "{screen}");
    assert!(screen.contains("  shift-tab             "), "{screen}");
    // The commands stand above on the same page.
    session.press("g");
    session.see("First steps");
    session.press("q");
    session.see("/ commands");
}

#[test]
fn a_command_known_from_elsewhere_does_what_it_is_called_for() {
    let place = Place::new(vec![Turn::text("Hello.")]);
    let skill = place.project().join("skills/release-notes");
    std::fs::create_dir_all(&skill).expect("skill folder");
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: release-notes\ndescription: Write the notes of a release.\n---\nText.\n",
    )
    .expect("skill");
    let mut session = place.start(&[], 100, 50);
    session.see("/ commands");
    session.submit("/usage");
    session.see("no requests have been made in this session yet");
    session.submit("/skills");
    session.see("  release-notes  Write the notes of a release.");
    session.submit("/statusline");
    session.see("  ✓ mode");
    // The settings are a list, and what is chosen there can be changed at once.
    session.submit("/config");
    session.see("↑↓ choose   enter change   type to search   esc back");
    session.press("perm");
    session.see("> permissions");
    std::thread::sleep(std::time::Duration::from_millis(300));
    session.press("\r");
    let screen = session.see("auto (current)");
    assert_eq!(row(&screen, "> /"), "> /permissions", "{screen}");
}

#[test]
fn the_start_tells_what_is_known_of_the_project_and_then_makes_room() {
    let place = Place::new(vec![Turn::text("Fixed."), Turn::text("Hello.")]);
    std::fs::write(place.project().join("AGENTS.md"), "Be short.\n").expect("file");
    let output = place.run(&["ask", "fix the login page"], "");
    assert!(output.status.success(), "{output:?}");
    for columns in [100, 50] {
        let mut session = place.start(&[], columns, 30);
        let screen = session.see("> say what to change, or ask about");
        let said = screen.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            said.contains(
                "AGENTS.md is read · last here, just now: \"fix the login page\", /resume"
            ),
            "{screen}"
        );
        // The words go with the first letter, and do not come back after a message.
        session.press("h");
        session.until("the letter alone", |screen| {
            screen.lines().any(|row| row.trim_end() == "> h")
        });
        session.press("\u{15}");
        session.see("> say what to change");
        session.submit("/quit");
        session.ended();
    }
}

#[test]
fn a_plan_stands_in_the_conversation_once() {
    let plan = |id: &str, statuses: [&str; 3]| {
        let steps = ["Read the code", "Change the sign", "Run the test"];
        let steps: Vec<serde_json::Value> = steps
            .iter()
            .zip(statuses)
            .map(|(step, status)| serde_json::json!({"step": step, "status": status}))
            .collect();
        let arguments = serde_json::json!({ "plan": steps });
        Turn::call(id, "update_plan", &arguments.to_string())
    };
    let place = Place::new(vec![
        plan("p1", ["in_progress", "pending", "pending"]),
        plan("p2", ["completed", "in_progress", "pending"]),
        plan("p3", ["completed", "completed", "completed"]),
        Turn::text("All three are done."),
        Turn::text("Nothing more."),
    ]);
    let mut session = place.start(&["--permission-mode", "full-access"], 90, 50);
    session.see("/ commands");
    session.submit("do it");
    let screen = session.see("All three are done.");
    for (line, times) in [
        ("  ● Read the code", 1),
        ("  ○ Run the test", 1),
        ("  ✓ step 1 of 3: Read the code", 1),
        ("  ✓ step 2 of 3: Change the sign", 1),
        ("  ✓ step 3 of 3: Run the test", 1),
    ] {
        assert_eq!(screen.matches(line).count(), times, "{line}: {screen}");
    }
    session.see("plan 3/3");
    session.until("the prompt", |screen| screen.contains("/ commands"));
    session.submit("anything else?");
    let screen = session.see("Nothing more.");
    // A turn that had nothing to do with it does not speak of it.
    assert_eq!(screen.matches("plan 3/3").count(), 1, "{screen}");
}

#[test]
fn what_a_turn_ends_with_stands_apart_and_undo_names_the_message() {
    let edit = serde_json::json!({
        "path": "app.py", "old_string": "one", "new_string": "two",
    });
    let shell = serde_json::json!({
        "action": "run", "command": "echo up; sleep 60", "yield_time_ms": 500,
    });
    let place = Place::new(vec![
        Turn::call("e", "edit_file", &edit.to_string()),
        Turn::text("Changed."),
        Turn::text("Nothing to run."),
        Turn::call("s", "shell", &shell.to_string()),
        Turn::text("It runs."),
    ]);
    std::fs::write(place.project().join("app.py"), "one\n").expect("file");
    let made = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(place.project())
        .status();
    let has_git = made.is_ok_and(|status| status.success());
    let mut session = place.start(&["--permission-mode", "full-access"], 50, 60);
    session.see("> say what");
    session.submit("make it two");
    let screen = session.see("! not verified: ");
    let rows: Vec<&str> = screen.lines().map(str::trim_end).collect();
    let at = rows
        .iter()
        .position(|row| row.starts_with("  1 file +1 -1 · "))
        .unwrap_or_else(|| panic!("no line of the turn:\n{screen}"));
    assert_eq!(rows[at - 1], "", "{screen}");
    assert!(
        !rows[at].contains(" in ") && !rows[at].contains(" out"),
        "{screen}"
    );
    // What matters wraps where it does not fit.
    assert_eq!(
        rows[at + 1],
        "  ! not verified: nothing checked app.py after it",
        "{screen}"
    );
    assert_eq!(rows[at + 2], "    changed", "{screen}");
    session.until("the prompt", |screen| screen.contains("/ commands"));
    session.submit("/undo");
    if has_git {
        let screen = session.see("/redo brings it back");
        assert!(screen.contains("before \"make it two\""), "{screen}");
    } else {
        session.see("restored app.py");
    }
    session.submit("start it");
    let screen = session.see("It runs.");
    assert!(
        row(&screen, "started ").starts_with("● started  echo up; "),
        "{screen}"
    );
    session.until("the prompt", |screen| screen.contains("/ commands"));
    session.submit("/quit");
    session.ended();
    // A list says how a session is only where that is something to know.
    let mut session = place.start(&["-r"], 100, 30);
    let screen = session.see("enter open");
    assert!(!screen.contains("done "), "{screen}");
    // The prompt, the title, the list: in the order of every other list.
    let mut lines = screen.lines().map(str::trim_end);
    assert!(lines.any(|line| line == ">"), "{screen}");
    assert_eq!(lines.next(), Some("sessions in this workspace"), "{screen}");
    assert!(
        row(&screen, "make it two").contains("  2 turns  "),
        "{screen}"
    );
}

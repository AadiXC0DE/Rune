//! What is typed while the program starts, waits or works is never lost, and what
//! happens while nobody types is shown all the same.

#![allow(clippy::expect_used, clippy::panic)]

mod support;

use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

use rune_testkit::scripted::Turn;
use support::terminal::{Place, Terminal, WAIT};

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

/// Waits until `text` is saved as not sent.
fn saved(place: &Place, text: &str) {
    let folder = place.root.path().join("state/drafts");
    let started = std::time::Instant::now();
    loop {
        let found = std::fs::read_dir(&folder)
            .into_iter()
            .flatten()
            .flatten()
            .map(|file| file.path())
            // One is written beside it first, and then takes its place.
            .filter(|path| path.extension().is_some_and(|end| end == "txt"))
            .any(|path| std::fs::read_to_string(path).is_ok_and(|kept| kept.contains(text)));
        if found {
            return;
        }
        assert!(started.elapsed() < WAIT, "{text:?} was not saved");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The words of an earlier session stood in front of the ones typed at the start, and
/// both were sent as one message.
#[test]
fn what_an_earlier_session_left_is_never_part_of_what_is_typed_at_the_start() {
    let place = Place::new(vec![Turn::text("A-RUST-PROJECT")]);
    let mut session = place.start(&[], 100, 30);
    session.see("/ commands");
    session.press("delete the whole build folder and");
    session.see("> delete the whole build folder and");
    saved(&place, "delete the whole build folder and");
    // Its window is closed.
    drop(session);
    let mut session = place.start(&[], 100, 30);
    type_on(&mut session, "what is this?\r");
    // Up is for the prompt, once the turn is over.
    let screen = session.until("the end of the turn", |screen| {
        screen.contains("A-RUST-PROJECT") && screen.contains("/ commands")
    });
    let said = "not sent last time: \"delete the whole build folder and\"; up brings it back";
    assert!(screen.contains(said), "{screen}");
    let sent = place.provider.requests();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].body.contains("what is this?"), "{}", sent[0].body);
    assert!(
        !sent[0].body.contains("delete the whole"),
        "{}",
        sent[0].body
    );
    session.press("\u{1b}[A");
    session.see("> delete the whole build folder and");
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

/// Whether this is what stands in the prompt.
fn prompts(screen: &str, text: &str) -> bool {
    screen.lines().any(|row| row.trim_end() == text)
}

/// The model's side of a conversation: the last message of each request.
fn asked(place: &Place) -> Vec<String> {
    place
        .provider
        .requests()
        .iter()
        .map(|request| {
            let body: serde_json::Value = serde_json::from_str(&request.body).expect("JSON");
            let last = body["messages"].as_array().and_then(|all| all.last());
            last.expect("a message")["content"].to_string()
        })
        .collect()
}

/// They stood in the prompt in one piece, `firstsecondhalf`, and nothing was sent.
#[test]
fn messages_sent_while_a_start_hook_runs_keep_their_order_and_their_ends() {
    let place = Place::new(vec![Turn::text("ONE"), Turn::text("TWO")]);
    let done = place.root.path().join("done");
    with_hook(&place, "session_start", &slow(8, &done));
    let mut session = place.start(&[], 100, 30);
    session.see("/ commands");
    session.submit("first");
    session.see("waits for the session_start hook");
    session.submit("second");
    session.see("queued 1: second");
    session.press("half");
    session.see("> half");
    assert!(!done.exists(), "typed too late to say anything");
    session.see("TWO");
    session.until("what is still being typed", |screen| {
        prompts(screen, "> half")
    });
    let asked = asked(&place);
    assert_eq!(asked.len(), 2, "{asked:?}");
    assert!(asked[0].contains("first"), "{asked:?}");
    assert!(
        asked[1].contains("second") && !asked[1].contains("half"),
        "{asked:?}"
    );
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

/// The terminal stood still while it ran, and of two lines typed then none was sent.
#[test]
fn the_prompt_is_alive_while_a_prompt_hook_runs_and_each_line_is_sent() {
    let place = Place::new(vec![Turn::text("ONE"), Turn::text("TWO")]);
    let done = place.root.path().join("done");
    with_hook(&place, "user_prompt", &slow(6, &done));
    let mut session = place.start(&[], 100, 30);
    session.see("/ commands");
    session.submit("first");
    session.see("waits for the user_prompt hook");
    session.submit("second");
    session.see("queued 1: second");
    session.submit("/quit");
    session.see("queued 2: /quit");
    assert!(!done.exists(), "typed too late to say anything");
    assert_eq!(session.ended(), Some(0));
    let asked = asked(&place);
    assert_eq!(asked.len(), 2, "{asked:?}");
    assert!(asked[0].contains("first"), "{asked:?}");
    assert!(
        asked[1].contains("second") && !asked[1].contains("quit"),
        "{asked:?}"
    );
}

/// The hook may be there to hold the message back, so without it nothing is sent.
#[test]
fn a_prompt_hook_that_is_stopped_gives_the_messages_back() {
    let place = Place::new(vec![Turn::text("ONE")]);
    let done = place.root.path().join("done");
    with_hook(&place, "user_prompt", &slow(25, &done));
    let mut session = place.start(&[], 100, 30);
    session.see("/ commands");
    session.submit("first");
    session.see("waits for the user_prompt hook");
    session.submit("second");
    session.see("queued 1: second");
    session.press("half");
    session.see("> half");
    session.press("\u{1b}");
    session.see("the user_prompt hook was stopped, so nothing was sent");
    session.until("all of it in the prompt", |screen| {
        let rows: Vec<&str> = screen.trim_end().lines().map(str::trim).collect();
        rows.ends_with(&["> first", "", "second", "", "half"])
    });
    assert_eq!(place.provider.request_count(), 0);
    assert!(!done.exists());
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
    session.see("running  sleep 4");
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
    session.see("running  sleep 4");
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
    session.see("running  sleep 30");
    // The keys named are those that do something now.
    let screen = session.see("esc stop   enter send after this");
    assert!(!screen.contains("shift-tab"), "{screen}");
    session.submit("next");
    session.see("queued 1: next");
    session.press("\u{1b}");
    let screen = session.until("the message in the prompt", |screen| {
        screen.lines().any(|row| row.trim_end() == "> next") && !screen.contains("queued 1")
    });
    let row = screen.lines().find(|row| row.contains("ran      sleep 30"));
    assert!(
        row.is_some_and(|row| row.contains("interrupted")),
        "{screen}"
    );
    assert_eq!(place.provider.request_count(), 0);
}

/// Whether a row of the screen says how many commands run.
fn counts_one(screen: &str) -> bool {
    screen.contains("· 1 running")
}

#[test]
fn a_command_that_ends_while_nobody_types_is_told_to_the_user_and_the_model() {
    let call = serde_json::json!({
        "action": "run",
        "command": "echo up; sleep 6; echo 'crashed: port in use'; exit 3",
        "yield_time_ms": 500,
    })
    .to_string();
    let place = Place::new(vec![
        Turn::call("s1", "shell", &call),
        Turn::text("STARTED"),
        Turn::text("IT-CRASHED"),
    ]);
    let mut session = place.start(&["--permission-mode", "full-access"], 110, 40);
    session.see("/ commands");
    session.submit("start the server");
    session.until("the server to run", |screen| {
        screen.contains("STARTED") && counts_one(screen)
    });
    // No key is pressed from here on.
    let screen = session.see("` exited with status 3 after ");
    assert!(screen.contains("s: crashed: port in use"), "{screen}");
    session.until("the count to go", |screen| !counts_one(screen));
    session.submit("/tasks");
    let screen = session.see("ended since you last looked:");
    assert!(screen.contains("no commands are running"), "{screen}");
    session.submit("/tasks");
    session.until("it to be shown once", |screen| {
        screen.matches("no commands are running").count() == 2
    });
    assert_eq!(
        session
            .screen()
            .matches("ended since you last looked")
            .count(),
        1
    );
    session.submit("how is it?");
    session.see("IT-CRASHED");
    let sent = place.provider.requests();
    let last = sent.last().expect("a request");
    assert!(last.body.contains("exited with status 3"), "{}", last.body);
}

/// A tool server: `late` fails after a while, `short` answers and then ends.
const SERVER: &str = r#"
import json, os, sys, threading, time
if sys.argv[1] == "late":
    time.sleep(5)
    sys.stderr.write("DATABASE_URL is not set\n")
    sys.exit(4)
def end():
    time.sleep(5)
    os._exit(1)
threading.Thread(target=end, daemon=True).start()
for line in sys.stdin:
    asked = json.loads(line)
    if "id" not in asked:
        continue
    if asked["method"] == "initialize":
        result = {"protocolVersion": asked["params"]["protocolVersion"], "capabilities": {"tools": {}},
                  "serverInfo": {"name": "notes", "version": "1"}}
    else:
        result = {"tools": [{"name": "add", "description": "Add", "inputSchema": {"type": "object", "properties": {}}}]}
    print(json.dumps({"jsonrpc": "2.0", "id": asked["id"], "result": result}), flush=True)
"#;

/// Has tool servers by these names, each given its own.
fn with_servers(place: &Place, script: &str, names: &[&str]) {
    let path = place.root.path().join("server.py");
    std::fs::write(&path, script).expect("server");
    let python = if cfg!(windows) { "python" } else { "python3" };
    let mut config = String::from("auto_upgrade = false\n");
    for name in names {
        let words = serde_json::to_string(&[path.to_string_lossy().as_ref(), name]).expect("words");
        let _ = writeln!(
            config,
            "[mcp_servers.{name}]\ncommand = \"{python}\"\nargs = {words}"
        );
    }
    std::fs::write(place.root.path().join("config/rune/config.toml"), config).expect("config");
}

#[test]
fn a_tool_server_that_fails_or_ends_while_nobody_types_is_named() {
    let place = Place::new(Vec::new());
    with_servers(&place, SERVER, &["late", "short"]);
    let mut session = place.start(&[], 110, 40);
    session.see("/ commands");
    let screen = session.until("both servers", |screen| {
        screen.contains("MCP server `late`") && screen.contains("MCP server short: it ended")
    });
    assert!(screen.contains("DATABASE_URL is not set"), "{screen}");
    session.submit("/mcp");
    session.see("short  failed: it ended by itself; the next call starts it again");
}

#[test]
fn another_branch_is_shown_without_a_key() {
    let place = Place::new(Vec::new());
    let git = std::process::Command::new("git")
        .args(["init", "-q", "-b", "branch-one"])
        .current_dir(place.project())
        .status()
        .expect("git");
    assert!(git.success());
    let mut session = place.start(&[], 120, 30);
    session.see("branch-one");
    let head = place.project().join(".git/HEAD");
    std::fs::write(head, "ref: refs/heads/branch-two\n").expect("HEAD");
    session.see("branch-two");
}

#[test]
fn a_hook_that_fails_is_kept_in_the_conversation_once() {
    let call = |id: &str| {
        let arguments = serde_json::json!({ "action": "run", "command": format!("echo {id}") });
        Turn::call(id, "shell", &arguments.to_string())
    };
    let place = Place::new(vec![call("s1"), call("s2"), Turn::text("ALL-DONE")]);
    let words: [&str; 3] = if cfg!(windows) {
        ["cmd", "/C", "echo jq: command not found 1>&2 & exit 7"]
    } else {
        ["/bin/sh", "-c", "echo 'jq: command not found' >&2; exit 7"]
    };
    with_hook(&place, "post_tool", &words.map(str::to_owned));
    let mut session = place.start(&["--permission-mode", "full-access"], 110, 40);
    session.see("/ commands");
    session.submit("go");
    let screen = session.see("ALL-DONE");
    let line = "hook \"slow\" failed: exited with status 7: jq: command not found";
    assert_eq!(screen.matches(line).count(), 1, "{screen}");
    // It is in the whole transcript too.
    session.press("\u{f}");
    session.until("the transcript", |screen| {
        screen.contains(line) && !screen.contains("/ commands")
    });
}

/// A tool server that is there at once the first time and takes its time after that.
const SLOW_AGAIN: &str = r#"
import json, os, sys, time
seen = os.path.join(os.path.dirname(os.path.abspath(__file__)), "started")
if os.path.exists(seen):
    time.sleep(8)
open(seen, "w").close()
for line in sys.stdin:
    asked = json.loads(line)
    if "id" not in asked:
        continue
    if asked["method"] == "initialize":
        result = {"protocolVersion": asked["params"]["protocolVersion"], "capabilities": {"tools": {}},
                  "serverInfo": {"name": "notes", "version": "1"}}
    else:
        result = {"tools": [{"name": "add", "description": "Add", "inputSchema": {"type": "object", "properties": {}}}]}
    print(json.dumps({"jsonrpc": "2.0", "id": asked["id"], "result": result}), flush=True)
"#;

#[test]
fn the_prompt_is_alive_while_a_server_is_connected_again() {
    let place = Place::new(vec![Turn::text("ANSWERED")]);
    with_servers(&place, SLOW_AGAIN, &["notes"]);
    let mut session = place.start(&[], 110, 40);
    session.see("/ commands");
    session.until("the server to be there", |screen| {
        screen.contains("mcp 1/1")
    });
    session.submit("/mcp reconnect notes");
    session.see("reconnecting notes...");
    session.press("fix it");
    let screen = session.see("> fix it");
    assert!(!screen.contains("reconnected MCP server"), "{screen}");
    std::thread::sleep(Duration::from_millis(300));
    session.press("\r");
    let screen = session.see("ANSWERED");
    assert!(screen.contains("reconnected MCP server notes"), "{screen}");
    // Somebody who does not want to wait has the prompt back at once.
    session.submit("/mcp reconnect notes");
    session.see("esc stops waiting");
    session.press("\u{1b}");
    session.see("still connecting notes; /mcp says when it is there");
}

#[test]
fn a_message_sent_while_a_server_is_connected_again_is_sent_without_what_follows() {
    let place = Place::new(vec![Turn::text("ANSWERED")]);
    with_servers(&place, SLOW_AGAIN, &["notes"]);
    let mut session = place.start(&[], 110, 40);
    session.see("/ commands");
    session.until("the server to be there", |screen| {
        screen.contains("mcp 1/1")
    });
    session.submit("/mcp reconnect notes");
    session.see("reconnecting notes...");
    session.submit("fix it");
    session.see("queued 1: fix it");
    session.press("and then");
    let screen = session.see("> and then");
    assert!(!screen.contains("reconnected MCP server"), "{screen}");
    session.see("ANSWERED");
    session.until("what is still being typed", |screen| {
        prompts(screen, "> and then")
    });
    let asked = asked(&place);
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert!(
        asked[0].contains("fix it") && !asked[0].contains("and then"),
        "{asked:?}"
    );
}

/// Adds this to the configuration file while a session is open.
fn add_to_config(place: &Place, text: &str) {
    let path = place.root.path().join("config/rune/config.toml");
    let before = std::fs::read_to_string(&path).expect("config");
    std::fs::write(&path, format!("{before}{text}")).expect("config");
}

/// A tool server that is there at once.
const SERVES: &str = r#"
import json, sys
for line in sys.stdin:
    asked = json.loads(line)
    if "id" not in asked:
        continue
    if asked["method"] == "initialize":
        result = {"protocolVersion": asked["params"]["protocolVersion"], "capabilities": {"tools": {}},
                  "serverInfo": {"name": sys.argv[1], "version": "1"}}
    else:
        result = {"tools": [{"name": "add", "description": "Add", "inputSchema": {"type": "object", "properties": {}}}]}
    print(json.dumps({"jsonrpc": "2.0", "id": asked["id"], "result": result}), flush=True)
"#;

#[test]
fn a_server_or_hook_added_while_a_session_is_open_is_named() {
    let place = Place::new(Vec::new());
    let mut session = place.start(&[], 120, 40);
    session.see("/ commands");
    add_to_config(
        &place,
        "[mcp_servers.second]\ncommand = \"never-run\"\n\
         [[hooks]]\nevent = \"pre_tool\"\nname = \"guard\"\nargv = [\"never-run\"]\n",
    );
    session.submit("/mcp");
    session.see("second  added after this session started; start rune again for that");
    session.submit("/reload");
    session.see("not taken up: MCP server second, hook \"guard\"; start rune again for that");
}

#[test]
fn a_server_added_while_a_session_is_open_connects_when_it_is_asked_for() {
    let place = Place::new(vec![Turn::text("ANSWERED")]);
    with_servers(&place, SERVES, &["first"]);
    let written =
        std::fs::read_to_string(place.root.path().join("config/rune/config.toml")).expect("config");
    let second = written
        .split_once("[mcp_servers.first]")
        .expect("a server")
        .1
        .replace("\"first\"", "\"second\"");
    let config = place.root.path().join("config/rune/config.toml");
    std::fs::write(&config, format!("mcp_tools = \"deferred\"\n{written}")).expect("config");
    let mut session = place.start(&[], 120, 40);
    session.see("/ commands");
    add_to_config(&place, &format!("[mcp_servers.second]{second}"));
    session.submit("/mcp");
    session.see("/mcp reconnect second connects it");
    session.submit("/mcp reconnect second");
    session.see("reconnected MCP server second");
    session.submit("/mcp");
    session.see("second  connected  1 tools");
    session.submit("use it");
    session.see("ANSWERED");
    let sent = place.provider.requests();
    assert!(
        sent[0]
            .body
            .contains("The user added the MCP server second"),
        "{}",
        sent[0].body
    );
}

#[test]
fn a_stopped_command_stays_on_the_screen_with_what_it_printed() {
    let command = format!("echo part-one; {}", sleep(30, "part-two"));
    let call = serde_json::json!({ "action": "run", "command": command }).to_string();
    let place = Place::new(vec![Turn::call("s1", "shell", &call), Turn::text("NEVER")]);
    let mut session = place.start(&["--permission-mode", "full-access"], 110, 40);
    session.see("/ commands");
    session.submit("build it");
    session.until("its first output", |screen| {
        screen.lines().any(|row| row.trim() == "part-one")
    });
    session.press("\u{1b}");
    let screen = session.see("  interrupted");
    let row = screen
        .lines()
        .find(|row| row.contains("ran      echo part-one;"))
        .unwrap_or_else(|| panic!("no row of the command in:\n{screen}"));
    assert!(row.contains("interrupted"), "{row}");
    assert!(
        screen.lines().any(|row| row.trim() == "part-one"),
        "{screen}"
    );
}

#[test]
fn a_file_another_program_made_is_in_the_list_when_it_opens_again() {
    let place = Place::new(Vec::new());
    std::fs::write(place.project().join("note-old.md"), "old").expect("file");
    let mut session = place.start(&[], 100, 30);
    session.see("/ commands");
    session.press("@note");
    session.see("note-old.md");
    session.press("\u{1b}");
    session.until("the list to close", |screen| {
        !screen.contains("note-old.md")
    });
    session.press("\u{15}");
    session.until("an empty prompt", |screen| !screen.contains("@note"));
    std::fs::write(place.project().join("note-new.md"), "new").expect("file");
    session.press("@note");
    let screen = session.see("note-new.md");
    assert!(screen.contains("note-old.md"), "{screen}");
}

/// Nothing of it was there after a window was closed while the model worked.
#[test]
fn what_is_typed_and_queued_during_a_turn_is_there_after_the_window_was_closed() {
    let call = serde_json::json!({ "action": "run", "command": sleep(60, "SLOW") }).to_string();
    let place = Place::new(vec![Turn::call("s1", "shell", &call), Turn::text("LATER")]);
    let mut session = place.start(&["--permission-mode", "full-access"], 100, 40);
    session.see("/ commands");
    session.submit("run it");
    session.see("running  sleep 60");
    session.press("queued one");
    session.see("> queued one");
    std::thread::sleep(Duration::from_millis(300));
    session.press("\t");
    session.see("queued 1: queued one");
    session.submit("a correction");
    session.see("steering: a correction");
    session.press("half a thought");
    session.see("> half a thought");
    saved(&place, "half a thought");
    drop(session);

    let mut session = place.start(&[], 100, 40);
    session.see("3 messages were not sent last time; up brings them back");
    session.until("an empty prompt", |screen| {
        prompts(screen, "> say what to change, or ask about this project")
    });
    for text in ["> half a thought", "> queued one", "> a correction"] {
        session.press("\u{1b}[A");
        session.see(text);
    }
}

/// The same with a card open over it, whatever was typed last.
#[test]
fn what_was_typed_before_a_question_is_there_after_the_window_was_closed() {
    let call = serde_json::json!({ "action": "run", "command": sleep(1, "NEVER") }).to_string();
    let place = Place::new(vec![
        Turn::call(
            "s1",
            "shell",
            &serde_json::json!({ "action": "run", "command": "echo one" }).to_string(),
        ),
        Turn::call("s2", "shell", &call),
    ]);
    let mut session = place.start(&["--permission-mode", "ask"], 100, 40);
    session.see("/ commands");
    session.submit("run it");
    session.see("Run this command?");
    // It becomes part of the message, not an answer.
    type_on(&mut session, "and also");
    session.see("> and also");
    saved(&place, "and also");
    drop(session);
    let mut session = place.start(&[], 100, 40);
    session.see("not sent last time: \"and also\"; up brings it back");
}

/// The key stood in the row above the prompt and did nothing from the second turn on.
#[test]
fn a_message_queued_in_an_earlier_turn_can_be_edited_too() {
    let run = |id: &str| {
        let arguments = serde_json::json!({ "action": "run", "command": sleep(5, id) });
        Turn::call(id, "shell", &arguments.to_string())
    };
    let place = Place::new(vec![
        run("s1"),
        Turn::text("ONE"),
        run("s2"),
        Turn::text("TWO"),
    ]);
    let mut session = place.start(&["--permission-mode", "full-access"], 110, 40);
    session.see("/ commands");
    session.submit("start");
    session.see("running  sleep 5; echo s1");
    for (number, text) in ["second turn", "third turn"].iter().enumerate() {
        session.press(text);
        session.see(&format!("> {text}"));
        std::thread::sleep(Duration::from_millis(300));
        session.press("\t");
        session.see(&format!("queued {}: {text}", number + 1));
    }
    session.see("running  sleep 5; echo s2");
    session.see("alt-up edit queued");
    session.press("\u{1b}[1;3A");
    session.until("the message in the prompt", |screen| {
        prompts(screen, "> third turn") && !screen.contains("queued 1")
    });
    session.see("TWO");
    assert_eq!(place.provider.request_count(), 4);
}

/// It went to the model as these words, without the lines.
#[test]
fn a_message_with_lines_of_a_file_brings_them_when_it_is_typed_during_a_turn() {
    let call = serde_json::json!({ "action": "run", "command": sleep(4, "SLOW") }).to_string();
    let place = Place::new(vec![
        Turn::call("s1", "shell", &call),
        Turn::text("ONE"),
        Turn::text("TWO"),
    ]);
    std::fs::write(place.project().join("app.py"), "FIRST-LINE\nsecond\n").expect("file");
    let mut session = place.start(&["--permission-mode", "full-access"], 110, 40);
    session.see("/ commands");
    session.submit("run it");
    session.see("running  sleep 4");
    session.press("what is @app.py#1-1 for?");
    session.see("> what is @app.py#1-1 for?");
    std::thread::sleep(Duration::from_millis(300));
    session.press("\r");
    session.see("queued 1: what is @app.py#1-1 for?");
    session.see("TWO");
    let asked = asked(&place);
    assert_eq!(asked.len(), 3, "{asked:?}");
    assert!(!asked[1].contains("app.py"), "{asked:?}");
    assert!(asked[2].contains("FIRST-LINE"), "{asked:?}");
}

/// The row that said so went away with the first key, and the terminal looked idle.
#[test]
fn shortening_the_conversation_says_so_while_it_lasts() {
    let mut slow = Turn::text("nothing of use");
    slow.delay_ms = 6_000;
    let mut turns: Vec<Turn> = (1..=3)
        .map(|number| Turn::text(&format!("{}END-{number}", "word ".repeat(200))))
        .collect();
    turns.extend([slow.clone(), slow]);
    let place = Place::new(turns);
    std::fs::write(
        place.root.path().join("config/rune/config.toml"),
        "auto_upgrade = false\n[limits]\ncompaction_keep_tokens = 0\n",
    )
    .expect("config");
    let mut session = place.start(&[], 110, 40);
    session.see("/ commands");
    for number in 1..=3 {
        session.submit(&format!("message {number}"));
        session.until("the answer", |screen| {
            screen.contains(&format!("END-{number}")) && screen.contains("/ commands")
        });
    }
    session.submit("/compact");
    session.see("shortening the conversation");
    session.press("next");
    let screen = session.see("> next");
    assert!(screen.contains("shortening the conversation"), "{screen}");
    session.see("the conversation was not shortened: the model wrote no summary");
}

/// The message that waited and the words being typed became one, and Enter sent both.
#[test]
fn a_turn_that_fails_leaves_what_is_being_typed_alone() {
    let call = serde_json::json!({ "action": "run", "command": sleep(4, "SLOW") }).to_string();
    let place = Place::new(vec![
        Turn::call("s1", "shell", &call),
        Turn::http_error(400, r#"{"error":{"message":"no such thing"}}"#),
        Turn::text("ANSWERED"),
    ]);
    let mut session = place.start(&["--permission-mode", "full-access"], 110, 40);
    session.see("/ commands");
    session.submit("run it");
    session.see("running  sleep 4");
    session.press("waits here");
    session.see("> waits here");
    std::thread::sleep(Duration::from_millis(300));
    session.press("\t");
    session.see("queued 1: waits here");
    session.press("half");
    session.see("1 unsent message(s) kept: up brings back the last one");
    session.until("the words alone", |screen| prompts(screen, "> half"));
    session.press("\r");
    session.until("the end of the turn", |screen| {
        screen.contains("ANSWERED") && screen.contains("/ commands")
    });
    let asked = asked(&place);
    assert_eq!(asked.len(), 3, "{asked:?}");
    assert!(
        asked[2].contains("half") && !asked[2].contains("waits here"),
        "{asked:?}"
    );
    session.press("\u{1b}[A");
    session.see("> waits here");
}

/// The terminal stood still for as long as the browser was given, five minutes.
#[test]
fn the_prompt_is_alive_while_somebody_logs_in_to_a_server() {
    let place = Place::new(vec![Turn::text("ANSWERED")]);
    // It takes the connection and never says a word.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
    let address = silent.local_addr().expect("address");
    std::fs::write(
        place.root.path().join("config/rune/config.toml"),
        format!("auto_upgrade = false\n[mcp_servers.notes]\nurl = \"http://{address}/mcp\"\n"),
    )
    .expect("config");
    let mut session = place.start(&[], 110, 40);
    session.see("/ commands");
    session.submit("/mcp login notes");
    session.see("logging in to notes...");
    session.submit("fix it");
    session.see("queued 1: fix it");
    session.press("\u{1b}");
    session.see("stopped waiting; /mcp login notes asks for the login again");
    session.see("ANSWERED");
}

/// `/ commands` and `shift-tab mode` stood there, and neither did anything.
#[test]
fn a_question_with_yes_and_no_names_only_its_own_keys() {
    let place = Place::new(Vec::new());
    let mut session = place.start(&[], 110, 40);
    session.see("/ commands");
    session.submit("# always use tabs");
    session.see("y yes   n no");
    let screen = session.until("only its keys", |screen| !screen.contains("/ commands"));
    assert!(!screen.contains("shift-tab mode"), "{screen}");
    session.answer("n");
    session.see("AGENTS.md unchanged");
    session.see("/ commands");
}

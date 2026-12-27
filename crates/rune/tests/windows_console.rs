//! The terminal interface in a Windows pseudo console: startup, streaming,
//! approval, paste, resize and exit, against a scripted provider.

#![cfg(windows)]
#![allow(clippy::expect_used, clippy::panic)]

mod support;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rune_testkit::scripted::{ScriptedProvider, Turn};
use support::conpty::{ConPty, passing_console};

/// Long enough for a cold start on a loaded machine.
const WAIT: Duration = Duration::from_secs(20);

/// A workspace and the isolated folders a run keeps its state in.
struct Fixture {
    root: tempfile::TempDir,
    provider: ScriptedProvider,
}

impl Fixture {
    fn new(turns: Vec<Turn>) -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let config = root.path().join("config").join("rune");
        std::fs::create_dir_all(&config).expect("config folder");
        std::fs::write(config.join("config.toml"), "auto_upgrade = false\n").expect("config");
        Self {
            root,
            provider: ScriptedProvider::start(turns),
        }
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.root.path().join(relative)
    }

    /// Starts the binary with `arguments` in a console of `cols` by `rows`.
    fn spawn(&self, arguments: &[&str], cols: u16, rows: u16) -> ConPty {
        let mut argv = vec![env!("CARGO_BIN_EXE_rune")];
        argv.extend_from_slice(arguments);
        self.spawn_argv(&argv, cols, rows)
    }

    /// Starts `argv` with the run's isolated environment, in the workspace.
    fn spawn_argv(&self, argv: &[&str], cols: u16, rows: u16) -> ConPty {
        self.spawn_in(argv, &self.environment(), cols, rows)
    }

    /// Starts `argv` with `owned` as its whole environment, in the workspace.
    fn spawn_in(
        &self,
        argv: &[&str],
        owned: &[(&'static str, String)],
        cols: u16,
        rows: u16,
    ) -> ConPty {
        let env: Vec<(&str, &str)> = owned
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect();
        ConPty::spawn(argv, &env, self.root.path(), cols, rows).expect("the console starts")
    }

    /// The isolated environment of a run connected to the scripted provider.
    fn environment(&self) -> Vec<(&'static str, String)> {
        let root = self.root.path();
        let text = |relative: &str| self.path(relative).to_string_lossy().into_owned();
        let system_root = std::env::var("SystemRoot").expect("SystemRoot");
        let path = std::env::var("PATH").unwrap_or_default();
        let base_url = self.provider.base_url();
        vec![
            ("SystemRoot", system_root.clone()),
            ("windir", system_root),
            ("PATH", path),
            ("USERPROFILE", root.to_string_lossy().into_owned()),
            ("HOME", root.to_string_lossy().into_owned()),
            ("APPDATA", text("appdata")),
            ("LOCALAPPDATA", text("localappdata")),
            ("XDG_CONFIG_HOME", text("config")),
            ("XDG_DATA_HOME", text("data")),
            ("XDG_STATE_HOME", text("xdg-state")),
            ("RUNE_HOME", text("state")),
            ("RUNE_PROVIDER", String::from("chat_completions")),
            ("RUNE_BASE_URL", base_url),
            ("RUNE_MODEL", String::from("console-fixture")),
            ("RUNE_API_KEY_ENV", String::from("RUNE_CONSOLE_TEST_KEY")),
            ("RUNE_CONSOLE_TEST_KEY", String::from("fixture-key")),
            ("NO_COLOR", String::from("1")),
            ("TERM", String::from("xterm-256color")),
            // The commands these tests run are PowerShell, which a machine with
            // Git for Windows would otherwise not choose.
            ("RUNE_SHELL", String::from("powershell")),
        ]
    }
}

/// Returns the screen once it holds `needle`, or fails with the screen.
fn expect_screen(console: &mut ConPty, needle: &str) -> String {
    console
        .wait_for(needle, WAIT)
        .unwrap_or_else(|message| panic!("{message}"))
}

/// Types `text`, then presses Enter once the keys no longer look like a paste.
///
/// Waits for the text to be drawn first: on a busy machine the keys can still
/// be unread after any fixed pause, and Enter read together with them is part
/// of a paste.
fn submit(console: &mut ConPty, text: &str) {
    console.write(text.as_bytes()).expect("type");
    expect_screen(console, text);
    std::thread::sleep(Duration::from_millis(300));
    console.write(b"\r").expect("enter");
}

/// Returns the rows that hold the prompt.
fn prompt_rows(screen: &str) -> Vec<&str> {
    // What stands in an empty prompt before the first message is no draft.
    let words = "> say what to change, or ask about this project";
    screen
        .lines()
        .filter(|row| row.starts_with('>'))
        .map(|row| if row.trim_end() == words { ">" } else { row })
        .collect()
}

#[test]
fn the_console_harness_shows_what_a_program_prints() {
    let root = std::env::var("SystemRoot").expect("SystemRoot");
    let cmd = format!(r"{root}\System32\cmd.exe");
    let mut console = ConPty::spawn(
        &[&cmd, "/C", "echo console-harness-ok"],
        &[("SystemRoot", &root)],
        Path::new(&root),
        80,
        24,
    )
    .expect("the console starts");
    expect_screen(&mut console, "console-harness-ok");
    assert_eq!(console.wait_exit(WAIT), Some(0));
}

#[test]
fn startup_shows_the_prompt() {
    let fixture = Fixture::new(Vec::new());
    let mut console = fixture.spawn(&[], 100, 24);
    let screen = console
        .wait_until("the session line and an empty prompt", WAIT, |screen| {
            screen.contains("/ commands") && prompt_rows(screen) == [">"]
        })
        .unwrap_or_else(|message| panic!("{message}"));
    assert!(screen.contains("console-fixture"), "{screen}");
}

/// The console reports `AltGr` as Control with Alt, beside the character. These
/// are the key events themselves, as a German and a Polish keyboard give them.
#[test]
fn what_needs_altgr_is_typed() {
    let fixture = Fixture::new(Vec::new());
    let mut console = fixture.spawn(&[], 100, 30);
    expect_screen(&mut console, "/ commands");
    // The virtual key, its scan code and the character.
    for (key, scan, character) in [
        (0x51, 0x10, '@'),
        (0x37, 0x08, '{'),
        (0xDB, 0x0C, '\\'),
        (0x41, 0x1E, '\u{105}'),
    ] {
        for down in [1, 0] {
            // Left Control and right Alt.
            let event = format!("\x1b[{key};{scan};{};{down};9;1_", u32::from(character));
            console.write(event.as_bytes()).expect("key");
        }
    }
    console.write(b"end").expect("text");
    expect_screen(&mut console, "@{\\\u{105}end");
}

/// The environment of a machine where nothing is connected yet.
fn unconnected(fixture: &Fixture) -> Vec<(&'static str, String)> {
    let mut environment = fixture.environment();
    environment.retain(|(name, _)| {
        !matches!(
            *name,
            "RUNE_PROVIDER" | "RUNE_BASE_URL" | "RUNE_MODEL" | "RUNE_API_KEY_ENV"
        )
    });
    environment
}

/// Moves down the card to the row that starts with `target` and takes it, with
/// a draft on the prompt row above.
fn take_row(console: &mut ConPty, target: &str) {
    for _ in 0..30 {
        let screen = console
            .wait_until("a highlighted row", WAIT, |screen| {
                prompt_rows(screen).len() == 2
            })
            .unwrap_or_else(|message| panic!("{message}"));
        let row = prompt_rows(&screen)[1].to_owned();
        if row.starts_with(&format!("> {target}")) {
            console.write(b"\r").expect("enter");
            return;
        }
        console.write(b"\x1b[B").expect("down");
        console
            .wait_until("the next row", WAIT, |screen| {
                prompt_rows(screen).get(1).is_some_and(|now| *now != row)
            })
            .unwrap_or_else(|message| panic!("{message}"));
    }
    panic!("never reached {target}");
}

#[test]
fn a_first_start_takes_an_exported_key_on_enter() {
    let fixture = Fixture::new(Vec::new());
    // Offline, so the made-up key goes nowhere.
    let config = fixture.path("config").join("rune").join("config.toml");
    std::fs::write(&config, "auto_upgrade = false\noffline = true # for now\n").expect("config");
    let mut environment = unconnected(&fixture);
    environment.push(("ANTHROPIC_API_KEY", String::from("fixture-key")));
    let binary = env!("CARGO_BIN_EXE_rune");
    let mut console = fixture.spawn_in(&[binary], &environment, 100, 24);
    let screen = expect_screen(&mut console, "> anthropic    ANTHROPIC_API_KEY is set");
    assert!(
        screen.contains("rune ") && !screen.contains("ctx "),
        "no session behind it:\n{screen}"
    );
    console.write(b"\r").expect("enter");
    expect_screen(&mut console, "this session uses claude-sonnet-5-6");
    let saved = std::fs::read_to_string(&config).expect("config");
    assert!(saved.contains("offline = true # for now"), "{saved}");
    assert!(
        saved.contains("anthropic = \"claude-sonnet-5-6\""),
        "{saved}"
    );
}

#[test]
fn a_question_typed_before_connecting_is_answered_after_it() {
    let fixture = Fixture::new(vec![Turn::text("ANSWERED-AFTER-CONNECTING")]);
    let binary = env!("CARGO_BIN_EXE_rune");
    let mut console = fixture.spawn_in(&[binary], &unconnected(&fixture), 100, 30);
    expect_screen(&mut console, "connect a model to start");
    submit(&mut console, "what does this do?");
    expect_screen(&mut console, "your message is kept");
    // Escape puts the card away, never the message or the session.
    console.write(b"\x1b").expect("escape");
    console
        .wait_until("the card to be gone", WAIT, |screen| {
            !screen.contains("esc not now") && prompt_rows(screen) == ["> what does this do?"]
        })
        .unwrap_or_else(|message| panic!("{message}"));
    console.write(b"\r").expect("enter");
    expect_screen(&mut console, "your message is kept");
    take_row(&mut console, "more");
    console
        .wait_until("the rest of the list", WAIT, |screen| {
            !screen.contains("every other provider")
        })
        .unwrap_or_else(|message| panic!("{message}"));
    take_row(&mut console, "your own server");
    expect_screen(&mut console, "address of the server");
    submit(&mut console, &fixture.provider.base_url());
    expect_screen(&mut console, "API key for your own server");
    console.write(b"fixture-key").expect("key");
    expect_screen(&mut console, "(hidden, 11 characters)");
    // Enter right behind the key would be taken for the end of a paste.
    std::thread::sleep(Duration::from_millis(300));
    console.write(b"\r").expect("enter");
    expect_screen(&mut console, "name for this server");
    console.write(b"\r").expect("enter");
    let screen = expect_screen(&mut console, "ANSWERED-AFTER-CONNECTING");
    assert!(!screen.contains("fixture-key"), "{screen}");
    submit(&mut console, "/quit");
    assert_eq!(console.wait_exit(WAIT), Some(0));
}

/// Said at the start and not in between the work, and once for each user.
#[test]
fn that_commands_run_without_a_sandbox_is_said_once_at_the_start() {
    let fixture = Fixture::new(Vec::new());
    let mut first = fixture.spawn(&[], 80, 30);
    let screen = expect_screen(&mut first, "/ commands");
    let said = screen.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        said.contains("`rune config set sandbox windows` turns one on"),
        "{screen}"
    );
    submit(&mut first, "/quit");
    assert_eq!(first.wait_exit(WAIT), Some(0));
    let mut second = fixture.spawn(&[], 80, 30);
    let screen = expect_screen(&mut second, "/ commands");
    assert!(!screen.contains("without a sandbox"), "{screen}");
    assert!(screen.contains("· no sandbox"), "{screen}");
}

#[test]
fn a_streamed_answer_appears() {
    let fixture = Fixture::new(vec![Turn::text("STREAMED_ANSWER_TEXT")]);
    let mut console = fixture.spawn(&[], 100, 24);
    expect_screen(&mut console, "/ commands");
    submit(&mut console, "hello");
    expect_screen(&mut console, "STREAMED_ANSWER_TEXT");
    assert_eq!(fixture.provider.request_count(), 1);
}

#[test]
fn a_question_on_the_side_is_answered_during_a_turn_and_between_turns() {
    let aside = |matching: &str, answer: &str| Turn {
        match_text: Some(matching.to_owned()),
        ..Turn::text(answer)
    };
    let fixture = Fixture::new(vec![
        // Long enough to ask in; asked later, the question is answered too.
        Turn {
            delay_ms: 3_000,
            ..Turn::text("THE_TURN_IS_DONE")
        },
        aside("while it runs?", "ANSWERED_MEANWHILE"),
        aside("and now?", "ANSWERED_AFTER"),
    ]);
    let mut console = fixture.spawn(&[], 100, 30);
    expect_screen(&mut console, "/ commands");
    submit(&mut console, "hello");
    expect_screen(&mut console, "thinking");
    submit(&mut console, "/btw while it runs?");
    expect_screen(&mut console, "ANSWERED_MEANWHILE");
    expect_screen(&mut console, "THE_TURN_IS_DONE");

    submit(&mut console, "/btw and now?");
    expect_screen(&mut console, "ANSWERED_AFTER");
    // The prompt is free again.
    console.write(b"next draft").expect("type");
    expect_screen(&mut console, "> next draft");
    assert_eq!(fixture.provider.request_count(), 3);
}

#[test]
fn an_approval_can_be_answered() {
    let fixture = Fixture::new(vec![
        Turn::call(
            "shell-1",
            "shell",
            r#"{"action":"run","command":"echo APPROVAL_RAN"}"#,
        ),
        Turn::text("APPROVAL_DONE"),
    ]);
    let mut console = fixture.spawn(
        &["--permission-mode", "ask", "--allow-unsandboxed"],
        100,
        30,
    );
    expect_screen(&mut console, "/ commands");
    submit(&mut console, "run it");
    expect_screen(&mut console, "Run this command?");
    expect_screen(&mut console, "echo APPROVAL_RAN");
    expect_screen(&mut console, "y     run it once");
    // Keys in the first moments of a question do not answer it.
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(fixture.provider.request_count(), 1, "ran before approval");
    console.write(b"y").expect("approve");
    expect_screen(&mut console, "APPROVAL_DONE");
    let requests = fixture.provider.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1].body.contains("APPROVAL_RAN"),
        "the command's output did not reach the model: {}",
        requests[1].body
    );
}

/// Somebody who writes the next message while a command asks for approval has
/// letters like `a` and `y` in it, and pauses between words.
#[test]
fn a_message_being_typed_approves_nothing() {
    let fixture = Fixture::new(vec![
        Turn {
            delay_ms: 1_500,
            ..Turn::call(
                "shell-1",
                "shell",
                r#"{"action":"run","command":"echo APPROVAL_RAN"}"#,
            )
        },
        Turn::text("APPROVAL_DONE"),
    ]);
    let mut console = fixture.spawn(
        &["--permission-mode", "ask", "--allow-unsandboxed"],
        100,
        30,
    );
    expect_screen(&mut console, "/ commands");
    submit(&mut console, "run it");
    let message = "also any other package may be fine, say why and pray";
    let type_on = |console: &mut ConPty, text: &str| {
        for letter in text.chars() {
            console.write(letter.to_string().as_bytes()).expect("key");
            std::thread::sleep(Duration::from_millis(70));
            if letter == ',' {
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    };
    type_on(&mut console, message);
    expect_screen(&mut console, "y     run it once");
    // A longer pause, and then on again: the first letter would answer.
    std::thread::sleep(Duration::from_millis(1_500));
    type_on(&mut console, " and always");
    std::thread::sleep(Duration::from_millis(1_500));
    assert_eq!(fixture.provider.request_count(), 1, "typing approved it");
    console.write(b"y").expect("approve");
    let screen = expect_screen(&mut console, "APPROVAL_DONE");
    assert!(screen.contains("allowed by you"), "{screen}");
    // Every letter is in the message.
    let whole = format!("{message} and always");
    expect_screen(&mut console, &whole);
}

/// Leaving the sandbox is a question of its own, also where nothing else is
/// asked, and yes runs that one command outside.
#[test]
fn a_command_leaves_the_sandbox_only_with_a_yes() {
    // Beside the workspace, where the sandbox lets nothing be written.
    let beside = tempfile::tempdir().expect("tempdir");
    let written = beside.path().join("written.txt");
    let command = format!("echo x > '{}'", written.display());
    let call = serde_json::json!({
        "action": "run", "command": command, "outside_sandbox": true,
    });
    let fixture = Fixture::new(vec![
        Turn::call("shell-1", "shell", &call.to_string()),
        Turn::text("OUTSIDE_DONE"),
        Turn::text("OUTSIDE_DONE"),
    ]);
    let mut environment = fixture.environment();
    environment.push(("RUNE_SANDBOX", String::from("windows")));
    let argv = [
        env!("CARGO_BIN_EXE_rune"),
        "--permission-mode",
        "full-access",
    ];
    let mut console = fixture.spawn_in(&argv, &environment, 100, 30);
    expect_screen(&mut console, "/ commands");
    submit(&mut console, "run it");
    expect_screen(&mut console, "Run this outside the sandbox?");
    std::thread::sleep(Duration::from_millis(400));
    assert!(!written.exists(), "ran before the answer");
    console.write(b"y").expect("yes");
    std::thread::sleep(Duration::from_millis(400));
    console.write(b"\r").expect("confirm");
    expect_screen(&mut console, "OUTSIDE_DONE");
    assert!(written.exists());
}

#[test]
fn a_large_paste_becomes_a_chip() {
    let fixture = Fixture::new(Vec::new());
    let mut console = fixture.spawn(&[], 100, 24);
    expect_screen(&mut console, "/ commands");
    // A console paste arrives as keys in a burst; Enter inside the burst is a
    // line of the paste, not a submission.
    let pasted = (1..=40).fold(String::new(), |mut pasted, line| {
        let _ = write!(pasted, "pasted line {line}\r");
        pasted
    });
    console.write(pasted.as_bytes()).expect("paste");
    let screen = expect_screen(&mut console, "[pasted #1:");
    assert!(!screen.contains("pasted line 2"), "{screen}");
    assert_eq!(fixture.provider.request_count(), 0, "the paste was sent");
}

/// Some terminals leave the line ends of a paste as they are.
#[test]
fn a_paste_with_line_feeds_is_one_message() {
    for ending in ["\r\n", "\n"] {
        let fixture = Fixture::new(vec![Turn::text("PASTE_READ")]);
        let mut console = fixture.spawn(&[], 100, 24);
        expect_screen(&mut console, "/ commands");
        let line = |n: usize| format!("pasted line {n} ends");
        let text = (1..=40).map(line).collect::<Vec<_>>().join(ending);
        console.write(text.as_bytes()).expect("paste");
        let screen = expect_screen(&mut console, "[pasted #1:");
        assert!(screen.contains("40 lines"), "{screen}");
        std::thread::sleep(Duration::from_millis(300));
        console.write(b"\r").expect("send");
        expect_screen(&mut console, "PASTE_READ");
        assert_eq!(fixture.provider.request_count(), 1);
        let sent = &fixture.provider.requests()[0].body;
        assert!(
            sent.contains(&format!("{}\\n{}", line(1), line(2))),
            "{sent}"
        );
        assert!(sent.contains(&line(40)), "{sent}");
    }
}

/// The console hands a paste over key by key, and to draw the prompt after each
/// one took half a minute for a page of a log.
#[test]
fn a_page_of_text_is_pasted_at_once_and_whole() {
    let fixture = Fixture::new(vec![Turn::text("PASTE_READ")]);
    let mut console = fixture.spawn(&[], 100, 24);
    expect_screen(&mut console, "/ commands");
    let line = |n: usize| format!("{n:03} a line of a log, some words long");
    let text = (1..=200).map(line).collect::<Vec<_>>().join("\r");
    let begun = Instant::now();
    console.write(text.as_bytes()).expect("paste");
    let screen = expect_screen(&mut console, "[pasted #1:");
    let took = begun.elapsed();
    assert!(took < Duration::from_secs(12), "{took:?}");
    assert!(screen.contains("200 lines"), "{screen}");
    assert!(!screen.contains("[pasted #2"), "{screen}");
    std::thread::sleep(Duration::from_millis(300));
    console.write(b"\r").expect("send");
    expect_screen(&mut console, "PASTE_READ");
    let sent = &fixture.provider.requests()[0].body;
    for n in 1..=200 {
        assert!(sent.contains(&line(n)), "line {n} is missing");
    }
}

#[test]
fn a_dropped_image_file_is_attached() {
    let fixture = Fixture::new(Vec::new());
    let picture = fixture.root.path().join("shot.png");
    std::fs::write(&picture, [0x89, b'P', b'N', b'G', 13, 10, 26, 10]).expect("picture");
    let mut console = fixture.spawn(&[], 100, 24);
    expect_screen(&mut console, "/ commands");
    let path = picture.to_str().expect("UTF-8");
    console.write(path.as_bytes()).expect("drop");
    expect_screen(&mut console, "[image #1: shot.png");
}

/// A Windows console tells of a key that is let go, which is no key.
#[test]
fn the_list_of_keys_stays_until_it_is_closed() {
    let fixture = Fixture::new(Vec::new());
    let mut console = fixture.spawn(&[], 100, 40);
    expect_screen(&mut console, "/ commands");
    // The console's own form of a key: down, and then up.
    console.write(b"\x1b[191;53;63;1;16;1_").expect("down");
    expect_screen(&mut console, "Keys while it works");
    console.write(b"\x1b[191;53;63;0;16;1_").expect("up");
    std::thread::sleep(Duration::from_millis(700));
    let screen = expect_screen(&mut console, "Keys while it works");
    assert!(!screen.contains("> ?"), "{screen}");
    console.write(b"q").expect("close");
    let gone = Instant::now();
    while console.screen().contains("Keys while it works") {
        assert!(gone.elapsed() < Duration::from_secs(10), "still open");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Waits until a draft that holds `text` is saved.
fn saved_draft(fixture: &Fixture, text: &str) {
    let started = Instant::now();
    loop {
        let drafts = std::fs::read_dir(fixture.path("state").join("drafts"));
        let found = drafts.into_iter().flatten().flatten().any(|entry| {
            // One is written beside it first, and then takes its place.
            entry.path().extension().is_some_and(|end| end == "txt")
                && std::fs::read_to_string(entry.path()).is_ok_and(|draft| draft.contains(text))
        });
        if found {
            return;
        }
        assert!(started.elapsed() < WAIT, "{text:?} was not saved");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_draft_stays_with_its_session_and_comes_back_with_what_was_pasted() {
    let fixture = Fixture::new(Vec::new());
    let mut first = fixture.spawn(&[], 100, 30);
    expect_screen(&mut first, "/ commands");
    first.write(b"see ").expect("type");
    expect_screen(&mut first, "> see");
    std::thread::sleep(Duration::from_millis(300));
    let pasted = (1..=40).fold(String::new(), |mut pasted, line| {
        let _ = write!(pasted, "pasted line {line}\r");
        pasted
    });
    first.write(pasted.as_bytes()).expect("paste");
    expect_screen(&mut first, "[pasted #1:");
    saved_draft(&fixture, "pasted line 40");

    // A second session in the folder has nothing to do with that draft.
    let mut second = fixture.spawn(&[], 100, 30);
    let screen = second
        .wait_until("an empty prompt", WAIT, |screen| {
            screen.contains("/ commands") && prompt_rows(screen) == [">"]
        })
        .unwrap_or_else(|message| panic!("{message}"));
    assert!(!screen.contains("not sent last time"), "{screen}");
    second.write(b"another").expect("type");
    saved_draft(&fixture, "another");
    saved_draft(&fixture, "pasted line 40");

    // The first ends without leaving, as when its window is closed.
    drop(first);
    let mut third = fixture.spawn(&[], 100, 50);
    let screen = expect_screen(&mut third, "not sent last time: \"see pasted line 1 pasted");
    let prompt = prompt_rows(&screen).concat();
    assert!(!prompt.contains("pasted"), "{screen}");
    third.write(b"\x1b[A").expect("up");
    expect_screen(&mut third, "pasted line 40");
}

#[test]
fn resize_redraws_without_garbage() {
    let fixture = Fixture::new(Vec::new());
    let mut console = fixture.spawn(&[], 100, 24);
    expect_screen(&mut console, "/ commands");
    console.write(b"draft before resize").expect("type");
    expect_screen(&mut console, "> draft before resize");
    console.resize(60, 24).expect("resize");
    let screen = console
        .wait_until("one intact prompt line at 60 columns", WAIT, |screen| {
            prompt_rows(screen) == ["> draft before resize"]
        })
        .unwrap_or_else(|message| panic!("{message}"));
    assert!(
        screen.lines().all(|row| row.chars().count() <= 60),
        "{screen}"
    );
    // The draft is still the draft: typing continues it.
    console.write(b" and after").expect("type");
    expect_screen(&mut console, "> draft before resize and after");
}

/// Reports the console's input and output modes, runs the program named by its
/// first argument in the same console, reports the first change it saw while
/// the program ran, and reports the modes again once it has exited.
const MODE_PROBE: &str = "\
import ctypes, subprocess, sys, threading, time
k = ctypes.windll.kernel32
k.CreateFileW.restype = ctypes.c_void_p
def mode(name):
    h = k.CreateFileW(name, 0xC0000000, 3, None, 3, 0, None)
    m = ctypes.c_uint(0)
    k.GetConsoleMode(ctypes.c_void_p(h), ctypes.byref(m))
    k.CloseHandle(ctypes.c_void_p(h))
    return m.value
def modes():
    return 'in=%d out=%d' % (mode('CONIN$'), mode('CONOUT$'))
before = modes()
print('probe-before', before, flush=True)
child = subprocess.Popen(sys.argv[1:])
changed = []
def sample():
    while child.poll() is None and not changed:
        now = modes()
        if now != before:
            changed.append(now)
        time.sleep(0.02)
watcher = threading.Thread(target=sample)
watcher.start()
code = child.wait()
watcher.join()
print('probe-during', changed[0] if changed else 'unchanged', flush=True)
print('probe-exit', code, flush=True)
print('probe-after', modes(), flush=True)
";

#[test]
fn ctrl_d_exits_cleanly() {
    let fixture = Fixture::new(Vec::new());
    let python = support::python();
    let binary = env!("CARGO_BIN_EXE_rune");
    let mut console = fixture.spawn_argv(&[python, "-c", MODE_PROBE, binary], 100, 24);
    expect_screen(&mut console, "/ commands");
    std::thread::sleep(Duration::from_millis(300));
    console.write(b"\x04").expect("ctrl-d");
    expect_screen(&mut console, "probe-after in=");
    // The probe's lines are read from everything the console drew, because
    // the session's own drawing may have moved the first one off the screen.
    let transcript = console.transcript();
    let value = |prefix: &str| {
        let start = transcript
            .find(prefix)
            .unwrap_or_else(|| panic!("no {prefix:?} in {transcript:?}"))
            + prefix.len();
        transcript[start..]
            .split(['\r', '\n', '\u{1b}'])
            .next()
            .unwrap_or_default()
            .trim()
            .to_owned()
    };
    assert_eq!(value("probe-exit "), "0", "{transcript:?}");
    // Rune changes the modes for its own use and hands back the ones it found.
    let before = value("probe-before ");
    let during = value("probe-during ");
    assert_ne!(during, "unchanged", "{transcript:?}");
    assert_ne!(during, before, "{transcript:?}");
    assert_eq!(value("probe-after "), before, "{transcript:?}");
    assert_eq!(console.wait_exit(WAIT), Some(0));
}

/// Windows ended the run at once: nothing was printed, the session looked like one that
/// had crashed, and its requests were in no ledger.
#[test]
fn ctrl_c_stops_a_run_that_says_so_and_can_be_continued() {
    for json in [false, true] {
        let fixture = Fixture::new(vec![
            Turn::call(
                "sleep-1",
                "shell",
                r#"{"action":"run","command":"echo up; Start-Sleep -Seconds 120","yield_time_ms":120000}"#,
            ),
            Turn::text("too late"),
        ]);
        let mut arguments = vec![
            "--permission-mode",
            "full-access",
            "--allow-unsandboxed",
            "ask",
            "wait",
        ];
        arguments.extend(json.then_some("--json"));
        let mut console = fixture.spawn(&arguments, 160, 50);
        let started = Instant::now();
        while fixture.provider.request_count() == 0 {
            assert!(started.elapsed() < WAIT, "nothing was asked");
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_secs(1));
        console.write(b"\x03").expect("ctrl-c");
        let hint = if json {
            "\"stop_reason\""
        } else {
            "goes on from there"
        };
        let screen = expect_screen(&mut console, hint);
        assert!(screen.contains("the run was stopped by Ctrl-C"), "{screen}");
        assert_eq!(console.wait_exit(WAIT), Some(130), "{screen}");
        assert_eq!(fixture.provider.request_count(), 1);
        let mut usage = fixture.spawn(&["usage", "--json"], 200, 50);
        expect_screen(&mut usage, "console-fixture");
    }
}

/// `/exit` went to the model as a message, and the session stayed open.
#[test]
fn exit_typed_during_a_turn_leaves_and_a_mistyped_command_stays_in_the_prompt() {
    let mut held = Turn::text("the answer");
    held.delay_ms = 10_000;
    let fixture = Fixture::new(vec![held, Turn::text("never asked for")]);
    let mut console = fixture.spawn(&["--allow-unsandboxed"], 110, 30);
    expect_screen(&mut console, "/ commands");
    submit(&mut console, "go");
    let started = Instant::now();
    while fixture.provider.request_count() == 0 {
        assert!(started.elapsed() < WAIT, "nothing was asked");
        std::thread::sleep(Duration::from_millis(20));
    }
    submit(&mut console, "/udno");
    console
        .wait_until("the answer, and the command to correct", WAIT, |screen| {
            screen.contains("did you mean /undo?") && screen.contains("> /udno")
        })
        .unwrap_or_else(|message| panic!("{message}"));
    console.write(&[0x7f; 5]).expect("backspaces");
    submit(&mut console, "/exit");
    expect_screen(&mut console, "the session ends when this turn finishes");
    assert_eq!(console.wait_exit(WAIT), Some(0));
    assert_eq!(fixture.provider.request_count(), 1);
}

/// The notice said that the session ends with the turn, and it did only when the turn went
/// well. A refusal even opened the list of models.
#[test]
fn quit_typed_during_a_turn_leaves_when_the_turn_fails() {
    for (asked, status) in [("/quit", 400), ("/exit", 401)] {
        let mut held = Turn::http_error(status, r#"{"error":{"message":"no such thing"}}"#);
        held.delay_ms = 6_000;
        let fixture = Fixture::new(vec![held]);
        let mut console = fixture.spawn(&["--allow-unsandboxed"], 110, 30);
        expect_screen(&mut console, "/ commands");
        submit(&mut console, "go");
        let started = Instant::now();
        while fixture.provider.request_count() == 0 {
            assert!(started.elapsed() < WAIT, "nothing was asked");
            std::thread::sleep(Duration::from_millis(20));
        }
        submit(&mut console, asked);
        expect_screen(&mut console, "the session ends when this turn finishes");
        let left = console.wait_exit(WAIT);
        assert_eq!(left, Some(0), "{asked}: {}", console.screen());
    }

    // A command of the user's takes no message in, and is no reason to stay either.
    let fixture = Fixture::new(Vec::new());
    let mut console = fixture.spawn(
        &["--allow-unsandboxed", "--permission-mode", "full-access"],
        110,
        30,
    );
    expect_screen(&mut console, "/ commands");
    submit(&mut console, "!Start-Sleep 6; exit 3");
    std::thread::sleep(Duration::from_secs(1));
    submit(&mut console, "/quit");
    expect_screen(&mut console, "the session ends when this turn finishes");
    assert_eq!(console.wait_exit(WAIT), Some(0), "{}", console.screen());
}

#[test]
fn an_accessible_turn_stops_on_slash_cancel() {
    // The turn runs a command that sleeps far longer than the test waits, so
    // only a cancel ends it in time. The command is PowerShell, which the
    // fixture's `shell` setting chooses.
    let fixture = Fixture::new(vec![
        Turn::call(
            "sleep-1",
            "shell",
            r#"{"action":"run","command":"Start-Sleep -Seconds 120","yield_time_ms":120000}"#,
        ),
        Turn::text("too late"),
    ]);
    let mut console = fixture.spawn(
        &[
            "--accessible",
            "--permission-mode",
            "full-access",
            "--allow-unsandboxed",
        ],
        100,
        30,
    );
    expect_screen(&mut console, "/cancel stops a running turn; /exit quits");
    console.write(b"/cancel\r").expect("cancel at idle");
    expect_screen(&mut console, "Notice: no turn is running");
    console.write(b"wait for it\r").expect("prompt");
    // Accessible mode prints a call when it finishes, so the command is
    // known to be running once the model has asked for it and a moment has
    // passed for PowerShell to start.
    let started = Instant::now();
    while fixture.provider.request_count() == 0 {
        assert!(
            started.elapsed() < WAIT,
            "the prompt never reached the model"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_secs(2));
    console.write(b"/cancel\r").expect("cancel");
    expect_screen(&mut console, "Notice: cancelling the turn");
    let screen = console
        .wait_until("the input prompt again", WAIT, |screen| {
            screen
                .matches("Input: enter a prompt or slash command")
                .count()
                >= 3
        })
        .unwrap_or_else(|message| panic!("{message}"));
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "the turn ran on"
    );
    assert!(!screen.contains("too late"), "{screen}");
    // The model was never asked again after the cancel.
    assert_eq!(fixture.provider.request_count(), 1);
}

#[test]
fn slash_cancel_stops_a_request_still_waiting_for_its_response() {
    // The endpoint holds the response head for a minute, as an overloaded
    // provider does, so the cancel has to reach the request itself rather
    // than wait for the head timeout.
    let mut held = Turn::text("too late");
    held.delay_ms = 60_000;
    let fixture = Fixture::new(vec![held]);
    let mut console = fixture.spawn(
        &[
            "--accessible",
            "--permission-mode",
            "full-access",
            "--allow-unsandboxed",
        ],
        100,
        30,
    );
    expect_screen(&mut console, "/cancel stops a running turn; /exit quits");
    console.write(b"answer slowly\r").expect("prompt");
    let started = Instant::now();
    while fixture.provider.request_count() == 0 {
        assert!(
            started.elapsed() < WAIT,
            "the prompt never reached the model"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(500));
    let cancelled = Instant::now();
    console.write(b"/cancel\r").expect("cancel");
    expect_screen(&mut console, "Notice: cancelling the turn");
    let screen = console
        .wait_until("the input prompt again", WAIT, |screen| {
            screen
                .matches("Input: enter a prompt or slash command")
                .count()
                >= 2
        })
        .unwrap_or_else(|message| panic!("{message}"));
    assert!(
        cancelled.elapsed() < Duration::from_secs(10),
        "the cancel waited for the held response: {:?}",
        cancelled.elapsed()
    );
    assert!(!screen.contains("too late"), "{screen}");
}

/// A parent that starts one child whose reply is held, then answers.
fn slow_child_turns() -> Vec<Turn> {
    let mut child = Turn::text("LATE_CHILD_FINDINGS");
    child.delay_ms = 60_000;
    child.match_text = Some("SLOW-CHILD".to_owned());
    vec![
        Turn::call(
            "subagent-1",
            "subagent",
            r#"{"action":"run","task":"SLOW-CHILD survey the tree"}"#,
        ),
        child,
        Turn::text("PARENT_DONE"),
    ]
}

#[test]
fn a_running_child_shows_a_chip_and_ctrl_x_can_stop_it() {
    let fixture = Fixture::new(slow_child_turns());
    let mut console = fixture.spawn(&["--permission-mode", "full-access"], 120, 30);
    expect_screen(&mut console, "/ commands");
    submit(&mut console, "delegate it");
    expect_screen(&mut console, "1 subagent");
    expect_screen(&mut console, "ctrl-x subagents");
    // Ctrl-X opens the list of the turn's children.
    console.write(b"\x18").expect("ctrl-x");
    let screen = expect_screen(&mut console, "1  running");
    assert!(screen.contains("subagents"), "{screen}");
    assert!(screen.contains("SLOW-CHILD survey the tree"), "{screen}");
    assert!(
        screen.contains("enter read   s tell it something   k stop   esc back"),
        "{screen}"
    );
    // Enter shows the child's transcript; q comes back to the list.
    console.write(b"\r").expect("view");
    let viewer = console
        .wait_until("the child's transcript", WAIT, |screen| {
            screen.contains("SLOW-CHILD survey the tree") && !screen.contains("k stop")
        })
        .unwrap_or_else(|message| panic!("{message}"));
    assert!(!viewer.contains("delegate it"), "{viewer}");
    console.write(b"q").expect("close the viewer");
    expect_screen(&mut console, "k stop");
    // s asks for one line and queues it for the child.
    console.write(b"s").expect("steer");
    expect_screen(&mut console, "tell subagent 1 something: one line");
    submit(&mut console, "look only at src");
    expect_screen(&mut console, "subagent 1 is told at its next step");
    let stopped = Instant::now();
    console.write(b"k").expect("stop");
    // The stop ends the child at once, and the list closes with the turn.
    let screen = expect_screen(&mut console, "PARENT_DONE");
    assert!(screen.contains("the user stopped subagent 1"), "{screen}");
    assert!(!screen.contains("k stop"), "{screen}");
    assert!(
        stopped.elapsed() < Duration::from_secs(20),
        "the stop waited for the held reply: {:?}",
        stopped.elapsed()
    );
    assert!(!screen.contains("LATE_CHILD_FINDINGS"), "{screen}");
    let requests = fixture.provider.requests();
    let last = requests.last().expect("the parent's second request");
    assert!(
        last.body.contains("the user stopped child-1"),
        "the parent was not told: {}",
        last.body
    );
}

#[test]
fn an_accessible_session_announces_a_child_in_lines() {
    let mut child = Turn::text("CHILD_FINDINGS");
    child.match_text = Some("QUICK-CHILD".to_owned());
    let fixture = Fixture::new(vec![
        Turn::call(
            "subagent-1",
            "subagent",
            r#"{"action":"run","task":"QUICK-CHILD read the parser"}"#,
        ),
        child,
        Turn::text("PARENT_DONE"),
    ]);
    let mut console = fixture.spawn(
        &["--accessible", "--permission-mode", "full-access"],
        120,
        30,
    );
    expect_screen(&mut console, "/cancel stops a running turn; /exit quits");
    console.write(b"delegate it\r").expect("prompt");
    expect_screen(
        &mut console,
        "Notice: subagent 1 started: QUICK-CHILD read the parser",
    );
    let screen = expect_screen(&mut console, "Notice: subagent 1 finished (");
    expect_screen(&mut console, "PARENT_DONE");
    assert!(!screen.contains("1 subagent"), "{screen}");
}

#[test]
fn two_escapes_that_arrive_together_open_the_rewind_list() {
    let fixture = Fixture::new(vec![Turn::text("Noted.")]);
    let mut console = fixture.spawn(&[], 100, 24);
    expect_screen(&mut console, "/ commands");
    submit(&mut console, "remember this");
    console
        .wait_until("the end of the turn", WAIT, |screen| {
            screen.contains("Noted.") && screen.contains("/ commands")
        })
        .unwrap_or_else(|message| panic!("{message}"));
    console.write(b"\x1b\x1b").expect("escape twice");
    expect_screen(&mut console, "rewind to before which message?");
}

/// A child process that is ended with the test, however the test ends.
struct Ended(std::process::Child);

impl Drop for Ended {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn an_open_session_list_follows_what_the_sessions_do() {
    let fixture = Fixture::new(vec![Turn {
        delay_ms: 120_000,
        ..Turn::text("too late")
    }]);
    let mut run = Ended(
        std::process::Command::new(env!("CARGO_BIN_EXE_rune"))
            .args(["ask", "count the files"])
            .env_clear()
            .envs(fixture.environment())
            .current_dir(fixture.root.path())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("run"),
    );
    // Opened perhaps before the run has a session: it shows once it has.
    let mut console = fixture.spawn(&["-r"], 44, 20);
    let shown = expect_screen(&mut console, "working  count the files");
    assert!(!shown.contains("turns"), "no room for them: {shown}");
    console.write(b"\r").expect("enter");
    expect_screen(&mut console, "open in `rune ask`: still working");

    run.0.kill().expect("kill");
    run.0.wait().expect("wait");
    // No key is pressed: the list notices by itself.
    expect_screen(&mut console, "stopped  count the files");
    expect_screen(&mut console, "Rune was closed before it finished");
    console.write(b"\x03").expect("leave");
    assert_eq!(console.wait_exit(WAIT), Some(0));
}

#[test]
fn ctrl_x_in_the_session_list_stops_a_run() {
    let fixture = Fixture::new(vec![Turn {
        delay_ms: 120_000,
        ..Turn::text("too late")
    }]);
    let mut run = Ended(
        std::process::Command::new(env!("CARGO_BIN_EXE_rune"))
            .args(["ask", "count the files"])
            .env_clear()
            .envs(fixture.environment())
            .current_dir(fixture.root.path())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("run"),
    );
    let mut console = fixture.spawn(&["-r"], 80, 20);
    expect_screen(&mut console, "working  count the files");
    expect_screen(&mut console, "ctrl-x stop");
    console.write(b"\t").expect("tab");
    expect_screen(&mut console, "sessions in every workspace");
    console.write(b"\x18").expect("ctrl-x");
    expect_screen(&mut console, "stopped  count the files");
    run.0.wait().expect("the run ended by itself");
    // At rest it opens like any other session.
    console.write(b"\r").expect("enter");
    expect_screen(&mut console, "/ commands");
}

/// What a white terminal answers when it is asked for its background.
const WHITE: &str = "\x1b]11;rgb:ffff/ffff/ffff\x1b\\";
/// What a terminal answers when it is asked for its attributes.
const ATTRIBUTES: &str = "\x1b[?61;4;22c";
/// The question for the background.
const BACKGROUND_QUESTION: &str = "\x1b]11;?";
/// The colour of the model name in the light theme and in the dark one.
const LIGHT_ACCENT: &str = "38;2;9;105;218";
const DARK_ACCENT: &str = "38;2;122;162;247";

/// The environment of a terminal with every colour.
fn in_colour(fixture: &Fixture) -> Vec<(&'static str, String)> {
    let mut environment = fixture.environment();
    environment.retain(|(name, _)| *name != "NO_COLOR");
    environment.push(("COLORTERM", String::from("truecolor")));
    environment
}

/// Starts a session in a console that passes questions on, when the run names
/// one; the test plays the terminal.
fn in_a_passing_console(fixture: &Fixture) -> Option<ConPty> {
    let library = passing_console()?;
    let environment = in_colour(fixture);
    let env: Vec<(&str, &str)> = environment
        .iter()
        .map(|(name, value)| (*name, value.as_str()))
        .collect();
    let console = ConPty::spawn_in_library(
        &library,
        &[env!("CARGO_BIN_EXE_rune")],
        &env,
        fixture.root.path(),
        (100, 30),
    );
    Some(console.expect("the console starts"))
}

/// Waits until the prompt holds `draft` and checks that no part of an answer is
/// on the screen.
fn expect_draft(console: &mut ConPty, draft: &str) {
    let row = format!("> {draft}");
    let screen = console
        .wait_until(&row, WAIT, |screen| prompt_rows(screen) == [row.as_str()])
        .unwrap_or_else(|message| panic!("{message}"));
    assert!(
        !screen.contains("rgb") && !screen.contains("61;4"),
        "{screen}"
    );
}

/// Waits until the console has drawn with the colour `sgr` names.
fn expect_colour(console: &mut ConPty, sgr: &str) {
    console
        .wait_sent(sgr, WAIT)
        .unwrap_or_else(|message| panic!("{message}"));
}

/// An answer as the key presses a console makes of it, one for each character
/// and of no key. The console in Windows takes no answer from a terminal, but
/// these it hands on; two of the same in a row it would make one, so each is let
/// go.
fn as_presses(answer: &str) -> String {
    let mut presses = String::new();
    for character in answer.encode_utf16() {
        for down in [1, 0] {
            let _ = write!(presses, "[0;0;{character};{down};0;1_");
        }
    }
    presses
}

/// The console in Windows passes the question to nobody.
#[test]
fn without_an_answer_no_colour_for_a_dark_terminal_is_used() {
    let fixture = Fixture::new(Vec::new());
    let mut console =
        fixture.spawn_in(&[env!("CARGO_BIN_EXE_rune")], &in_colour(&fixture), 100, 30);
    expect_screen(&mut console, "/ commands");
    submit(&mut console, "/status");
    expect_screen(&mut console, "background unknown");
    let sent = console.transcript();
    assert!(!sent.contains("38;2;"), "{sent:?}");
}

#[test]
fn an_answer_that_comes_late_is_not_typed_and_brings_its_colours() {
    let fixture = Fixture::new(Vec::new());
    let mut console =
        fixture.spawn_in(&[env!("CARGO_BIN_EXE_rune")], &in_colour(&fixture), 100, 30);
    expect_screen(&mut console, "/ commands");
    // A bracket may begin an answer, and an answer may come in pieces.
    console.write(b"a[").expect("type");
    expect_draft(&mut console, "a[");
    let (head, tail) = WHITE.split_at(12);
    console.write(as_presses(head).as_bytes()).expect("answer");
    std::thread::sleep(Duration::from_millis(100));
    let rest = format!("{}b]", as_presses(tail));
    console.write(rest.as_bytes()).expect("answer");
    expect_draft(&mut console, "a[b]");
    expect_colour(&mut console, LIGHT_ACCENT);
    console.write(b"\x15").expect("clear");
    submit(&mut console, "/status");
    expect_screen(&mut console, "background #ffffff (light)");
}

#[test]
fn an_answer_among_typed_keys_is_told_from_them() {
    let fixture = Fixture::new(Vec::new());
    let Some(mut console) = in_a_passing_console(&fixture) else {
        return;
    };
    console
        .wait_sent(BACKGROUND_QUESTION, WAIT)
        .unwrap_or_else(|message| panic!("{message}"));
    // A backspace and an arrow are typed too, so what they did is there.
    let input = format!("helo{WHITE}\x08lo{ATTRIBUTES}!\x1b[Dyou ");
    console.write(input.as_bytes()).expect("answer");
    expect_screen(&mut console, "/ commands");
    expect_draft(&mut console, "helloyou !");
    expect_colour(&mut console, LIGHT_ACCENT);
    let sent = console.transcript();
    assert!(!sent.contains(DARK_ACCENT), "{sent:?}");
}

/// The console of newer terminals wraps the rows of an open list and leaves the cursor
/// among them, and those above it stayed on the screen for good.
#[test]
fn a_narrower_window_leaves_nothing_of_an_open_list_behind() {
    let fixture = Fixture::new(Vec::new());
    let Some(mut console) = in_a_passing_console(&fixture) else {
        return;
    };
    expect_screen(&mut console, "/ commands");
    // Something has to stand above, so that not all of it fits once it is wrapped.
    submit(&mut console, "/status");
    expect_screen(&mut console, "context");
    console.write(b"/").expect("type");
    expect_screen(&mut console, "choose   enter take");
    for (cols, cut) in [(50, true), (100, false)] {
        console.resize(cols, 24).expect("resize");
        console
            .wait_until("the list at this width", WAIT, |screen| {
                screen.contains("choose   enter take") && screen.contains('\u{2026}') == cut
            })
            .unwrap_or_else(|message| panic!("{message}"));
    }
    console.write(b"\x1b\x15").expect("close");
    console
        .wait_until("nothing of the list", WAIT, |screen| {
            screen.contains("/ commands") && !screen.contains("/undo")
        })
        .unwrap_or_else(|message| panic!("{message}"));
}

#[test]
fn a_dark_terminal_that_answers_gets_the_dark_colours() {
    let fixture = Fixture::new(Vec::new());
    let Some(mut console) = in_a_passing_console(&fixture) else {
        return;
    };
    console
        .wait_sent(BACKGROUND_QUESTION, WAIT)
        .unwrap_or_else(|message| panic!("{message}"));
    let answers = format!("{}{ATTRIBUTES}", WHITE.replace("ffff", "0c0c"));
    console.write(answers.as_bytes()).expect("answer");
    expect_colour(&mut console, DARK_ACCENT);
}

#[test]
fn a_terminal_that_never_answers_or_does_so_late_starts_all_the_same() {
    let fixture = Fixture::new(Vec::new());
    let Some(mut console) = in_a_passing_console(&fixture) else {
        return;
    };
    // Nothing is answered, so the session starts on its own.
    expect_screen(&mut console, "/ commands");
    console.write(b"ab").expect("type");
    expect_draft(&mut console, "ab");
    console
        .write(format!("{WHITE}{ATTRIBUTES}cd").as_bytes())
        .expect("answer");
    expect_draft(&mut console, "abcd");
    expect_colour(&mut console, LIGHT_ACCENT);
}

#[test]
fn nothing_is_asked_when_the_question_is_off_or_the_session_is_accessible() {
    for accessible in [false, true] {
        let fixture = Fixture::new(Vec::new());
        let Some(library) = passing_console() else {
            return;
        };
        let mut environment = in_colour(&fixture);
        let mut argv = vec![env!("CARGO_BIN_EXE_rune")];
        if accessible {
            argv.push("--accessible");
        } else {
            environment.push(("RUNE_NO_PROBE", String::from("1")));
        }
        let env: Vec<(&str, &str)> = environment
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect();
        let mut console =
            ConPty::spawn_in_library(&library, &argv, &env, fixture.root.path(), (100, 30))
                .expect("the console starts");
        expect_screen(&mut console, "console-fixture");
        let sent = console.transcript();
        assert!(!sent.contains(BACKGROUND_QUESTION), "{sent:?}");
    }
}

#[test]
fn a_file_made_a_moment_ago_is_found_by_its_mention() {
    let write = |path: &str| {
        Turn::call(
            "call-1",
            "write_file",
            &serde_json::json!({"path": path, "content": "x\n"}).to_string(),
        )
    };
    let fixture = Fixture::new(vec![
        write("notes/made_by_the_turn.md"),
        Turn::text("Done."),
    ]);
    let mut console = fixture.spawn(&["--permission-mode", "full-access"], 100, 30);
    expect_screen(&mut console, "/ commands");
    submit(&mut console, "go");
    expect_screen(&mut console, "Done.");
    // Another name matches as well, so the list is not empty without the file.
    console.write(b"@made_by").expect("type");
    expect_screen(&mut console, "> notes/made_by_the_turn.md");
    console.write(b"\x15").expect("clear");
    // One made in another window is in no list yet. The random name of a session, whose
    // files lie here too, once had the letters of a plainer one in it.
    std::fs::write(fixture.path("qqqqqq.txt"), "x").expect("file");
    console.write(b"@qqqqqq").expect("type");
    expect_screen(&mut console, "> qqqqqq.txt");
}

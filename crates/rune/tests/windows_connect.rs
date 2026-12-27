//! Connecting with a wrong key, a key for somebody else and a key given too
//! early, in a Windows pseudo console.

#![cfg(windows)]
#![allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod support;

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use support::conpty::ConPty;

/// Long enough for a cold start on a loaded machine.
const WAIT: Duration = Duration::from_secs(20);

const GOOD_KEY: &str = "good-fixture-key";

/// A service that takes one key. It answers for as long as the test runs.
struct Service {
    port: u16,
    /// The key and the body of every request.
    seen: Arc<Mutex<Vec<(String, String)>>>,
}

impl Service {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("address").port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&seen);
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let (mut head, mut length) = (String::new(), 0);
                let mut key = String::new();
                while reader.read_line(&mut head).is_ok_and(|read| read > 0)
                    && !head.ends_with("\r\n\r\n")
                {
                    let line = head.lines().last().unwrap_or_default();
                    let (name, value) = line.split_once(": ").unwrap_or_default();
                    match name.to_ascii_lowercase().as_str() {
                        "content-length" => length = value.parse().unwrap_or(0),
                        "authorization" => value.trim_start_matches("Bearer ").clone_into(&mut key),
                        _ => {}
                    }
                }
                let mut body = vec![0; length];
                let _ = reader.read_exact(&mut body);
                let body = String::from_utf8_lossy(&body).into_owned();
                let (status, kind, answer) = if key != GOOD_KEY {
                    let refusal = r#"{"error":{"message":"Incorrect API key provided."}}"#;
                    (401, "application/json", refusal.to_owned())
                } else if head.starts_with("GET") {
                    let list = r#"{"data":[{"id":"house-model"}]}"#;
                    (200, "application/json", list.to_owned())
                } else {
                    let text = r#"{"choices":[{"index":0,"delta":{"content":"HOUSE-ANSWER"},"finish_reason":"stop"}]}"#;
                    (
                        200,
                        "text/event-stream",
                        format!("data: {text}\n\ndata: [DONE]\n\n"),
                    )
                };
                kept.lock().expect("seen").push((key, body));
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} Fixture\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
                    answer.len()
                );
            }
        });
        Self { port, seen }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/v1", self.port)
    }

    fn keys(&self) -> Vec<String> {
        let seen = self.seen.lock().expect("seen");
        seen.iter().map(|(key, _)| key.clone()).collect()
    }
}

/// A home with a configuration and nothing else.
struct Home(tempfile::TempDir);

impl Home {
    fn new(config: &str) -> Self {
        let root = tempfile::tempdir().expect("home");
        std::fs::write(
            root.path().join("config.toml"),
            format!("auto_upgrade = false\nmodel_catalog = false\n{config}"),
        )
        .expect("config");
        Self(root)
    }

    fn environment(&self, more: &[(&str, &str)]) -> Vec<(String, String)> {
        let root = self.0.path();
        let text = |name: &str| root.join(name).to_string_lossy().into_owned();
        let system = std::env::var("SystemRoot").expect("SystemRoot");
        let mut all = vec![
            ("SystemRoot", system),
            ("PATH", std::env::var("PATH").unwrap_or_default()),
            ("USERPROFILE", root.to_string_lossy().into_owned()),
            ("HOME", root.to_string_lossy().into_owned()),
            ("APPDATA", text("appdata")),
            ("LOCALAPPDATA", text("localappdata")),
            ("XDG_CONFIG_HOME", text("config")),
            ("XDG_DATA_HOME", text("data")),
            ("RUNE_HOME", text("state")),
            ("RUNE_CONFIG", text("config.toml")),
            ("NO_COLOR", "1".to_owned()),
            ("TERM", "xterm-256color".to_owned()),
        ];
        all.extend(
            more.iter()
                .map(|(name, value)| (*name, (*value).to_owned())),
        );
        all.into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect()
    }

    fn spawn(&self, args: &[&str], more: &[(&str, &str)]) -> ConPty {
        let environment = self.environment(more);
        let environment: Vec<(&str, &str)> = environment
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        let argv = [&[env!("CARGO_BIN_EXE_rune")], args].concat();
        ConPty::spawn(&argv, &environment, self.0.path(), 110, 30).expect("the console starts")
    }

    /// Runs the binary to its end, without a terminal.
    fn run(&self, args: &[&str], more: &[(&str, &str)]) -> std::process::Output {
        std::process::Command::new(env!("CARGO_BIN_EXE_rune"))
            .args(args)
            .env_clear()
            .envs(self.environment(more))
            .current_dir(self.0.path())
            .stdin(std::process::Stdio::null())
            .output()
            .expect("run")
    }

    fn config(&self) -> String {
        std::fs::read_to_string(self.0.path().join("config.toml")).unwrap_or_default()
    }

    /// The files under the state folder that hold `text`.
    fn holding(&self, text: &str) -> Vec<String> {
        let mut folders = vec![self.0.path().to_owned()];
        let mut found = Vec::new();
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).expect("folder").flatten() {
                let path = entry.path();
                if path.is_dir() {
                    folders.push(path);
                } else if std::fs::read(&path)
                    .is_ok_and(|bytes| String::from_utf8_lossy(&bytes).contains(text))
                {
                    found.push(entry.file_name().to_string_lossy().into_owned());
                }
            }
        }
        found
    }
}

fn expect(console: &mut ConPty, needle: &str) -> String {
    console
        .wait_for(needle, WAIT)
        .unwrap_or_else(|message| panic!("{message}"))
}

/// Presses Enter once what was typed no longer looks like a paste.
fn enter(console: &mut ConPty) {
    std::thread::sleep(Duration::from_millis(300));
    console.write(b"\r").expect("enter");
}

fn submit(console: &mut ConPty, text: &str) {
    console.write(text.as_bytes()).expect("type");
    expect(console, text);
    enter(console);
}

fn give_key(console: &mut ConPty, key: &str) {
    console.write(key.as_bytes()).expect("key");
    expect(console, &format!("(hidden, {} characters)", key.len()));
    enter(console);
}

/// Takes the name that is proposed for a server.
fn take_name(console: &mut ConPty) {
    expect(console, "name for this server");
    expect(console, "> local");
    enter(console);
}

/// Moves down the card to the row that starts with `target` and takes it.
fn take_row(console: &mut ConPty, target: &str) {
    for _ in 0..30 {
        let screen = console
            .wait_until("a highlighted row", WAIT, |screen| {
                screen.lines().filter(|row| row.starts_with('>')).count() == 2
            })
            .unwrap_or_else(|message| panic!("{message}"));
        let marked = |screen: &str| {
            let mut rows = screen.lines().filter(|row| row.starts_with('>'));
            rows.nth(1).unwrap_or_default().to_owned()
        };
        let row = marked(&screen);
        if row.starts_with(&format!("> {target}")) {
            console.write(b"\r").expect("enter");
            return;
        }
        console.write(b"\x1b[B").expect("down");
        console
            .wait_until("the next row", WAIT, |screen| marked(screen) != row)
            .unwrap_or_else(|message| panic!("{message}"));
    }
    panic!("never reached {target}");
}

/// A text of the shape of a real key, built here so that none stands in the file.
fn key_like(prefix: &str) -> String {
    format!("{prefix}{}", "k3Vx9Qm2Tz7Lp4Wb8Rn5".repeat(3))
}

#[test]
fn a_refused_key_is_asked_for_again_and_never_becomes_the_model() {
    let service = Service::start();
    let home = Home::new("");
    let url = service.url();
    let mut console = home.spawn(&["connect", "chat_completions", "--url", &url], &[]);
    expect(&mut console, "API key:");
    console.write(b"bad-key\r").expect("key");
    expect(&mut console, "chat_completions refused the key");
    expect(&mut console, "Paste another key. Enter alone stops.");
    assert!(!home.config().contains("provider"), "{}", home.config());
    console
        .write(format!("{GOOD_KEY}\r").as_bytes())
        .expect("key");
    let screen = expect(&mut console, "model     house-model");
    assert!(!screen.contains(GOOD_KEY), "{screen}");
    assert_eq!(console.wait_exit(WAIT), Some(0));
    assert!(!home.config().contains("key"), "{}", home.config());
    assert_eq!(home.holding("bad-key"), Vec::<String>::new());
    assert_eq!(service.keys(), ["bad-key", GOOD_KEY]);
}

#[test]
fn a_refused_variable_is_replaced_by_another_key_for_good() {
    let service = Service::start();
    let home = Home::new(&format!(
        "provider = \"groq\"\nbase_url = \"{}\"\n[models]\ngroq = \"house-model\"\n",
        service.url()
    ));
    let exported = [("GROQ_API_KEY", "old-key")];
    let mut console = home.spawn(&[], &exported);
    expect(&mut console, "/ commands");
    submit(&mut console, "hello there");
    // The hint is followed to the letter.
    expect(&mut console, "groq refused the key in GROQ_API_KEY");
    expect(&mut console, "enter gives another one");
    enter(&mut console);
    expect(&mut console, "groq refused the key in GROQ_API_KEY");
    expect(&mut console, "API key for groq, in place of GROQ_API_KEY");
    give_key(&mut console, GOOD_KEY);
    expect(
        &mut console,
        "groq uses this key from now on, not GROQ_API_KEY",
    );
    expect(&mut console, "HOUSE-ANSWER");
    submit(&mut console, "/quit");
    assert_eq!(console.wait_exit(WAIT), Some(0));

    // The variable is still set, and is not used again.
    let before = service.keys().len();
    let asked = home.run(&["ask", "hello"], &exported);
    assert!(asked.status.success(), "{asked:?}");
    let again = home.run(&["connect", "groq", "--json"], &exported);
    assert!(again.status.success(), "{again:?}");
    assert!(
        service.keys()[before..].iter().all(|key| key == GOOD_KEY),
        "{:?}",
        service.keys()
    );
    // Until the stored key is removed, as the line said.
    let logout = home.run(&["auth", "logout", "groq"], &exported);
    assert!(logout.status.success(), "{logout:?}");
    home.run(&["models"], &exported);
    assert_eq!(service.keys().last().map(String::as_str), Some("old-key"));
}

#[test]
fn a_typed_address_gets_the_openai_key_only_after_a_yes() {
    for (exported, yes) in [("openai-secret", false), (GOOD_KEY, true)] {
        let service = Service::start();
        let home = Home::new("");
        let mut console = home.spawn(&[], &[("OPENAI_API_KEY", exported)]);
        expect(&mut console, "OPENAI_API_KEY is set");
        take_row(&mut console, "more");
        console
            .wait_until("the rest of the list", WAIT, |screen| {
                !screen.contains("every other provider")
            })
            .unwrap_or_else(|message| panic!("{message}"));
        take_row(&mut console, "your own server");
        expect(&mut console, "address of the server");
        submit(&mut console, &format!("localhost:{}", service.port));
        expect(
            &mut console,
            &format!(
                "send the key in OPENAI_API_KEY to localhost:{}?",
                service.port
            ),
        );
        assert_eq!(service.keys(), Vec::<String>::new());
        std::thread::sleep(Duration::from_millis(1_000));
        if yes {
            console.write(b"y").expect("yes");
        } else {
            console.write(b"n").expect("no");
            let screen = expect(&mut console, "API key for your own server");
            assert!(!screen.contains("works too"), "{screen}");
            give_key(&mut console, GOOD_KEY);
        }
        take_name(&mut console);
        expect(&mut console, "this session uses house-model");
        assert!(
            service.keys().iter().all(|key| key == GOOD_KEY),
            "{:?}",
            service.keys()
        );
    }
}

#[test]
fn a_key_given_as_a_message_is_offered_to_its_provider_and_nowhere_else() {
    // Offline, so the made-up key goes nowhere.
    let home = Home::new("offline = true\n");
    let key = key_like("sk-ant-api03-");
    let mut console = home.spawn(&[], &[]);
    expect(&mut console, "connect a model to start");
    console.write(key.as_bytes()).expect("paste");
    let screen = expect(&mut console, "enter connects anthropic with it");
    assert!(
        screen.contains("> anthropic    with the key you gave"),
        "{screen}"
    );
    assert!(screen.contains("not connected"), "{screen}");
    // Escape forgets it: the same row asks for a key again.
    console.write(b"\x1b").expect("escape");
    console
        .wait_until("the card to be gone", WAIT, |screen| {
            !screen.contains("esc not now")
        })
        .unwrap_or_else(|message| panic!("{message}"));
    submit(&mut console, "/connect anthropic");
    expect(&mut console, "API key for anthropic");
    console.write(b"\x1b").expect("escape");
    expect(&mut console, "esc not now");
    assert_eq!(home.holding(&key), Vec::<String>::new());

    console.write(key.as_bytes()).expect("paste");
    expect(&mut console, "enter connects anthropic with it");
    // An Enter that comes with the paste is no answer.
    std::thread::sleep(Duration::from_millis(1_000));
    enter(&mut console);
    expect(&mut console, "this session uses claude-sonnet-5-6");
    submit(&mut console, "/quit");
    assert_eq!(console.wait_exit(WAIT), Some(0));
    assert_eq!(home.holding(&key), ["credentials.json"]);
    assert!(!console.transcript().contains(&key[..30]), "it was drawn");
}

#[test]
fn a_key_nobody_can_be_named_for_is_not_the_first_message() {
    let service = Service::start();
    let home = Home::new("");
    let key = key_like("sk-");
    let mut console = home.spawn(&[], &[]);
    expect(&mut console, "connect a model to start");
    console.write(key.as_bytes()).expect("paste");
    let screen = expect(&mut console, "choose whose it is");
    assert!(!screen.contains("your message is kept"), "{screen}");
    // Escape forgets it.
    console.write(b"\x1b").expect("escape");
    console
        .wait_until("the card to be gone", WAIT, |screen| {
            !screen.contains("esc not now")
        })
        .unwrap_or_else(|message| panic!("{message}"));
    submit(&mut console, "what is this?");
    expect(&mut console, "your message is kept");
    take_row(&mut console, "more");
    console
        .wait_until("the rest of the list", WAIT, |screen| {
            !screen.contains("every other provider")
        })
        .unwrap_or_else(|message| panic!("{message}"));
    take_row(&mut console, "your own server");
    expect(&mut console, "address of the server");
    submit(&mut console, &service.url());
    expect(&mut console, "API key for");
    give_key(&mut console, GOOD_KEY);
    take_name(&mut console);
    expect(&mut console, "HOUSE-ANSWER");
    let seen = service.seen.lock().expect("seen").clone();
    assert!(
        seen.iter()
            .all(|(sent, body)| *sent == GOOD_KEY && !body.contains(&key)),
        "{seen:?}"
    );
    assert_eq!(home.holding(&key), Vec::<String>::new());
    assert!(!console.transcript().contains(&key[..30]), "it was drawn");
}

#[test]
fn a_key_that_could_be_anybodys_goes_to_the_provider_that_is_chosen_for_it() {
    // With a shape several services give theirs, and with none at all.
    for key in [
        key_like("sk-"),
        "k3Vx9Qm2Tz7Lp4Wb8Rn5Hd6Jc1Fg0Sa".to_owned(),
    ] {
        // Offline, so the made-up key goes nowhere.
        let home = Home::new("offline = true\n");
        let mut console = home.spawn(&[], &[]);
        expect(&mut console, "connect a model to start");
        console.write(key.as_bytes()).expect("paste");
        if !key.starts_with("sk-") {
            expect(&mut console, &key);
            enter(&mut console);
        }
        let screen = expect(&mut console, "choose whose it is");
        assert!(!screen.contains("your message is kept"), "{screen}");
        assert_eq!(home.holding(&key), Vec::<String>::new());
        take_row(&mut console, "deepseek");
        let screen = expect(&mut console, "saved deepseek without checking it");
        assert!(!screen.contains("API key for"), "{screen}");
        submit(&mut console, "/quit");
        assert_eq!(console.wait_exit(WAIT), Some(0));
        assert_eq!(home.holding(&key), ["credentials.json"]);
    }
}

#[test]
fn a_host_that_cannot_be_reached_is_named_while_it_is_tried_again() {
    // A proxy nothing listens at, so no name is looked up.
    let closed = TcpListener::bind("127.0.0.1:0").expect("bind");
    let proxy = format!("http://{}", closed.local_addr().expect("address"));
    drop(closed);
    let home = Home::new(
        "provider = \"groq\"\nbase_url = \"https://api.example.invalid/v1\"\n[models]\ngroq = \"m\"\n",
    );
    let mut console = home.spawn(
        &[],
        &[("GROQ_API_KEY", "fixture-key"), ("HTTPS_PROXY", &proxy)],
    );
    expect(&mut console, "/ commands");
    submit(&mut console, "hello there");
    let screen = expect(
        &mut console,
        &format!(
            "cannot reach the proxy {} (from HTTPS_PROXY); again in",
            proxy.trim_start_matches("http://")
        ),
    );
    assert!(screen.contains("esc stop"), "{screen}");
    assert!(!screen.contains("provider error"), "{screen}");
    console.write(b"\x1b").expect("escape");
    expect(&mut console, "interrupted");
}

/// A server that lists its models only under `/v1`, for anybody.
fn open_server() -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("address").port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&seen);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut head = String::new();
            while reader.read_line(&mut head).is_ok_and(|read| read > 0)
                && !head.ends_with("\r\n\r\n")
            {}
            let asked = head.lines().next().unwrap_or_default().to_owned();
            let (status, body) = if asked.starts_with("GET /v1/models ") {
                (200, r#"{"data":[{"id":"house-model"}]}"#)
            } else {
                (404, "404 page not found")
            };
            kept.lock().expect("seen").push(asked);
            let _ = write!(
                stream,
                "HTTP/1.1 {status} Fixture\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (port, seen)
}

#[test]
fn a_server_of_ones_own_is_connected_without_v1_and_without_a_key() {
    let (port, seen) = open_server();
    let home = Home::new("");
    let mut console = home.spawn(&[], &[]);
    expect(&mut console, "connect a model to start");
    // Its name in the list is typed instead of looked for.
    submit(&mut console, "your own server");
    let screen = expect(&mut console, "> your own server");
    assert!(!screen.contains("your message is kept"), "{screen}");
    enter(&mut console);
    expect(&mut console, "address of the server");
    submit(&mut console, &format!("http://127.0.0.1:{port}"));
    expect(&mut console, "enter alone if the server needs none");
    enter(&mut console);
    take_name(&mut console);
    expect(
        &mut console,
        "connected local; this session uses house-model",
    );
    submit(&mut console, "/quit");
    assert_eq!(console.wait_exit(WAIT), Some(0));
    let address = format!("base_url = \"http://127.0.0.1:{port}/v1\"");
    assert!(home.config().contains(&address), "{}", home.config());
    let seen = seen.lock().expect("seen").clone();
    assert!(seen[0].starts_with("GET /models "), "{seen:?}");
    assert!(seen[1].starts_with("GET /v1/models "), "{seen:?}");
}

#[test]
fn the_name_of_a_provider_marks_its_row_and_is_no_message() {
    let home = Home::new("offline = true\n");
    let mut console = home.spawn(&[], &[]);
    expect(&mut console, "connect a model to start");
    // One of the first rows, and one that is further down.
    for name in ["openrouter", "mistral"] {
        submit(&mut console, name);
        let screen = expect(&mut console, &format!("> {name} "));
        assert!(!screen.contains("your message is kept"), "{screen}");
    }
}

#[test]
fn a_list_of_providers_is_numbered_as_it_is_shown() {
    let home = Home::new("offline = true\n");
    let mut console = home.spawn(&["connect"], &[]);
    let screen = expect(&mut console, "provider:");
    let numbers: Vec<&str> = screen
        .lines()
        .filter_map(|row| row.trim_start().split_once(". "))
        .map(|(number, _)| number)
        .collect();
    assert_eq!(numbers, ["1", "2", "3", "4", "5", "6", "7"], "{screen}");
    console.write(b"6\r").expect("answer");
    expect(&mut console, "Paste your API key for deepseek");
}

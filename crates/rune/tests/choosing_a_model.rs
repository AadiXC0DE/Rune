//! What `/model` makes of a name: the one listed model it means, the list where several are
//! meant, a question where none is. And what the list says before Enter is pressed: which
//! models cannot work on files, what they cost, and how long a choice lasts.

#![allow(clippy::expect_used, clippy::panic)]

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rune_testkit::routes::{Asked, Reply, RouteServer};
use serde_json::{Value, json};
use support::terminal::Terminal;

/// A gateway with a list of models, which answers for all of them but `broken-name`.
fn gateway() -> RouteServer {
    RouteServer::start(|asked: &Asked| {
        if asked.method == "GET" {
            let dear = json!({"prompt": "0.000003", "completion": "0.000015"});
            return Reply::json(&json!({"data": [
                {"id": "talker", "capabilities": {"tools": false}},
                {"id": "big-opus-5", "pricing": dear},
                {"id": "big-sonnet-5"},
                {"id": "small-sonnet-5"},
            ]}));
        }
        if asked.json()["model"] == "broken-name" {
            return Reply::error(404, &json!({"error": {"message": "no such model"}}));
        }
        let usage = json!({"prompt_tokens": 1_000_000, "completion_tokens": 100_000});
        Reply::chat(&["GATEWAY-ANSWER"], &usage)
    })
}

struct Home(tempfile::TempDir);

impl Home {
    fn with(config: &str) -> Self {
        let root = tempfile::tempdir().expect("home");
        // Keys are only kept where nobody else can read.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let own = std::fs::Permissions::from_mode(0o700);
            std::fs::set_permissions(root.path(), own).expect("permissions");
        }
        std::fs::create_dir(root.path().join("project")).expect("project");
        let config = format!("auto_upgrade = false\nmodel_catalog = false\n{config}");
        std::fs::write(root.path().join("config.toml"), config).expect("config");
        Self(root)
    }

    fn new(server: &RouteServer) -> Self {
        Self::with(&format!(
            "provider = \"groq\"\nbase_url = \"{}/v1\"\n[models]\ngroq = \"big-sonnet-5\"\n",
            server.address()
        ))
    }

    fn config(&self) -> String {
        std::fs::read_to_string(self.0.path().join("config.toml")).expect("config")
    }

    fn environment(&self) -> Vec<(&'static str, String)> {
        let text = |name: &str| self.0.path().join(name).to_string_lossy().into_owned();
        let mut all = vec![
            ("PATH", std::env::var("PATH").unwrap_or_default()),
            ("HOME", text("")),
            ("USERPROFILE", text("")),
            ("XDG_CONFIG_HOME", text("config")),
            ("XDG_DATA_HOME", text("data")),
            ("XDG_STATE_HOME", text("xdg-state")),
            ("RUNE_HOME", text("state")),
            ("RUNE_CONFIG", text("config.toml")),
            // Nothing listens there, so no vendor hears of a test.
            ("HTTPS_PROXY", "http://127.0.0.1:9".to_owned()),
            ("RUNE_ALLOW_UNSANDBOXED", "1".to_owned()),
            ("GROQ_API_KEY", "fixture-key".to_owned()),
            ("NO_COLOR", "1".to_owned()),
            ("TERM", "xterm-256color".to_owned()),
        ];
        if cfg!(windows) {
            all.push(("SystemRoot", std::env::var("SystemRoot").expect("system")));
        }
        all
    }

    /// Opens a session that knows what the gateway lists.
    fn start(&self) -> Terminal {
        self.start_in(110, 30)
    }

    fn start_in(&self, columns: u16, rows: u16) -> Terminal {
        let project = self.0.path().join("project");
        let mut terminal = Terminal::start(&[], &self.environment(), &project, columns, rows);
        terminal.see("/ commands");
        terminal.submit("/model");
        terminal.see("big-opus-5");
        leave(&mut terminal);
        terminal
    }

    /// Runs these lines through a session without a terminal.
    fn lines(&self, lines: &str) -> String {
        let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_rune"))
            .env_clear()
            .envs(self.environment())
            .current_dir(self.0.path().join("project"))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("rune");
        let mut input = child.stdin.take().expect("input");
        std::io::Write::write_all(&mut input, lines.as_bytes()).expect("written");
        drop(input);
        let output = child.wait_with_output().expect("output");
        String::from_utf8_lossy(&output.stdout).into_owned()
    }
}

/// Enters a part of a name: the menu under it completes the name, and Enter takes it.
fn part(terminal: &mut Terminal, part: &str, whole: &str) {
    terminal.submit(&format!("/model {part}"));
    terminal.see(&format!("> /model {whole}"));
    enter(terminal);
}

/// Opens the list and narrows it.
fn narrow(terminal: &mut Terminal, text: &str) {
    terminal.submit("/model");
    terminal.see("tab only here");
    terminal.press(text);
    terminal.see(&format!("> {text}"));
    terminal.until("the narrowed list", |screen| !screen.contains("talker"));
}

fn leave(terminal: &mut Terminal) {
    terminal.press("\x1b");
    terminal.until("the prompt", |screen| !screen.contains("enter use, also"));
}

/// Presses Enter once what was typed no longer looks like a paste.
fn enter(terminal: &mut Terminal) {
    std::thread::sleep(Duration::from_millis(300));
    terminal.press("\r");
}

/// The models messages were sent to.
fn used(server: &RouteServer) -> Vec<Value> {
    let asked = server.asked();
    let messages = asked.iter().filter(|asked| asked.method == "POST");
    messages
        .map(|asked| asked.json()["model"].clone())
        .collect()
}

#[test]
fn a_part_of_a_name_is_the_model_it_means_and_several_are_shown() {
    let server = gateway();
    let home = Home::new(&server);
    let before = home.config();
    let mut terminal = home.start();
    part(&mut terminal, "opus", "big-opus-5");
    terminal.see("model set to big-opus-5 for this session; the list of /model can keep it");
    terminal.submit("hello");
    terminal.see("GATEWAY-ANSWER");
    assert_eq!(used(&server), ["big-opus-5"]);

    narrow(&mut terminal, "sonnet");
    let keys = "enter use, also for new sessions   tab only here";
    let screen = terminal.see(keys);
    assert!(screen.contains("> sonnet"), "{screen}");
    assert!(screen.contains("small-sonnet-5"), "{screen}");
    assert!(!screen.contains("talker"), "{screen}");
    terminal.press("\x1b[B");
    terminal.see("> small-sonnet-5");
    // Sooner it would count as part of what was typed at once.
    std::thread::sleep(Duration::from_millis(300));
    terminal.press("\t");
    terminal.see("model set to small-sonnet-5 for this session");
    assert_eq!(home.config(), before, "it was only for this session");

    narrow(&mut terminal, "sonnet");
    terminal.see(keys);
    enter(&mut terminal);
    terminal.see(", also for new sessions");
    assert!(home.config().contains("sonnet-5"), "{}", home.config());
}

#[test]
fn a_misspelled_name_is_asked_about_and_kept_only_after_an_answer() {
    let server = gateway();
    let home = Home::new(&server);
    let before = home.config();
    let mut terminal = home.start();
    terminal.submit("/model big-opsu-5");
    terminal.see("> big-opus-5  the nearest name");
    terminal.see("  use big-opsu-5 (not listed)");
    enter(&mut terminal);
    terminal.see("model set to big-opus-5, also for new sessions");
    assert!(
        home.config().contains("groq = \"big-opus-5\""),
        "{}",
        home.config()
    );

    // What was typed is one row down, and is asked about once.
    std::fs::write(home.0.path().join("config.toml"), &before).expect("config");
    terminal.submit("/model big-opsu-5");
    terminal.see("> big-opus-5  the nearest name");
    terminal.press("\x1b[B");
    terminal.see("> use big-opsu-5 (not listed)");
    enter(&mut terminal);
    terminal.see("> no model big-opsu-5 is listed; enter uses it anyway, esc goes back");
    enter(&mut terminal);
    terminal.see("for this session; new ones start on it once it has answered");
    assert_eq!(home.config(), before);
    terminal.submit("hello");
    terminal.see("GATEWAY-ANSWER");
    terminal.until("it is kept", |_| {
        home.config().contains("groq = \"big-opsu-5\"")
    });

    // One that fails is never the default.
    std::fs::write(home.0.path().join("config.toml"), &before).expect("config");
    terminal.submit("/model broken-name");
    terminal.see("> use broken-name (not listed)");
    enter(&mut terminal);
    terminal.see("> no model broken-name is listed");
    enter(&mut terminal);
    terminal.see("model set to broken-name for this session");
    terminal.submit("hello");
    terminal.see("no such model");
    terminal.see("/ commands");
    assert_eq!(home.config(), before);
}

#[test]
fn a_model_without_tools_is_named_so_and_used_only_after_a_yes() {
    let server = gateway();
    let home = Home::new(&server);
    let mut terminal = home.start();
    terminal.submit("/model talker");
    let screen = terminal.see("no tools");
    assert!(screen.contains("> talker"), "{screen}");
    enter(&mut terminal);
    terminal.see("talker cannot use tools: it can talk, but not read or change files.");
    terminal.answer("n");
    terminal.see("tab only here");
    enter(&mut terminal);
    terminal.see("use it anyway?");
    terminal.answer("y");
    terminal.see("model set to talker");

    // It stands after all others, although the gateway names it first.
    leave_and_list(&mut terminal);
    let screen = terminal.see("small-sonnet-5");
    let at = |text: &str| {
        screen
            .rfind(text)
            .unwrap_or_else(|| panic!("{text}: {screen}"))
    };
    assert!(at("talker (current)") < at("small-sonnet-5"), "{screen}");
    terminal.press("\x1b[B\r");
    terminal.see(", also for new sessions");
    leave_and_list(&mut terminal);
    let screen = terminal.see("no tools");
    let at = |text: &str| {
        screen
            .rfind(text)
            .unwrap_or_else(|| panic!("{text}: {screen}"))
    };
    assert!(at("small-sonnet-5") < at("no tools"), "{screen}");
}

fn leave_and_list(terminal: &mut Terminal) {
    terminal.until("the prompt", |screen| !screen.contains("enter use, also"));
    terminal.submit("/model");
}

/// Nothing around the list pushes the prompt or the marked row away where there is no room.
#[test]
fn the_list_fits_a_small_terminal() {
    let server = gateway();
    let home = Home::new(&server);
    let mut terminal = home.start_in(40, 12);
    terminal.submit("/model");
    let screen = terminal.see("enter use, also for new sessions");
    assert!(screen.contains("> big-sonnet-5 (current)"), "{screen}");
    assert!(screen.contains("  big-opus-5"), "{screen}");
    assert!(screen.lines().any(|row| row.trim_end() == ">"), "{screen}");
    leave(&mut terminal);
    terminal.submit("/model big-opsu-5");
    let screen = terminal.see("the nearest name");
    assert!(screen.contains("> big-opsu-5"), "{screen}");
    assert!(screen.contains("use big-opsu-5 (not listed)"), "{screen}");
}

/// A gateway names its prices, and no published list is there: they are shown, and what an
/// answer cost is counted with them.
#[test]
fn the_price_a_gateway_lists_is_shown_and_counted() {
    let server = gateway();
    let home = Home::new(&server);
    let mut terminal = home.start();
    part(&mut terminal, "opus", "big-opus-5");
    terminal.see("model set to big-opus-5");
    terminal.submit("/model");
    let screen = terminal.see("$3 in, $15 out");
    assert!(screen.contains("big-opus-5 (current)"), "{screen}");
    leave(&mut terminal);
    terminal.submit("hello");
    terminal.see("GATEWAY-ANSWER");
    terminal.submit("/cost");
    // A million tokens in and a tenth of that out.
    terminal.see("$4.50");
}

#[test]
fn a_name_in_a_line_is_compared_with_the_list_too() {
    let server = gateway();
    let home = Home::new(&server);
    let said = home.lines("hello\n/model sonnet\n/model opus\n/model big-opsu-5\n/quit\n");
    // A long line is wrapped to the width that is there.
    let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
    for part in [
        "the model stays big-sonnet-5: sonnet is in 2 names, as in big-sonnet-5, small-sonnet-5",
        "model set to big-opus-5 for this session",
        "model set to big-opsu-5 for this session",
        "groq does not list it; the nearest name is big-opus-5",
    ] {
        assert!(said.contains(part), "{part}:\n{said}");
    }
}

/// An Ollama with one model that is loaded with too little room and one that calls no
/// tools, once it `has` them. It makes copies.
fn ollama(has: &Arc<AtomicBool>) -> RouteServer {
    let has = Arc::clone(has);
    RouteServer::start(move |asked: &Asked| {
        let body = || asked.json();
        match asked.path.as_str() {
            "/api/tags" if has.load(Ordering::Acquire) => Reply::json(&json!({"models": [
                {"name": "gemma3:12b"}, {"name": "llama3.2:3b"}
            ]})),
            "/api/tags" => Reply::json(&json!({"models": []})),
            "/api/show" => {
                let tools = if body()["model"] == "gemma3:12b" {
                    json!([])
                } else {
                    json!(["tools"])
                };
                Reply::json(&json!({
                    "capabilities": tools,
                    "model_info": {"general.architecture": "x", "x.context_length": 131_072},
                }))
            }
            "/api/ps" => Reply::json(&json!({"models": [
                {"name": "llama3.2:3b", "context_length": 4096},
                {"name": "llama3.2:3b-64k", "context_length": 65_536},
            ]})),
            "/api/create" => Reply::json(&json!({"status": "success"})),
            "/api/chat" => Reply::json(&json!({"done": true})),
            "/v1/chat/completions" => Reply::chat(&["LOCAL-ANSWER"], &json!({})),
            _ => Reply::missing(),
        }
    })
}

/// Everything a new user meets there: no model yet, one without tools, one without room.
#[test]
fn an_ollama_without_a_usable_model_is_made_usable() {
    let has = Arc::new(AtomicBool::new(false));
    let server = ollama(&has);
    let home = Home::with("");
    let mut environment = home.environment();
    environment.retain(|(name, _)| *name != "GROQ_API_KEY");
    environment.push(("OLLAMA_HOST", server.address().replace("http://", "")));
    let project = home.0.path().join("project");
    let mut terminal = Terminal::start(&[], &environment, &project, 110, 30);
    terminal.see("connect a model to start");
    terminal.submit("ollama");
    terminal.see("> ollama ");
    enter(&mut terminal);
    terminal.see("ollama has no models yet. In another terminal: `ollama pull NAME`");
    terminal.see("enter try again");

    has.store(true, Ordering::Release);
    enter(&mut terminal);
    let screen = terminal.see("choose a model from ollama");
    assert!(
        screen.contains("> llama3.2:3b  too small for Rune, 4.0k context"),
        "{screen}"
    );
    assert!(
        screen.contains("gemma3:12b   no tools: it only talks, 131.0k context"),
        "{screen}"
    );
    enter(&mut terminal);
    let screen = terminal.see("y yes   n no, use it as it is");
    let said = screen.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        said.contains(
            "llama3.2:3b has 4.0k of context here, too small for Rune. make a copy with 65.5k, \
             called llama3.2:3b-64k?"
        ),
        "{screen}"
    );
    terminal.answer("y");
    terminal.see("connected ollama; this session uses llama3.2:3b-64k");
    let asked = server.asked();
    let made = asked.iter().find(|asked| asked.path == "/api/create");
    assert_eq!(
        made.expect("a copy").json(),
        json!({
            "model": "llama3.2:3b-64k", "from": "llama3.2:3b",
            "parameters": {"num_ctx": 65_536}, "stream": false,
        })
    );
    terminal.submit("hello");
    terminal.see("LOCAL-ANSWER");
    let asked = server.asked();
    let sent = asked
        .iter()
        .find(|asked| asked.path == "/v1/chat/completions");
    assert_eq!(sent.expect("a message").json()["model"], "llama3.2:3b-64k");

    // The same is offered in the list of a session.
    terminal.submit("/model");
    terminal.see("tab only here");
    terminal.press("3.2:3b");
    terminal.see("> 3.2:3b");
    terminal.press("\x1b[B");
    terminal.until("the row", |screen| {
        screen
            .lines()
            .any(|row| row.starts_with("> llama3.2:3b ") && row.contains("too small for Rune"))
    });
    enter(&mut terminal);
    terminal.see("make a copy with 65.5k");
    terminal.answer("n");
    terminal.see("model set to llama3.2:3b, also for new sessions");
}

/// What a gateway lists is what it asks for, and what is known of its models from before
/// can be older.
#[test]
fn a_listed_price_wins_over_one_known_before() {
    let server = RouteServer::start(|asked: &Asked| {
        if asked.method == "GET" {
            let now = json!({"prompt": "0.000009", "completion": "0.00009"});
            let id = "anthropic/claude-sonnet-5.5";
            // Also asked for what it says of the key.
            return Reply::json(&json!({"data": [{"id": id, "pricing": now}]}));
        }
        let usage = json!({"prompt_tokens": 100_000, "completion_tokens": 10_000});
        Reply::chat(&["GATEWAY-ANSWER"], &usage)
    });
    let home = Home::with("");
    let url = format!("{}/v1", server.address());
    let run = |args: &[&str]| -> Value {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_rune"))
            .args(args)
            .env_clear()
            .envs(home.environment())
            .env("OPENROUTER_API_KEY", "fixture-key")
            .current_dir(home.0.path().join("project"))
            .output()
            .expect("rune");
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice(&output.stdout).expect("JSON")
    };
    let named = ["--key-env", "OPENROUTER_API_KEY", "--json"];
    run(&[&["connect", "openrouter", "--url", &url][..], &named].concat());
    let prices = &run(&["models", "--json"])["models"][0]["prices"];
    assert_eq!(
        (&prices["input"], &prices["output"]),
        (&json!(9_000_000), &json!(90_000_000)),
        "{prices}"
    );
    // $0.90 for what was read and $0.90 for what was written.
    let asked = run(&["ask", "hi", "--json"]);
    assert_eq!(asked["cost_usd"], "1.800000", "{asked}");
}

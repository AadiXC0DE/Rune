//! What a session does with an API key: one pasted where a message belongs, one
//! in place of a refused one, one with something around it, and one that is only
//! exported. A key is in no request but its own, and in no file but the one for keys.

#![allow(clippy::expect_used, clippy::panic)]

mod support;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rune_testkit::routes::{Asked, Reply, RouteServer};
use serde_json::json;
use support::terminal::Terminal;

/// A text of the shape of a real key, built here so that none stands in the file.
fn key_like(prefix: &str) -> String {
    format!("{prefix}{}", "k3Vx9Qm2Tz7Lp4Wb8Rn5".repeat(3))
}

/// The part of a key that is looked for: enough to be no chance.
fn part(key: &str) -> &str {
    &key[key.len().saturating_sub(24)..]
}

/// A service that takes one key, and answers messages once it is let go.
struct Service {
    server: RouteServer,
    held: Arc<AtomicBool>,
    /// Whether a message has arrived, answered or not.
    asked: Arc<AtomicBool>,
}

impl Service {
    fn taking(good: &str) -> Self {
        Self::serving(good, "house-model")
    }

    /// An empty key stands for a service that looks at none.
    fn serving(good: &str, model: &'static str) -> Self {
        let any = good.is_empty();
        let good = format!("Bearer {good}");
        let held = Arc::new(AtomicBool::new(false));
        let asked = Arc::new(AtomicBool::new(false));
        let (waits, arrived) = (Arc::clone(&held), Arc::clone(&asked));
        let server = RouteServer::start(move |asked: &Asked| {
            if !any && asked.header("authorization") != Some(good.as_str()) {
                let why = json!({"error": {"message": "Incorrect API key provided."}});
                return Reply::error(401, &why);
            }
            if asked.method == "GET" {
                return Reply::json(&json!({"data": [{"id": model}]}));
            }
            arrived.store(true, Ordering::Release);
            while waits.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(20));
            }
            Reply::chat(&["HOUSE-ANSWER"], &json!({}))
        });
        Self {
            server,
            held,
            asked,
        }
    }

    fn url(&self) -> String {
        format!("{}/v1", self.server.address())
    }

    /// The bodies of the messages it was sent with a key it takes.
    fn messages(&self) -> Vec<String> {
        self.server
            .asked()
            .into_iter()
            .filter(|asked| asked.method == "POST")
            .map(|asked| asked.body)
            .collect()
    }

    fn keys(&self) -> Vec<String> {
        let sent = |asked: &Asked| {
            asked
                .header("authorization")
                .unwrap_or_default()
                .trim_start_matches("Bearer ")
                .to_owned()
        };
        self.server.asked().iter().map(sent).collect()
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.held.store(false, Ordering::Release);
    }
}

/// A home with a configuration and nothing else.
struct Home(tempfile::TempDir);

impl Home {
    fn new(config: &str) -> Self {
        let root = tempfile::tempdir().expect("home");
        // Keys are only kept where nobody else can read.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let own = std::fs::Permissions::from_mode(0o700);
            std::fs::set_permissions(root.path(), own).expect("permissions");
        }
        std::fs::create_dir(root.path().join("project")).expect("project");
        std::fs::write(
            root.path().join("config.toml"),
            format!("auto_upgrade = false\nmodel_catalog = false\n{config}"),
        )
        .expect("config");
        Self(root)
    }

    /// On this service, under a name whose keys have a shape of their own.
    fn on(service: &Service) -> Self {
        Self::new(&format!(
            "provider = \"groq\"\nbase_url = \"{}\"\n[models]\ngroq = \"house-model\"\n",
            service.url()
        ))
    }

    fn config(&self) -> String {
        std::fs::read_to_string(self.0.path().join("config.toml")).expect("config")
    }

    fn environment(&self, more: &[(&'static str, &str)]) -> Vec<(&'static str, String)> {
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
            ("NO_COLOR", "1".to_owned()),
            ("TERM", "xterm-256color".to_owned()),
        ];
        if cfg!(windows) {
            all.push(("SystemRoot", std::env::var("SystemRoot").expect("system")));
        }
        all.extend(
            more.iter()
                .map(|(name, value)| (*name, (*value).to_owned())),
        );
        all
    }

    fn start(&self, more: &[(&'static str, &str)]) -> Terminal {
        let project = self.0.path().join("project");
        Terminal::start(&[], &self.environment(more), &project, 110, 30)
    }

    /// Runs the binary to its end, without a terminal.
    fn run(&self, args: &[&str], more: &[(&'static str, &str)]) -> std::process::Output {
        std::process::Command::new(env!("CARGO_BIN_EXE_rune"))
            .args(args)
            .env_clear()
            .envs(self.environment(more))
            .current_dir(self.0.path().join("project"))
            .stdin(std::process::Stdio::null())
            .output()
            .expect("run")
    }

    /// The same with lines on standard input, as answers or as a session of lines.
    fn typed(
        &self,
        args: &[&str],
        lines: &str,
        more: &[(&'static str, &str)],
    ) -> std::process::Output {
        let child = std::process::Command::new(env!("CARGO_BIN_EXE_rune"))
            .args(args)
            .env_clear()
            .envs(self.environment(more))
            .current_dir(self.0.path().join("project"))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("rune");
        support::answered(child, lines)
    }

    /// The files of this home that hold `text`: requests, history, sessions and
    /// drafts are all among them.
    fn holding(&self, text: &str) -> Vec<String> {
        fn look(folder: &Path, text: &str, found: &mut Vec<String>) {
            for entry in std::fs::read_dir(folder).expect("folder").flatten() {
                let path = entry.path();
                if path.is_dir() {
                    look(&path, text, found);
                } else if std::fs::read(&path)
                    .is_ok_and(|bytes| String::from_utf8_lossy(&bytes).contains(text))
                {
                    found.push(entry.file_name().to_string_lossy().into_owned());
                }
            }
        }
        let mut found = Vec::new();
        look(self.0.path(), text, &mut found);
        found
    }
}

/// An address nothing listens at.
fn closed() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.local_addr().expect("address").to_string()
}

/// Presses Enter once what was typed no longer looks like a paste.
fn enter(terminal: &mut Terminal) {
    std::thread::sleep(Duration::from_millis(300));
    terminal.press("\r");
}

/// Presses Enter once a card with a key to give away takes it for an answer.
fn agree(terminal: &mut Terminal) {
    std::thread::sleep(Duration::from_millis(1_200));
    terminal.press("\r");
}

/// A fault nobody sees until the key is replaced: the old one was good when the
/// session began.
#[test]
fn a_key_pasted_as_a_message_replaces_the_refused_one_and_is_no_message() {
    let new = key_like("gsk_");
    let service = Service::taking(&new);
    let home = Home::on(&service);
    let mut terminal = home.start(&[("GROQ_API_KEY", "revoked-key")]);
    terminal.see("/ commands");
    terminal.submit("fix the sum");
    let screen = terminal.see("enter gives another one and sends the message");
    assert!(
        screen.contains("groq refused the key in GROQ_API_KEY: Incorrect API key provided."),
        "{screen}"
    );

    terminal.press(&new);
    let screen = terminal.see(", in place of the one there");
    assert!(
        screen.contains("that is an API key, so it was not sent or kept"),
        "{screen}"
    );
    assert!(
        screen.contains("enter use it for groq (127.0.0.1:"),
        "{screen}"
    );
    assert_eq!(home.holding(part(&new)), Vec::<String>::new());
    agree(&mut terminal);
    // The message that failed goes out again without a question.
    let screen = terminal.see("HOUSE-ANSWER");
    assert!(!screen.contains("retry the failed message"), "{screen}");
    assert!(!screen.contains(part(&new)), "it was drawn: {screen}");
    terminal.submit("/quit");
    assert_eq!(terminal.ended(), Some(0));

    let messages = service.messages();
    assert!(messages.len() >= 2, "{messages:?}");
    assert!(
        messages.iter().all(|body| !body.contains(part(&new))),
        "{messages:?}"
    );
    assert_eq!(home.holding(part(&new)), ["credentials.json"]);
}

#[test]
fn enter_after_a_refused_key_asks_for_another_and_sends_the_message_again() {
    let service = Service::taking("good-fixture-key");
    let home = Home::on(&service);
    let mut terminal = home.start(&[("GROQ_API_KEY", "revoked-key")]);
    terminal.see("/ commands");
    terminal.submit("fix the sum");
    terminal.see("enter gives another one and sends the message");
    enter(&mut terminal);
    terminal.see("API key for groq");
    // Escape leads back to the prompt, not to a list nobody opened.
    terminal.press("\x1b");
    let screen = terminal.until("the prompt", |screen| !screen.contains("API key for"));
    assert!(!screen.contains("add a provider"), "{screen}");
    enter(&mut terminal);
    terminal.see("API key for groq");
    terminal.press("good-fixture-key");
    terminal.see("(hidden, 16 characters)");
    enter(&mut terminal);
    let screen = terminal.see("HOUSE-ANSWER");
    assert!(!screen.contains("retry the failed message"), "{screen}");
    let last = service.messages().pop().expect("a message");
    assert!(last.contains("fix the sum"), "{last}");
}

/// The same while a turn runs, where a message would steer it, and with what a
/// shell wants around a key.
#[test]
fn a_key_pasted_while_a_turn_runs_waits_for_a_decision_and_is_no_correction() {
    let service = Service::taking("good-fixture-key");
    let home = Home::on(&service);
    let mut terminal = home.start(&[("GROQ_API_KEY", "good-fixture-key")]);
    terminal.see("/ commands");
    service.held.store(true, Ordering::Release);
    terminal.submit("take your time");
    terminal.until("a request", |_| service.asked.load(Ordering::Acquire));

    let key = key_like("gsk_");
    terminal.press(&format!("export GROQ_API_KEY=\"{key}\""));
    terminal.see("that is an API key, so it was not sent or kept");
    // The spinner draws ten frames a second, and each took the notice away again.
    std::thread::sleep(Duration::from_millis(1_500));
    let screen = terminal.screen();
    assert!(screen.contains("that is an API key"), "{screen}");
    service.held.store(false, Ordering::Release);
    terminal.see("HOUSE-ANSWER");
    terminal.see(", in place of the one there");
    terminal.press("\x1b");
    let screen = terminal.until("no offer", |screen| !screen.contains("esc forget it"));
    assert!(!screen.contains(part(&key)), "it was drawn: {screen}");
    // Nor does undoing bring it back.
    terminal.press("\x1f");
    terminal.submit("and now?");
    terminal.until("the next request", |_| service.messages().len() == 2);
    terminal.submit("/quit");
    assert_eq!(terminal.ended(), Some(0));
    let messages = service.messages();
    assert!(
        messages.iter().all(|body| !body.contains(part(&key))),
        "{messages:?}"
    );
    assert_eq!(home.holding(part(&key)), Vec::<String>::new());
    assert!(!service.keys().contains(&key), "{:?}", service.keys());
}

/// A token of something else is no message either, and there is nothing to use it for.
#[test]
fn a_token_that_no_provider_issues_is_only_kept_out() {
    let service = Service::taking("good-fixture-key");
    let home = Home::on(&service);
    let mut terminal = home.start(&[("GROQ_API_KEY", "good-fixture-key")]);
    terminal.see("/ commands");
    let token = key_like("ghp_");
    terminal.press(&token);
    let screen = terminal.see("that is a secret (GitHub token), so it was not sent or kept");
    assert!(!screen.contains("enter use it"), "{screen}");
    // Named behind the command it goes no other way.
    let key = key_like("sk-ant-api03-");
    terminal.press(&format!("/connect anthropic {key}"));
    let screen = terminal.see("enter connect anthropic with it");
    assert!(!screen.contains(part(&key)), "it was drawn: {screen}");
    terminal.press("\x1b");
    terminal.until("no offer", |screen| !screen.contains("esc forget it"));
    terminal.submit("/quit");
    assert_eq!(terminal.ended(), Some(0));
    for secret in [&token, &key] {
        assert_eq!(home.holding(part(secret)), Vec::<String>::new());
    }
    assert_eq!(service.messages(), Vec::<String>::new());
}

/// Lines from a pipe or a screen reader are messages by the same rule.
#[test]
fn a_key_given_as_a_line_to_a_connected_session_is_not_sent() {
    use std::io::Write as _;

    let service = Service::taking("good-fixture-key");
    let home = Home::on(&service);
    let key = key_like("gsk_");
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_rune"))
        .arg("--accessible")
        .env_clear()
        .envs(home.environment(&[("GROQ_API_KEY", "good-fixture-key")]))
        .current_dir(home.0.path().join("project"))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("rune");
    child
        .stdin
        .take()
        .expect("input")
        .write_all(format!("{key}\nhello\n/quit\n").as_bytes())
        .expect("typed");
    let output = child.wait_with_output().expect("output");
    let said = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        said.contains("so it was not sent or kept; /connect groq asks for one"),
        "{said}"
    );
    assert!(said.contains("HOUSE-ANSWER"), "{said}");
    let messages = service.messages();
    assert_eq!(messages.len(), 1, "{messages:?}");
    assert!(!messages.concat().contains(part(&key)), "{messages:?}");
    assert_eq!(home.holding(part(&key)), Vec::<String>::new());
}

#[test]
fn an_exported_key_is_used_and_never_written_down() {
    let key = key_like("gsk_");
    let service = Service::taking(&key);
    let home = Home::on(&service);
    let exported = [("GROQ_API_KEY", key.as_str())];
    let connected = home.run(&["connect", "groq", "--json"], &exported);
    assert!(connected.status.success(), "{connected:?}");
    let said = String::from_utf8_lossy(&connected.stdout).into_owned();
    assert!(
        said.contains("the key is read from GROQ_API_KEY each time and is not saved"),
        "{said}"
    );
    // The same from inside a session.
    let mut terminal = home.start(&exported);
    terminal.see("/ commands");
    terminal.submit("/connect groq");
    terminal.see("the key is read from GROQ_API_KEY each time and is not saved");
    terminal.submit("hello");
    terminal.see("HOUSE-ANSWER");
    terminal.submit("/quit");
    assert_eq!(terminal.ended(), Some(0));
    assert_eq!(home.holding(part(&key)), Vec::<String>::new());

    // A shell without the variable is told which one.
    let mut terminal = home.start(&[]);
    terminal.see("GROQ_API_KEY is not set here, and no key for groq is saved");
}

/// A copy an earlier version made is named where it still is.
#[test]
fn a_key_saved_before_is_named_when_the_variable_is_used() {
    let service = Service::taking("good-fixture-key");
    let home = Home::on(&service);
    let state = home.0.path().join("state");
    let state = state.to_str();
    let paths = rune_core::paths::Paths::resolve(state, None, None, None, state);
    rune_net::auth::store(&paths, "groq", "old-copy").expect("stored");
    let exported = [("GROQ_API_KEY", "good-fixture-key")];
    let connected = home.run(&["connect", "groq", "--json"], &exported);
    let said = String::from_utf8_lossy(&connected.stdout).into_owned();
    assert!(
        said.contains("one saved earlier is still here, and `rune auth logout groq` removes it"),
        "{said}"
    );
    assert!(
        home.run(&["auth", "logout", "groq"], &[]).status.success(),
        "removed"
    );
    assert_eq!(home.holding("old-copy"), Vec::<String>::new());
}

/// The key exported for OpenAI is no stand-in for one that is missing.
#[test]
fn a_service_with_its_own_variable_never_gets_the_openai_key() {
    let service = Service::taking("gateway-secret");
    let home = Home::new("");
    let url = service.url();
    let connect = ["connect", "chat_completions", "--url", &url, "--json"];
    let connected = home.run(
        &[&connect[..], &["--key-env", "GATEWAY_KEY"]].concat(),
        &[
            ("GATEWAY_KEY", "gateway-secret"),
            ("OPENAI_API_KEY", "openai-secret"),
        ],
    );
    assert!(connected.status.success(), "{connected:?}");
    let asked = home.run(&["ask", "hello"], &[("OPENAI_API_KEY", "openai-secret")]);
    assert_eq!(asked.status.code(), Some(1), "{asked:?}");
    assert!(
        !service.keys().contains(&"openai-secret".to_owned()),
        "{:?}",
        service.keys()
    );
    assert_eq!(home.holding("gateway-secret"), Vec::<String>::new());
}

#[test]
fn a_key_is_taken_out_of_the_line_it_was_copied_from() {
    let key = key_like("gsk_");
    let service = Service::taking(&key);
    let home = Home::on(&service);
    let mut terminal = home.start(&[]);
    terminal.see("GROQ_API_KEY is not set here");
    terminal.submit("groq");
    // Its row is marked from the start, so the empty prompt is what says that it was read.
    terminal.see(">\n");
    enter(&mut terminal);
    terminal.see("API key for groq");
    let line = format!("export GROQ_API_KEY=\"{key}\"");
    terminal.press(&line);
    terminal.see(&format!("(hidden, {} characters)", line.len()));
    enter(&mut terminal);
    let screen = terminal.see("took the key out of `export GROQ_API_KEY=\"...\"`");
    assert!(!screen.contains(part(&key)), "it was drawn: {screen}");
    terminal.submit("/quit");
    assert_eq!(terminal.ended(), Some(0));
    assert_eq!(home.holding(part(&key)), ["credentials.json"]);
    assert_eq!(home.holding(&format!("\\\"{key}")), Vec::<String>::new());
    assert!(
        service.keys().iter().all(|sent| *sent == key),
        "{:?}",
        service.keys()
    );

    // `set NAME="value"` leaves the quotes in the variable on Windows.
    let quoted = format!("\"{key}\"");
    let home = Home::on(&service);
    let connected = home.run(
        &["connect", "groq", "--json"],
        &[("GROQ_API_KEY", quoted.as_str())],
    );
    assert!(connected.status.success(), "{connected:?}");
}

#[test]
fn a_key_of_another_provider_is_not_sent_and_connects_that_one() {
    // Everything that leaves would pass here.
    let outside = RouteServer::start(|_: &Asked| Reply::missing());
    let address = outside.address();
    let proxied = [("HTTPS_PROXY", address.as_str())];
    let key = key_like("sk-ant-api03-");
    let home = Home::new("");
    let exported = [&proxied[..], &[("OPENAI_API_KEY", key.as_str())]].concat();
    let refused = home.run(&["connect", "openai", "--json"], &exported);
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    let said = String::from_utf8_lossy(&refused.stderr).into_owned()
        + &String::from_utf8_lossy(&refused.stdout);
    assert!(
        said.contains(
            "the key in OPENAI_API_KEY is a key of anthropic, not of openai, so it was not sent"
        ),
        "{said}"
    );
    assert!(said.contains("`rune connect anthropic` takes it"), "{said}");

    // Offline, so that what is accepted goes nowhere either.
    let home = Home::new("offline = true\n");
    let mut terminal = home.start(&proxied);
    terminal.see("connect a model to start");
    terminal.submit("openai");
    terminal.see("> openai ");
    enter(&mut terminal);
    terminal.see("API key for openai");
    terminal.press(&key);
    terminal.see(&format!("(hidden, {} characters)", key.len()));
    enter(&mut terminal);
    let screen = terminal.see("enter connect anthropic with it   esc back");
    assert!(
        screen.contains("that is a key of anthropic, not of openai, so it was not sent"),
        "{screen}"
    );
    assert_eq!(home.holding(part(&key)), Vec::<String>::new());
    // Escape leads back to the field.
    terminal.press("\x1b");
    terminal.see("API key for openai");
    terminal.press(&key);
    terminal.see(&format!("(hidden, {} characters)", key.len()));
    enter(&mut terminal);
    terminal.see("enter connect anthropic with it");
    agree(&mut terminal);
    terminal.see("saved anthropic without checking it");
    terminal.submit("/quit");
    assert_eq!(terminal.ended(), Some(0));
    assert_eq!(home.holding(part(&key)), ["credentials.json"]);
    assert_eq!(outside.lines(), Vec::<String>::new());
}

/// A key nothing answered to is kept in the field, not in a file, until something does
/// or the user says to save it.
#[test]
fn nothing_is_called_connected_that_has_not_answered() {
    let home = Home::new("");
    let mut terminal = home.start(&[]);
    terminal.see("connect a model to start");
    terminal.submit("groq");
    terminal.see("> groq ");
    enter(&mut terminal);
    terminal.see("API key for groq");
    let key = key_like("gsk_");
    terminal.press(&key);
    terminal.see(&format!("(hidden, {} characters)", key.len()));
    enter(&mut terminal);
    let screen = terminal.see("enter try again   ctrl-s save without checking   esc back");
    assert!(screen.contains("api.groq.com"), "no reason: {screen}");
    assert!(
        screen.contains(&format!("(hidden, {} characters)", key.len())),
        "the key is gone: {screen}"
    );
    assert!(!screen.contains("connected groq"), "{screen}");
    assert_eq!(home.holding(part(&key)), Vec::<String>::new());
    // Saved only when the user says so, and then not called connected.
    terminal.press("\x13");
    let screen = terminal.see("saved groq without checking it; this session uses");
    assert!(!screen.contains("connected groq"), "{screen}");
    assert_eq!(home.holding(part(&key)), ["credentials.json"]);
}

/// A key that was pasted with more than itself, and is not found in it.
#[test]
fn what_cannot_be_a_key_is_not_sent() {
    let service = Service::taking("good-fixture-key");
    let home = Home::on(&service);
    let mut terminal = home.start(&[("GROQ_API_KEY", "good-fixture-key")]);
    terminal.see("/ commands");
    terminal.submit("hello");
    terminal.see("HOUSE-ANSWER");
    let before = service.server.lines().len();
    let mut terminal = home.start(&[]);
    terminal.see("GROQ_API_KEY is not set here");
    // The mark is on what is configured, though it is not the first of the list.
    terminal.see("> groq ");
    enter(&mut terminal);
    terminal.see("API key for groq");
    terminal.press("good-fixture-key and a word");
    terminal.see("(hidden, 27 characters)");
    enter(&mut terminal);
    terminal.see("a key is one word of letters, digits and signs. It was not sent");
    assert_eq!(service.server.lines().len(), before);
}

#[test]
fn a_failed_address_comes_back_to_be_corrected_and_the_key_with_it() {
    let service = Service::taking("good-fixture-key");
    let home = Home::new("");
    let mut terminal = home.start(&[]);
    terminal.see("connect a model to start");
    terminal.submit("your own server");
    terminal.see("> your own server");
    enter(&mut terminal);
    terminal.see("address of the server");
    let wrong = closed();
    terminal.submit(&wrong);
    terminal.see("API key for your own server");
    terminal.press("good-fixture-key");
    terminal.see("(hidden, 16 characters)");
    enter(&mut terminal);
    let screen = terminal.see("enter try again   ctrl-s save without checking   esc back");
    assert!(screen.contains("nothing is listening at"), "{screen}");
    assert!(screen.contains(&format!("> http://{wrong}/v1")), "{screen}");
    // Control-U empties the line. The key is not asked for again.
    terminal.press("\x15");
    terminal.until("an empty field", |screen| {
        !screen.contains(&format!("> http://{wrong}"))
    });
    terminal.submit(&service.url());
    terminal.see("name for this server");
    enter(&mut terminal);
    terminal.see("connected local; this session uses house-model");
}

/// The mark stays on what was tried, and Enter tries it again.
#[test]
fn a_local_server_that_is_off_is_tried_again_with_enter() {
    let home = Home::new("");
    let place = closed();
    let mut terminal = home.start(&[("OLLAMA_HOST", &place)]);
    terminal.see("connect a model to start");
    terminal.submit("ollama");
    terminal.see("> ollama ");
    enter(&mut terminal);
    let screen = terminal.see("enter try again");
    assert!(screen.contains("> ollama "), "{screen}");
    assert!(
        screen.contains("ollama is not running: nothing is listening at"),
        "{screen}"
    );
    assert!(screen.contains("`ollama serve`"), "{screen}");
    assert!(!screen.contains("base_url"), "{screen}");
    // `more`, typed, marks the first row that was not there before.
    terminal.submit("more");
    terminal.see("> your own server");
}

#[test]
fn an_address_in_the_house_is_used_after_a_yes() {
    let home = Home::new("");
    let mut terminal = home.start(&[]);
    terminal.see("connect a model to start");
    terminal.submit("your own server");
    terminal.see("> your own server");
    enter(&mut terminal);
    terminal.see("address of the server");
    terminal.submit("http://homeserver.local:8000");
    terminal.see("needs the number of the server and not its name");
    terminal.press("\x15");
    // Without a scheme, and of a range nobody answers in here.
    terminal.see(">\n");
    terminal.submit("10.255.255.1:8000");
    terminal.see("this address is not encrypted");
    terminal.answer("n");
    terminal.see("enter continue   esc back");
    terminal.see("> http://10.255.255.1:8000/v1");
    enter(&mut terminal);
    terminal.see("y yes   n no, change the address");
    terminal.answer("y");
    terminal.see("enter alone if the server needs none");
    assert!(
        !std::fs::read_to_string(home.0.path().join("config.toml"))
            .expect("config")
            .contains("plain_http")
    );
}

/// Somebody without a key is told where one is made, and somebody with nothing at all what
/// there is without a bill.
#[test]
fn a_person_without_a_key_is_told_where_to_get_one() {
    let home = Home::new("");
    // Over SSH there is no browser to open.
    let mut terminal = home.start(&[("SSH_CONNECTION", "203.0.113.5 5 198.51.100.7 22")]);
    terminal.see("connect a model to start");
    enter(&mut terminal);
    let screen = terminal.see("make one at https://platform.claude.com/settings/keys");
    assert!(!screen.contains("ctrl-o"), "{screen}");

    let mut terminal = home.start(&[]);
    terminal.see("nothing yet");
    terminal.submit("nothing yet");
    terminal.see("> nothing yet");
    enter(&mut terminal);
    let screen = terminal.see("two ways to a model without a bill");
    assert!(screen.contains("> ollama"), "{screen}");
    assert!(screen.contains(":free"), "{screen}");
    // Escape leads back to the list.
    terminal.press("\x1b");
    terminal.see("connect a model to start");
    terminal.submit("nothing yet");
    terminal.see("> nothing yet");
    enter(&mut terminal);
    terminal.see("two ways to a model without a bill");
    terminal.press("\x1b[B");
    terminal.see("> openrouter");
    enter(&mut terminal);
    terminal.see("make one at https://openrouter.ai/settings/keys   ctrl-o opens it");
}

/// Opens the question for the address of a server of one's own and answers it.
fn give_address(terminal: &mut Terminal, url: &str) {
    terminal.submit("your own server");
    terminal.see("> your own server");
    enter(terminal);
    terminal.see("address of the server");
    terminal.submit(url);
}

/// Each server keeps its address, its key and its model, and adding one is not going there.
#[test]
fn a_second_server_does_not_take_the_place_of_the_first() {
    let corp = Service::serving("corp-secret-key", "corp-large");
    let lab = Service::serving("", "lab-coder");
    let home = Home::new("");
    let mut terminal = home.start(&[]);
    terminal.see("connect a model to start");
    give_address(&mut terminal, &corp.url());
    terminal.see("API key for your own server");
    terminal.press("corp-secret-key");
    terminal.see("(hidden, 15 characters)");
    enter(&mut terminal);
    // The name that is proposed can be changed.
    terminal.see("> local");
    terminal.press("\x15ollama");
    terminal.see("> ollama");
    enter(&mut terminal);
    terminal.see("ollama is the name of a provider; choose another");
    terminal.press("\x15corp");
    terminal.see("> corp");
    enter(&mut terminal);
    terminal.see("connected corp; this session uses corp-large");

    terminal.submit("/connect");
    terminal.see("add a provider");
    give_address(&mut terminal, &lab.url());
    terminal.see("enter alone if the server needs none");
    enter(&mut terminal);
    terminal.see("> local");
    enter(&mut terminal);
    let screen = terminal.see("enter use lab-coder from local now   esc stay here");
    assert!(
        screen.contains("added local. this session stays on corp-large"),
        "{screen}"
    );
    terminal.press("\x1b");
    terminal.see("this session stays on corp-large; /model goes there");
    assert!(
        home.config().contains("provider = \"corp\""),
        "{}",
        home.config()
    );
    terminal.submit("hello corp");
    terminal.see("HOUSE-ANSWER");
    assert_eq!((corp.messages().len(), lab.messages().len()), (1, 0));

    // It is there when it is wanted, also without a restart.
    terminal.submit("/model local::lab-coder");
    terminal.see("model set to lab-coder on local");
    terminal.submit("hello lab");
    terminal.until("the lab is asked", |_| lab.messages().len() == 1);
    // And the first one is where it was, with its key.
    terminal.submit("/model corp::corp-large");
    terminal.see("model set to corp-large on corp");
    terminal.submit("hello again");
    terminal.until("corp is asked", |_| corp.messages().len() == 2);
    assert!(
        corp.keys().iter().all(|key| key == "corp-secret-key"),
        "{:?}",
        corp.keys()
    );
    assert!(!lab.keys().contains(&"corp-secret-key".to_owned()));
}

/// Enter goes there, for this session and for new ones.
#[test]
fn enter_goes_on_with_the_provider_that_was_added() {
    let corp = Service::serving("corp-secret-key", "corp-large");
    let lab = Service::serving("", "lab-coder");
    let home = Home::on(&corp);
    let mut terminal = home.start(&[("GROQ_API_KEY", "corp-secret-key")]);
    terminal.see("/ commands");
    terminal.submit("/connect");
    terminal.see("add a provider");
    give_address(&mut terminal, &lab.url());
    terminal.see("enter alone if the server needs none");
    enter(&mut terminal);
    terminal.see("> local");
    enter(&mut terminal);
    terminal.see("enter use lab-coder from local now");
    // Those who press Enter once more while they wait, or hold it, have not answered.
    for wait in [300, 400, 500, 30, 30, 30, 500] {
        std::thread::sleep(Duration::from_millis(wait));
        terminal.press("\r");
    }
    std::thread::sleep(Duration::from_millis(300));
    let screen = terminal.screen();
    assert!(
        screen.contains("this session stays on ") && !screen.contains("connected local"),
        "{screen}"
    );
    agree(&mut terminal);
    terminal.see("connected local; this session uses lab-coder");
    assert!(
        home.config().contains("provider = \"local\""),
        "{}",
        home.config()
    );
    terminal.submit("hello lab");
    terminal.until("the lab is asked", |_| lab.messages().len() == 1);
}

/// `rune connect`, with a name of one's own, and with the numbered questions.
#[test]
fn a_named_server_may_need_no_key() {
    let lab = Service::serving("", "lab-coder");
    let home = Home::new("");
    let url = lab.url();
    let connected = home.run(&["connect", "gpu-box", "--url", &url, "--json"], &[]);
    assert!(connected.status.success(), "{connected:?}");
    let said = String::from_utf8_lossy(&connected.stdout).into_owned();
    assert!(said.contains("gpu-box is used without a key"), "{said}");
    let asked = home.run(&["ask", "hello"], &[]);
    assert!(asked.status.success(), "{asked:?}");

    // One that wants a key says so, and nothing is saved.
    let corp = Service::serving("corp-secret-key", "corp-large");
    let before = home.config();
    let url = corp.url();
    let refused = home.run(&["connect", "corp", "--url", &url, "--json"], &[]);
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    assert_eq!(home.config(), before);
}

/// The questions of a shell keep the first server too.
#[test]
fn a_second_server_is_named_in_the_numbered_questions() {
    let corp = Service::serving("corp-secret-key", "corp-large");
    let lab = Service::serving("", "lab-coder");
    let home = Home::new("");
    let connect = |answers: String| {
        let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_rune"))
            .arg("connect")
            .env_clear()
            .envs(home.environment(&[]))
            .current_dir(home.0.path().join("project"))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("rune");
        let mut typed = child.stdin.take().expect("input");
        std::io::Write::write_all(&mut typed, answers.as_bytes()).expect("typed");
        drop(typed);
        let output = child.wait_with_output().expect("output");
        assert!(output.status.success(), "{output:?}");
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    let said = connect(format!(
        "chat_completions\n{}\ncorp-secret-key\n",
        corp.url()
    ));
    assert!(said.contains("connected chat_completions"), "{said}");
    let said = connect(format!("chat_completions\n{}\nlab\n\n", lab.url()));
    assert!(said.contains("name (press Enter for local)"), "{said}");
    assert!(said.contains("connected lab"), "{said}");
    assert!(said.contains("model     lab-coder"), "{said}");
    let asked = home.run(&["ask", "--provider", "chat_completions", "hello"], &[]);
    assert!(asked.status.success(), "{asked:?}");
    assert_eq!(corp.messages().len(), 1);

    // Naming the first one with another address and a key for it says what that does.
    let url = lab.url();
    let args = [
        "connect",
        "chat_completions",
        "--url",
        &url,
        "--key-env",
        "LAB_KEY",
        "--json",
    ];
    let output = home.run(&args, &[("LAB_KEY", "lab-fixture-key")]);
    let said = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        said.contains(&format!("it takes the place of {}", corp.url())),
        "{said}"
    );
}

/// Every other tool asks for the variable and nothing more, so a run says what is missing.
#[test]
fn a_run_with_only_an_exported_key_is_told_how_to_use_it() {
    let home = Home::new("");
    let exported = [
        ("ANTHROPIC_API_KEY", "good-fixture-key"),
        ("GROQ_API_KEY", "good-fixture-key"),
    ];
    let asked = home.run(&["ask", "hi"], &exported);
    assert_eq!(asked.status.code(), Some(1), "{asked:?}");
    let said = String::from_utf8_lossy(&asked.stderr).into_owned();
    assert!(
        said.contains(
            "hint: ANTHROPIC_API_KEY is set: add --provider anthropic, or set \
             RUNE_PROVIDER=anthropic, or --provider groq for GROQ_API_KEY"
        ),
        "{said}"
    );
    let shown = home.run(&["auth"], &exported);
    let shown = String::from_utf8_lossy(&shown.stdout).into_owned();
    assert!(
        shown.contains("GROQ_API_KEY, for `--provider groq`"),
        "{shown}"
    );

    // A model that is written with its provider names it.
    let home = Home::new(
        "[limits]
provider_max_attempts = 1
",
    );
    let asked = home.run(&["ask", "--model", "groq::some-model", "hi"], &exported);
    let said = String::from_utf8_lossy(&asked.stderr).into_owned();
    // The proxy of these tests is closed, and its place says that.
    assert!(
        said.contains("cannot reach the proxy 127.0.0.1:9 (from HTTPS_PROXY)"),
        "{said}"
    );
}

#[test]
fn what_people_call_a_provider_finds_it() {
    let home = Home::new("offline = true\n");
    let exported = [("ANTHROPIC_API_KEY", "good-fixture-key")];
    let connected = home.run(&["connect", "claude", "--json"], &exported);
    assert!(connected.status.success(), "{connected:?}");
    assert!(
        home.config().contains("provider = \"anthropic\""),
        "{}",
        home.config()
    );
    for (name, words) in [("aws", "clouds have no entry"), ("copilot", "Copilot plan")] {
        let refused = home.run(&["connect", name, "--json"], &[]);
        let said = String::from_utf8_lossy(&refused.stderr).into_owned();
        assert!(said.contains(words), "{said}");
    }
}

/// Looked up as the name of a host, a key would be told to the network.
#[test]
fn a_key_pasted_as_an_address_goes_nowhere() {
    let outside = RouteServer::start(|_: &Asked| Reply::missing());
    let address = outside.address();
    let home = Home::new("");
    let mut terminal = home.start(&[("HTTPS_PROXY", address.as_str())]);
    terminal.see("connect a model to start");
    let key = key_like("sk-ant-api03-");
    terminal.submit("your own server");
    terminal.see("> your own server");
    enter(&mut terminal);
    terminal.see("address of the server");
    terminal.press(&key);
    let screen = terminal.see("(hidden, 73 characters)");
    assert!(!screen.contains(part(&key)), "it was drawn: {screen}");
    enter(&mut terminal);
    terminal.see("that looks like an API key, not an address");
    assert_eq!(outside.lines(), Vec::<String>::new());
    assert_eq!(home.holding(part(&key)), Vec::<String>::new());
}

/// Without keys to press the question is a line, and a message typed there is none.
#[test]
fn a_message_typed_at_the_question_of_an_added_server_is_kept() {
    let corp = Service::serving("corp-secret-key", "corp-large");
    let lab = Service::serving("", "lab-coder");
    let home = Home::on(&corp);
    let child = std::process::Command::new(env!("CARGO_BIN_EXE_rune"))
        .arg("--accessible")
        .env_clear()
        .envs(home.environment(&[("GROQ_API_KEY", "corp-secret-key")]))
        .current_dir(home.0.path().join("project"))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("rune");
    let typed = format!(
        "/connect chat_completions@@{}@@@@hello there@@/quit@@",
        lab.url()
    );
    let output = support::answered(child, &typed.replace("@@", "\n"));
    let said = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        said.contains("Use lab-coder from chat_completions now? [y/N]"),
        "{said}"
    );
    assert!(said.contains("this session stays on"), "{said}");
    assert!(corp.messages().concat().contains("hello there"), "{said}");
    assert_eq!(lab.messages(), Vec::<String>::new());
}

/// Runs the program to its end, with something on its standard input.
fn run(home: &Home, key: &str, args: &[&str], input: &str) -> std::process::Output {
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    let mut child = Command::new(env!("CARGO_BIN_EXE_rune"))
        .args(args)
        .env_clear()
        .envs(home.environment(&[("GROQ_API_KEY", key)]))
        .envs(std::env::var("SYSTEMROOT").map(|root| ("SYSTEMROOT", root)))
        .current_dir(home.0.path().join("project"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("rune");
    let mut stdin = child.stdin.take().expect("stdin");
    stdin.write_all(input.as_bytes()).expect("written");
    drop(stdin);
    child.wait_with_output().expect("ended")
}

/// Every file below a folder that holds a text.
fn holding(folder: &Path, text: &str) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(folder).expect("folder").flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(holding(&path, text));
        } else if String::from_utf8_lossy(&std::fs::read(&path).unwrap_or_default()).contains(text)
        {
            found.push(path);
        }
    }
    found
}

#[test]
fn a_key_as_the_whole_prompt_of_one_run_is_not_sent() {
    let good = key_like("gsk_");
    let pasted = key_like("gsk_new");
    let service = Service::taking(&good);
    let home = Home::on(&service);
    let exported = format!("export GROQ_API_KEY=\"{pasted}\"");
    for (args, input) in [
        (vec!["ask", pasted.as_str()], ""),
        (vec!["ask", "--json", pasted.as_str()], ""),
        (vec!["ask", "--jsonl"], exported.as_str()),
        (vec!["ask", "--background", pasted.as_str()], ""),
    ] {
        let done = run(&home, &good, &args, input);
        assert_eq!(done.status.code(), Some(1), "{args:?}: {done:?}");
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&done.stdout),
            String::from_utf8_lossy(&done.stderr)
        );
        assert!(said.contains("so it was not sent or kept"), "{said}");
        assert!(!said.contains(part(&pasted)), "{said}");
    }
    assert!(service.messages().is_empty(), "{:?}", service.messages());
    assert_eq!(
        holding(home.0.path(), part(&pasted)),
        Vec::<std::path::PathBuf>::new()
    );

    // Among other words it is a message, and masked as before.
    let done = run(
        &home,
        &good,
        &["ask", &format!("is {pasted} still in use?")],
        "",
    );
    assert!(done.status.success(), "{done:?}");
    assert_eq!(service.messages().len(), 1);
}

#[test]
fn a_key_sent_from_an_editor_is_refused() {
    use std::io::{BufRead as _, Write as _};

    let good = key_like("gsk_");
    let pasted = key_like("gsk_new");
    let service = Service::taking(&good);
    let home = Home::on(&service);
    let folder = home.0.path().join("project");
    let first = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 1}}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "session/new",
               "params": {"cwd": folder.to_string_lossy(), "mcpServers": []}}),
    ];
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_rune"))
        .arg("acp")
        .env_clear()
        .envs(home.environment(&[("GROQ_API_KEY", good.as_str())]))
        .envs(std::env::var("SYSTEMROOT").map(|root| ("SYSTEMROOT", root)))
        .current_dir(&folder)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("rune acp");
    let mut input = child.stdin.take().expect("stdin");
    let mut output = std::io::BufReader::new(child.stdout.take().expect("stdout")).lines();
    let mut reply = |id: i64| -> serde_json::Value {
        loop {
            let line = output.next().expect("a reply").expect("read");
            let said: serde_json::Value = serde_json::from_str(&line).expect("JSON");
            if said["id"] == id {
                return said;
            }
        }
    };
    for request in &first {
        writeln!(input, "{request}").expect("written");
    }
    let session = reply(2)["result"]["sessionId"].clone();
    let prompt = json!({"jsonrpc": "2.0", "id": 3, "method": "session/prompt", "params": {
        "sessionId": session, "prompt": [{"type": "text", "text": pasted}]}});
    writeln!(input, "{prompt}").expect("written");
    let said = reply(3)["error"].to_string();
    assert!(said.contains("so it was not sent or kept"), "{said}");
    assert!(!said.contains(part(&pasted)), "{said}");
    drop(input);
    child.wait().expect("ended");
    assert!(service.messages().is_empty(), "{:?}", service.messages());
    assert_eq!(
        holding(home.0.path(), part(&pasted)),
        Vec::<std::path::PathBuf>::new()
    );
}

/// Opens the list of what is connected and chooses there: rows down, then Enter, for each step.
fn choose(terminal: &mut Terminal, steps: &[(usize, &str)]) -> String {
    terminal.submit("/connect");
    terminal.see("choose   enter open");
    let mut screen = String::new();
    for (down, then) in steps {
        for _ in 0..*down {
            terminal.press("\x1b[B");
        }
        terminal.press("\r");
        screen = terminal.see(then);
    }
    screen
}

/// `/connect` shows what is there, goes on with it, and takes it away, also the one in use.
#[test]
fn what_is_connected_is_shown_used_and_taken_away() {
    let corp = Service::serving("corp-secret-key", "corp-large");
    let lab = Service::serving("", "lab-coder");
    let home = Home::new("");
    let key = [("CORP_KEY", "corp-secret-key")];
    let (corp_url, lab_url) = (corp.url(), lab.url());
    let connects = home.run(&["connect", "lab", "--url", &lab_url, "--json"], &[]);
    assert!(connects.status.success(), "{connects:?}");
    let more = ["--key-env", "CORP_KEY", "--json"];
    let args = [&["connect", "corp", "--url", &corp_url][..], &more].concat();
    let connects = home.run(&args, &key);
    assert!(connects.status.success(), "{connects:?}");

    let mut terminal = home.start(&key);
    terminal.see("/ commands");
    let screen = choose(&mut terminal, &[(1, "enter do it   esc back")]);
    assert!(
        screen.contains(&format!("lab   no key · {lab_url}")),
        "{screen}"
    );
    assert!(screen.contains("goes on with lab-coder"), "{screen}");
    // Escape leads back to the list, which names the one in use first.
    terminal.press("\x1b");
    let screen = terminal.see("add a provider");
    let at = |text: &str| {
        screen
            .find(text)
            .unwrap_or_else(|| panic!("{text}: {screen}"))
    };
    let used = format!("in use · key from CORP_KEY · {corp_url}");
    assert!(at("connected") < at(&used), "{screen}");
    assert!(at(&used) < at("no key ·"), "{screen}");
    assert!(at("no key ·") < at("add a provider"), "{screen}");
    terminal.press("\x1b");
    terminal.until("the prompt", |screen| !screen.contains("add a provider"));

    choose(
        &mut terminal,
        &[
            (1, "use it now"),
            (0, "model set to lab-coder on lab, also for new sessions"),
        ],
    );
    terminal.submit("hello lab");
    terminal.until("the lab is asked", |_| lab.messages().len() == 1);
    assert_eq!(corp.messages().len(), 0);

    let screen = choose(
        &mut terminal,
        &[(1, "use it now"), (2, "y then enter remove it   n keep it")],
    );
    assert!(
        screen.contains("remove corp? CORP_KEY stays as it is. saved sessions stay."),
        "{screen}"
    );
    terminal.answer("n");
    terminal.see("key from CORP_KEY");
    terminal.press("\x1b");
    terminal.until("the prompt", |screen| !screen.contains("add a provider"));
    choose(
        &mut terminal,
        &[(1, "use it now"), (2, "y then enter remove it   n keep it")],
    );
    terminal.answer("y");
    enter(&mut terminal);
    terminal.see("removed corp");
    assert!(!home.config().contains("corp"), "{}", home.config());

    // The last one goes as well, and what is typed then waits for another.
    let screen = choose(
        &mut terminal,
        &[
            (0, "choose another model"),
            (2, "y then enter remove it   n keep it"),
        ],
    );
    assert!(!screen.contains("CORP_KEY"), "{screen}");
    assert!(
        screen.contains("this session has no model then."),
        "{screen}"
    );
    terminal.answer("y");
    enter(&mut terminal);
    terminal.see("removed lab");
    terminal.see("connect a model to start");
    assert!(!home.config().contains("lab"), "{}", home.config());
    terminal.submit("hello again");
    terminal.see("your message is kept");
    assert_eq!((corp.messages().len(), lab.messages().len()), (0, 1));
}

/// A key that is there is told of where another is asked for, and is gone from the computer
/// once its provider is removed.
#[test]
fn a_saved_key_is_replaced_and_deleted_from_the_list() {
    let (first, second) = (
        key_like("gsk_"),
        "gsk_Hd5Yc8Nf1Rk6Wm3Xj9Bt4Vz7Lg2Ps5Qa8".to_owned(),
    );
    let service = Service::taking("");
    let home = Home::on(&service);
    let mut terminal = home.start(&[]);
    terminal.see("connect a model to start");
    terminal.press("\r");
    terminal.see("API key for groq");
    terminal.press(&first);
    terminal.see("characters)");
    enter(&mut terminal);
    terminal.see("connected groq; this session uses house-model");

    let screen = choose(
        &mut terminal,
        &[(0, "give it another key"), (1, "API key for groq")],
    );
    assert!(
        screen.contains("in place of the one saved here"),
        "{screen}"
    );
    terminal.press(&second);
    terminal.see("characters)");
    enter(&mut terminal);
    terminal.until("the new key", |_| service.keys().contains(&second));
    terminal.submit("hello");
    terminal.see("HOUSE-ANSWER");
    assert_eq!(service.keys().last(), Some(&second));
    assert_eq!(home.holding(part(&first)), Vec::<String>::new());

    let screen = choose(
        &mut terminal,
        &[
            (0, "give it another key"),
            (2, "y then enter remove it   n keep it"),
        ],
    );
    assert!(
        screen.contains("remove groq? its key is deleted from this computer."),
        "{screen}"
    );
    terminal.answer("y");
    enter(&mut terminal);
    terminal.see("removed groq");
    assert_eq!(home.holding(part(&second)), Vec::<String>::new());
}

/// The list of these gateways is open to anybody, so it says nothing about a key.
#[test]
fn a_wrong_key_is_refused_where_the_list_of_models_is_open() {
    for (name, path) in [("openrouter", "/v1/key"), ("vercel", "/v1/credits")] {
        let server = RouteServer::start(move |asked: &Asked| {
            if asked.path == "/v1/models" {
                return Reply::json(&json!({"data": [{"id": "vendor/model"}]}));
            }
            assert_eq!(asked.path, path);
            match asked.header("authorization") {
                Some("Bearer good-fixture-key") => Reply::json(&json!({"data": {}})),
                _ => Reply::error(401, &json!({"error": {"message": "User not found."}})),
            }
        });
        let home = Home::new("");
        let url = format!("{}/v1", server.address());
        let variable = if name == "vercel" {
            "AI_GATEWAY_API_KEY"
        } else {
            "OPENROUTER_API_KEY"
        };
        let args = [
            "connect",
            name,
            "--url",
            &url,
            "--key-env",
            variable,
            "--json",
        ];
        let before = home.config();
        let refused = home.run(&args, &[(variable, "wrong-fixture-key")]);
        assert_eq!(refused.status.code(), Some(1), "{refused:?}");
        let said = format!("{refused:?}");
        assert!(
            said.contains(&format!(
                "{name} refused the key in {variable}: User not found."
            )),
            "{said}"
        );
        assert_eq!(home.config(), before);
        let connected = home.run(&args, &[(variable, "good-fixture-key")]);
        assert!(connected.status.success(), "{connected:?}");
    }
}

/// The key of a vendor stays with the vendor: an address given with the command has not
/// been said to be for it.
#[test]
fn an_exported_key_goes_to_no_new_address_without_a_word_about_it() {
    let service = Service::serving("", "house-model");
    let url = service.url();
    let key = key_like("sk-ant-api03-");
    let exported: &[(&'static str, &str)] = &[("ANTHROPIC_API_KEY", &key)];
    // Whoever gives an address and says "claude" names a server of their own.
    let home = Home::new("");
    let output = home.run(&["connect", "claude", "--url", &url, "--json"], exported);
    assert!(output.status.success(), "{output:?}");
    assert!(
        home.config().contains("provider = \"claude\""),
        "{}",
        home.config()
    );
    assert!(!service.keys().contains(&key), "{:?}", service.keys());

    let home = Home::new("");
    let before = (home.config(), service.server.asked().len());
    let connect = ["connect", "anthropic", "--url", &url, "--json"];
    let refused = home.run(&connect, exported);
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    let said = String::from_utf8_lossy(&refused.stderr).into_owned();
    let place = url.trim_start_matches("http://").trim_end_matches("/v1");
    assert!(
        said.contains(&format!(
            "the key in ANTHROPIC_API_KEY may not be meant for {place}"
        )),
        "{said}"
    );
    assert_eq!((home.config(), service.server.asked().len()), before);

    // With a person there it is a question that names both, and the answer is no.
    let kept = home.typed(&connect[..4], "\n\n", exported);
    let said = String::from_utf8_lossy(&kept.stdout).into_owned();
    assert!(
        said.contains(&format!("send the key in ANTHROPIC_API_KEY to {place}?")),
        "{said}"
    );
    assert_eq!((home.config(), service.server.asked().len()), before);

    // Naming the variable for this address is the word.
    let named = [&connect[..], &["--key-env", "ANTHROPIC_API_KEY"]].concat();
    let connected = home.run(&named, exported);
    assert!(connected.status.success(), "{connected:?}");
    let sent = service.server.asked();
    assert_eq!(
        sent.last().expect("asked").header("x-api-key"),
        Some(key.as_str())
    );
}

/// A saved key and a variable named for a server belong to where that server is.
#[test]
fn a_key_of_a_server_does_not_follow_it_to_another_address() {
    let first = Service::serving("", "first-model");
    let second = Service::serving("", "second-model");
    let home = Home::new("");
    let connect = |url: &str, more: &[&str], variables: &[(&'static str, &str)]| {
        let args = [&["connect", "corp", "--url", url, "--json"], more].concat();
        home.run(&args, variables)
    };
    let exported = [("CORP_KEY", "corp-fixture-key")];
    let named = connect(&first.url(), &["--key-env", "CORP_KEY"], &exported);
    assert!(named.status.success(), "{named:?}");
    let before = home.config();
    let refused = connect(&second.url(), &[], &exported);
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("the key in CORP_KEY may not be meant"),
        "{refused:?}"
    );
    assert_eq!(home.config(), before);

    // The same for one that was given by hand, which is in the file for keys.
    let home = Home::new("");
    let mut terminal = home.start(&[]);
    terminal.see("connect a model to start");
    give_address(&mut terminal, &first.url());
    terminal.see("API key for your own server");
    terminal.press("corp-fixture-key");
    terminal.see("(hidden, 16 characters)");
    enter(&mut terminal);
    terminal.see("> local");
    enter(&mut terminal);
    terminal.see("connected local; this session uses first-model");
    terminal.submit("/quit");
    assert_eq!(terminal.ended(), Some(0));
    let args = ["connect", "local", "--url", &second.url(), "--json"];
    let refused = home.run(&args, &[]);
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    assert!(
        String::from_utf8_lossy(&refused.stderr)
            .contains("the key saved for local was not given for"),
        "{refused:?}"
    );
    assert!(second.server.asked().is_empty(), "something was sent");
    // At the address it was given for it is used as before.
    let args = ["connect", "local", "--url", &first.url(), "--json"];
    let again = home.run(&args, &[]);
    assert!(again.status.success(), "{again:?}");
    assert_eq!(first.keys().last().expect("asked"), "corp-fixture-key");
}

/// Keys are found by a name, so a server cannot have the one of a search service.
#[test]
fn a_server_cannot_be_called_like_a_search_service() {
    let service = Service::serving("", "house-model");
    let url = service.url();
    let home = Home::new("");
    let exported: &[(&'static str, &str)] = &[("TAVILY_API_KEY", "tvly-fixture-key")];
    for (name, why) in [
        ("tavily", "tavily is the name of a search service"),
        ("Brave", "brave is the name of a search service"),
        ("default", "default means every provider"),
    ] {
        let output = home.run(&["connect", name, "--url", &url, "--json"], exported);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let said = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(said.contains(why), "{said}");
    }
    let mut terminal = home.start(&[]);
    terminal.see("connect a model to start");
    give_address(&mut terminal, &url);
    terminal.see("enter alone if the server needs none");
    enter(&mut terminal);
    terminal.see("> local");
    terminal.press("\x15tavily");
    terminal.see("> tavily");
    enter(&mut terminal);
    terminal.see("tavily is the name of a search service; choose another");

    // One from before gets no key of the service.
    let home = Home::new(&format!(
        "provider = \"tavily\"\nbase_url = \"{url}\"\n[models]\ntavily = \"house-model\"\n"
    ));
    let asked = home.run(&["ask", "hi"], exported);
    assert_ne!(asked.status.code(), Some(0), "{asked:?}");
    let said = String::from_utf8_lossy(&asked.stderr).into_owned();
    assert!(said.contains("`rune connect my-tavily --url"), "{said}");
    let keys = service.keys();
    assert!(!keys.iter().any(|key| key.contains("tvly")), "{keys:?}");
}

/// Many services give keys that look alike, and people press Enter after pasting. Neither
/// may send a key to the wrong one or delete the one that works.
#[test]
fn an_enter_by_habit_after_a_pasted_key_sends_it_nowhere() {
    let service = Service::serving("", "house-model");
    let home = Home::new("");
    let mut terminal = home.start(&[]);
    terminal.see("connect a model to start");
    give_address(&mut terminal, &service.url());
    terminal.see("API key for your own server");
    terminal.press("corp-fixture-key");
    terminal.see("(hidden, 16 characters)");
    enter(&mut terminal);
    terminal.see("> local");
    enter(&mut terminal);
    terminal.see("connected local; this session uses house-model");

    // One of another service, which has no shape of its own.
    let foreign = format!("sk-{}", "k3Vx9Qm2Tz7Lp4Wb".repeat(2));
    terminal.press(&foreign);
    let screen = terminal.see("esc forget it");
    let place = service.url();
    let place = place.trim_start_matches("http://").trim_end_matches("/v1");
    assert!(
        screen.contains(&format!("y then enter send it to local ({place})")),
        "{screen}"
    );
    assert!(
        screen.contains("local has a saved key, which is deleted for this one"),
        "{screen}"
    );
    // Neither the Enter pressed by habit nor one that is held, nor a patient one.
    for _ in 0..5 {
        std::thread::sleep(Duration::from_millis(400));
        terminal.press("\r");
    }
    agree(&mut terminal);
    terminal.submit("/help");
    terminal.see("First steps");
    assert!(!service.keys().contains(&foreign), "{:?}", service.keys());
    assert_eq!(home.holding(part(&foreign)), Vec::<String>::new());
    assert_eq!(home.holding("corp-fixture-key"), ["credentials.json"]);
    // Escape and a letter right behind it would be one key.
    terminal.press("\x1b");
    terminal.until("the page to close", |screen| {
        !screen.contains("First steps")
    });

    // Said in a word it is sent, and what is gone is named.
    terminal.press(&foreign);
    terminal.see("y then enter send it to local");
    terminal.answer("y");
    agree(&mut terminal);
    terminal.see("the key saved for local before is deleted");
    assert!(service.keys().contains(&foreign), "{:?}", service.keys());
    assert_eq!(home.holding(part(&foreign)), ["credentials.json"]);
}

/// Before a session has a provider the list opens over a pasted key. Its first row is no
/// choice until somebody has seen it.
#[test]
fn an_enter_by_habit_gives_a_key_to_no_first_row() {
    let home = Home::new("");
    let mut terminal = home.start(&[]);
    terminal.see("connect a model to start");
    let key = format!("sk-{}", "k3Vx9Qm2Tz7Lp4Wb".repeat(2));
    terminal.press(&key);
    terminal.see("choose whose it is");
    enter(&mut terminal);
    std::thread::sleep(Duration::from_millis(600));
    let screen = terminal.screen();
    assert!(screen.contains("choose whose it is"), "{screen}");
    assert!(!screen.contains("cannot reach"), "{screen}");
}

/// A question can open under the hands of somebody who writes.
#[test]
fn a_letter_in_a_word_is_no_yes() {
    let service = Service::serving("", "house-model");
    let home = Home::new("");
    let url = service.url();
    let exported = [("CORP_KEY", "corp-fixture-key")];
    let args = ["connect", "corp", "--url", &url, "--key-env", "CORP_KEY"];
    let connected = home.run(&args, &exported);
    assert!(connected.status.success(), "{connected:?}");
    let before = home.config();

    let mut terminal = home.start(&exported);
    terminal.see("/ commands");
    terminal.submit("/connect");
    terminal.see("> corp");
    enter(&mut terminal);
    terminal.see("> choose another model");
    terminal.press("\x1b[B\x1b[B");
    terminal.see("> remove it");
    enter(&mut terminal);
    terminal.see("y then enter remove it   n keep it");
    // Letter by letter, as somebody types who did not see it open.
    std::thread::sleep(Duration::from_millis(1_000));
    for letter in ["t", "r", "y", " ", "m", "y"] {
        terminal.press(letter);
        std::thread::sleep(Duration::from_millis(60));
    }
    terminal.see("> try my");
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(home.config(), before);
    // Alone it only says that Enter is missing, and Enter alone means nothing.
    std::thread::sleep(Duration::from_millis(1_000));
    terminal.press("\r");
    terminal.see("y then enter remove it");
    terminal.press("y");
    terminal.see(
        "
enter remove it   n keep it",
    );
    assert_eq!(home.config(), before);
    terminal.press("n");
    let screen = terminal.until("no question", |screen| !screen.contains("remove corp?"));
    // What was typed is still there.
    assert!(screen.contains("> try my"), "{screen}");
    assert_eq!(home.config(), before);
}

/// Everybody who connected one server has it under the name of its protocol.
#[test]
fn another_key_for_a_server_does_not_ask_where_it_is() {
    let service = Service::serving("", "house-model");
    let home = Home::new("");
    let url = service.url();
    let first = home.typed(
        &["connect", "chat_completions", "--url", &url],
        "first-fixture-key\n",
        &[],
    );
    assert!(first.status.success(), "{first:?}");
    let mut terminal = home.start(&[]);
    terminal.see("/ commands");
    choose(&mut terminal, &[(0, "> choose another model")]);
    terminal.press("\x1b[B");
    terminal.see("> give it another key");
    enter(&mut terminal);
    let screen = terminal.see("API key for your own server, in place of the one saved here");
    assert!(!screen.contains("address of the server"), "{screen}");
    terminal.press("second-fixture-key");
    terminal.see("(hidden, 18 characters)");
    enter(&mut terminal);
    terminal.see("connected your own server; this session uses house-model");
    assert_eq!(service.keys().last().expect("asked"), "second-fixture-key");
    assert!(home.config().contains(&url), "{}", home.config());
    assert_eq!(home.holding("first-fixture-key"), Vec::<String>::new());
}

/// A key can be typed wherever something else is asked for. It is drawn nowhere, and no
/// error repeats it.
#[test]
fn a_key_typed_for_something_else_is_not_shown() {
    let service = Service::taking("good-fixture-key");
    let home = Home::on(&service);
    let mut terminal = home.start(&[("GROQ_API_KEY", "good-fixture-key")]);
    terminal.see("/ commands");
    // Behind the name of a provider it needs no shape.
    let plain = "VdD53X83k3Vx9Qm2Tz7Lp4Wb8Rn5";
    terminal.press(&format!("/connect mistral {plain}"));
    let screen = terminal.see("> /connect mistral (hidden, 28 characters)");
    assert!(!screen.contains(plain), "{screen}");
    enter(&mut terminal);
    let screen = terminal.see("enter connect mistral");
    assert!(!screen.contains(plain), "{screen}");
    terminal.press("\x1b");
    terminal.until("no offer", |screen| !screen.contains("esc forget it"));

    // Behind a command and as a note.
    let key = key_like("sk-ant-api03-");
    for line in [format!("/plan {key}"), format!("# {key}")] {
        terminal.press(&line);
        let screen = terminal.see("enter connect anthropic");
        assert!(!screen.contains(part(&key)), "{screen}");
        terminal.press("\x1b");
        terminal.until("no offer", |screen| !screen.contains("esc forget it"));
    }

    // In the list of models, where it would be sent as the name of one.
    terminal.submit("/model");
    terminal.see("tab only here");
    terminal.press(&key);
    let screen = terminal.see("that looks like an API key, not the id of a model");
    assert!(!screen.contains(part(&key)), "{screen}");
    for _ in 0..3 {
        enter(&mut terminal);
    }
    terminal.press("\x1b");
    terminal.see("/ commands");
    terminal.submit("/quit");
    assert_eq!(terminal.ended(), Some(0));
    for secret in [plain, part(&key)] {
        assert_eq!(home.holding(secret), Vec::<String>::new());
        assert!(
            !service
                .server
                .asked()
                .iter()
                .any(|one| one.body.contains(secret))
        );
    }
}

/// The same in a shell, where what is said can be in a log.
#[test]
fn a_key_given_to_a_command_is_not_repeated() {
    let home = Home::new("");
    let key = key_like("sk-ant-api03-");
    let plain = "VdD53X83k3Vx9Qm2Tz7Lp4Wb8Rn5";
    let before = home.config();
    let address = format!("https://house.example/v1?key={key}");
    let exported = format!("export OPENAI_API_KEY={key}");
    let unknown = "x".repeat(60);
    let said = |output: &std::process::Output| {
        assert_ne!(output.status.code(), Some(0), "{output:?}");
        [&output.stdout[..], &output.stderr[..]]
            .iter()
            .map(|text| String::from_utf8_lossy(text).into_owned())
            .collect::<String>()
    };
    for (args, why) in [
        (&["connect", &key][..], "history of your shell"),
        (&["connect", plain], "history of your shell"),
        (&["connect", &exported], "history of your shell"),
        (&["connect", &unknown], "that is not a provider"),
        (
            &["connect", "corp", "--url", &address],
            "there is an API key in that address",
        ),
        (
            &[
                "connect",
                "corp",
                "--url",
                "http://127.0.0.1:9/v1",
                "--key-env",
                &key,
            ],
            "the name of the variable",
        ),
        (
            &["connect", "anthropic", "--as", &key],
            "not the name of an account",
        ),
        (&["auth", "logout", &key], "looks like an API key"),
        (&["ask", "hi", "--model", &key], "not the id of a model"),
    ] {
        let said = said(&home.run(args, &[]));
        assert!(said.contains(why), "{said}");
        for secret in [part(&key), plain, unknown.as_str()] {
            assert!(!said.contains(secret), "{said}");
        }
    }
    let lines = format!("{exported}\nmy key is {key}\n{plain}\n");
    let said = said(&home.typed(&["connect"], &lines, &[]));
    assert_eq!(said.matches("looks like an API key").count(), 3, "{said}");
    assert!(
        !said.contains(part(&key)) && !said.contains(plain),
        "{said}"
    );
    assert_eq!(home.config(), before);
}

/// Two windows on one provider: what one of them was given is there for the other.
#[test]
fn a_key_another_session_was_given_is_used_before_one_is_asked_for() {
    let service = Service::taking("new-fixture-key");
    let home = Home::on(&service);
    let stored = |key: &str| {
        let folder = home.0.path().join("state");
        let paths = rune_core::paths::Paths::resolve(
            None,
            None,
            None,
            None,
            Some(folder.to_str().expect("a path")),
        );
        rune_net::auth::store(&paths, "groq", key).expect("stored");
    };
    stored("old-fixture-key");
    let mut terminal = home.start(&[]);
    terminal.see("/ commands");
    terminal.submit("fix the sum");
    terminal.see("enter gives another one and sends the message");
    stored("new-fixture-key");
    enter(&mut terminal);
    let screen = terminal.see("HOUSE-ANSWER");
    assert!(!screen.contains("API key for groq"), "{screen}");
}

/// The file of what was typed before is for the arrow up, and a file like any other.
#[test]
fn a_key_in_a_message_is_in_no_history() {
    let service = Service::serving("", "house-model");
    let home = Home::on(&service);
    let mut terminal = home.start(&[("GROQ_API_KEY", "fixture-key")]);
    terminal.see("/ commands");
    let key = key_like("sk-ant-api03-");
    terminal.press(&format!("why is {key} refused?"));
    terminal.see("refused?");
    enter(&mut terminal);
    terminal.see("HOUSE-ANSWER");
    terminal.submit("/quit");
    assert_eq!(terminal.ended(), Some(0));
    assert!(!home.holding("refused?").is_empty());
    assert_eq!(home.holding(part(&key)), Vec::<String>::new());
}

/// A server that takes the connection and says nothing is named, and so is the proxy that
/// does so. A server that was removed leaves nothing for the next one of its name.
#[test]
fn what_is_silent_is_named_and_what_is_removed_is_gone() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let place = listener.local_addr().expect("address").to_string();
    let home = Home::new("");
    let url = format!("http://{place}/v1");
    let output = home.run(&["connect", "corp", "--url", &url, "--json"], &[]);
    let said = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        said.contains(&format!("{place} did not answer in time")),
        "{said}"
    );
    assert!(!said.contains("global"), "{said}");
    drop(listener);

    let service = Service::serving("", "house-model");
    let url = service.url();
    let home = Home::new(&format!(
        "provider = \"corp\"\nbase_url = \"{url}\"\n[models]\ncorp = \"house-model\"\n\
         [providers.corp.headers]\nx-house = \"header-fixture-secret\"\n"
    ));
    let connected = home.run(&["connect", "corp", "--url", &url, "--json"], &[]);
    assert!(connected.status.success(), "{connected:?}");
    let mut terminal = home.start(&[]);
    terminal.see("/ commands");
    choose(
        &mut terminal,
        &[(0, "> choose another model"), (2, "y then enter remove it")],
    );
    terminal.answer("y");
    enter(&mut terminal);
    terminal.see("removed corp");
    assert!(
        !home.config().contains("header-fixture-secret"),
        "{}",
        home.config()
    );
}

/// Every request costs, so the Enter that sent a message does not send it again while it
/// is still down.
#[test]
fn a_held_enter_does_not_send_a_failed_message_again() {
    let server = RouteServer::start(|asked: &Asked| {
        if asked.method == "GET" {
            return Reply::json(&json!({"data": [{"id": "house-model"}]}));
        }
        Reply::error(500, &json!({"error": {"message": "house is down"}}))
    });
    let home = Home::new(&format!(
        "provider = \"groq\"\nbase_url = \"{}/v1\"\n[models]\ngroq = \"house-model\"\n\
         [limits]\nprovider_max_attempts = 1\n",
        server.address()
    ));
    let mut terminal = home.start(&[("GROQ_API_KEY", "fixture-key")]);
    terminal.see("/ commands");
    terminal.submit("hello");
    for _ in 0..60 {
        std::thread::sleep(Duration::from_millis(30));
        terminal.press("\r");
    }
    let sent = || {
        let asked = server.asked();
        asked.iter().filter(|one| one.method == "POST").count()
    };
    terminal.see("enter retries");
    assert_eq!(sent(), 1, "{}", terminal.screen());
    // One that is meant does.
    agree(&mut terminal);
    terminal.until("another request", |_| sent() == 2);
}

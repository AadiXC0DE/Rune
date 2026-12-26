//! `rune connect` through the real binary: which model a connection starts on,
//! what it does to the configuration file, and what it says when nothing
//! answers.
#![allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod support;
use support::CommandExt as _;

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Answers every request with what `reply` returns for its first line, and
/// keeps the request heads.
struct Server {
    address: std::net::SocketAddr,
    heads: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Server {
    fn start(reply: impl Fn(&str) -> (u16, String) + Send + 'static) -> Self {
        Self::by_head(move |head| reply(head.lines().next().unwrap_or_default()))
    }

    fn by_head(reply: impl Fn(&str) -> (u16, String) + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        let heads = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (kept, stopped) = (Arc::clone(&heads), Arc::clone(&stop));
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stopped.load(Ordering::SeqCst) {
                    return;
                }
                let Ok(mut stream) = stream else { continue };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                let mut head = String::new();
                let mut reader = BufReader::new(&mut stream);
                while reader.read_line(&mut head).is_ok_and(|read| read > 0)
                    && !head.ends_with("\r\n\r\n")
                {}
                let (status, body) = reply(&head);
                kept.lock().expect("heads").push(head);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} Fixture\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Self {
            address,
            heads,
            stop,
            thread: Some(thread),
        }
    }

    fn listing(body: &str) -> Self {
        let body = body.to_owned();
        Self::start(move |_| (200, body.clone()))
    }

    fn url(&self) -> String {
        format!("http://{}", self.address)
    }

    fn heads(&self) -> Vec<String> {
        self.heads.lock().expect("heads").clone()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.address);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// An address nothing listens at.
fn closed_url() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("address");
    drop(listener);
    format!("http://{address}")
}

struct Home(tempfile::TempDir);

impl Home {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("home");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
                .expect("private home");
        }
        Self(dir)
    }

    fn with_config(text: &str) -> Self {
        let home = Self::new();
        let path = home.config_path();
        rune_core::paths::write_private(camino::Utf8Path::from_path(&path).expect("utf8"), text)
            .expect("config");
        home
    }

    fn path(&self) -> &Path {
        self.0.path()
    }

    fn config_path(&self) -> std::path::PathBuf {
        self.path().join("config.toml")
    }

    fn config(&self) -> String {
        std::fs::read_to_string(self.config_path()).unwrap_or_default()
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rune"));
        command
            .isolated_env()
            .env("HOME", self.path())
            .env("RUNE_HOME", self.path().join("state"))
            .env("RUNE_CONFIG", self.config_path())
            .env("XDG_CONFIG_HOME", self.path().join("config"))
            .env("XDG_DATA_HOME", self.path().join("data"))
            // The published catalog is never downloaded by a test.
            .env("RUNE_MODELS_DEV_URL", closed_url())
            .current_dir(self.path())
            .args(args);
        command
    }

    /// `rune connect <provider> --json` with the provider reached at `url`.
    fn connect_at(&self, provider: &str, variable: &str, url: &str) -> Output {
        self.command(&["connect", provider, "--json"])
            .env("RUNE_PROVIDER", provider)
            .env("RUNE_BASE_URL", url)
            .env(variable, "fixture-key")
            .output()
            .expect("connect")
    }

    fn has_credentials(&self) -> bool {
        self.path().join("state/credentials.json").exists()
    }
}

fn report(output: &Output) -> serde_json::Value {
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).expect("one JSON report")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Two pages, with the default model on the second.
fn anthropic_pages(line: &str) -> (u16, String) {
    let body = if line.contains("after_id=claude-newest") {
        r#"{"data":[{"type":"model","id":"claude-sonnet-5-6","display_name":"Claude Sonnet 5.6"}],"has_more":false,"last_id":"claude-sonnet-5-6"}"#
    } else {
        r#"{"data":[{"type":"model","id":"claude-newest","display_name":"Claude Newest"}],"has_more":true,"last_id":"claude-newest"}"#
    };
    (200, body.to_owned())
}

#[test]
fn a_valid_anthropic_key_ends_on_a_model_and_lists_the_rest() {
    let server = Server::start(anthropic_pages);
    let home = Home::new();
    let connected = report(&home.connect_at("anthropic", "ANTHROPIC_API_KEY", &server.url()));
    assert_eq!(connected["model"], "claude-sonnet-5-6");
    assert_eq!(connected["checked"], true);
    assert!(connected.get("next_step").is_none(), "{connected}");
    assert_eq!(
        connected["note"], "the key is read from ANTHROPIC_API_KEY each time and is not saved",
        "{connected}"
    );
    assert!(!home.has_credentials(), "the exported key was copied");
    let saved: toml::Table = toml::from_str(&home.config()).expect("config");
    assert_eq!(
        saved["models"]["anthropic"].as_str(),
        Some("claude-sonnet-5-6")
    );
    for head in server.heads() {
        let head = head.to_ascii_lowercase();
        assert!(head.starts_with("get /v1/models?limit="), "{head}");
        assert!(head.contains("\r\nx-api-key: fixture-key\r\n"), "{head}");
        assert!(head.contains("\r\nanthropic-version: "), "{head}");
    }

    let models = home
        .command(&["models", "--json"])
        .env("ANTHROPIC_API_KEY", "fixture-key")
        .output()
        .expect("models");
    let listed: Vec<String> = report(&models)["models"]
        .as_array()
        .expect("models")
        .iter()
        .map(|model| model["id"].as_str().expect("id").to_owned())
        .collect();
    assert_eq!(listed, ["claude-newest", "claude-sonnet-5-6"]);
}

#[test]
fn an_account_without_the_default_gets_the_first_model_that_takes_tools() {
    // The vendor's list starts with models that do something else, which only
    // the published catalog knows.
    let server = Server::listing(
        r#"{"data":[{"id":"words-to-vectors"},{"id":"unheard-of"},{"id":"gpt-small"}]}"#,
    );
    let catalog = Server::listing(
        r#"{"openai":{"models":{
            "words-to-vectors":{"tool_call":false,"limit":{"context":8000}},
            "gpt-small":{"tool_call":true,"limit":{"context":8000}}}}}"#,
    );
    let home = Home::new();
    let output = home
        .command(&["connect", "openai", "--json"])
        .env("RUNE_PROVIDER", "openai")
        .env("RUNE_BASE_URL", server.url())
        .env("OPENAI_API_KEY", "fixture-key")
        .env("RUNE_MODELS_DEV_URL", catalog.url())
        .output()
        .expect("connect");
    let connected = report(&output);
    assert_eq!(connected["model"], "gpt-small");
    let note = connected["note"].as_str().expect("a note");
    assert!(note.contains("does not list gpt-"), "{note}");
}

#[test]
fn a_key_that_may_not_list_models_starts_on_the_default_and_says_so() {
    let server = Server::start(|_| {
        (
            403,
            r#"{"error":{"message":"this key may not list models"}}"#.to_owned(),
        )
    });
    let home = Home::new();
    let connected = report(&home.connect_at("mistral", "MISTRAL_API_KEY", &server.url()));
    assert_eq!(connected["model"], "mistral-large-latest");
    let note = connected["note"].as_str().expect("a note");
    assert!(note.contains("did not list its models"), "{note}");
    assert!(note.contains("the built-in default"), "{note}");

    // A server of the user's own has no default, so the model is asked for by
    // a command that works.
    let home = Home::new();
    let refused = home.connect_at("chat_completions", "OPENAI_API_KEY", &server.url());
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    assert!(
        stderr(&refused).contains("`rune connect chat_completions --model <id>`"),
        "{refused:?}"
    );
    assert_eq!(home.config(), "");
    let named = home
        .command(&["connect", "chat_completions", "--model", "mine", "--json"])
        .env("RUNE_PROVIDER", "chat_completions")
        .env("RUNE_BASE_URL", server.url())
        .env("OPENAI_API_KEY", "fixture-key")
        .output()
        .expect("connect");
    assert_eq!(report(&named)["model"], "mine");
}

#[test]
fn an_endpoint_that_does_not_answer_is_not_connected() {
    let before = "# mine\nprovider = 'openai' # work\n[models]\nopenai = 'gpt-x'\n";
    for json in [true, false] {
        let home = Home::with_config(before);
        let mut args = vec!["connect", "lmstudio"];
        args.extend(json.then_some("--json"));
        let output = home
            .command(&args)
            .env("RUNE_PROVIDER", "lmstudio")
            .env("RUNE_BASE_URL", closed_url())
            .stdin(Stdio::null())
            .output()
            .expect("connect");
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let said = stderr(&output);
        assert!(said.contains("did not answer"), "{said}");
        assert!(said.contains("--offline"), "{said}");
        assert!(
            !String::from_utf8_lossy(&output.stdout).contains("connected"),
            "{output:?}"
        );
        assert_eq!(home.config(), before);
    }
    let home = Home::new();
    let output = home.connect_at("anthropic", "ANTHROPIC_API_KEY", &closed_url());
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(!home.has_credentials(), "an unchecked key was stored");
}

#[test]
fn an_offline_connection_is_saved_and_not_called_connected() {
    let home = Home::new();
    let output = home
        .command(&["--offline", "connect", "anthropic"])
        .env("ANTHROPIC_API_KEY", "fixture-key")
        .output()
        .expect("connect");
    assert!(output.status.success(), "{output:?}");
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(
        said.contains("saved anthropic without checking it (offline)"),
        "{said}"
    );
    assert!(said.contains("model     claude-sonnet-5-6"), "{said}");
    assert!(home.config().contains("anthropic"), "{}", home.config());
    assert!(!home.has_credentials(), "the exported key was copied");
}

const COMMENTED: &str = "\
# My settings. Keep this line.
effort = \"high\"          # thinking is cheap

provider = \"openai\"      # the work account
base_url = \"https://api.openai.com/v1\"

# One model per provider.
[models]
openai = \"gpt-6.2-sol\"   # the team agreed on this

[[permission.rules]]     # last on purpose
decision = \"deny\"
tool = \"shell\"
pattern = \"rm *\"
";

#[test]
fn connecting_changes_only_the_lines_it_has_to() {
    let home = Home::with_config(COMMENTED);
    let output = home
        .command(&["--offline", "connect", "anthropic", "--json"])
        .env("ANTHROPIC_API_KEY", "fixture-key")
        .output()
        .expect("connect");
    assert_eq!(report(&output)["model"], "claude-sonnet-5-6");
    let expected = COMMENTED
        .replace(
            "provider = \"openai\"      # the work",
            "provider = \"anthropic\"      # the work",
        )
        .replace("https://api.openai.com/v1", "https://api.anthropic.com")
        .replace(
            "# the team agreed on this\n",
            "# the team agreed on this\nanthropic = \"claude-sonnet-5-6\"\n",
        );
    assert_eq!(home.config(), expected);

    // Connecting it again has nothing left to change.
    let again = home
        .command(&["--offline", "connect", "anthropic", "--json"])
        .env("ANTHROPIC_API_KEY", "fixture-key")
        .output()
        .expect("connect");
    assert!(again.status.success(), "{again:?}");
    assert_eq!(home.config(), expected);

    // And going back finds the model that was chosen for the first one.
    let back = home
        .command(&["--offline", "connect", "openai", "--json"])
        .env("OPENAI_API_KEY", "fixture-key")
        .output()
        .expect("connect");
    assert_eq!(report(&back)["model"], "gpt-6.2-sol");
}

#[test]
fn a_local_server_never_gets_another_providers_model() {
    let home = Home::with_config(COMMENTED);
    // Offline, so the outcome does not depend on what runs on this machine.
    let output = home
        .command(&["--offline", "connect", "ollama", "--json"])
        .output()
        .expect("connect");
    let connected = report(&output);
    assert_ne!(connected["model"], "gpt-6.2-sol");
    let saved: toml::Table = toml::from_str(&home.config()).expect("config");
    assert_eq!(saved["provider"].as_str(), Some("ollama"));
    assert_ne!(
        saved["models"].get("ollama").and_then(toml::Value::as_str),
        Some("gpt-6.2-sol")
    );
    assert_eq!(saved["models"]["openai"].as_str(), Some("gpt-6.2-sol"));
    for comment in COMMENTED
        .lines()
        .filter_map(|line| line.find('#').and_then(|at| line.get(at..)))
    {
        assert!(home.config().contains(comment), "{comment} was dropped");
    }
}

#[test]
fn a_model_entry_that_already_names_the_model_keeps_its_details() {
    let config = "provider = \"xai\"\n\n[models.xai]\nid = \"grok-4.7\"\ncontext_window = 256000 # measured\n";
    let home = Home::with_config(config);
    let output = home
        .command(&["--offline", "connect", "xai", "--json"])
        .env("XAI_API_KEY", "fixture-key")
        .output()
        .expect("connect");
    assert_eq!(report(&output)["model"], "grok-4.7");
    assert_eq!(
        home.config(),
        config.replace("\"xai\"\n", "\"xai\"\nbase_url = \"https://api.x.ai/v1\"\n")
    );
}

#[test]
fn a_key_variable_set_for_one_provider_is_not_used_for_the_next() {
    let config = "provider = \"openai\"\napi_key_env = \"WORK_KEY\"\n";
    let home = Home::with_config(config);
    let refused = home
        .command(&["--offline", "connect", "anthropic", "--json"])
        .env("WORK_KEY", "openai-secret")
        .output()
        .expect("connect");
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    assert!(stderr(&refused).contains("no API key found"), "{refused:?}");
    assert_eq!(home.config(), config);

    let connected = home
        .command(&["--offline", "connect", "anthropic", "--json"])
        .env("WORK_KEY", "openai-secret")
        .env("ANTHROPIC_API_KEY", "anthropic-secret")
        .output()
        .expect("connect");
    assert!(connected.status.success(), "{connected:?}");
    assert!(!home.config().contains("api_key_env"), "{}", home.config());
    let said = report(&connected)["note"].to_string();
    assert!(said.contains("ANTHROPIC_API_KEY"), "{said}");
}

#[test]
fn an_unknown_name_is_corrected_instead_of_asked_for_an_endpoint() {
    for (name, hint) in [
        ("antropic", "did you mean `anthropic`?"),
        ("nosuch", "`rune connect chat_completions`"),
    ] {
        let home = Home::new();
        let output = home
            .command(&["connect", name])
            .stdin(Stdio::null())
            .output()
            .expect("connect");
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let said = stderr(&output);
        assert!(
            said.contains(&format!("`{name}` is not a provider this build knows")),
            "{said}"
        );
        assert!(said.contains(hint), "{said}");
        assert!(output.stdout.is_empty(), "{output:?}");
        assert_eq!(home.config(), "");
    }
    // A provider the user named themselves, with its address, still connects.
    let server = Server::listing(r#"{"data":[{"id":"house-model"}]}"#);
    let home = Home::with_config(&format!(
        "provider = \"my-gateway\"\nbase_url = \"{}/v1\"\napi_key_env = \"GATEWAY_KEY\"\n",
        server.url()
    ));
    let output = home
        .command(&["connect", "my-gateway", "--json"])
        .env("GATEWAY_KEY", "fixture-key")
        .output()
        .expect("connect");
    assert_eq!(report(&output)["model"], "house-model");
}

#[test]
fn an_exported_key_is_offered_first_and_nothing_is_sent_before_the_choice() {
    // Every request to a vendor would go through this proxy.
    let proxy = Server::start(|_| (403, String::new()));
    let home = Home::new();
    let mut child = home
        .command(&["connect"])
        .env("DEEPSEEK_API_KEY", "fixture-key")
        .env("XAI_API_KEY", "other-key")
        .env("HTTPS_PROXY", proxy.url())
        .env("https_proxy", proxy.url())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("connect");
    let mut stdout = child.stdout.take().expect("stdout");
    let mut said = Vec::new();
    let mut byte = [0_u8; 1];
    while !said.ends_with(b"\nprovider: ") {
        assert_eq!(
            stdout.read(&mut byte).expect("output"),
            1,
            "{}",
            String::from_utf8_lossy(&said)
        );
        said.push(byte[0]);
    }
    let said = String::from_utf8_lossy(&said).into_owned();
    let at = |text: &str| {
        said.find(text)
            .unwrap_or_else(|| panic!("no {text}: {said}"))
    };
    assert!(at("deepseek: DEEPSEEK_API_KEY is set") < at("xai: XAI_API_KEY is set"));
    assert!(at("Press Enter for deepseek.") < at("  1. anthropic"));
    assert_eq!(proxy.heads(), Vec::<String>::new());

    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(b"\n")
        .expect("enter");
    let output = child.wait_with_output().expect("connect");
    let heads = proxy.heads();
    assert!(
        heads
            .first()
            .is_some_and(|head| head.starts_with("CONNECT api.deepseek.com:443 ")),
        "{heads:?}"
    );
    // The proxy let nothing through, so there is no connection to report.
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(stderr(&output).contains("did not answer"), "{output:?}");
    assert_eq!(home.config(), "");
}

#[test]
fn enter_alone_connects_the_first_exported_key() {
    let connect = |input: &'static [u8]| {
        let home = Home::new();
        let mut child = home
            .command(&["--offline", "connect"])
            .env("DEEPSEEK_API_KEY", "fixture-key")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("connect");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(input)
            .expect("answer");
        (child.wait_with_output().expect("connect"), home)
    };
    let (output, home) = connect(b"\n");
    assert!(output.status.success(), "{output:?}");
    let saved: toml::Table = toml::from_str(&home.config()).expect("config");
    assert_eq!(saved["provider"].as_str(), Some("deepseek"));
    assert_eq!(saved["models"]["deepseek"].as_str(), Some("deepseek-flash"));

    // The end of the input is not an answer.
    let (output, home) = connect(b"");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        stderr(&output).contains("no provider was chosen"),
        "{output:?}"
    );
    assert_eq!(home.config(), "");
}

const HOME_SERVER: &str = "http://192.168.77.20:11434/v1";

#[test]
fn a_server_on_the_users_network_needs_their_agreement_to_plain_http() {
    let home = Home::with_config("theme = \"dark\"\n");
    let connect = |url: &str, more: &[&str]| {
        // Offline, so nobody's network is reached for the test.
        let args = ["--offline", "connect", "ollama", "--json", "--url", url];
        home.command(&[&args, more].concat())
            .output()
            .expect("connect")
    };

    let refused = connect(HOME_SERVER, &[]);
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    assert!(stderr(&refused).contains("unencrypted"), "{refused:?}");
    assert!(stderr(&refused).contains("--plain-http"), "{refused:?}");
    assert_eq!(home.config(), "theme = \"dark\"\n", "nothing was saved");

    let agreed = connect(HOME_SERVER, &["--plain-http"]);
    assert_eq!(report(&agreed)["base_url"], HOME_SERVER);
    assert!(
        stderr(&agreed).contains("your key, your code"),
        "the warning is shown even so: {agreed:?}"
    );
    let saved: toml::Table = toml::from_str(&home.config()).expect("config");
    assert_eq!(
        saved["providers"]["ollama"]["plain_http"].as_str(),
        Some("192.168.77.20")
    );

    // The agreement is for that address, whatever the configuration says next.
    let moved = home
        .command(&["models"])
        .env("RUNE_BASE_URL", "http://192.168.77.21:11434/v1")
        .output()
        .expect("models");
    assert_eq!(moved.status.code(), Some(1), "{moved:?}");
    assert!(stderr(&moved).contains("unencrypted"), "{moved:?}");

    // And it ends with the connection.
    let back = connect("http://127.0.0.1:11434/v1", &[]);
    assert!(back.status.success(), "{back:?}");
    assert!(!home.config().contains("plain_http"), "{}", home.config());
}

#[test]
fn no_agreement_opens_plain_http_to_the_internet() {
    let home = Home::new();
    for url in ["http://models.example.com/v1", "http://203.0.113.5/v1"] {
        let refused = home
            .command(&[
                "--offline",
                "connect",
                "ollama",
                "--json",
                "--url",
                url,
                "--plain-http",
            ])
            .output()
            .expect("connect");
        assert_eq!(refused.status.code(), Some(1), "{url}: {refused:?}");
        assert!(
            stderr(&refused).contains("http:// is only accepted for this machine"),
            "{url}: {refused:?}"
        );
    }
    assert!(!home.config_path().exists());
}

#[test]
fn a_project_cannot_agree_for_the_user() {
    let home = Home::with_config(&format!(
        "provider = \"ollama\"\nanonymous = true\nbase_url = \"{HOME_SERVER}\"\n[models]\nollama = \"m\"\n"
    ));
    std::fs::write(
        home.path().join(".rune.toml"),
        "[providers.ollama]\nplain_http = \"192.168.77.20\"\n",
    )
    .expect("project file");
    let refused = home
        .command(&["ask", "hello"])
        .current_dir(home.path())
        .output()
        .expect("ask");
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    assert!(stderr(&refused).contains("unencrypted"), "{refused:?}");
}

#[test]
fn a_person_is_asked_before_plain_http_is_used() {
    use std::io::Write as _;
    for (answer, accepted) in [("n\n", false), ("\n", false), ("y\n", true)] {
        let home = Home::new();
        let mut child = home
            .command(&["--offline", "connect", "ollama", "--url", HOME_SERVER])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("connect");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(answer.as_bytes())
            .expect("answer");
        let output = child.wait_with_output().expect("connect");
        let shown = String::from_utf8_lossy(&output.stdout);
        assert!(shown.contains("not encrypted"), "{answer:?}: {output:?}");
        assert_eq!(output.status.success(), accepted, "{answer:?}: {output:?}");
        assert_eq!(home.config_path().exists(), accepted, "{answer:?}");
    }
}

impl Server {
    /// Lists its models to `good` and refuses every other key.
    fn for_key(good: &'static str, status: u16, refusal: &'static str) -> Self {
        Self::by_head(move |head| {
            if head.contains(&format!("Bearer {good}")) {
                (200, r#"{"data":[{"id":"house-model"}]}"#.to_owned())
            } else {
                (status, refusal.to_owned())
            }
        })
    }

    /// The keys it was sent, in order.
    fn keys(&self) -> Vec<String> {
        self.heads()
            .iter()
            .flat_map(|head| head.lines())
            .filter(|line| {
                line.to_ascii_lowercase()
                    .starts_with("authorization: bearer ")
            })
            .map(|line| line[22..].to_owned())
            .collect()
    }
}

/// What a vendor says to a wrong key.
const WRONG_KEY: &str =
    r#"{"error":{"message":"Incorrect API key provided.","code":"invalid_api_key"}}"#;

/// Runs `rune connect` with `input` as everything a script typed.
fn connect_with(home: &Home, args: &[&str], environment: &[(&str, &str)], input: &str) -> Output {
    let mut child = home
        .command(&[&["connect"], args].concat())
        .envs(environment.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("connect");
    // It may end before it has read everything.
    let _ = child
        .stdin
        .take()
        .expect("stdin")
        .write_all(input.as_bytes());
    child.wait_with_output().expect("connect")
}

#[test]
fn a_refused_key_is_an_error_and_nothing_is_saved() {
    // Some vendors refuse a key with 403 and say so.
    for status in [401, 403] {
        let server = Server::for_key("good-key", status, WRONG_KEY);
        let url = format!("{}/v1", server.url());
        for (name, json, key, input, hint) in [
            // One that has a default model, and one that has not.
            ("openai", true, "bad-key", "", "correct OPENAI_API_KEY"),
            (
                "openai",
                false,
                "bad-key",
                "",
                "`rune connect openai --url ",
            ),
            (
                "chat_completions",
                false,
                "bad-key",
                "",
                "`rune connect chat_completions --url ",
            ),
            // The line after the refused key is not the id of a model.
            (
                "chat_completions",
                false,
                "",
                "bad-key
good-key
",
                "in a terminal and paste a key that works",
            ),
        ] {
            let home = Home::new();
            let mut all = vec![name];
            all.extend(json.then_some("--json"));
            let variables = [
                ("RUNE_PROVIDER", name),
                ("RUNE_BASE_URL", url.as_str()),
                ("OPENAI_API_KEY", key),
            ];
            let refused = connect_with(&home, &all, &variables, input);
            assert_eq!(
                refused.status.code(),
                Some(1),
                "{status} {all:?}: {refused:?}"
            );
            let said = stderr(&refused);
            assert!(said.contains(&format!("{name} refused the key")), "{said}");
            assert!(said.contains("nothing was saved"), "{said}");
            assert!(said.contains(hint), "{hint}: {said}");
            assert!(!said.contains("bad-key"), "{said}");
            assert!(
                !String::from_utf8_lossy(&refused.stdout).contains("connected"),
                "{refused:?}"
            );
            assert_eq!(home.config(), "", "{all:?}");
            assert!(!home.has_credentials(), "{all:?}");
        }
        assert!(
            server.keys().iter().all(|key| key == "bad-key"),
            "{:?}",
            server.keys()
        );
    }
}

#[test]
fn the_openai_key_goes_to_another_host_only_after_a_yes() {
    let server = Server::for_key("openai-key", 401, WRONG_KEY);
    let url = format!("{}/v1", server.url());
    let host = server.address.to_string();
    let exported = [("OPENAI_API_KEY", "openai-key")];
    let typed = ["chat_completions", "--url", &url];

    // Nobody to ask: the error names what to run, and that works.
    let home = Home::new();
    for output in [
        connect_with(&home, &[&typed[..], &["--json"]].concat(), &exported, ""),
        connect_with(&home, &typed, &exported, ""),
    ] {
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let said = stderr(&output);
        assert!(
            said.contains(&format!("may not be meant for {host}")),
            "{said}"
        );
        assert!(
            said.contains(&format!(
                "`rune connect chat_completions --url {url} --key-env OPENAI_API_KEY`"
            )),
            "{said}"
        );
        assert_eq!(home.config(), "");
    }
    assert_eq!(server.keys(), Vec::<String>::new());
    let named = connect_with(
        &home,
        &[&typed[..], &["--key-env", "OPENAI_API_KEY", "--json"]].concat(),
        &exported,
        "",
    );
    assert_eq!(report(&named)["model"], "house-model");
    assert!(
        home.config().contains("api_key_env = \"OPENAI_API_KEY\""),
        "{}",
        home.config()
    );
    assert_eq!(server.keys(), ["openai-key"]);

    // A yes is remembered for the host, whatever is connected in between.
    let home = Home::new();
    let agreed = connect_with(&home, &typed, &exported, "y\n");
    assert!(agreed.status.success(), "{agreed:?}");
    let asked = format!("send the key in OPENAI_API_KEY to {host}?");
    assert!(
        String::from_utf8_lossy(&agreed.stdout).contains(&asked),
        "{agreed:?}"
    );
    let other = connect_with(
        &home,
        &["ollama", "--json"],
        &[("RUNE_OFFLINE", "true")],
        "",
    );
    assert!(other.status.success(), "{other:?}");
    let again = connect_with(&home, &[&typed[..], &["--json"]].concat(), &exported, "");
    assert_eq!(report(&again)["model"], "house-model");
}

#[test]
fn a_no_keeps_the_openai_key_from_the_host_for_good() {
    let server = Server::for_key("its-own-key", 401, WRONG_KEY);
    let url = format!("{}/v1", server.url());
    let exported = [("OPENAI_API_KEY", "openai-key")];
    let home = Home::new();
    let typed = ["chat_completions", "--url", &url];
    let connected = connect_with(&home, &typed, &exported, "\nits-own-key\n");
    assert!(connected.status.success(), "{connected:?}");
    assert!(
        String::from_utf8_lossy(&connected.stdout)
            .contains("chat_completions uses this key from now on, not OPENAI_API_KEY"),
        "{connected:?}"
    );
    let models = |home: &Home| {
        home.command(&["models", "--json"])
            .envs(exported)
            .output()
            .expect("models")
    };
    assert_eq!(report(&models(&home))["models"][0]["id"], "house-model");

    // The same when the variable was not there yet as the key was given.
    let home = Home::new();
    let connected = connect_with(&home, &typed, &[], "its-own-key\n");
    assert!(connected.status.success(), "{connected:?}");
    assert!(
        !String::from_utf8_lossy(&connected.stdout).contains("OPENAI_API_KEY"),
        "{connected:?}"
    );
    assert_eq!(report(&models(&home))["models"][0]["id"], "house-model");
    assert!(
        server.keys().iter().all(|key| key == "its-own-key"),
        "{:?}",
        server.keys()
    );
}

#[test]
fn a_configured_gateway_gets_the_openai_key_without_a_question() {
    let server = Server::for_key("openai-key", 401, WRONG_KEY);
    for more in ["", "api_key_env = \"OPENAI_API_KEY\"\n"] {
        let home = Home::with_config(&format!(
            "provider = \"chat_completions\"\nbase_url = \"{}/v1\"\n{more}",
            server.url()
        ));
        let before = server.keys().len();
        for args in [
            &["models", "--json"][..],
            &["connect", "chat_completions", "--json"],
            &["models", "--json"],
        ] {
            let output = home
                .command(args)
                .env("OPENAI_API_KEY", "openai-key")
                .output()
                .expect("run");
            assert!(output.status.success(), "{more} {args:?}: {output:?}");
        }
        assert_eq!(server.keys()[before..], ["openai-key"; 3], "{more}");
    }
}

#[test]
fn a_named_key_variable_has_to_be_set() {
    let home = Home::new();
    let output = connect_with(
        &home,
        &["groq", "--key-env", "RUNE_TEST_NOT_SET", "--json"],
        &[("GROQ_API_KEY", "another-key")],
        "",
    );
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        stderr(&output).contains("RUNE_TEST_NOT_SET is not set"),
        "{output:?}"
    );
    assert_eq!(home.config(), "");
}

#[test]
fn an_address_on_this_machine_needs_no_scheme() {
    let server = Server::for_key("its-own-key", 401, WRONG_KEY);
    let home = Home::new();
    let output = connect_with(
        &home,
        &["chat_completions"],
        &[],
        &format!("localhost:{}\nits-own-key\n", server.address.port()),
    );
    assert!(output.status.success(), "{output:?}");
    assert!(
        home.config().contains(&format!(
            "\"http://localhost:{}/v1\"",
            server.address.port()
        )),
        "{}",
        home.config()
    );
}

#[test]
fn a_key_given_where_a_provider_is_asked_for_is_not_repeated() {
    let home = Home::new();
    // Built here, so that nothing of a key's shape stands in this file.
    let key = format!("sk-{}", "k3Vx9Qm2Tz7Lp4Wb8Rn5".repeat(2));
    let output = connect_with(&home, &[], &[], &format!("{key}\n"));
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let shown = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        stderr(&output)
    );
    assert!(shown.contains("That looks like an API key"), "{shown}");
    assert!(!shown.contains(&key), "{shown}");
}

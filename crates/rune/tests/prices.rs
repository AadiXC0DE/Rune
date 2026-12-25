//! What a run says it cost: on a fresh home, before and after the published
//! price list arrives, and the same amount wherever it is shown.
#![allow(clippy::expect_used, clippy::panic)]

mod support;
use support::CommandExt as _;

use std::io::{BufRead as _, BufReader, Write as _};
use std::net::TcpListener;
use std::process::{Child, ChildStdin, Command, Output, Stdio};

use rune_net::models_dev::{Prices, built_in, dollars};
use rune_net::stream::Usage;
use rune_testkit::scripted::{ScriptedProvider, Turn};
use serde_json::{Value, json};

/// A preset that speaks the scripted provider's dialect.
const PROVIDER: &str = "mistral";

/// A model of that provider the table in the binary does not have.
const UNLISTED: &str = "scripted-new-model";

/// A list that prices it at a dollar per million tokens in and two out.
const LIST: &str = r#"{"mistral":{"models":{"scripted-new-model":{"limit":{"context":64000,"output":4000},"cost":{"input":1,"output":2}}}}}"#;

/// Serves the price list, or closes every connection when there is none.
fn price_list(body: Option<&'static str>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("address");
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let (Ok(mut stream), Some(body)) = (stream, body) else {
                continue;
            };
            let mut line = String::new();
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            while reader.read_line(&mut line).is_ok_and(|read| read > 2) {
                line.clear();
            }
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    format!("http://{address}/api.json")
}

struct Home {
    dir: tempfile::TempDir,
    provider: ScriptedProvider,
    list: String,
    model: String,
}

impl Home {
    fn new(model: &str, list: Option<&'static str>, turns: Vec<Turn>) -> Self {
        let dir = tempfile::tempdir().expect("home");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
                .expect("private home");
        }
        Self {
            dir,
            provider: ScriptedProvider::start(turns),
            list: price_list(list),
            model: model.to_owned(),
        }
    }

    /// The model the preset starts on, whose price the binary carries.
    fn with_default_model(turns: Vec<Turn>) -> (Self, Prices) {
        let model = rune_net::providers::lookup(PROVIDER)
            .and_then(|provider| provider.default_model)
            .expect("default model");
        let prices = built_in(PROVIDER)
            .and_then(|table| table.get(model))
            .and_then(|limits| limits.prices)
            .expect("built-in price");
        (Self::new(model, None, turns), prices)
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.dir.path().join(name);
        let path = camino::Utf8Path::from_path(&path).expect("utf8");
        rune_core::paths::create_dir_private(path.parent().expect("parent")).expect("directory");
        rune_core::paths::write_private(path, text).expect("written");
    }

    fn command(&self, args: &[&str]) -> Command {
        let root = self.dir.path();
        let mut command = Command::new(env!("CARGO_BIN_EXE_rune"));
        command
            .isolated_env()
            .env("HOME", root)
            .env("RUNE_HOME", root.join("state"))
            .env("RUNE_CONFIG", root.join("config.toml"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("RUNE_PROVIDER", PROVIDER)
            .env("RUNE_BASE_URL", self.provider.base_url())
            .env("RUNE_MODEL", &self.model)
            .env("RUNE_API_KEY_ENV", "RUNE_FIXTURE_KEY")
            .env("RUNE_FIXTURE_KEY", "fixture-key")
            .env("RUNE_MODELS_DEV_URL", &self.list)
            .current_dir(root)
            .args(args);
        command
    }

    fn ask(&self, flags: &[&str]) -> (Output, Value) {
        let args = [&["ask", "--json", "--no-save"], flags, &["Say done."]].concat();
        let output = self.command(&args).output().expect("ask");
        let result = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|err| panic!("{err}: {output:?}"));
        (output, result)
    }

    /// `rune usage --json` for the last day.
    fn usage(&self) -> Value {
        let output = self.command(&["usage", "--json"]).output().expect("usage");
        serde_json::from_slice(&output.stdout).unwrap_or_else(|err| panic!("{err}: {output:?}"))
    }
}

/// What the reported tokens of a run cost at these prices.
fn cost(usage: &Value, prices: Prices) -> String {
    let count = |name: &str| usage[name].as_u64();
    let usage = Usage {
        input_tokens: count("input_tokens"),
        output_tokens: count("output_tokens"),
        cache_read_tokens: count("cache_read_tokens"),
        ..Usage::default()
    };
    dollars(prices.cost(&usage).expect("counted"))
}

#[test]
fn a_spending_limit_works_on_a_fresh_home_without_a_network() {
    let (home, prices) = Home::with_default_model(vec![Turn::text("Done.")]);
    let (output, result) = home.ask(&["--max-cost", "1"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(result["cost_usd"], cost(&result["usage"], prices));
    assert!(result.get("unpriced_requests").is_none(), "{result}");
}

#[test]
fn a_spending_limit_downloads_the_list_before_it_gives_up() {
    let home = Home::new(UNLISTED, Some(LIST), vec![Turn::text("Done.")]);
    let (output, result) = home.ask(&["--max-cost", "1"]);
    assert!(output.status.success(), "{output:?}");
    assert!(result["cost_usd"].is_string(), "{result}");

    let unreachable = Home::new(UNLISTED, None, vec![Turn::text("Done.")]);
    let (output, _) = unreachable.ask(&["--max-cost", "1"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(unreachable.provider.request_count(), 0);
}

#[test]
fn a_run_nobody_can_price_says_so_instead_of_naming_an_amount() {
    let home = Home::new(UNLISTED, None, vec![Turn::text("Done.")]);
    let (output, result) = home.ask(&[]);
    assert!(output.status.success(), "{output:?}");
    assert!(result.get("cost_usd").is_none(), "{result}");
    assert_eq!(result["unpriced_requests"], 1);
}

#[test]
fn a_declared_price_wins_over_every_list() {
    let (home, _) = Home::with_default_model(vec![Turn::text("Done.")]);
    home.write(
        "config.toml",
        &format!(
            "[models.{PROVIDER}]\nid = \"{}\"\nprices = {{ input = 9000000, output = 9000000 }}\n",
            home.model
        ),
    );
    let (_, result) = home.ask(&[]);
    let declared = Prices {
        input: 9_000_000,
        output: 9_000_000,
        ..Prices::default()
    };
    assert_eq!(result["cost_usd"], cost(&result["usage"], declared));
}

/// A session driven through its line interface.
struct Session {
    child: Child,
    input: ChildStdin,
    output: BufReader<std::process::ChildStdout>,
}

impl Session {
    fn start(home: &Home) -> Self {
        let mut child = home
            .command(&["--accessible"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("session");
        Self {
            input: child.stdin.take().expect("stdin"),
            output: BufReader::new(child.stdout.take().expect("stdout")),
            child,
        }
    }

    /// Sends a line and returns what the session printed for it, on one line of
    /// which `wanted` must stand.
    fn say(&mut self, line: &str, wanted: &str) -> String {
        // The answer to this second command marks where the first one's ends.
        writeln!(
            self.input,
            "{line}
/budget"
        )
        .expect("line");
        let mut seen = Vec::new();
        loop {
            let mut next = String::new();
            let read = self.output.read_line(&mut next).expect("output");
            assert!(read > 0, "the session ended: {seen:?}");
            if next.contains("no spend limit") {
                break;
            }
            seen.push(next);
        }
        seen.iter()
            .find(|line| line.contains(wanted))
            .cloned()
            .unwrap_or_else(|| panic!("no `{wanted}` in {seen:?}"))
    }
}

/// An amount as a person is shown it.
fn shown_as(dollars: &str) -> String {
    let dollars: f64 = dollars.parse().expect("an amount");
    rune_net::cost::short_dollars((dollars * 1_000_000.0).round() as u64)
}

#[test]
fn earlier_requests_are_priced_once_the_list_arrives() {
    let home = Home::new(UNLISTED, None, vec![Turn::text("First answer.")]);
    let mut session = Session::start(&home);
    session.say("hello", "First answer.");
    session.say("/cost", "cost unknown this session (1 turn, 1 request");
    assert!(home.usage().get("total_cost").is_none());
    assert_eq!(home.usage()["unpriced_requests"], 1);

    home.write("state/models-dev.json", LIST);
    let shown = session.say("/cost", "spent $");
    let usage = home.usage();
    let total = usage["total_cost"].as_str().expect("priced");
    assert!(usage.get("unpriced_requests").is_none(), "{usage}");
    assert!(
        shown.contains(&format!("spent {} this session", shown_as(total))),
        "{shown} against {usage}"
    );
    let listed = Prices {
        input: 1_000_000,
        output: 2_000_000,
        ..Prices::default()
    };
    assert_eq!(total, cost(&usage["tokens"], listed));

    writeln!(session.input, "/exit").expect("exit");
    assert!(session.child.wait().expect("ended").success());
}

#[test]
fn an_editor_session_reports_the_cost_and_window_of_a_default_model() {
    let (home, prices) = Home::with_default_model(vec![Turn::text("Done.")]);
    let mut child = home
        .command(&["acp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("acp");
    let mut input = child.stdin.take().expect("stdin");
    let mut output = BufReader::new(child.stdout.take().expect("stdout"));
    let mut call = |id: u64, method: &str, params: Value| {
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(input, "{request}").expect("request");
        let mut updates = Vec::new();
        loop {
            let mut line = String::new();
            assert!(output.read_line(&mut line).expect("frame") > 0, "ended");
            let frame: Value = serde_json::from_str(&line).expect("JSON");
            if frame["id"] == id {
                return (frame["result"].clone(), updates);
            }
            updates.push(frame["params"]["update"].clone());
        }
    };
    call(1, "initialize", json!({"protocolVersion": 1}));
    let (created, _) = call(
        2,
        "session/new",
        json!({"cwd": home.dir.path(), "mcpServers": []}),
    );
    let session = created["sessionId"].clone();
    let (_, updates) = call(
        3,
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": "Say done."}]}),
    );
    let update = updates
        .iter()
        .find(|update| update["sessionUpdate"] == "usage_update")
        .unwrap_or_else(|| panic!("no usage update: {updates:?}"));
    let window = built_in(PROVIDER)
        .and_then(|table| table.get(&home.model))
        .and_then(|limits| limits.context);
    assert_eq!(update["size"].as_u64(), window);
    assert_eq!(update["cost"]["currency"], "USD");

    let (state, _) = call(4, "_rune/session/state", json!({"sessionId": session}));
    let shown = state["usage"]["costUsd"].as_str().expect("cost");
    assert_eq!(
        update["cost"]["amount"].as_f64(),
        shown.parse::<f64>().ok(),
        "{update} against {state}"
    );
    assert!(prices.input > 0 && shown != "0.000000", "{state}");
    drop(input);
    let _ = child.wait();
}

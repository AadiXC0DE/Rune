//! What `web_search` tells the model when it is refused, finds nothing, or is
//! given a key, and when it is offered at all.

#![allow(clippy::expect_used, clippy::panic)]

mod support;
use support::CommandExt as _;

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use rune_testkit::scripted::{ScriptedProvider, Turn};
use serde_json::{Value, json};

/// What the search page sends instead of results: a challenge, with a status
/// that is a success. Cut down from a page it sent.
const CHALLENGE: &str = r#"<html><body><div class="anomaly-modal__title">Unfortunately, bots use DuckDuckGo too.</div>
<div class="anomaly-modal__description">Please complete the following challenge to confirm this search was made by a human.</div></body></html>"#;

/// One request a search service received.
#[derive(Clone, Debug)]
struct Asked {
    line: String,
    headers: String,
    body: String,
}

/// A stand-in for every search service: gives each request the same answer.
struct FakeSearch {
    address: String,
    asked: Arc<Mutex<Vec<Asked>>>,
}

impl FakeSearch {
    fn start(status: &str, body: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = format!("http://{}", listener.local_addr().expect("address"));
        let asked = Arc::new(Mutex::new(Vec::new()));
        let (seen, status, body) = (Arc::clone(&asked), status.to_owned(), body.to_owned());
        // Ends with the test process; it holds nothing that needs closing.
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let request = read_request(&stream);
                seen.lock().expect("lock").push(request);
                let _ = write!(
                    &stream,
                    "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Self { address, asked }
    }

    fn asked(&self) -> Vec<Asked> {
        self.asked.lock().expect("lock").clone()
    }
}

fn read_request(stream: &TcpStream) -> Asked {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).expect("request line");
    let mut headers = String::new();
    let mut length = 0;
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).expect("header");
        if header.trim().is_empty() {
            break;
        }
        let header = header.to_ascii_lowercase();
        if let Some(value) = header.strip_prefix("content-length:") {
            length = value.trim().parse().expect("length");
        }
        headers.push_str(&header);
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).expect("body");
    Asked {
        line,
        headers,
        body: String::from_utf8(body).expect("utf8"),
    }
}

fn rune(root: &Path, search: &FakeSearch) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rune"));
    command
        .isolated_env()
        .env("HOME", root)
        .env("RUNE_HOME", root.join("state"))
        .env("RUNE_CONFIG", root.join("config.toml"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("RUNE_WEB_SEARCH_URL", &search.address)
        .current_dir(root);
    command
}

/// One `rune ask` in which the model searches once.
struct Searched {
    /// The tools offered, by request.
    offered: Vec<Vec<String>>,
    /// The result the model was given.
    result: String,
}

fn search_once(
    root: &Path,
    search: &FakeSearch,
    arguments: &Value,
    keys: &[(&str, &str)],
) -> Searched {
    let provider = ScriptedProvider::start(vec![
        Turn::call("find", "web_search", &arguments.to_string()),
        Turn::text("done"),
    ]);
    let output = rune(root, search)
        .env("RUNE_PROVIDER", "chat_completions")
        .env("RUNE_BASE_URL", provider.base_url())
        .env("RUNE_MODEL", "fixture-model")
        .env("RUNE_API_KEY_ENV", "RUNE_SEARCH_TEST_KEY")
        .env("RUNE_SEARCH_TEST_KEY", "fixture-key")
        .envs(keys.iter().copied())
        .args(["ask", "find it"])
        .output()
        .expect("run rune");
    let bodies: Vec<Value> = provider
        .requests()
        .iter()
        .map(|request| serde_json::from_str(&request.body).expect("request body"))
        .collect();
    assert_eq!(bodies.len(), 2, "{output:?}");
    let names = |body: &Value| -> Vec<String> {
        body["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .filter_map(|tool| tool["function"]["name"].as_str())
            .map(str::to_owned)
            .collect()
    };
    let result = bodies[1]["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .find(|message| message["role"] == "tool")
        .expect("a result")["content"]
        .as_str()
        .expect("text")
        .to_owned();
    Searched {
        offered: bodies.iter().map(names).collect(),
        result,
    }
}

fn offers(searched: &Searched, name: &str) -> bool {
    let offered: Vec<bool> = searched
        .offered
        .iter()
        .map(|tools| tools.iter().any(|tool| tool == name))
        .collect();
    assert!(
        offered.windows(2).all(|pair| pair[0] == pair[1]),
        "the tools changed during the run: {:?}",
        searched.offered
    );
    offered[0]
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn a_refused_search_says_so_and_later_runs_do_not_offer_it() {
    let root = tempfile::tempdir().expect("temporary directory");
    let search = FakeSearch::start("202 Accepted", CHALLENGE);
    let first = search_once(root.path(), &search, &json!({"query": "rust"}), &[]);
    assert!(offers(&first, "web_search"));
    assert!(first.result.contains("refused"), "{}", first.result);
    assert!(
        first.result.contains("rune connect brave"),
        "{}",
        first.result
    );
    assert!(!first.result.contains("no results"), "{}", first.result);
    // The page was asked once, by a program that says which one it is.
    let asked = search.asked();
    assert_eq!(asked.len(), 1);
    assert!(
        asked[0].line.starts_with("GET /lite/?q=rust ") && asked[0].body.is_empty(),
        "{:?}",
        asked[0]
    );
    assert!(asked[0].headers.contains("rune/"), "{}", asked[0].headers);

    // Nothing can answer a search here, so the next run leaves the tool out
    // and keeps the one that still works.
    let second = search_once(root.path(), &search, &json!({"query": "rust"}), &[]);
    assert!(!offers(&second, "web_search"));
    assert!(offers(&second, "web_fetch"));
    assert_eq!(search.asked().len(), 1, "an unoffered search was sent");

    // A key brings it back.
    let brave = FakeSearch::start("200 OK", r#"{"type":"search","web":{"results":[]}}"#);
    let keyed = search_once(
        root.path(),
        &brave,
        &json!({"query": "rust"}),
        &[("BRAVE_API_KEY", "fixture-search-key")],
    );
    assert!(offers(&keyed, "web_search"));
    assert!(
        keyed.result.contains("no results were found"),
        "{}",
        keyed.result
    );
}

#[test]
fn a_page_without_results_is_no_results_and_the_tool_stays() {
    let root = tempfile::tempdir().expect("temporary directory");
    let search = FakeSearch::start(
        "200 OK",
        "<html><body><table><tr><td>No results.</td></tr></table></body></html>",
    );
    for _ in 0..2 {
        let searched = search_once(root.path(), &search, &json!({"query": "zxqv"}), &[]);
        assert!(offers(&searched, "web_search"));
        assert!(
            searched.result.contains("no results were found"),
            "{}",
            searched.result
        );
        assert!(!searched.result.contains("refused"), "{}", searched.result);
    }
}

#[test]
fn an_exported_key_searches_with_its_service_and_stays_out_of_the_address() {
    let root = tempfile::tempdir().expect("temporary directory");
    let key = "fixture-search-key";
    let answer = json!({"type": "search", "web": {"results": [
        {"title": "Rust", "url": "https://rust-lang.org/", "description": format!("said {key} aloud")},
        {"title": "Other", "url": "https://other.example/", "description": "elsewhere"},
    ]}});
    let search = FakeSearch::start("200 OK", &answer.to_string());
    let searched = search_once(
        root.path(),
        &search,
        &json!({"query": "rust & c", "allowed_domains": ["rust-lang.org"]}),
        &[("BRAVE_API_KEY", key)],
    );
    assert!(
        searched.result.contains("https://rust-lang.org/"),
        "{}",
        searched.result
    );
    assert!(
        !searched.result.contains("other.example"),
        "{}",
        searched.result
    );
    // What the service says goes to the provider without the key.
    assert!(!searched.result.contains(key), "{}", searched.result);
    let asked = search.asked();
    assert_eq!(asked.len(), 1);
    assert!(
        asked[0]
            .line
            .starts_with("GET /res/v1/web/search?q=rust+%26+c"),
        "{}",
        asked[0].line
    );
    assert!(!asked[0].line.contains(key), "{}", asked[0].line);
    assert!(
        asked[0]
            .headers
            .contains(&format!("x-subscription-token: {key}")),
        "{}",
        asked[0].headers
    );
}

#[test]
fn a_connected_service_is_used_without_the_variable_and_can_be_removed() {
    let root = tempfile::tempdir().expect("temporary directory");
    let key = "fixture-tavily-key";
    let answer = json!({"query": "q", "results": [
        {"title": "Rust", "url": "https://rust-lang.org/", "content": "A language."},
    ]});
    let search = FakeSearch::start("200 OK", &answer.to_string());
    // An exported key stays where it is.
    let output = rune(root.path(), &search)
        .env("TAVILY_API_KEY", key)
        .args(["connect", "tavily"])
        .output()
        .expect("run rune");
    assert!(output.status.success(), "{output:?}");
    assert!(stdout(&output).contains("is not saved"), "{output:?}");
    assert!(!root.path().join("state/credentials.json").exists());

    let child = rune(root.path(), &search)
        .args(["connect", "tavily"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("run rune");
    let output = support::answered(child, &format!("{key}\n"));
    assert!(output.status.success(), "{output:?}");
    assert!(!stdout(&output).contains(key), "{output:?}");

    let searched = search_once(
        root.path(),
        &search,
        &json!({"query": "rust", "blocked_domains": ["spam.example"], "max_results": 3}),
        &[],
    );
    assert!(
        searched.result.contains("A language."),
        "{}",
        searched.result
    );
    let asked = search.asked();
    let last = asked.last().expect("a search");
    assert!(last.line.starts_with("POST /search "), "{}", last.line);
    assert!(
        last.headers
            .contains(&format!("authorization: bearer {key}")),
        "{}",
        last.headers
    );
    let body: Value = serde_json::from_str(&last.body).expect("JSON");
    assert_eq!(body["query"], "rust");
    assert_eq!(body["max_results"], 3);
    assert_eq!(body["exclude_domains"], json!(["spam.example"]));

    let logout = |name: &str| {
        rune(root.path(), &search)
            .args(["auth", "logout", name])
            .output()
            .expect("run rune")
    };
    assert!(!logout("tavly").status.success(), "a mistyped name passed");
    // It is listed beside the provider in use.
    let listed = rune(root.path(), &search)
        .arg("auth")
        .output()
        .expect("run rune");
    assert!(stdout(&listed).contains("tavily"), "{listed:?}");
    assert!(stdout(&logout("tavily")).contains("removed the stored credential for tavily"));
}

#[test]
fn a_key_the_service_refuses_is_not_stored() {
    let root = tempfile::tempdir().expect("temporary directory");
    let answer = json!({"type": "ErrorResponse", "error": {
        "code": "SUBSCRIPTION_TOKEN_INVALID", "detail": "The provided token is invalid.", "status": 422,
    }});
    let search = FakeSearch::start("422 Unprocessable Entity", &answer.to_string());
    let output = rune(root.path(), &search)
        .env("BRAVE_API_KEY", "fixture-search-key")
        .args(["connect", "brave"])
        .output()
        .expect("run rune");
    assert!(!output.status.success(), "{output:?}");
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(said.contains("refused the key"), "{said}");
    assert!(!root.path().join("state/credentials.json").exists());
}

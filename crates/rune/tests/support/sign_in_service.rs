//! A stand-in for the service that signs a user in and answers on their plan,
//! written from what its vendor documents. It checks every request it gets the
//! way the documentation says the service does, and keeps the ones it refused.
//!
//! The browser is the test: [`Service::browser`] follows the address Rune
//! shows, answers as the user would, and comes back to Rune's listener.

#![allow(
    dead_code,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpStream;
use std::process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use ring::rand::SystemRandom;
use ring::signature::{KeyPair as _, RSA_PKCS1_SHA256, RsaKeyPair};
use rune_testkit::routes::{Asked, Reply, RouteServer};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::support::CommandExt as _;

pub const SCOPE: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";

/// What is wrong with an answer.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Flaw {
    Declined,
    State,
    NoRegistration,
    OtherRegistration,
    Nonce,
    Audience,
    Issuer,
    Signature,
    UnknownKey,
    Expired,
    Scope,
}

/// What the service knows.
#[derive(Default)]
pub struct Books {
    pub flaw: Option<Flaw>,
    /// Who signs in: the account's identifier, which is also its email name.
    pub user: String,
    registrations: u32,
    issued: u32,
    /// Codes not exchanged yet: the authorize parameters and who signed in.
    codes: BTreeMap<String, (BTreeMap<String, String>, String)>,
    /// The session each token belongs to. Of the refresh tokens only the
    /// newest works, and using an older one ends the session.
    refresh: BTreeMap<String, u32>,
    spent: BTreeMap<String, u32>,
    access: BTreeMap<String, u32>,
    /// Every token ever issued, to look for where none may be.
    pub tokens: Vec<String>,
    /// How the next refreshes are answered instead of with tokens.
    pub refuse_refresh: Option<(u16, Value)>,
    /// Requests that broke a documented rule.
    pub wrong: Vec<String>,
    pub revoked: Vec<BTreeMap<String, String>>,
    pub deaf_to_revocation: bool,
    pub refreshes: u32,
}

pub struct Service {
    pub server: RouteServer,
    books: Arc<Mutex<Books>>,
}

type Answers = dyn Fn(&Value, &mut Books) -> Reply + Send + Sync;

impl Books {
    fn end(&mut self, session: u32) {
        self.refresh.retain(|_, of| *of != session);
        self.access.retain(|_, of| *of != session);
    }
}

impl Service {
    /// A service whose model answers with `answers`, given the request.
    pub fn start(answers: impl Fn(&Value, &mut Books) -> Reply + Send + Sync + 'static) -> Self {
        let books = Arc::new(Mutex::new(Books {
            user: "ada".to_owned(),
            ..Books::default()
        }));
        let kept = Arc::clone(&books);
        let answers: Box<Answers> = Box::new(answers);
        let server = RouteServer::start(move |asked| {
            let mut books = kept.lock().unwrap_or_else(PoisonError::into_inner);
            // The issuer is wherever this server is.
            let host = format!("http://{}", asked.header("host").unwrap_or_default());
            answer(&host, asked, &mut books, answers.as_ref())
        });
        Self { server, books }
    }

    /// A service whose model says hello.
    pub fn greeting() -> Self {
        Self::start(|_, _| says("Hello from the plan."))
    }

    pub fn books(&self) -> MutexGuard<'_, Books> {
        self.books.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The requests to a path.
    pub fn asked(&self, path: &str) -> Vec<Asked> {
        let mut asked = self.server.asked();
        asked.retain(|asked| asked.path == path);
        asked
    }

    /// The bodies the model was sent.
    pub fn bodies(&self) -> Vec<Value> {
        self.asked("/v1/responses")
            .iter()
            .map(Asked::json)
            .collect()
    }

    /// Opens the address Rune shows and answers as the user. Returns the
    /// parameters the browser was sent on with, and the page it ends on.
    pub fn browser(&self, address: &str) -> (BTreeMap<String, String>, String) {
        let (head, _) = get(address);
        let onward = head
            .lines()
            .find_map(|line| line.strip_prefix("Location: "))
            .unwrap_or_else(|| panic!("no redirect: {head}"));
        let (place, query) = onward.split_once('?').expect("a query");
        assert_eq!(
            place,
            format!("{}/api/accounts/authorize", self.server.address())
        );
        let asked = form(query);
        let back = self.authorize(&asked);
        let (_, page) = get(&back);
        (asked, page)
    }

    /// What the service sends the browser back to.
    pub fn authorize(&self, asked: &BTreeMap<String, String>) -> String {
        let mut books = self.books();
        let mut answer: Vec<(&str, String)> = vec![("state", asked["state"].clone())];
        if books.flaw == Some(Flaw::State) {
            answer = vec![("state", "of-another-sign-in".to_owned())];
        }
        if books.flaw == Some(Flaw::Declined) {
            answer.push(("error", "access_denied".to_owned()));
        } else {
            let mut asked = asked.clone();
            if asked["client_id"] == "dynamic_agent_client" {
                books.registrations += 1;
                let id = format!("oaiapp_registered-{}", books.registrations);
                if books.flaw != Some(Flaw::NoRegistration) {
                    answer.push(("client_id", id.clone()));
                }
                asked.insert("client_id".to_owned(), id);
            } else if books.flaw == Some(Flaw::OtherRegistration) {
                answer.push(("client_id", "oaiapp_someone-elses".to_owned()));
            }
            books.issued += 1;
            let code = format!("code-{}", books.issued);
            let user = books.user.clone();
            books.codes.insert(code.clone(), (asked, user));
            answer.push(("code", code));
            answer.push(("scope", SCOPE.to_owned()));
        }
        let query: Vec<String> = answer
            .iter()
            .map(|(name, value)| format!("{name}={}", value.replace(' ', "+")))
            .collect();
        format!("{}?{}", asked["redirect_uri"], query.join("&"))
    }
}

/// An answer of the model that is only text.
pub fn says(text: &str) -> Reply {
    Reply::events(&[
        json!({"type": "response.output_text.delta", "delta": text}),
        json!({"type": "response.completed", "response": {
            "status": "completed",
            "output": [],
            "usage": {"input_tokens": 1_000, "output_tokens": 100, "total_tokens": 1_100},
        }}),
    ])
}

/// An answer of the model that calls one tool after some hidden reasoning.
pub fn calls(name: &str, arguments: &Value) -> Reply {
    let call = json!({
        "type": "function_call", "id": "fc_1", "call_id": "call_1",
        "name": name, "namespace": "rune", "arguments": arguments.to_string(),
    });
    let mut announced = call.clone();
    announced["arguments"] = json!("");
    let reasoning = json!({
        "type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "sealed-thought",
    });
    Reply::events(&[
        json!({"type": "response.output_item.done", "item": reasoning}),
        json!({"type": "response.output_item.added", "item": announced}),
        json!({
            "type": "response.function_call_arguments.delta",
            "item_id": "fc_1", "delta": arguments.to_string(),
        }),
        json!({"type": "response.output_item.done", "item": call}),
        json!({"type": "response.completed", "response": {
            "status": "completed",
            "output": [],
            "usage": {"input_tokens": 1_000, "output_tokens": 100, "total_tokens": 1_100},
        }}),
    ])
}

/// Whether a request already carries the result of a call.
pub fn has_result(body: &Value) -> bool {
    body["input"].as_array().is_some_and(|items| {
        items
            .iter()
            .any(|item| item["type"] == "function_call_output")
    })
}

fn answer(issuer: &str, asked: &Asked, books: &mut Books, model: &Answers) -> Reply {
    match asked.line().as_str() {
        "GET /.well-known/jwks.json" => Reply::json(&json!({"keys": [public_key()]})),
        "GET /.well-known/openid-configuration" => Reply::json(&json!({
            "issuer": issuer,
            "revocation_endpoint": format!("{issuer}/api/accounts/oauth/revoke"),
        })),
        "POST /api/accounts/oauth/token" => exchange(issuer, &form(&asked.body), books),
        "POST /api/accounts/oauth/revoke" => {
            if books.deaf_to_revocation {
                return Reply::error(503, &json!({}));
            }
            let form = form(&asked.body);
            if let Some(session) = books.refresh.get(&form["token"]).copied() {
                books.end(session);
            }
            books.revoked.push(form);
            Reply::json(&Value::Null)
        }
        "GET /v1/models" | "POST /v1/responses" => {
            let token = asked
                .header("authorization")
                .and_then(|value| value.strip_prefix("Bearer "))
                .unwrap_or_default();
            if !books.access.contains_key(token) {
                return Reply::error(
                    401,
                    &json!({"error": {
                        "code": "subscription_sharing_invalid_user",
                        "message": "The subscriber could not be validated.",
                    }}),
                );
            }
            if asked.method == "GET" {
                return Reply::json(&json!({"models": [
                    {"slug": "gpt-hidden", "display_name": "Hidden", "visibility": "hide"},
                    {"slug": "gpt-6.2-sol", "display_name": "GPT-6.2 Sol", "visibility": "list"},
                    {"slug": "gpt-6.1-sol", "display_name": "GPT-6.1 Sol", "visibility": "list"},
                ]}));
            }
            let body = asked.json();
            if let Err(why) = documented(&body) {
                books.wrong.push(why.clone());
                return Reply::error(
                    400,
                    &json!({"error": {
                        "code": "subscription_sharing_unsupported_capability",
                        "message": "Not supported.",
                        "param": why,
                    }}),
                );
            }
            model(&body, books)
        }
        _ => {
            books.wrong.push(asked.line());
            Reply::missing()
        }
    }
}

/// Checks a request against the documented limits of this route.
fn documented(body: &Value) -> Result<(), String> {
    const REFUSED: &[&str] = &[
        "background",
        "conversation",
        "max_output_tokens",
        "max_tool_calls",
        "metadata",
        "moderation",
        "multi_agent",
        "previous_response_id",
        "prompt",
        "prompt_cache_retention",
        "safety_identifier",
        "service_tier",
        "temperature",
        "top_logprobs",
        "top_p",
        "truncation",
        "user",
    ];
    if let Some(field) = REFUSED.iter().find(|field| body.get(**field).is_some()) {
        return Err((*field).to_owned());
    }
    if body["store"] != false {
        return Err("store".to_owned());
    }
    if body["stream"] != true {
        return Err("stream".to_owned());
    }
    let items = body["input"].as_array().ok_or("input")?;
    if items.iter().any(|item| item["role"] == "system") {
        return Err("input.role".to_owned());
    }
    let tools = body.get("tools").and_then(Value::as_array);
    for tool in tools.into_iter().flatten() {
        let functions = tool["tools"].as_array();
        let grouped = tool["type"] == "namespace"
            && functions.is_some_and(|all| {
                !all.is_empty() && all.iter().all(|one| one["type"] == "function")
            });
        if !grouped {
            return Err("tools".to_owned());
        }
    }
    Ok(())
}

fn exchange(issuer: &str, form: &BTreeMap<String, String>, books: &mut Books) -> Reply {
    let refuse = |code: &str| Reply::error(400, &json!({"error": code}));
    let resource = form.get("resource").map(String::as_str);
    if resource != Some("https://api.openai.com/v1") || form.contains_key("scope") {
        books.wrong.push(format!("token request {form:?}"));
        return refuse("invalid_target");
    }
    match form["grant_type"].as_str() {
        "authorization_code" => {
            let Some((asked, user)) = books.codes.remove(&form["code"]) else {
                return refuse("invalid_grant");
            };
            let challenge = base64url(&Sha256::digest(form["code_verifier"].as_bytes()));
            if form["redirect_uri"] != asked["redirect_uri"]
                || form["client_id"] != asked["client_id"]
                || challenge != asked["code_challenge"]
            {
                books.wrong.push(format!("code exchange {form:?}"));
                return refuse("invalid_grant");
            }
            let proof = id_token(issuer, &asked, &user, books.flaw);
            books.issued += 1;
            let session = books.issued;
            tokens(books, session, Some(&proof))
        }
        "refresh_token" => {
            books.refreshes += 1;
            if let Some((status, body)) = &books.refuse_refresh {
                return Reply::error(*status, body);
            }
            let old = &form["refresh_token"];
            if let Some(session) = books.spent.get(old).copied() {
                books.end(session);
                return refuse("refresh_token_reused");
            }
            let Some(session) = books.refresh.remove(old) else {
                return refuse("invalid_grant");
            };
            books.spent.insert(old.clone(), session);
            tokens(books, session, None)
        }
        _ => refuse("unsupported_grant_type"),
    }
}

fn tokens(books: &mut Books, session: u32, proof: Option<&str>) -> Reply {
    books.issued += 1;
    // The shape of a real one, which is what a careless filter goes by, with a
    // middle that no such filter knows.
    let access = format!("plan.access.number-{}.of-this-test", books.issued);
    let refresh = format!("plan.refresh.number-{}.of-this-test", books.issued);
    for token in [&access, &refresh] {
        books.tokens.push(token.clone());
    }
    books.access.insert(access.clone(), session);
    books.refresh.insert(refresh.clone(), session);
    let mut scope = SCOPE.to_owned();
    if books.flaw == Some(Flaw::Scope) {
        scope = scope.replace(" chatgpt.tokens.use.direct", "");
    }
    let mut answer = json!({
        "access_token": access,
        "refresh_token": refresh,
        "token_type": "Bearer",
        "expires_in": 3_600,
        "scope": scope,
        "earliest_refresh_at": 0,
    });
    if let Some(proof) = proof {
        books.tokens.push(proof.to_owned());
        answer["id_token"] = json!(proof);
    }
    Reply::json(&answer)
}

fn key() -> RsaKeyPair {
    RsaKeyPair::from_pkcs8(include_bytes!("../data/sign_in_key.der")).expect("the test key")
}

fn public_key() -> Value {
    // A sequence of two integers, of 2048 bits and of 3 bytes.
    let key = key();
    let der = key.public_key().as_ref();
    assert_eq!((der.len(), &der[265..267]), (270, &[2, 3][..]));
    json!({
        "kty": "RSA", "use": "sig", "alg": "RS256", "kid": "key-1",
        "n": base64url(&der[9..265]),
        "e": base64url(&der[267..]),
    })
}

fn id_token(
    issuer: &str,
    asked: &BTreeMap<String, String>,
    user: &str,
    flaw: Option<Flaw>,
) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("after 1970")
        .as_secs();
    let or = |wrong: Flaw, value: String, other: &str| {
        if flaw == Some(wrong) {
            other.to_owned()
        } else {
            value
        }
    };
    let head = json!({
        "alg": "RS256", "typ": "JWT", "kid": or(Flaw::UnknownKey, "key-1".to_owned(), "key-9"),
    });
    let claims = json!({
        "iss": or(Flaw::Issuer, issuer.to_owned(), "https://elsewhere.test"),
        "sub": format!("subject-of-{user}"),
        "aud": [or(Flaw::Audience, asked["client_id"].clone(), "oaiapp_another-program")],
        "nonce": or(Flaw::Nonce, asked["nonce"].clone(), "of-another-sign-in"),
        "email": format!("{user}@example.com"),
        "email_verified": true,
        "iat": now - 7_200,
        "exp": if flaw == Some(Flaw::Expired) { now - 3_600 } else { now + 3_600 },
    });
    let signed = format!(
        "{}.{}",
        base64url(head.to_string().as_bytes()),
        base64url(claims.to_string().as_bytes())
    );
    let key = key();
    let mut signature = vec![0; 256];
    key.sign(
        &RSA_PKCS1_SHA256,
        &SystemRandom::new(),
        signed.as_bytes(),
        &mut signature,
    )
    .expect("signed");
    if flaw == Some(Flaw::Signature) {
        signature[7] ^= 1;
    }
    format!("{signed}.{}", base64url(&signature))
}

pub fn base64url(bytes: &[u8]) -> String {
    rune_tools::contract::base64_encode(bytes)
        .trim_end_matches('=')
        .replace('+', "-")
        .replace('/', "_")
}

/// Reads a query or a form.
pub fn form(text: &str) -> BTreeMap<String, String> {
    let decode = |text: &str| {
        let mut out = Vec::new();
        let mut bytes = text.bytes();
        while let Some(byte) = bytes.next() {
            out.push(match byte {
                b'+' => b' ',
                b'%' => {
                    let digits = [bytes.next().expect("hex"), bytes.next().expect("hex")];
                    let digits = std::str::from_utf8(&digits).expect("ascii");
                    u8::from_str_radix(digits, 16).expect("hex")
                }
                byte => byte,
            });
        }
        String::from_utf8(out).expect("utf8")
    };
    text.split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(name, value)| (decode(name), decode(value)))
        .collect()
}

/// One GET, as a browser makes it. Returns the head and the body.
pub fn get(url: &str) -> (String, String) {
    let rest = url.strip_prefix("http://").expect("an http address");
    let (host, path) = rest.split_at(rest.find('/').expect("a path"));
    let mut stream = TcpStream::connect(host).expect("Rune listens");
    stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .expect("timeout");
    // Cookies of other local servers come along, since they go by the address.
    let cookie = "c".repeat(20_000);
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nCookie: a={cookie}\r\n\r\n"
    )
    .expect("sent");
    let mut reply = String::new();
    stream.read_to_string(&mut reply).expect("answered");
    let (head, body) = reply.split_once("\r\n\r\n").expect("a head");
    (head.to_owned(), body.to_owned())
}

/// A profile of its own, whose sign-ins go to a stand-in.
pub struct Home {
    pub root: tempfile::TempDir,
    service: String,
}

impl Home {
    pub fn new(service: &Service) -> Self {
        let root = tempfile::tempdir().expect("home");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))
                .expect("private home");
        }
        std::fs::create_dir(root.path().join("project")).expect("project");
        std::fs::write(root.path().join("project/words.txt"), "some words\n").expect("file");
        let home = Self {
            root,
            service: service.server.address(),
        };
        home.configure("");
        home
    }

    /// Writes the user configuration, with what every test needs before it.
    pub fn configure(&self, text: &str) {
        let path = self.path("config.toml");
        rune_core::paths::write_private(
            camino::Utf8Path::from_path(&path).expect("utf8"),
            &format!("model_catalog = false\n{text}"),
        )
        .expect("configuration");
    }

    pub fn path(&self, name: &str) -> std::path::PathBuf {
        self.root.path().join(name)
    }

    pub fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.path(name)).unwrap_or_default()
    }

    /// The stored sign-in, or null.
    pub fn stored(&self) -> Value {
        serde_json::from_str(&self.read("state/chatgpt.json")).unwrap_or_default()
    }

    /// Changes the stored sign-in, as time would.
    pub fn alter(&self, change: impl Fn(&mut Value)) {
        let mut stored = self.stored();
        change(&mut stored);
        let path = self.path("state/chatgpt.json");
        rune_core::paths::write_private_atomic(
            camino::Utf8Path::from_path(&path).expect("utf8"),
            &stored.to_string(),
        )
        .expect("altered");
    }

    /// Makes the stored access token run out.
    pub fn run_out(&self) {
        self.alter(|stored| stored["tokens"]["expires_at"] = json!(1));
    }

    pub fn command(&self, args: &[&str]) -> Command {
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
            .env("RUNE_ALLOW_UNSANDBOXED", "1")
            .env("RUNE_TEST_CHATGPT_URL", &self.service)
            .current_dir(root.join("project"))
            .args(args);
        command
    }

    pub fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("rune")
    }

    /// Runs a command that has to work, and returns what it printed.
    pub fn works(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(output.status.success(), "{args:?}: {output:?}");
        text(&output)
    }

    /// Signs in with `rune connect chatgpt`.
    pub fn sign_in(&self, service: &Service) -> String {
        let (output, _) = self.signing_in(service, &["connect", "chatgpt"]);
        assert!(output.status.success(), "{output:?}");
        text(&output)
    }

    /// Runs a command that signs in, with the browser's part done. Returns
    /// what it printed and what the browser was sent on with.
    pub fn signing_in(
        &self,
        service: &Service,
        args: &[&str],
    ) -> (Output, BTreeMap<String, String>) {
        let mut waiting = Waiting::start(self.command(args));
        let (asked, _) = service.browser(&waiting.address());
        (waiting.finish(), asked)
    }
}

/// Everything a command printed.
pub fn text(output: &Output) -> String {
    [&output.stdout, &output.stderr]
        .map(|shown| String::from_utf8_lossy(shown).into_owned())
        .concat()
}

/// A command that waits for the browser.
pub struct Waiting {
    child: Child,
    shown: String,
    lines: BufReader<ChildStdout>,
}

impl Waiting {
    pub fn start(command: Command) -> Self {
        Self::spawn(command).0
    }

    /// Starts a command that is typed to as well.
    pub fn with_input(mut command: Command) -> (Self, ChildStdin) {
        command.stdin(Stdio::piped());
        let (waiting, input) = Self::spawn(command);
        (waiting, input.expect("input"))
    }

    fn spawn(mut command: Command) -> (Self, Option<ChildStdin>) {
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("rune");
        let lines = BufReader::new(child.stdout.take().expect("output"));
        let input = child.stdin.take();
        let waiting = Self {
            child,
            shown: String::new(),
            lines,
        };
        (waiting, input)
    }

    /// Reads up to the address to open, which stands on its own line.
    pub fn address(&mut self) -> String {
        loop {
            let mut line = String::new();
            let read = self.lines.read_line(&mut line).expect("a line");
            assert!(read > 0, "no address in {}", self.shown);
            self.shown.push_str(&line);
            if line.starts_with("http://127.0.0.1:") {
                return line.trim().to_owned();
            }
        }
    }

    pub fn finish(mut self) -> Output {
        let mut rest = String::new();
        self.lines.read_to_string(&mut rest).expect("the rest");
        self.shown.push_str(&rest);
        let mut output = self.child.wait_with_output().expect("an end");
        output.stdout = self.shown.into_bytes();
        output
    }
}

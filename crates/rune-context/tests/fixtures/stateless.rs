//! A scripted server that takes no handshake, and some that do, for the tests of
//! how the client tells them apart.
//!
//! The same script answers over standard input and output, in the fixture binary,
//! and over HTTP, in the test itself. What kind of server it is stands in a file
//! that is read for every message, so a server can be replaced by one of another
//! kind while its command or address stays the same. It is strict: a request
//! that lacks what the protocol asks for is refused.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

const REVISION: &str = "2026-07-28";

/// Sends one message to the client.
pub type Say<'a> = &'a dyn Fn(&Value);

#[derive(Default)]
struct State {
    /// Whether a handshake was made, for the kinds that want one.
    greeted: bool,
    /// How often the tools were listed.
    listed: u64,
    /// Jobs handed out, the looks at each, and what they were told.
    jobs: u64,
    looks: BTreeMap<String, u64>,
    told: BTreeMap<String, Value>,
    /// Requests the client gave up.
    cancelled: Vec<Value>,
}

pub struct Script {
    directory: PathBuf,
    state: Mutex<State>,
}

impl Script {
    pub fn new(directory: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            directory,
            state: Mutex::default(),
        })
    }

    /// The kind of server this is right now.
    pub fn kind(&self) -> String {
        std::fs::read_to_string(self.directory.join("kind")).expect("kind")
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("state")
    }

    /// Appends one line to the log.
    pub fn note(&self, line: &str) {
        let mut log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.directory.join("log"))
            .expect("log");
        log.write_all(format!("{}\n", line.trim()).as_bytes())
            .expect("log");
    }

    /// Notes a message as it came. Returns it, read.
    pub fn received(&self, line: &str) -> Value {
        self.note(line);
        let message: Value = serde_json::from_str(line).expect("a message");
        if message["method"] == "notifications/cancelled" {
            let id = message["params"]["requestId"].clone();
            self.state().cancelled.push(id);
        }
        message
    }

    /// Over HTTP a closed connection says it instead, so only one side uses this.
    #[allow(dead_code)]
    pub fn is_cancelled(&self, id: &Value) -> bool {
        self.state().cancelled.contains(id)
    }

    /// Answers one request. `gone` says whether the client still waits for it.
    /// False when the server ends over it.
    pub fn answer(&self, request: &Value, say: Say<'_>, gone: &dyn Fn() -> bool) -> bool {
        let kind = self.kind();
        let id = &request["id"];
        let method = request["method"].as_str().unwrap_or_default();
        let refuse = |code: i64, message: &str, data: Value| {
            let mut error = json!({ "code": code, "message": message });
            if !data.is_null() {
                error["data"] = data;
            }
            say(&json!({ "jsonrpc": "2.0", "id": id, "error": error }));
            true
        };
        let nothing = Value::Null;

        let meta = &request["params"]["_meta"];
        let spoken = &meta["io.modelcontextprotocol/protocolVersion"];
        if kind.starts_with("old") || kind == "both" && spoken.is_null() {
            return self.answer_old(&kind, request, say);
        }
        if method == "initialize" {
            return match kind.as_str() {
                "hang" => true,
                "hints" => refuse(-32020, "a header is missing", nothing),
                "tells" => refuse(-32602, "this server speaks 2026-07-28", nothing),
                "other" => refuse(-32600, "not a valid request", nothing),
                "terse" | "mute" | "liar" => refuse(-32602, "parameters are missing", nothing),
                _ => refuse(
                    -32022,
                    "that revision is not spoken here",
                    json!({ "supported": [REVISION], "requested": "2025-11-25" }),
                ),
            };
        }
        if spoken != REVISION || !meta["io.modelcontextprotocol/clientCapabilities"].is_object() {
            return refuse(-32602, "the request does not say what it is", nothing);
        }
        let result = |mut result: Value| {
            if kind != "untyped" && result.get("resultType").is_none() {
                result["resultType"] = json!("complete");
            }
            say(&json!({ "jsonrpc": "2.0", "id": id, "result": result }));
            true
        };
        match method {
            "server/discover" if kind == "mute" => true,
            "server/discover" if kind == "liar" => {
                result(json!({ "supportedVersions": ["2025-11-25"], "capabilities": {} }))
            }
            "server/discover" => result(json!({
                "supportedVersions": [REVISION], "capabilities": { "tools": {} },
                "ttlMs": 0, "cacheScope": "public",
            })),
            "tools/list" => {
                let listed = {
                    let mut state = self.state();
                    state.listed = state.listed.saturating_add(1);
                    state.listed
                };
                // An empty cursor leads to the second page.
                let mut page = if request["params"]["cursor"].is_null() {
                    let mut page = tools(listed);
                    page["nextCursor"] = json!("");
                    page
                } else {
                    json!({ "tools": [
                        { "name": "second-page", "inputSchema": { "type": "object" } }
                    ] })
                };
                page["ttlMs"] = json!(300_000);
                page["cacheScope"] = json!("private");
                result(page)
            }
            "tools/call" => self.call(request, say, gone, &result, &refuse),
            "tasks/get" | "tasks/update" | "tasks/cancel" => {
                self.job(method, request, &result, &refuse)
            }
            _ => refuse(-32601, "no such method", nothing),
        }
    }

    /// Answers as a server of the older kind.
    fn answer_old(&self, kind: &str, request: &Value, say: Say<'_>) -> bool {
        let id = &request["id"];
        let answer = |result: Value| {
            say(&json!({ "jsonrpc": "2.0", "id": id, "result": result }));
        };
        let refuse = |code: i64, message: &str| {
            say(&json!({
                "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message }
            }));
        };
        let method = request["method"].as_str().unwrap_or_default();
        if method == "initialize" {
            let asked = request["params"]["protocolVersion"].as_str();
            if kind == "old-unset" {
                refuse(-32000, "GITHUB_TOKEN is not set");
                return true;
            }
            if kind == "old-picky" && asked != Some("2025-03-26") {
                refuse(-32602, "unsupported protocol version");
                return true;
            }
            self.state().greeted = true;
            answer(json!({ "protocolVersion": asked, "capabilities": { "tools": {} } }));
            return true;
        }
        if !self.state().greeted {
            match kind {
                "old-quiet" => return true,
                "old-exits" => return false,
                "old-strict" => {
                    refuse(-32600, "the handshake comes first");
                    return true;
                }
                // The others answer whoever asks.
                _ => {}
            }
        }
        match method {
            "tools/list" => answer(json!({ "tools": [
                { "name": "plain", "inputSchema": { "type": "object" } }
            ] })),
            "tools/call" if kind == "old-numbers" => refuse(-32022, "charged, then failed"),
            "tools/call" => answer(json!({
                "content": [{ "type": "text", "text": "an old result" }]
            })),
            _ => refuse(-32601, "no such method"),
        }
        true
    }

    fn call(
        &self,
        request: &Value,
        say: Say<'_>,
        gone: &dyn Fn() -> bool,
        result: &dyn Fn(Value) -> bool,
        refuse: &dyn Fn(i64, &str, Value) -> bool,
    ) -> bool {
        let params = &request["params"];
        let state = &params["requestState"];
        let name = params["name"].as_str().unwrap_or_default();
        match name {
            "asks" if state.is_null() => result(json!({
                "resultType": "input_required",
                "inputRequests": { "where": { "method": "roots/list" } },
                "requestState": "opaque \u{e4}",
            })),
            "asks" => {
                let folder = params["inputResponses"]["where"]["roots"][0]["uri"]
                    .as_str()
                    .is_some_and(|uri| uri.starts_with("file://"));
                result(text(&format!("told the folder: {folder}, state: {state}")))
            }
            "asks-more" => result(json!({
                "resultType": "input_required",
                "inputRequests": { "name": {
                    "method": "elicitation/create",
                    "params": { "mode": "form", "message": "Who are you?" }
                } },
            })),
            "later" if state.is_null() => {
                result(json!({ "resultType": "input_required", "requestState": "busy" }))
            }
            "asks-for-ever" => result(json!({
                "resultType": "input_required", "inputRequests": {}, "requestState": "again"
            })),
            "odd" => result(json!({ "resultType": "riddle", "content": [] })),
            "needs" => refuse(
                -32021,
                "a form to fill in is needed",
                json!({ "requiredCapabilities": { "elicitation": {} } }),
            ),
            // Its description changes after the first listing, and it takes only
            // a call that was made after that.
            "moved" if self.state().listed < 3 => {
                refuse(-32020, "a header is missing", json!(null))
            }
            "expired" => refuse(-32001, "one of our own codes", json!(null)),
            "steps" => {
                for step in 1..=3 {
                    say(&json!({
                        "jsonrpc": "2.0", "method": "notifications/progress",
                        "params": {
                            "progressToken": params["_meta"]["progressToken"],
                            "progress": step, "total": 3, "message": "Reading",
                        },
                    }));
                    std::thread::sleep(Duration::from_millis(300));
                }
                result(text("read all"))
            }
            // Asks as servers may no longer do, and answers all the same.
            "rude" => {
                say(&json!({ "jsonrpc": "2.0", "id": "r", "method": "roots/list" }));
                result(text("went on"))
            }
            "silent" => {
                while !gone() {
                    std::thread::sleep(Duration::from_millis(10));
                }
                self.note(&json!({ "method": "gone", "id": request["id"] }).to_string());
                true
            }
            name if name.starts_with("job") => {
                let number = {
                    let mut state = self.state();
                    state.jobs = state.jobs.saturating_add(1);
                    state.jobs
                };
                let status = if name == "job-done" {
                    "completed"
                } else {
                    "working"
                };
                let mut job = job_state(&format!("{name}#{number}"), status, "queued");
                job["resultType"] = json!("task");
                result(job)
            }
            _ => result(text("a plain result")),
        }
    }

    fn job(
        &self,
        method: &str,
        request: &Value,
        result: &dyn Fn(Value) -> bool,
        refuse: &dyn Fn(i64, &str, Value) -> bool,
    ) -> bool {
        let params = &request["params"];
        let capabilities = &params["_meta"]["io.modelcontextprotocol/clientCapabilities"];
        if capabilities["extensions"]["io.modelcontextprotocol/tasks"].is_null() {
            return refuse(-32021, "jobs are not announced", json!(null));
        }
        let id = params["taskId"].as_str().unwrap_or_default().to_owned();
        let kind = id.split('#').next().unwrap_or_default().to_owned();
        if method == "tasks/cancel" {
            return result(json!({}));
        }
        if method == "tasks/update" {
            let told = params["inputResponses"].clone();
            self.state().told.insert(id, told);
            return result(json!({}));
        }
        let look = {
            let mut state = self.state();
            let look = state.looks.entry(id.clone()).or_insert(0);
            *look = look.saturating_add(1);
            *look
        };
        let part = format!("part {look} of 2");
        let question = |method: &str| {
            let mut state = job_state(&id, "input_required", &part);
            state["inputRequests"] = json!({ "q": { "method": method } });
            state
        };
        match kind.as_str() {
            "job-forgotten" => refuse(-32602, "Task not found", json!(null)),
            "job-for-ever" => result(job_state(&id, "working", &part)),
            // The question stands for one more look after it was answered.
            "job-asks" if look < 3 => result(question("roots/list")),
            "job-asks" => {
                let told = self.state().told.get(&id).cloned().unwrap_or_default();
                let uri = told["q"]["roots"][0]["uri"].as_str().unwrap_or_default();
                let folder = uri.starts_with("file://");
                let mut state = job_state(&id, "completed", &part);
                state["result"] = text(&format!("told the folder: {folder}"));
                result(state)
            }
            "job-asks-more" => result(question("elicitation/create")),
            _ if look == 1 && kind != "job-done" => result(job_state(&id, "working", &part)),
            "job-breaks" => {
                let mut state = job_state(&id, "failed", &part);
                state["error"] = json!({ "code": -32603, "message": "the tool threw" });
                result(state)
            }
            "job-ends-somehow" => result(job_state(&id, "completed", &part)),
            "job-fails" => {
                let mut state = job_state(&id, "completed", &part);
                state["result"] = text("the build broke");
                state["result"]["isError"] = json!(true);
                result(state)
            }
            _ => {
                let mut state = job_state(&id, "completed", &part);
                state["result"] = text("the job's result");
                result(state)
            }
        }
    }
}

fn tools(listed: u64) -> Value {
    let mut tools: Vec<Value> = [
        "plain",
        "asks",
        "asks-more",
        "later",
        "asks-for-ever",
        "odd",
        "needs",
        "expired",
        "steps",
        "rude",
        "silent",
        "w\u{f6}rk",
        "job",
        "job-done",
        "job-fails",
        "job-breaks",
        "job-asks",
        "job-asks-more",
        "job-for-ever",
        "job-ends-somehow",
        "job-forgotten",
    ]
    .iter()
    .map(|name| json!({ "name": name, "inputSchema": { "type": "object" } }))
    .collect();
    let marked = |name: &str, kind: &str, header: &str| {
        json!({ "name": name, "inputSchema": {
            "type": "object",
            "properties": { "region": { "type": kind, "x-mcp-header": header } }
        } })
    };
    tools.push(marked("marked", "string", "Region"));
    tools.push(marked("marked-badly", "number", "Region"));
    // Two pages are one listing.
    let moved = if listed < 3 { "Before" } else { "After" };
    tools.push(marked("moved", "string", moved));
    json!({ "tools": tools })
}

fn text(words: &str) -> Value {
    json!({ "content": [{ "type": "text", "text": words }] })
}

fn job_state(job: &str, status: &str, message: &str) -> Value {
    json!({
        "taskId": job,
        "status": status,
        "statusMessage": message,
        "createdAt": "2026-07-28T10:30:00Z",
        "lastUpdatedAt": "2026-07-28T10:30:00Z",
        "ttlMs": 60_000,
        "pollIntervalMs": 500,
    })
}

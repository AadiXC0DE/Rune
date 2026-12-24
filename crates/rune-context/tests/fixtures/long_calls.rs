//! A scripted server whose tools take long, for the client's tests.
//!
//! The same script answers over standard input and output, in the fixture
//! binary, and over HTTP, in the test itself. Each tool is one way of taking
//! long, named after it. Every message received is appended to a file, so a test
//! sees what the client sent, byte for byte.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

/// What the script has its transport do after an answer.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum After {
    /// Serve the next request.
    Next,
    /// End as a server that crashes does.
    Die,
}

/// The state of one server.
pub struct Script {
    /// Where the messages received go.
    log: PathBuf,
    /// Whether the server knows of jobs.
    jobs: bool,
    /// Looks at each job so far, and whether it was cancelled.
    looks: Mutex<BTreeMap<String, u64>>,
    cancelled: Mutex<Vec<Value>>,
    next_job: AtomicU64,
    /// What the reports of the last job carry.
    job_token: Mutex<Value>,
}

/// Sends one message to the client; false when it is gone.
pub type Say<'a> = &'a dyn Fn(&Value) -> bool;

impl Script {
    pub fn new(log: PathBuf, jobs: bool) -> Arc<Self> {
        Arc::new(Self {
            log,
            jobs,
            looks: Mutex::default(),
            cancelled: Mutex::default(),
            next_job: AtomicU64::new(1),
            job_token: Mutex::default(),
        })
    }

    /// Notes a message as it came. Returns it, read.
    pub fn received(&self, line: &str) -> Value {
        let mut log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log)
            .expect("log");
        writeln!(log, "{}", line.trim()).expect("log");
        let message: Value = serde_json::from_str(line).expect("a message");
        if message["method"] == "notifications/cancelled" {
            let mut cancelled = self.cancelled.lock().expect("cancelled");
            cancelled.push(message["params"]["requestId"].clone());
        }
        message
    }

    fn is_cancelled(&self, id: &Value) -> bool {
        self.cancelled.lock().expect("cancelled").contains(id)
    }

    fn tools() -> Value {
        let plain = [
            "plain", "steps", "flood", "stranger", "forever", "silent", "dies",
        ];
        let jobs = [
            "job",
            "job-fails",
            "job-fails-quietly",
            "job-busy",
            "job-limited",
            "job-breaks",
            "job-forever",
            "job-dies",
            "job-forgotten",
            "job-asks",
        ];
        let mut tools: Vec<Value> = plain
            .iter()
            .map(|name| json!({ "name": name, "inputSchema": { "type": "object" } }))
            .collect();
        tools.extend(jobs.iter().map(|name| {
            json!({
                "name": name,
                "inputSchema": { "type": "object" },
                "execution": { "taskSupport": "required" }
            })
        }));
        json!({ "tools": tools })
    }

    /// Answers one request.
    pub fn answer(&self, request: &Value, say: Say<'_>) -> After {
        let id = &request["id"];
        let result = |result: Value| say(&json!({ "jsonrpc": "2.0", "id": id, "result": result }));
        let refuse = |code: i64, message: &str| {
            say(&json!({
                "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message }
            }))
        };
        match request["method"].as_str().unwrap_or_default() {
            "initialize" => {
                let mut capabilities = json!({ "tools": {} });
                if self.jobs {
                    capabilities["tasks"] =
                        json!({ "cancel": {}, "requests": { "tools": { "call": {} } } });
                }
                result(json!({
                    "protocolVersion": request["params"]["protocolVersion"],
                    "capabilities": capabilities,
                }));
            }
            "tools/list" => {
                result(Self::tools());
            }
            "tools/call" => return self.call(request, say),
            "tasks/get" => {
                let job = request["params"]["taskId"].as_str().unwrap_or_default();
                let look = {
                    let mut looks = self.looks.lock().expect("looks");
                    let look = looks.entry(job.to_owned()).or_insert(0);
                    *look = look.saturating_add(1);
                    *look
                };
                let kind = job.split('#').next().unwrap_or_default();
                if kind == "job-dies" {
                    return After::Die;
                }
                if kind == "job-forgotten" {
                    refuse(-32602, "Failed to retrieve task: Task not found");
                    return After::Next;
                }
                if kind == "job-busy" && look == 2 {
                    // Too much at work to answer, and it says how far it is.
                    let token = self.job_token.lock().expect("token").clone();
                    for step in 1..=8 {
                        say(&json!({
                            "jsonrpc": "2.0",
                            "method": "notifications/progress",
                            "params": { "progressToken": token, "progress": step, "total": 8 },
                        }));
                        std::thread::sleep(Duration::from_millis(400));
                    }
                }
                let status = match (kind, look) {
                    ("job-asks", _) => "input_required",
                    (_, 1 | 2) | ("job-forever", _) => "working",
                    ("job-fails" | "job-fails-quietly" | "job-breaks", _) => "failed",
                    _ => "completed",
                };
                result(state(job, status, &format!("part {look} of 3")));
            }
            "tasks/result" => {
                let job = request["params"]["taskId"].as_str().unwrap_or_default();
                match job.split('#').next().unwrap_or_default() {
                    "job-fails" => {
                        let mut failed = text("the build broke");
                        failed["isError"] = json!(true);
                        result(failed);
                    }
                    "job-fails-quietly" => {
                        result(text("the build broke"));
                    }
                    "job-breaks" => {
                        refuse(-32603, "the tool threw");
                    }
                    "job-asks" => {
                        // Asks where the work is, and goes on once it is told.
                        say(&json!({ "jsonrpc": "2.0", "id": "where", "method": "roots/list" }));
                        while !std::fs::read_to_string(&self.log)
                            .is_ok_and(|log| log.contains("\"id\":\"where\""))
                        {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        result(text("went on after the answer"));
                    }
                    _ => {
                        result(text("the job's result"));
                    }
                }
            }
            "tasks/cancel" => {
                let job = request["params"]["taskId"].as_str().unwrap_or_default();
                result(state(job, "cancelled", ""));
            }
            _ => {
                refuse(-32601, "no such method");
            }
        }
        After::Next
    }

    fn call(&self, request: &Value, say: Say<'_>) -> After {
        let id = &request["id"];
        let token = &request["params"]["_meta"]["progressToken"];
        let report = |token: &Value, progress: u64, total: u64, message: &str| {
            say(&json!({
                "jsonrpc": "2.0",
                "method": "notifications/progress",
                "params": {
                    "progressToken": token, "progress": progress, "total": total,
                    "message": message,
                },
            }))
        };
        let answer = |words: &str| {
            say(&json!({ "jsonrpc": "2.0", "id": id, "result": text(words) }));
        };
        let name = request["params"]["name"].as_str().unwrap_or_default();
        match name {
            // Longer than the operation timeout of the tests in all, with a
            // report well within it each time.
            "steps" => {
                for step in 1..=8 {
                    report(token, step, 8, "Reading\u{1b}[2J pages");
                    std::thread::sleep(Duration::from_millis(400));
                }
                answer("read all");
            }
            "flood" => {
                for step in 1..=20_000 {
                    report(token, step, 20_000, "flood");
                }
                answer("dry again");
            }
            "stranger" => {
                report(&json!(424_242), 1, 2, "not yours");
                report(&json!("424242"), 1, 2, "not yours");
                answer("only the result");
            }
            "forever" => {
                let mut step = 0;
                while !self.is_cancelled(id) && report(token, step, 0, "still at it") {
                    step = u64::saturating_add(step, 1);
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            "silent" => {
                while !self.is_cancelled(id) {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            "dies" => {
                report(token, 1, 2, "last words");
                std::thread::sleep(Duration::from_millis(50));
                return After::Die;
            }
            // Only a call that asks for a job gets one.
            name if name.starts_with("job") => {
                if request["params"]["task"].is_null() {
                    say(&json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32601, "message": "this tool runs as a task" }
                    }));
                } else {
                    let number = self.next_job.fetch_add(1, Ordering::SeqCst);
                    *self.job_token.lock().expect("token") = token.clone();
                    let job = state(&format!("{name}#{number}"), "working", "queued");
                    say(&json!({ "jsonrpc": "2.0", "id": id, "result": { "task": job } }));
                }
            }
            _ => answer("a plain result"),
        }
        After::Next
    }
}

fn text(words: &str) -> Value {
    json!({ "content": [{ "type": "text", "text": words }] })
}

fn state(job: &str, status: &str, message: &str) -> Value {
    json!({
        "taskId": job,
        "status": status,
        "statusMessage": message,
        "createdAt": "2025-11-25T10:30:00Z",
        "lastUpdatedAt": "2025-11-25T10:30:00Z",
        "ttl": 60_000,
        "pollInterval": 500,
    })
}

// Integration tests assert by panicking, and call the C entry points the way a
// C host would.
#![allow(
    unsafe_code,
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::indexing_slicing
)]

//! The C entry points, called through raw pointers against a scripted endpoint.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use rune_capi::{
    RUNE_ERR_JSON, RUNE_ERR_NULL, RUNE_ERR_STATE, RUNE_ERR_UTF8, RUNE_OK, RuneHandle,
    rune_abi_version, rune_close, rune_free_string, rune_last_error, rune_open, rune_send,
    rune_set_callback, rune_version,
};
use rune_testkit::{MockEndpoint, Script};
use serde_json::{Value, json};

/// Time a test waits for a frame before failing, so a defect reports rather
/// than hangs.
const FRAME_TIMEOUT: Duration = Duration::from_secs(30);

/// What the callback does besides recording a frame.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Reaction {
    /// Only record.
    Record,
    /// Answer `_rune/tool/call` from inside the callback, as a C host would.
    AnswerToolCalls,
    /// Close the handle from inside the callback on the first response.
    CloseOnResponse,
}

/// Everything the callback sees. The callback must not panic, so it stores raw
/// text and the test parses it.
struct Frames {
    seen: Mutex<Vec<String>>,
    arrived: Condvar,
    reaction: Reaction,
    handle: AtomicPtr<RuneHandle>,
    /// Codes the calls made from inside the callback returned.
    inner_codes: Mutex<Vec<(&'static str, c_int)>>,
}

impl Frames {
    fn note(&self, label: &'static str, code: c_int) {
        if let Ok(mut codes) = self.inner_codes.lock() {
            codes.push((label, code));
        }
    }
}

unsafe extern "C" fn record(user: *mut c_void, frame: *const c_char) {
    // SAFETY: the tests register a pointer to a live `Frames` that outlives
    // the handle, and Rune passes a frame valid for this call.
    let frames = unsafe { &*user.cast::<Frames>() };
    // SAFETY: as above.
    let text = unsafe { CStr::from_ptr(frame) }
        .to_string_lossy()
        .into_owned();
    let handle = frames.handle.load(Ordering::SeqCst);
    match frames.reaction {
        Reaction::Record => {}
        Reaction::AnswerToolCalls => {
            let parsed: Option<Value> = serde_json::from_str(&text).ok();
            if let Some(request) = parsed.filter(|frame| frame["method"] == "_rune/tool/call") {
                let answer = json!({
                    "jsonrpc": "2.0",
                    "id": request["id"],
                    "result": {"content": [{"type": "text", "text": "answered inside"}]},
                })
                .to_string();
                let answer = CString::new(answer).unwrap_or_default();
                // SAFETY: the handle is live until the test closes it, which
                // happens after the prompt this call belongs to has finished.
                frames.note("send", unsafe { rune_send(handle, answer.as_ptr()) });
                // SAFETY: as above.
                frames.note("set_callback", unsafe {
                    rune_set_callback(handle, Some(record), user)
                });
            }
        }
        Reaction::CloseOnResponse => {
            if text.contains("\"result\"") && !handle.is_null() {
                frames.handle.store(ptr::null_mut(), Ordering::SeqCst);
                // SAFETY: the test makes no further call on this handle.
                unsafe { rune_close(handle) };
                frames.note("closed", RUNE_OK);
            }
        }
    }
    if let Ok(mut seen) = frames.seen.lock() {
        seen.push(text);
    }
    frames.arrived.notify_all();
}

/// Returns and frees this thread's last error message.
fn last_error() -> String {
    let raw = rune_last_error();
    assert!(!raw.is_null(), "an error was recorded");
    // SAFETY: a fresh string from rune_last_error, freed once below.
    let text = unsafe { CStr::from_ptr(raw) }
        .to_string_lossy()
        .into_owned();
    // SAFETY: as above.
    unsafe { rune_free_string(raw) };
    text
}

/// A host holding one handle against a scripted endpoint.
struct Host {
    handle: *mut RuneHandle,
    frames: Box<Frames>,
    mock: MockEndpoint,
    root: tempfile::TempDir,
}

impl Host {
    fn open(scripts: Vec<Script>, reaction: Reaction) -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(root.path().join("workspace")).expect("workspace");
        let mock = MockEndpoint::start(scripts);
        let options = json!({
            "baseUrl": mock.base_url(),
            "apiKey": "test-key",
            "model": "test/model",
            "workspace": root.path().join("workspace"),
            "mode": "ask",
            "stateDir": root.path(),
            "logFile": root.path().join("diagnostics.log"),
        });
        let options = CString::new(options.to_string()).unwrap();
        // SAFETY: a valid NUL-terminated string.
        let handle = unsafe { rune_open(options.as_ptr()) };
        assert!(!handle.is_null(), "rune_open failed: {}", last_error());
        let frames = Box::new(Frames {
            seen: Mutex::new(Vec::new()),
            arrived: Condvar::new(),
            reaction,
            handle: AtomicPtr::new(handle),
            inner_codes: Mutex::new(Vec::new()),
        });
        let user = ptr::from_ref::<Frames>(&frames).cast_mut().cast::<c_void>();
        // SAFETY: a live handle; `frames` outlives it.
        let code = unsafe { rune_set_callback(handle, Some(record), user) };
        assert_eq!(code, RUNE_OK);
        Self {
            handle,
            frames,
            mock,
            root,
        }
    }

    fn workspace(&self) -> std::path::PathBuf {
        self.root.path().join("workspace")
    }

    fn send_text(&self, text: &str) -> c_int {
        let text = CString::new(text).unwrap();
        // SAFETY: a live handle and a valid NUL-terminated string.
        unsafe { rune_send(self.handle, text.as_ptr()) }
    }

    fn request(&self, id: i64, method: &str, params: &Value) {
        let frame = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        assert_eq!(self.send_text(&frame.to_string()), RUNE_OK);
    }

    /// Every frame seen so far, parsed.
    fn frames(&self) -> Vec<Value> {
        self.frames
            .seen
            .lock()
            .unwrap()
            .iter()
            .map(|text| {
                serde_json::from_str(text)
                    .unwrap_or_else(|err| panic!("the callback got a non-frame `{text}`: {err}"))
            })
            .collect()
    }

    /// Waits for the first frame matching `wanted`.
    fn wait_for(&self, what: &str, wanted: impl Fn(&Value) -> bool) -> Value {
        let started = Instant::now();
        let mut seen = self.frames.seen.lock().unwrap();
        loop {
            let found = seen
                .iter()
                .filter_map(|text| serde_json::from_str::<Value>(text).ok())
                .find(|frame| wanted(frame));
            if let Some(frame) = found {
                return frame;
            }
            let remaining = FRAME_TIMEOUT.saturating_sub(started.elapsed());
            assert!(
                !remaining.is_zero(),
                "no {what} within {FRAME_TIMEOUT:?}: {seen:?}"
            );
            seen = self.frames.arrived.wait_timeout(seen, remaining).unwrap().0;
        }
    }

    fn response(&self, id: i64) -> Value {
        self.wait_for(&format!("response {id}"), |frame| {
            frame["id"] == id && frame.get("method").is_none()
        })
    }

    fn initialize(&self) -> Value {
        self.request(
            1,
            "initialize",
            &json!({"protocolVersion": 1, "clientCapabilities": {}}),
        );
        self.response(1)
    }

    fn open_session(&self) -> String {
        let initialized = self.initialize();
        assert_eq!(initialized["result"]["protocolVersion"], 1, "{initialized}");
        let tools = json!([{
            "name": "lookup_ticket",
            "description": "Look a ticket up in the tracker.",
            "readOnly": true,
            "inputSchema": {
                "type": "object",
                "properties": {"id": {"type": "string"}},
                "required": ["id"],
            },
        }]);
        self.request(
            2,
            "session/new",
            &json!({
                "cwd": self.workspace(),
                "mcpServers": [],
                "_meta": {"rune": {"tools": tools}},
            }),
        );
        let opened = self.response(2);
        opened["result"]["sessionId"]
            .as_str()
            .unwrap_or_else(|| panic!("no session id in {opened}"))
            .to_owned()
    }

    fn prompt(&self, id: i64, session: &str, text: &str) {
        self.request(
            id,
            "session/prompt",
            &json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]}),
        );
    }

    /// Closes the handle, returning how long it took.
    fn close(&mut self) -> Duration {
        let started = Instant::now();
        // SAFETY: a live handle, closed once.
        unsafe { rune_close(self.handle) };
        self.handle = ptr::null_mut();
        started.elapsed()
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: a live handle, closed once.
            unsafe { rune_close(self.handle) };
        }
    }
}

fn updates(frames: &[Value], tag: &str) -> Vec<Value> {
    frames
        .iter()
        .filter(|frame| {
            frame["method"] == "session/update" && frame["params"]["update"]["sessionUpdate"] == tag
        })
        .cloned()
        .collect()
}

#[test]
fn a_prompt_streams_updates_and_a_host_tool_is_answered_through_send() {
    let mut host = Host::open(
        vec![
            Script::tool_call("h1", "lookup_ticket", r#"{"id":"T-7"}"#),
            Script::text("found it"),
        ],
        Reaction::Record,
    );
    let initialized = host.initialize();
    assert_eq!(
        initialized["result"]["_meta"]["rune"]["toolCallMethod"], "_rune/tool/call",
        "{initialized}"
    );
    let session = host.open_session();
    host.prompt(3, &session, "check T-7");

    let call = host.wait_for("a host tool call", |frame| {
        frame["method"] == "_rune/tool/call"
    });
    assert_eq!(call["params"]["sessionId"], session.as_str());
    assert_eq!(call["params"]["name"], "lookup_ticket");
    assert_eq!(call["params"]["arguments"], json!({"id": "T-7"}));
    let answer = json!({
        "jsonrpc": "2.0",
        "id": call["id"],
        "result": {"content": [{"type": "text", "text": "host says hi"}]},
    });
    assert_eq!(host.send_text(&answer.to_string()), RUNE_OK);

    let answered = host.response(3);
    assert_eq!(answered["result"]["stopReason"], "end_turn", "{answered}");
    let frames = host.frames();
    let text: String = updates(&frames, "agent_message_chunk")
        .iter()
        .filter_map(|frame| frame["params"]["update"]["content"]["text"].as_str())
        .collect();
    assert_eq!(text, "found it");
    let finished = updates(&frames, "tool_call_update");
    assert!(
        finished
            .iter()
            .any(|frame| frame["params"]["update"]["status"] == "completed"),
        "{finished:?}"
    );
    let last = host.mock.last_body().expect("a model request");
    assert!(last.to_string().contains("host says hi"), "{last}");

    let took = host.close();
    assert!(took < Duration::from_secs(10), "close took {took:?}");
    let count = host.frames.seen.lock().unwrap().len();
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(host.frames.seen.lock().unwrap().len(), count);
}

#[test]
fn the_callback_can_answer_a_request_from_inside_itself() {
    let host = Host::open(
        vec![
            Script::tool_call("h1", "lookup_ticket", r#"{"id":"T-8"}"#),
            Script::text("done"),
        ],
        Reaction::AnswerToolCalls,
    );
    let session = host.open_session();
    host.prompt(3, &session, "check T-8");
    let answered = host.response(3);
    assert_eq!(answered["result"]["stopReason"], "end_turn", "{answered}");
    let last = host.mock.last_body().expect("a model request");
    assert!(last.to_string().contains("answered inside"), "{last}");
    assert_eq!(
        *host.frames.inner_codes.lock().unwrap(),
        [("send", RUNE_OK), ("set_callback", RUNE_ERR_STATE)]
    );
}

#[test]
fn close_ends_a_turn_that_waits_on_the_host() {
    let mut host = Host::open(
        vec![
            Script::tool_call("h1", "lookup_ticket", r#"{"id":"T-9"}"#),
            Script::text("never"),
        ],
        Reaction::Record,
    );
    let session = host.open_session();
    host.prompt(3, &session, "check T-9");
    host.wait_for("a host tool call", |frame| {
        frame["method"] == "_rune/tool/call"
    });
    let took = host.close();
    assert!(took < Duration::from_secs(15), "close took {took:?}");
    let count = host.frames.seen.lock().unwrap().len();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(host.frames.seen.lock().unwrap().len(), count);
}

#[test]
fn the_callback_can_close_its_own_handle() {
    let mut host = Host::open(vec![Script::text("x")], Reaction::CloseOnResponse);
    host.initialize();
    // The callback closed the handle; the test must not close it again.
    host.handle = ptr::null_mut();
    assert_eq!(
        *host.frames.inner_codes.lock().unwrap(),
        [("closed", RUNE_OK)]
    );
    let count = host.frames.seen.lock().unwrap().len();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(host.frames.seen.lock().unwrap().len(), count);
}

#[test]
fn null_and_malformed_arguments_are_refused() {
    // SAFETY: null is an accepted argument.
    assert!(unsafe { rune_open(ptr::null()) }.is_null());
    assert_eq!(last_error(), "options_json is null");

    let not_json = CString::new("{").unwrap();
    // SAFETY: a valid NUL-terminated string.
    assert!(unsafe { rune_open(not_json.as_ptr()) }.is_null());
    assert!(last_error().contains("options_json is not valid"));

    let not_utf8 = CString::new(vec![b'{', 0xff, b'}']).unwrap();
    // SAFETY: a valid NUL-terminated string.
    assert!(unsafe { rune_open(not_utf8.as_ptr()) }.is_null());
    assert!(last_error().contains("UTF-8"));

    let missing = CString::new(r#"{"baseUrl": "http://127.0.0.1:9/v1"}"#).unwrap();
    // SAFETY: a valid NUL-terminated string.
    assert!(unsafe { rune_open(missing.as_ptr()) }.is_null());
    assert!(last_error().contains("model"));

    let frame = CString::new(r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#).unwrap();
    // SAFETY: null handles are accepted arguments.
    unsafe {
        assert_eq!(rune_send(ptr::null_mut(), frame.as_ptr()), RUNE_ERR_NULL);
        assert_eq!(
            rune_set_callback(ptr::null_mut(), Some(record), ptr::null_mut()),
            RUNE_ERR_NULL
        );
        rune_close(ptr::null_mut());
        rune_free_string(ptr::null_mut());
    }

    let host = Host::open(vec![Script::text("x")], Reaction::Record);
    // SAFETY: a live handle; null frames are accepted arguments.
    assert_eq!(
        unsafe { rune_send(host.handle, ptr::null()) },
        RUNE_ERR_NULL
    );
    assert_eq!(last_error(), "frame_json is null");
    assert_eq!(host.send_text("{\"jsonrpc\":"), RUNE_ERR_JSON);
    assert!(last_error().contains("not valid JSON"));
    // SAFETY: a live handle and a valid NUL-terminated string.
    assert_eq!(
        unsafe { rune_send(host.handle, not_utf8.as_ptr()) },
        RUNE_ERR_UTF8
    );
    assert!(host.frames().is_empty(), "nothing reached the server");

    // Valid JSON that is not a request is the server's to answer.
    assert_eq!(host.send_text("[1,\n2]"), RUNE_OK);
    let refused = host.wait_for("an error response", |frame| frame.get("error").is_some());
    assert!(refused["id"].is_null(), "{refused}");

    // Without a callback nothing could be answered, so nothing is sent.
    // SAFETY: a live handle.
    assert_eq!(
        unsafe { rune_set_callback(host.handle, None, ptr::null_mut()) },
        RUNE_OK
    );
    assert_eq!(host.send_text(&frame.to_string_lossy()), RUNE_ERR_STATE);
    assert!(last_error().contains("callback"));
}

#[test]
fn version_and_abi_are_reported() {
    assert_eq!(rune_abi_version(), 1);
    // SAFETY: rune_version returns a static NUL-terminated string.
    let version = unsafe { CStr::from_ptr(rune_version()) };
    assert_eq!(version.to_str().unwrap(), env!("CARGO_PKG_VERSION"));
}

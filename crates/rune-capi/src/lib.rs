//! C ABI for running Rune sessions in process.
//!
//! A host opens a handle, registers a callback, and exchanges JSON-RPC
//! messages with the same protocol server `rune acp` runs over stdio. Nothing
//! here interprets the protocol: [`rune_send`] feeds the server's input and
//! every line the server writes reaches the callback as one message.
//!
//! The contract for each function, including who owns each pointer, is in
//! `include/rune.h`.

// The C boundary needs raw pointers and exported symbols. Every unsafe block
// carries its own SAFETY note.
#![allow(unsafe_code)]
#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used, clippy::panic))]

mod options;

use std::cell::{Cell, RefCell};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io::{self, BufRead, Read, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;

use rune_acp::Server;

pub use options::Options;

/// Version of this ABI. Raised whenever a signature or contract changes.
pub const ABI_VERSION: c_int = 1;

/// The call succeeded.
pub const RUNE_OK: c_int = 0;
/// A required pointer argument was null.
pub const RUNE_ERR_NULL: c_int = -1;
/// A string argument was not valid UTF-8.
pub const RUNE_ERR_UTF8: c_int = -2;
/// A string argument was not valid JSON.
pub const RUNE_ERR_JSON: c_int = -3;
/// The handle cannot do this now: it is closed, has no callback, or the call
/// came from inside its own callback where it would deadlock.
pub const RUNE_ERR_STATE: c_int = -4;
/// Rune panicked while handling the call. The handle should be closed.
pub const RUNE_ERR_PANIC: c_int = -5;

/// Receives one JSON-RPC message, NUL-terminated and borrowed for the call.
pub type RuneCallback = unsafe extern "C" fn(user: *mut c_void, frame_json: *const c_char);

thread_local! {
    static LAST_ERROR: RefCell<Option<CString>> = const { RefCell::new(None) };
    /// The sink whose callback this thread is running, by address; zero when none.
    static IN_CALLBACK: Cell<usize> = const { Cell::new(0) };
}

/// Records the message [`rune_last_error`] returns on this thread.
fn set_error(message: impl Into<String>) {
    let mut message = message.into();
    message.retain(|c| c != '\0');
    let message = CString::new(message).ok();
    LAST_ERROR.with(|slot| *slot.borrow_mut() = message);
}

/// Runs an entry point, turning a panic into `fallback` and an error message.
fn guard<T>(fallback: T, body: impl FnOnce() -> T) -> T {
    match catch_unwind(AssertUnwindSafe(body)) {
        Ok(value) => value,
        Err(payload) => {
            let detail = payload
                .downcast_ref::<&str>()
                .map(|text| (*text).to_owned())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "no message".to_owned());
            set_error(format!("rune panicked: {detail}"));
            fallback
        }
    }
}

/// Reads a borrowed C string argument.
///
/// # Safety
///
/// `raw` is null or points to a NUL-terminated string that stays valid and
/// unchanged for the returned lifetime.
unsafe fn read_str<'a>(raw: *const c_char, what: &str) -> Result<&'a str, c_int> {
    if raw.is_null() {
        set_error(format!("{what} is null"));
        return Err(RUNE_ERR_NULL);
    }
    // SAFETY: non-null, and the caller promises a NUL-terminated string that
    // outlives the borrow.
    let bytes = unsafe { CStr::from_ptr(raw) };
    bytes.to_str().map_err(|err| {
        set_error(format!("{what} is not valid UTF-8: {err}"));
        RUNE_ERR_UTF8
    })
}

/// A callback and the pointer the host asked to have passed back to it.
#[derive(Clone, Copy)]
struct Callback {
    function: RuneCallback,
    user: *mut c_void,
}

// SAFETY: the header requires the callback and its user pointer to be usable
// from any thread, since frames are delivered on Rune's threads.
unsafe impl Send for Callback {}

/// Where the server's output goes.
struct Sink {
    /// Held for the length of each delivery, so replacing or clearing the
    /// callback waits for a delivery in progress to return.
    callback: Mutex<Option<Callback>>,
    /// Bytes written since the last newline.
    partial: Mutex<Vec<u8>>,
    /// Set once the handle is closed; no delivery happens after that.
    closed: AtomicBool,
}

impl Sink {
    fn address(self: &Arc<Self>) -> usize {
        Arc::as_ptr(self) as usize
    }

    /// True when the calling thread is inside this sink's callback.
    fn is_current(self: &Arc<Self>) -> bool {
        IN_CALLBACK.with(Cell::get) == self.address()
    }

    fn deliver(self: &Arc<Self>, line: &[u8]) {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() || self.closed.load(Ordering::SeqCst) {
            return;
        }
        // JSON escapes every control character, so a frame never holds a NUL.
        let Ok(frame) = CString::new(line) else {
            return;
        };
        let slot = self.callback.lock().unwrap_or_else(PoisonError::into_inner);
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        let Some(callback) = *slot else {
            return;
        };
        let previous = IN_CALLBACK.with(|current| current.replace(self.address()));
        // SAFETY: the host registered this function for this user pointer and
        // promised it does not unwind. `frame` outlives the call.
        unsafe { (callback.function)(callback.user, frame.as_ptr()) };
        IN_CALLBACK.with(|current| current.set(previous));
        drop(slot);
    }
}

/// The server's output stream: whole lines go to the callback.
struct SinkWriter(Arc<Sink>);

impl Write for SinkWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let lines = {
            let mut partial = self
                .0
                .partial
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            partial.extend_from_slice(buf);
            let mut lines = Vec::new();
            while let Some(end) = partial.iter().position(|&byte| byte == b'\n') {
                let mut line: Vec<u8> = partial.drain(..=end).collect();
                line.pop();
                lines.push(line);
            }
            lines
        };
        for line in lines {
            self.0.deliver(&line);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The server's input stream, fed by [`rune_send`]. Ends when every sender is
/// dropped.
struct ChannelReader {
    receiver: Receiver<Vec<u8>>,
    current: Vec<u8>,
    position: usize,
}

impl Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let available = self.fill_buf()?;
        let count = available.len().min(buf.len());
        buf[..count].copy_from_slice(&available[..count]);
        self.consume(count);
        Ok(count)
    }
}

impl BufRead for ChannelReader {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        while self.position >= self.current.len() {
            match self.receiver.recv() {
                Ok(next) => {
                    self.current = next;
                    self.position = 0;
                }
                Err(_) => return Ok(&[]),
            }
        }
        Ok(&self.current[self.position..])
    }

    fn consume(&mut self, amount: usize) {
        self.position = self.position.saturating_add(amount).min(self.current.len());
    }
}

/// An open in-process server.
pub struct RuneHandle {
    input: Mutex<Option<Sender<Vec<u8>>>>,
    sink: Arc<Sink>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for RuneHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuneHandle").finish_non_exhaustive()
    }
}

impl RuneHandle {
    fn open(options: &str) -> Result<Self, String> {
        let config = Options::parse(options)?.into_config()?;
        let sink = Arc::new(Sink {
            callback: Mutex::new(None),
            partial: Mutex::new(Vec::new()),
            closed: AtomicBool::new(false),
        });
        let server = Server::new(config, SinkWriter(Arc::clone(&sink)))
            .map_err(|err| format!("could not start the server: {err}"))?;
        let server = Arc::new(server);
        let (sender, receiver) = channel();
        let reader = ChannelReader {
            receiver,
            current: Vec::new(),
            position: 0,
        };
        let thread = std::thread::Builder::new()
            .name("rune-capi".to_owned())
            .spawn(move || {
                // A panic here ends this connection only; the host sees it as
                // a server that stopped answering, and close still joins.
                let _ = catch_unwind(AssertUnwindSafe(|| server.run(reader)));
            })
            .map_err(|err| format!("could not start the server thread: {err}"))?;
        Ok(Self {
            input: Mutex::new(Some(sender)),
            sink,
            thread: Some(thread),
        })
    }

    fn send(&self, frame: &str) -> c_int {
        if let Err(err) = serde_json::from_str::<serde::de::IgnoredAny>(frame) {
            set_error(format!("the frame is not valid JSON: {err}"));
            return RUNE_ERR_JSON;
        }
        if self
            .sink
            .callback
            .try_lock()
            .is_ok_and(|callback| callback.is_none())
        {
            set_error("set a callback before sending, or no answer can be delivered");
            return RUNE_ERR_STATE;
        }
        // In valid JSON a line break can only be whitespace between tokens,
        // so a frame stays one line for the server's reader.
        let mut line: Vec<u8> = frame
            .bytes()
            .map(|byte| {
                if byte == b'\n' || byte == b'\r' {
                    b' '
                } else {
                    byte
                }
            })
            .collect();
        line.push(b'\n');
        let input = self.input.lock().unwrap_or_else(PoisonError::into_inner);
        if input
            .as_ref()
            .is_some_and(|sender| sender.send(line).is_ok())
        {
            RUNE_OK
        } else {
            set_error("the server is no longer running");
            RUNE_ERR_STATE
        }
    }

    fn set_callback(&self, callback: Option<Callback>) -> c_int {
        if self.sink.is_current() {
            set_error("rune_set_callback cannot be called from inside the handle's callback");
            return RUNE_ERR_STATE;
        }
        if self.sink.closed.load(Ordering::SeqCst) {
            set_error("the handle is closed");
            return RUNE_ERR_STATE;
        }
        *self
            .sink
            .callback
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = callback;
        RUNE_OK
    }

    fn close(mut self) {
        let inside = self.sink.is_current();
        if inside {
            // This thread holds the callback lock and may be the server's own
            // thread, so neither can be waited on. Stop deliveries and let the
            // server end on its own once its input closes.
            self.sink.closed.store(true, Ordering::SeqCst);
        }
        self.input
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if inside {
            return;
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let mut callback = self
            .sink
            .callback
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.sink.closed.store(true, Ordering::SeqCst);
        *callback = None;
    }
}

/// Starts an in-process server. Returns null on failure.
///
/// # Safety
///
/// `options_json` is null or a NUL-terminated string valid for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rune_open(options_json: *const c_char) -> *mut RuneHandle {
    guard(std::ptr::null_mut(), || {
        // SAFETY: forwarded from this function's contract.
        let Ok(options) = (unsafe { read_str(options_json, "options_json") }) else {
            return std::ptr::null_mut();
        };
        match RuneHandle::open(options) {
            Ok(handle) => Box::into_raw(Box::new(handle)),
            Err(message) => {
                set_error(message);
                std::ptr::null_mut()
            }
        }
    })
}

/// Sets the function every server message is delivered to; null clears it.
///
/// # Safety
///
/// `handle` is null or a live handle from [`rune_open`]. `callback`, when
/// set, may be called from any thread with `user` until it is replaced or the
/// handle is closed, and must not unwind.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rune_set_callback(
    handle: *mut RuneHandle,
    callback: Option<RuneCallback>,
    user: *mut c_void,
) -> c_int {
    guard(RUNE_ERR_PANIC, || {
        // SAFETY: the caller passes null or a live handle not being closed.
        let Some(handle) = (unsafe { handle.as_ref() }) else {
            set_error("handle is null");
            return RUNE_ERR_NULL;
        };
        handle.set_callback(callback.map(|function| Callback { function, user }))
    })
}

/// Hands one JSON-RPC message to the server.
///
/// # Safety
///
/// `handle` is null or a live handle from [`rune_open`]; `frame_json` is null
/// or a NUL-terminated string valid for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rune_send(handle: *mut RuneHandle, frame_json: *const c_char) -> c_int {
    guard(RUNE_ERR_PANIC, || {
        // SAFETY: the caller passes null or a live handle not being closed.
        let Some(handle) = (unsafe { handle.as_ref() }) else {
            set_error("handle is null");
            return RUNE_ERR_NULL;
        };
        // SAFETY: forwarded from this function's contract.
        match unsafe { read_str(frame_json, "frame_json") } {
            Ok(frame) => handle.send(frame),
            Err(code) => code,
        }
    })
}

/// Ends the server and frees the handle. Null is ignored.
///
/// # Safety
///
/// `handle` is null or a live handle from [`rune_open`], used by no other call
/// during or after this one.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rune_close(handle: *mut RuneHandle) {
    guard((), || {
        if handle.is_null() {
            return;
        }
        // SAFETY: the pointer came from Box::into_raw in rune_open and the
        // caller gives up every other use of it.
        let handle = unsafe { Box::from_raw(handle) };
        handle.close();
    });
}

/// Returns this thread's last error message, or null. Free it with
/// [`rune_free_string`].
#[unsafe(no_mangle)]
pub extern "C" fn rune_last_error() -> *mut c_char {
    guard(std::ptr::null_mut(), || {
        LAST_ERROR.with(|slot| {
            slot.borrow()
                .as_ref()
                .map_or(std::ptr::null_mut(), |message| message.clone().into_raw())
        })
    })
}

/// Frees a string Rune returned. Null is ignored.
///
/// # Safety
///
/// `text` is null or a string returned by [`rune_last_error`] that has not
/// been freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rune_free_string(text: *mut c_char) {
    guard((), || {
        if text.is_null() {
            return;
        }
        // SAFETY: the pointer came from CString::into_raw and is freed once.
        drop(unsafe { CString::from_raw(text) });
    });
}

/// Returns the library version as a static NUL-terminated string.
#[unsafe(no_mangle)]
pub extern "C" fn rune_version() -> *const c_char {
    concat!(env!("CARGO_PKG_VERSION"), "\0").as_ptr().cast()
}

/// Returns [`ABI_VERSION`].
#[unsafe(no_mangle)]
pub extern "C" fn rune_abi_version() -> c_int {
    ABI_VERSION
}

#[cfg(test)]
mod tests {
    use super::*;

    fn take_error() -> String {
        let raw = rune_last_error();
        assert!(!raw.is_null());
        // SAFETY: a fresh string from rune_last_error, freed once below.
        let text = unsafe { CStr::from_ptr(raw) }
            .to_string_lossy()
            .into_owned();
        // SAFETY: as above.
        unsafe { rune_free_string(raw) };
        text
    }

    #[test]
    fn a_panic_inside_an_entry_point_becomes_an_error_code() {
        let code = guard(RUNE_ERR_PANIC, || -> c_int { panic!("broken invariant") });
        assert_eq!(code, RUNE_ERR_PANIC);
        assert_eq!(take_error(), "rune panicked: broken invariant");
        let detail = String::from("owned message");
        let code = guard(RUNE_ERR_PANIC, || -> c_int { panic!("{detail}") });
        assert_eq!(code, RUNE_ERR_PANIC);
        assert_eq!(take_error(), "rune panicked: owned message");
        assert_eq!(guard(RUNE_ERR_PANIC, || RUNE_OK), RUNE_OK);
    }

    #[test]
    fn the_channel_reader_ends_when_the_sender_goes() {
        let (sender, receiver) = channel();
        let mut reader = ChannelReader {
            receiver,
            current: Vec::new(),
            position: 0,
        };
        sender.send(b"one\ntw".to_vec()).unwrap();
        sender.send(b"o\n".to_vec()).unwrap();
        drop(sender);
        let mut text = String::new();
        reader.read_to_string(&mut text).unwrap();
        assert_eq!(text, "one\ntwo\n");
    }

    #[test]
    fn the_sink_splits_writes_into_lines() {
        unsafe extern "C" fn collect(user: *mut c_void, frame: *const c_char) {
            // SAFETY: the test passes a live Mutex<Vec<String>> and a frame
            // valid for the call.
            let seen = unsafe { &*user.cast::<Mutex<Vec<String>>>() };
            // SAFETY: as above.
            let frame = unsafe { CStr::from_ptr(frame) };
            seen.lock()
                .unwrap()
                .push(frame.to_string_lossy().into_owned());
        }
        let seen: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let sink = Arc::new(Sink {
            callback: Mutex::new(Some(Callback {
                function: collect,
                user: std::ptr::from_ref(&seen).cast_mut().cast(),
            })),
            partial: Mutex::new(Vec::new()),
            closed: AtomicBool::new(false),
        });
        let mut writer = SinkWriter(Arc::clone(&sink));
        writer.write_all(b"{\"a\":1}\n{\"b\"").unwrap();
        writer.write_all(b":2}\r\n\n").unwrap();
        sink.closed.store(true, Ordering::SeqCst);
        writer.write_all(b"{\"c\":3}\n").unwrap();
        assert_eq!(*seen.lock().unwrap(), ["{\"a\":1}", "{\"b\":2}"]);
    }
}

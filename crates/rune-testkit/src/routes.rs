//! A fake server that answers by address.
//!
//! The scripted provider plays a conversation. This one plays a kind of
//! server: the test gives a function from a request to a reply, and reads back
//! afterwards everything that was asked.

use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

/// One request as it arrived.
#[derive(Clone, Debug)]
pub struct Asked {
    /// The method.
    pub method: String,
    /// The path with its query.
    pub path: String,
    /// Headers, names in lower case.
    pub headers: Vec<(String, String)>,
    /// The body as text.
    pub body: String,
}

impl Asked {
    /// The method and path, such as `GET /v1/models`.
    #[must_use]
    pub fn line(&self) -> String {
        format!("{} {}", self.method, self.path)
    }

    /// A header's value.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(known, _)| known == name)
            .map(|(_, value)| value.as_str())
    }

    /// The body as JSON, or null when it is none.
    #[must_use]
    pub fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).unwrap_or_default()
    }
}

/// What to answer.
#[derive(Clone, Debug)]
pub struct Reply {
    status: u16,
    content_type: &'static str,
    /// More headers, each with its line end.
    headers: String,
    body: String,
}

impl Reply {
    /// The same reply with one more header.
    #[must_use]
    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        let _ = write!(self.headers, "{name}: {value}\r\n");
        self
    }

    /// A JSON document.
    #[must_use]
    pub fn json(value: &serde_json::Value) -> Self {
        Self {
            status: 200,
            content_type: "application/json",
            headers: String::new(),
            body: value.to_string(),
        }
    }

    /// An error status with a JSON body.
    #[must_use]
    pub fn error(status: u16, value: &serde_json::Value) -> Self {
        Self {
            status,
            ..Self::json(value)
        }
    }

    /// A page of the web, as a network that wants a sign-in answers with.
    #[must_use]
    pub fn page(html: &str) -> Self {
        Self {
            content_type: "text/html; charset=utf-8",
            body: html.into(),
            ..Self::json(&serde_json::Value::Null)
        }
    }

    /// The answer of a server that has nothing at this address.
    #[must_use]
    pub fn missing() -> Self {
        Self::error(404, &serde_json::json!({ "error": "not found" }))
    }

    /// Server-sent events, one for each value.
    #[must_use]
    pub fn events(events: &[serde_json::Value]) -> Self {
        let mut body = String::new();
        for event in events {
            // Every dialect that names its events names them in the data too.
            if let Some(kind) = event.get("type").and_then(serde_json::Value::as_str) {
                let _ = writeln!(body, "event: {kind}");
            }
            let _ = write!(body, "data: {event}\n\n");
        }
        Self {
            status: 200,
            content_type: "text/event-stream",
            headers: String::new(),
            body,
        }
    }

    /// A chat completion that streams `text` in these pieces and stops.
    #[must_use]
    pub fn chat(pieces: &[&str], usage: &serde_json::Value) -> Self {
        let mut events: Vec<serde_json::Value> = pieces
            .iter()
            .map(|piece| serde_json::json!({"choices":[{"index":0,"delta":{"content":piece}}]}))
            .collect();
        events.push(serde_json::json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}));
        events.push(serde_json::json!({"choices":[],"usage":usage}));
        let mut reply = Self::events(&events);
        reply.body.push_str("data: [DONE]\n\n");
        reply
    }
}

/// A server answering with a function until it is dropped.
#[derive(Debug)]
pub struct RouteServer {
    port: u16,
    stop: Arc<AtomicBool>,
    asked: Arc<Mutex<Vec<Asked>>>,
}

impl RouteServer {
    /// Starts the server on a free port of this machine.
    ///
    /// # Panics
    ///
    /// Panics when no port can be bound, which no test can go on without.
    #[must_use]
    pub fn start(answer: impl Fn(&Asked) -> Reply + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
        let port = listener.local_addr().expect("a bound address").port();
        let stop = Arc::new(AtomicBool::new(false));
        let asked = Arc::new(Mutex::new(Vec::new()));
        let answer = Arc::new(answer);
        let (stopping, seen) = (Arc::clone(&stop), Arc::clone(&asked));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stopping.load(Ordering::Acquire) {
                    return;
                }
                let Ok(stream) = stream else { continue };
                let (answer, seen) = (Arc::clone(&answer), Arc::clone(&seen));
                std::thread::spawn(move || {
                    let _ = serve(&stream, answer.as_ref(), &seen);
                });
            }
        });
        Self { port, stop, asked }
    }

    /// The server's address without a path.
    #[must_use]
    pub fn address(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Every request so far, in the order they arrived.
    #[must_use]
    pub fn asked(&self) -> Vec<Asked> {
        self.asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The method and path of every request so far.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        self.asked().iter().map(Asked::line).collect()
    }
}

impl Drop for RouteServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Wakes the accepting thread so it can see that it should end.
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }
}

/// Ends an answer so that all of it arrives.
///
/// A connection closed right behind its last bytes can lose them on a busy
/// machine. So the end is said first, and the client's own is waited for.
pub(crate) fn finish(mut stream: &TcpStream) -> std::io::Result<()> {
    stream.flush()?;
    stream.shutdown(std::net::Shutdown::Write)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut rest = [0; 512];
    while stream.read(&mut rest)? > 0 {}
    Ok(())
}

fn serve(
    stream: &TcpStream,
    answer: &(dyn Fn(&Asked) -> Reply + Send + Sync),
    seen: &Mutex<Vec<Asked>>,
) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    // One handle for both directions: on Windows the end said on one of two can
    // get lost.
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(());
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();
    let mut headers = Vec::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let Some((name, value)) = line.trim_end().split_once(':') else {
            break;
        };
        headers.push((name.to_ascii_lowercase(), value.trim().to_owned()));
    }
    let length = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .and_then(|(_, value)| value.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0_u8; length];
    reader.read_exact(&mut body)?;
    let request = Asked {
        method,
        path,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    };
    let reply = answer(&request);
    seen.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(request);
    let mut out = stream;
    write!(
        out,
        "HTTP/1.1 {} Status\r\ncontent-type: {}\r\n{}content-length: {}\r\nconnection: close\r\n\r\n{}",
        reply.status,
        reply.content_type,
        reply.headers,
        reply.body.len(),
        reply.body
    )?;
    finish(stream)
}

//! The proxy one command connects to.
//!
//! It takes `CONNECT` and plain HTTP requests, one to a connection, and makes
//! every decision before it opens a connection of its own.

use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use camino::{Utf8Path, Utf8PathBuf};
use rune_core::hosts::{Host, HostList, split_port};

use super::relay::{Stream, pass, start};
use super::{Hosts, Refusal, Refused, Upstream, Way, lock};

// The one place outside Rune's own clients that opens connections, and only
// for a command, to a host its user named.
type Server = std::net::TcpStream;

/// What a command connects with. Its network is its own on Linux, so the only
/// thing both sides can reach there is a file.
#[cfg(target_os = "linux")]
type Client = std::os::unix::net::UnixStream;
#[cfg(target_os = "linux")]
type Listener = std::os::unix::net::UnixListener;
#[cfg(not(target_os = "linux"))]
type Client = std::net::TcpStream;
#[cfg(not(target_os = "linux"))]
type Listener = std::net::TcpListener;

/// Most connections of one command at a time.
const MOST_CONNECTIONS: usize = 128;

/// Longest head of a request or an answer.
const HEAD_BYTES: usize = 64 * 1024;

/// How long a head may take to arrive.
const HEAD_LIMIT: Duration = Duration::from_secs(30);

/// How long one address may take to answer.
const CONNECT_LIMIT: Duration = Duration::from_secs(15);

/// Most refusals remembered; a command that asks for more says nothing new.
const MOST_REFUSED: usize = 16;

/// The proxy of one command. Dropping it ends every connection it holds.
#[derive(Debug)]
pub struct Gate {
    way: Way,
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    hosts: Arc<Hosts>,
    /// What this command may reach besides.
    once: HostList,
    refused: Mutex<Vec<Refused>>,
    ended: AtomicBool,
    /// The open connections, to end them with the command.
    open: Mutex<Vec<Connection>>,
    next: AtomicU64,
}

/// A command's side of a connection, and the other one once there is one.
#[derive(Debug)]
struct Connection {
    number: u64,
    client: Arc<Client>,
    server: Option<Arc<Server>>,
}

impl Gate {
    /// Opens a gate for one command.
    ///
    /// # Errors
    /// Returns the operating system's error when it cannot be listened on.
    pub fn open(hosts: &Arc<Hosts>, once: HostList) -> io::Result<Self> {
        let (listener, port, socket) = listen()?;
        let local = once.names_this_machine() || lock(&hosts.allowed).names_this_machine();
        let gate = Self {
            way: Way {
                port,
                socket,
                program: hosts.program.clone(),
                local,
            },
            inner: Arc::new(Inner {
                hosts: Arc::clone(hosts),
                once,
                refused: Mutex::default(),
                ended: AtomicBool::new(false),
                open: Mutex::default(),
                next: AtomicU64::new(0),
            }),
        };
        let inner = Arc::clone(&gate.inner);
        start(move || inner.accept(&listener))?;
        Ok(gate)
    }

    /// How the command's sandbox leads to this gate.
    #[must_use]
    pub const fn way(&self) -> &Way {
        &self.way
    }

    /// The connections refused so far, each once.
    #[must_use]
    pub fn refused(&self) -> Vec<Refused> {
        lock(&self.inner.refused).clone()
    }

    fn wake(&self) -> io::Result<Client> {
        #[cfg(target_os = "linux")]
        let woken = Client::connect(self.way.socket.as_deref().unwrap_or(Utf8Path::new("")));
        #[cfg(not(target_os = "linux"))]
        let woken = Client::connect(("127.0.0.1", self.way.port));
        woken
    }
}

impl Drop for Gate {
    fn drop(&mut self) {
        self.inner.ended.store(true, Ordering::SeqCst);
        for open in std::mem::take(&mut *lock(&self.inner.open)) {
            open.client.end(Shutdown::Both);
            if let Some(server) = open.server {
                server.end(Shutdown::Both);
            }
        }
        // The thread waits for a connection, so it is given one.
        let _ = self.wake();
        if let Some(folder) = self.way.socket.as_deref().and_then(Utf8Path::parent) {
            let _ = std::fs::remove_dir_all(folder);
        }
    }
}

/// Listens in a new folder only this user can open. It is in `/tmp`, which a
/// sandboxed command does not see, and where the path of a socket is short
/// enough.
#[cfg(target_os = "linux")]
fn listen() -> io::Result<(Listener, u16, Option<Utf8PathBuf>)> {
    use std::os::unix::fs::DirBuilderExt as _;
    static MADE: AtomicU64 = AtomicU64::new(0);
    let mut left = 1000_u32;
    loop {
        let number = MADE.fetch_add(1, Ordering::Relaxed);
        let folder = format!("/tmp/rune-gate-{}-{number}", std::process::id());
        let made = std::fs::DirBuilder::new().mode(0o700).create(&folder);
        left = left.saturating_sub(1);
        match made {
            Ok(()) => {
                let socket = Utf8PathBuf::from(folder).join("gate");
                let listener = Listener::bind(&socket)?;
                return Ok((listener, super::INSIDE_PORT, Some(socket)));
            }
            // Left by an earlier process with this number.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists && left > 0 => {}
            Err(error) => return Err(error),
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn listen() -> io::Result<(Listener, u16, Option<Utf8PathBuf>)> {
    let listener = Listener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port();
    Ok((listener, port, None))
}

/// What a request asks for.
struct Request {
    host: Host,
    port: u16,
    /// The head to send on; `None` for `CONNECT`.
    head: Option<Head>,
}

struct Head {
    method: String,
    path: String,
    version: String,
    /// The other lines, without those that concern a proxy.
    lines: String,
}

impl Inner {
    fn accept(self: &Arc<Self>, listener: &Listener) {
        loop {
            let accepted = listener.accept();
            if self.ended.load(Ordering::SeqCst) {
                return;
            }
            let Ok((client, _)) = accepted else {
                // Out of descriptors, say: the next try may do better.
                std::thread::sleep(Duration::from_millis(20));
                continue;
            };
            let client = Arc::new(client);
            let number = self.next.fetch_add(1, Ordering::Relaxed);
            {
                let mut open = lock(&self.open);
                if open.len() >= MOST_CONNECTIONS {
                    continue;
                }
                open.push(Connection {
                    number,
                    client: Arc::clone(&client),
                    server: None,
                });
            }
            let inner = Arc::clone(self);
            let served = start(move || {
                inner.serve(&client, number);
                inner.close(number);
            });
            if served.is_err() {
                self.close(number);
            }
        }
    }

    fn serve(&self, client: &Arc<Client>, number: u64) {
        client.limit(Some(HEAD_LIMIT));
        let Ok((head, rest)) = read_head(&mut &**client) else {
            return;
        };
        let Some(request) = Request::parse(&head) else {
            answer(client, "400 Rune: this is not a request a proxy can take");
            return;
        };
        let server = self.reach(&request).and_then(|mut server| {
            let sent = request.head.as_ref().map_or(Ok(()), |head| {
                server.write_all(
                    head.on_the_wire(&request, self.hands_on(&request))
                        .as_bytes(),
                )
            });
            sent.and_then(|()| server.write_all(&rest))
                .map_err(|error| Refusal::Failed(error.kind().to_string()))?;
            Ok(server)
        });
        let server = match server {
            Ok(server) => server,
            Err(why) => {
                let refused = Refused {
                    host: request.host,
                    port: request.port,
                    why,
                };
                let status = if matches!(refused.why, Refusal::Failed(_)) {
                    "502"
                } else {
                    "403"
                };
                let answered = format!("{status} Rune: {refused}");
                // Known before the command hears of it and perhaps ends.
                {
                    let mut known = lock(&self.refused);
                    if known.len() < MOST_REFUSED && !known.contains(&refused) {
                        known.push(refused);
                    }
                }
                answer(client, &answered);
                return;
            }
        };
        if request.head.is_none()
            && (&**client)
                .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                .is_err()
        {
            return;
        }
        client.limit(None);
        let server = Arc::new(server);
        // Recorded before the flag is read: either the drop finds it here, or
        // the flag is already set.
        if let Some(entry) = lock(&self.open)
            .iter_mut()
            .find(|open| open.number == number)
        {
            entry.server = Some(Arc::clone(&server));
        }
        if self.ended.load(Ordering::SeqCst) {
            return;
        }
        pass(client, &server);
    }

    fn close(&self, number: u64) {
        lock(&self.open).retain(|open| open.number != number);
    }

    /// The outside proxy that is handed a plain request as it is, if any.
    fn hands_on(&self, request: &Request) -> Option<&Upstream> {
        let proxy = self.hosts.outside.proxy_for(&request.host, false);
        proxy.and_then(|proxy| proxy.as_ref().ok())
    }

    /// Decides about a host and connects to it.
    fn reach(&self, request: &Request) -> Result<Server, Refusal> {
        let Request { host, port, head } = request;
        // Before any lookup: a name can carry a message to whoever answers
        // for it.
        if !self.hosts.allows(&self.once, host, *port) {
            return Err(Refusal::Unlisted);
        }
        match self.hosts.outside.proxy_for(host, head.is_none()) {
            None => {
                let addresses = self.look_up(host, *port)?;
                let good: Vec<SocketAddr> = addresses
                    .iter()
                    .filter(|address| self.hosts.leads_to(&self.once, host, address.ip(), *port))
                    .copied()
                    .collect();
                match addresses.first() {
                    Some(first) if good.is_empty() => Err(Refusal::Inward(first.ip())),
                    _ => connect(&good),
                }
            }
            Some(Err(reason)) => Err(Refusal::Failed(reason.clone())),
            Some(Ok(proxy)) => {
                let mut server = connect(&self.look_up(&proxy.host, proxy.port)?)?;
                if head.is_none() {
                    ask_upstream(&mut server, proxy, host, *port)?;
                }
                Ok(server)
            }
        }
    }

    fn look_up(&self, host: &Host, port: u16) -> Result<Vec<SocketAddr>, Refusal> {
        let addresses = match host {
            Host::Address(address) => vec![(*address, port).into()],
            // Said by this machine and nobody else.
            _ if host.is_localhost() => vec![
                (std::net::Ipv4Addr::LOCALHOST, port).into(),
                (std::net::Ipv6Addr::LOCALHOST, port).into(),
            ],
            Host::Name(name) => (self.hosts.resolver)(name, port).unwrap_or_default(),
        };
        if addresses.is_empty() {
            return Err(Refusal::Failed("the name has no address".to_owned()));
        }
        Ok(addresses)
    }
}

fn connect(addresses: &[SocketAddr]) -> Result<Server, Refusal> {
    let mut last = io::ErrorKind::AddrNotAvailable;
    for address in addresses {
        match Server::connect_timeout(address, CONNECT_LIMIT) {
            Ok(server) => {
                let _ = server.set_nodelay(true);
                return Ok(server);
            }
            Err(error) => last = error.kind(),
        }
    }
    Err(Refusal::Failed(last.to_string()))
}

/// Has the outside proxy open the connection.
fn ask_upstream(
    server: &mut Server,
    proxy: &Upstream,
    host: &Host,
    port: u16,
) -> Result<(), Refusal> {
    let failed = |error: io::Error| Refusal::Failed(error.kind().to_string());
    let login = login_line(proxy.login.as_deref());
    let ask = format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n{login}\r\n");
    server.write_all(ask.as_bytes()).map_err(failed)?;
    server.limit(Some(HEAD_LIMIT));
    let (head, rest) = read_head(server).map_err(failed)?;
    server.limit(None);
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|status| status.parse::<u16>().ok());
    match status {
        // Nothing may follow yet: the client speaks first.
        Some(200..=299) if rest.is_empty() => Ok(()),
        Some(status) => Err(Refusal::Failed(format!(
            "the proxy of this machine answered {status}"
        ))),
        None => Err(Refusal::Failed(
            "the proxy of this machine gave no answer".to_owned(),
        )),
    }
}

fn login_line(login: Option<&str>) -> String {
    login.map_or_else(String::new, |login| {
        format!("Proxy-Authorization: {login}\r\n")
    })
}

/// Reads up to the empty line that ends a head, and returns what came after it
/// too.
fn read_head(stream: &mut impl Read) -> io::Result<(String, Vec<u8>)> {
    let mut seen = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        if let Some(at) = seen.windows(4).position(|window| window == b"\r\n\r\n") {
            let rest = seen.split_off(at.saturating_add(4));
            seen.truncate(at);
            let head = String::from_utf8(seen).map_err(io::Error::other)?;
            return Ok((head, rest));
        }
        let read = stream.read(&mut chunk)?;
        if read == 0 || seen.len() > HEAD_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        seen.extend(chunk.iter().take(read));
    }
}

/// Answers a request that goes nowhere. The reason stands in the first line,
/// which is the part many programs show.
fn answer(mut client: &Client, status: &str) {
    let body = status.get(4..).unwrap_or_default();
    let sent = write!(
        client,
        "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}\n",
        body.len().saturating_add(1)
    );
    if sent.is_ok() {
        client.end(Shutdown::Write);
        // Closing with something unread would take the answer back.
        client.limit(Some(Duration::from_secs(1)));
        let _ = io::copy(&mut client.take(HEAD_BYTES as u64), &mut io::sink());
    }
}

impl Request {
    /// Reads a head. `None` for one that says something other than one plain
    /// request for one host.
    fn parse(head: &str) -> Option<Self> {
        let mut lines = head.split("\r\n");
        let mut words = lines.next()?.split(' ');
        let (method, target, version) = (words.next()?, words.next()?, words.next()?);
        let plain = |text: &str| text.bytes().all(|byte| byte.is_ascii_graphic());
        if words.next().is_some()
            || method.is_empty()
            || !plain(method)
            || !plain(target)
            || !matches!(version, "HTTP/1.1" | "HTTP/1.0")
        {
            return None;
        }
        if method == "CONNECT" {
            let (host, port) = split_port(target)?;
            return Some(Self {
                host: Host::parse(host)?,
                port: port?,
                head: None,
            });
        }
        let scheme = target.get(..7)?;
        if !scheme.eq_ignore_ascii_case("http://") {
            return None;
        }
        let rest = target.get(7..)?;
        let (authority, path) = rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
        let (host, port) = split_port(authority)?;
        // A connection carries one request, so that the next one is decided
        // about too.
        let mut dropped = vec![
            "host",
            "connection",
            "proxy-connection",
            "proxy-authorization",
            "keep-alive",
        ];
        for line in lines.clone() {
            let (name, value) = line.split_once(':')?;
            // No line folding and no stray line ends: a server might read them
            // another way than this does.
            if name.is_empty()
                || !plain(name)
                || value
                    .bytes()
                    .any(|byte| byte.is_ascii_control() && byte != b'\t')
            {
                return None;
            }
            if name.eq_ignore_ascii_case("connection") {
                dropped.extend(value.split(',').map(str::trim));
            }
        }
        let mut kept = String::new();
        for line in lines {
            let name = line.split(':').next().unwrap_or_default();
            if !dropped.iter().any(|gone| name.eq_ignore_ascii_case(gone)) {
                kept.push_str(line);
                kept.push_str("\r\n");
            }
        }
        Some(Self {
            host: Host::parse(host)?,
            port: port.unwrap_or(80),
            head: Some(Head {
                method: method.to_owned(),
                path: if path.starts_with('/') {
                    path.to_owned()
                } else {
                    format!("/{path}")
                },
                version: version.to_owned(),
                lines: kept,
            }),
        })
    }
}

impl Head {
    /// The head as the server gets it, or `outside`, the proxy it
    /// goes through.
    fn on_the_wire(&self, request: &Request, outside: Option<&Upstream>) -> String {
        let place = if request.port == 80 {
            request.host.to_string()
        } else {
            format!("{}:{}", request.host, request.port)
        };
        let mut head = format!("{} ", self.method);
        if outside.is_some() {
            head.push_str("http://");
            head.push_str(&place);
        }
        head.push_str(&self.path);
        head.push(' ');
        head.push_str(&self.version);
        // The name that was checked, whatever the request said.
        head.push_str("\r\nHost: ");
        head.push_str(&place);
        head.push_str("\r\nConnection: close\r\n");
        head.push_str(&login_line(
            outside.and_then(|proxy| proxy.login.as_deref()),
        ));
        head.push_str(&self.lines);
        head.push_str("\r\n");
        head
    }
}

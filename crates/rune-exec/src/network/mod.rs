//! Letting a command reach the hosts its user named, and no other.
//!
//! The sandbox leaves such a command one place to connect to: a [`Gate`], a
//! small proxy in this process that is made for that command and ends with it.
//! The gate checks the name, looks it up itself, checks the address and then
//! connects to that very address, so what was checked is what is used. It does
//! not look into an encrypted connection.
//!
//! A program that does not use the proxy named in its environment reaches
//! nothing at all.

mod gate;
mod relay;

use std::collections::BTreeMap;
use std::io;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs as _};
use std::sync::{Mutex, MutexGuard, PoisonError};

use camino::{Utf8Path, Utf8PathBuf};
use rune_core::hosts::{Host, HostList};

pub use gate::Gate;
#[cfg(target_os = "linux")]
use relay::INSIDE_PORT;
#[cfg(target_os = "linux")]
pub use relay::run_step;

/// What holding a command to its hosts does not do, one statement each.
pub const NOT_CHECKED: [&str; 3] = [
    "a program that does not use the proxy in HTTP_PROXY and HTTPS_PROXY reaches nothing",
    "what is sent to a listed host is not looked at, and such a host may pass it on",
    "a listed name never leads to this machine or a private network; list that address itself",
];

/// Looks a name up.
pub type Resolver = dyn Fn(&str, u16) -> io::Result<Vec<SocketAddr>> + Send + Sync;

/// Why a connection was not made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The host is not on the list.
    Unlisted,
    /// Every address of the host is this machine's or a private network's.
    Inward(IpAddr),
    /// The host is allowed and could not be reached.
    Failed(String),
}

/// A connection a command asked for and did not get.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refused {
    /// The host.
    pub host: Host,
    /// The port.
    pub port: u16,
    /// Why.
    pub why: Refusal,
}

impl std::fmt::Display for Refused {
    /// Everything shown here was read as a host or a number, so none of it can
    /// carry text of the command's own.
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { host, port, why } = self;
        match why {
            Refusal::Unlisted => write!(out, "{host}:{port} is not in network_hosts"),
            Refusal::Inward(address) => write!(
                out,
                "{host}:{port} leads to {address}, on this machine or a private network, and that \
                 address is not in network_hosts"
            ),
            Refusal::Failed(reason) => write!(out, "{host}:{port} was not reached: {reason}"),
        }
    }
}

/// What the commands of one session may reach.
///
/// Sessions of one process each have their own, so an answer given in one
/// says nothing about another.
pub struct Hosts {
    /// What the user's configuration lists, with what they allowed since.
    allowed: Mutex<HostList>,
    /// Hosts the user said no to, which are not asked about again.
    declined: Mutex<Vec<(Host, u16)>>,
    /// The proxy this machine itself has to use.
    outside: Outside,
    resolver: Box<Resolver>,
    /// This program, which the Linux sandbox starts once more inside.
    program: Utf8PathBuf,
}

impl std::fmt::Debug for Hosts {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.debug_struct("Hosts")
            .field("allowed", &self.allowed)
            .finish_non_exhaustive()
    }
}

impl Hosts {
    /// Builds the hosts of one session. `variables` are this process's own,
    /// where an outside proxy is named.
    #[must_use]
    pub fn new(
        allowed: HostList,
        program: Utf8PathBuf,
        variables: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        Self {
            allowed: Mutex::new(allowed),
            declined: Mutex::default(),
            outside: Outside::from_variables(variables),
            resolver: Box::new(|name, port| Ok((name, port).to_socket_addrs()?.collect())),
            program,
        }
    }

    /// Looks names up another way.
    #[must_use]
    pub fn with_resolver(mut self, resolver: Box<Resolver>) -> Self {
        self.resolver = resolver;
        self
    }

    /// Allows a host for the rest of the session.
    pub fn allow(&self, host: Host, port: u16) {
        lock(&self.allowed).add_host(host, port);
    }

    /// Records that the user does not want this host reached.
    pub fn decline(&self, host: Host, port: u16) {
        lock(&self.declined).push((host, port));
    }

    /// Whether the user said no to this host in this session.
    #[must_use]
    pub fn declined(&self, host: &Host, port: u16) -> bool {
        lock(&self.declined)
            .iter()
            .any(|(known, at)| known == host && *at == port)
    }

    /// Whether `host` may be reached, by the session or this command alone.
    fn allows(&self, once: &HostList, host: &Host, port: u16) -> bool {
        once.allows(host, port) || lock(&self.allowed).allows(host, port)
    }

    fn leads_to(&self, once: &HostList, host: &Host, address: IpAddr, port: u16) -> bool {
        // The machine's public addresses are its own too.
        let own = is_own(address);
        let leads = |list: &HostList| {
            list.leads_to(host, address, port)
                && (!own || list.allows(&Host::Address(address), port))
        };
        leads(once) || leads(&lock(&self.allowed))
    }
}

/// Whether an address is one of this machine's: a connection to it would come
/// from the same address.
fn is_own(address: IpAddr) -> bool {
    !address.is_loopback() && address_towards(address) == Some(address)
}

/// This machine's address in the network around it, when there is one.
#[cfg(any(windows, test))]
pub(crate) fn own_address() -> Option<IpAddr> {
    // An address reserved for documentation, so never this machine's.
    address_towards(std::net::Ipv4Addr::new(192, 0, 2, 1).into())
        .filter(|address| !address.is_loopback())
}

/// The address a connection to `address` would come from. Asking sends nothing.
fn address_towards(address: IpAddr) -> Option<IpAddr> {
    let any: IpAddr = if address.is_ipv4() {
        std::net::Ipv4Addr::UNSPECIFIED.into()
    } else {
        std::net::Ipv6Addr::UNSPECIFIED.into()
    };
    let socket = std::net::UdpSocket::bind((any, 0)).ok()?;
    socket.connect((address, 9)).ok()?;
    socket.local_addr().ok().map(|local| local.ip())
}

/// A proxy the machine has to use, `http://` only.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Upstream {
    host: Host,
    port: u16,
    /// The value of the header that signs in to it.
    login: Option<String>,
}

/// The proxies this machine's own environment names.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Outside {
    /// For encrypted connections and for plain ones; `Err` holds what kind of
    /// proxy it is when it is one the gate cannot use.
    secure: Option<Result<Upstream, String>>,
    plain: Option<Result<Upstream, String>>,
    /// Hosts reached without it.
    direct: Vec<String>,
}

impl Outside {
    fn from_variables(variables: &dyn Fn(&str) -> Option<String>) -> Self {
        let first = |names: &[&str]| {
            names
                .iter()
                .find_map(|name| variables(name).filter(|value| !value.trim().is_empty()))
        };
        let direct = first(&["NO_PROXY", "no_proxy"]).unwrap_or_default();
        Self {
            secure: first(&["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"])
                .map(|value| Upstream::parse(&value)),
            plain: first(&["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"])
                .map(|value| Upstream::parse(&value)),
            direct: direct
                .split(',')
                .map(|entry| {
                    entry
                        .trim()
                        .trim_start_matches("*.")
                        .trim_start_matches('.')
                })
                .filter(|entry| !entry.is_empty())
                .map(str::to_ascii_lowercase)
                .collect(),
        }
    }

    /// The proxy a connection has to go through, if any.
    fn proxy_for(&self, host: &Host, secure: bool) -> Option<&Result<Upstream, String>> {
        let chosen = if secure { &self.secure } else { &self.plain }.as_ref()?;
        let local =
            host.is_localhost() || matches!(host, Host::Address(address) if address.is_loopback());
        let name = match host {
            Host::Name(name) => name.clone(),
            Host::Address(address) => address.to_string(),
        };
        let direct = self.direct.iter().any(|entry| {
            entry == "*"
                || name == *entry
                || name
                    .strip_suffix(entry.as_str())
                    .is_some_and(|front| front.ends_with('.'))
        });
        (!local && !direct).then_some(chosen)
    }
}

impl Upstream {
    fn parse(value: &str) -> Result<Self, String> {
        let value = value.trim();
        let (scheme, rest) = value.split_once("://").unwrap_or(("http", value));
        if !scheme.eq_ignore_ascii_case("http") {
            return Err(format!(
                "the proxy of this machine is not an http:// one, and Rune cannot pass a command's \
                 connection to it ({})",
                scheme.escape_debug()
            ));
        }
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        let (login, place) = authority
            .rsplit_once('@')
            .map_or((None, authority), |(login, place)| (Some(login), place));
        let (host, port) = rune_core::hosts::split_port(place)
            .and_then(|(host, port)| Some((Host::parse(host)?, port.unwrap_or(80))))
            .ok_or("the proxy of this machine has no usable address")?;
        Ok(Self {
            host,
            port,
            login: login.map(|login| format!("Basic {}", base64(&percent_decoded(login)))),
        })
    }
}

fn percent_decoded(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let Some((&first, after)) = rest.split_first() {
        let code = after
            .get(..2)
            .filter(|_| first == b'%')
            .and_then(|digits| std::str::from_utf8(digits).ok())
            .and_then(|digits| u8::from_str_radix(digits, 16).ok());
        out.push(code.unwrap_or(first));
        rest = if code.is_some() {
            after.get(2..).unwrap_or_default()
        } else {
            after
        };
    }
    out
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let at = |index: usize| u32::from(chunk.get(index).copied().unwrap_or(0));
        let group = at(0) << 16 | at(1) << 8 | at(2);
        for (index, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            out.push(if index <= chunk.len() {
                char::from(ALPHABET[(group >> shift & 63) as usize])
            } else {
                '='
            });
        }
    }
    out
}

/// How a command's sandbox lets it reach its gate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Way {
    /// The port of 127.0.0.1 the command connects to.
    pub port: u16,
    /// The socket that port is passed on to from inside the Linux sandbox,
    /// which has a network of its own.
    pub socket: Option<Utf8PathBuf>,
    /// This program.
    pub program: Utf8PathBuf,
    /// Whether the command may want a server of this machine, which it then
    /// has to ask the gate for.
    local: bool,
}

impl Way {
    /// A way through a port alone, for a sandbox's own tests.
    #[must_use]
    pub fn through(port: u16) -> Self {
        Self {
            port,
            socket: None,
            program: Utf8PathBuf::new(),
            local: false,
        }
    }

    /// What runs a command in the Linux sandbox with its gate at hand: this
    /// program, which then becomes the command that follows.
    pub(crate) fn step(program: &Utf8Path, socket: &Utf8Path) -> Vec<String> {
        [program.as_str(), relay::VERB, "run", socket.as_str()]
            .map(str::to_owned)
            .to_vec()
    }

    /// Names the gate in a command's environment, in place of any other proxy.
    pub fn name_in(&self, environment: &mut BTreeMap<String, String>) {
        let url = format!("http://127.0.0.1:{}", self.port);
        environment.retain(|name, _| {
            !["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"]
                .iter()
                .any(|known| name.eq_ignore_ascii_case(known))
        });
        let mut set = |name: &str, value: &str| {
            environment.insert(name.to_owned(), value.to_owned());
            // Windows has one variable for both spellings.
            if !cfg!(windows) {
                environment.insert(name.to_ascii_lowercase(), value.to_owned());
            }
        };
        for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
            set(name, &url);
        }
        // Servers the command itself starts are inside with it.
        if !self.local {
            set("NO_PROXY", "localhost,127.0.0.1,::1");
        }
        // Node's own client looks at the variables only when told to.
        environment.insert("NODE_USE_ENV_PROXY".to_owned(), "1".to_owned());
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests;

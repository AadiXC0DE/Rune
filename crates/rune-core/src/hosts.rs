//! Which hosts commands may reach, as the user writes them in `network_hosts`.
//!
//! A list only says yes or no about a name and a port, and about the address a
//! name leads to. Looking names up and connecting is left to whoever asks.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Words that stand for the hosts a package manager downloads from.
///
/// Only the registry itself: what a single package fetches from elsewhere while
/// it installs is asked about like any other host.
pub const PRESETS: &[(&str, &[&str])] = &[
    ("npm", &["registry.npmjs.org"]),
    ("cargo", CARGO),
    ("pip", &["pypi.org", "files.pythonhosted.org"]),
    ("go", &["proxy.golang.org", "sum.golang.org"]),
];

/// On Windows cargo also asks, in the clear, whether the registry's certificate
/// was revoked, and does nothing without an answer. The two hosts are the ones
/// the certificate names.
const CARGO: &[&str] = if cfg!(windows) {
    &[
        "index.crates.io",
        "static.crates.io",
        "ocsp.globalsign.com:80",
        "crl.globalsign.com:80",
    ]
} else {
    &["index.crates.io", "static.crates.io"]
};

/// The ports an entry without one stands for.
const WEB_PORTS: [u16; 2] = [80, 443];

/// The name of this machine, which always means its loopback addresses.
const LOCALHOST: &str = "localhost";

/// A host as a program names it: a name or an address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Host {
    /// A name in lower case, without a final dot.
    Name(String),
    /// A written address.
    Address(IpAddr),
}

impl Host {
    /// Reads a host, an IPv6 address with or without its brackets. `None` for
    /// anything that is neither a name nor an address in its usual form.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let bare = text
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
            .unwrap_or(text);
        if let Ok(address) = bare.parse::<IpAddr>() {
            return Some(Self::Address(address.to_canonical()));
        }
        let name = text.strip_suffix('.').unwrap_or(text).to_ascii_lowercase();
        let plain = name.len() <= 253
            && name.split('.').all(|label| {
                !label.is_empty()
                    && label
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
            });
        plain.then_some(Self::Name(name))
    }

    /// Whether this is the name of this machine.
    #[must_use]
    pub fn is_localhost(&self) -> bool {
        matches!(self, Self::Name(name) if name == LOCALHOST)
    }
}

impl std::fmt::Display for Host {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Name(name) => out.write_str(name),
            Self::Address(IpAddr::V6(address)) => write!(out, "[{address}]"),
            Self::Address(address) => write!(out, "{address}"),
        }
    }
}

/// Splits `host:port`, where the port may be missing. `None` for a port that
/// is no number.
#[must_use]
pub fn split_port(text: &str) -> Option<(&str, Option<u16>)> {
    match text.rsplit_once(':') {
        // An address in brackets has colons of its own, and so has a bare one.
        Some((host, port))
            if !port.ends_with(']') && (!host.contains(':') || host.ends_with(']')) =>
        {
            let digits = !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit());
            let port = port.parse().ok().filter(|port| digits && *port != 0)?;
            Some((host, Some(port)))
        }
        _ => Some((text, None)),
    }
}

/// One thing that may be reached.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Rule {
    /// The host, or for `*.name` the name whose subdomains are meant.
    host: Host,
    below: bool,
    port: Option<u16>,
}

impl Rule {
    fn covers(&self, host: &Host, port: u16) -> bool {
        let named = match (self.below, &self.host, host) {
            (true, Host::Name(above), Host::Name(name)) => name
                .strip_suffix(above.as_str())
                .is_some_and(|front| front.ends_with('.')),
            (true, ..) => false,
            (false, listed, host) => listed == host,
        };
        named
            && self
                .port
                .map_or(WEB_PORTS.contains(&port), |listed| listed == port)
    }
}

/// The hosts commands may reach.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostList(Vec<Rule>);

impl HostList {
    /// Adds an entry as the user writes it: a preset, a host, `*.` and a host,
    /// each host with or without a port.
    ///
    /// # Errors
    /// Returns why the entry means nothing.
    pub fn add(&mut self, entry: &str) -> Result<(), String> {
        let entry = entry.trim();
        if let Some((_, hosts)) = PRESETS.iter().find(|(name, _)| *name == entry) {
            for host in *hosts {
                self.add(host)?;
            }
            return Ok(());
        }
        let wrong = || {
            format!(
                "`{entry}` is not a host: write a name, `*.` and a name, or an address, each with \
                 or without `:port`, or one of npm, cargo, pip and go"
            )
        };
        let (host, port) = split_port(entry).ok_or_else(wrong)?;
        let (host, below) = host
            .strip_prefix("*.")
            .map_or((host, false), |rest| (rest, true));
        let host = Host::parse(host).ok_or_else(wrong)?;
        match &host {
            // `*.com` and `*.localhost` name no one's hosts in particular.
            Host::Name(name) if below && !name.contains('.') => return Err(wrong()),
            Host::Address(_) if below => return Err(wrong()),
            _ => {}
        }
        self.0.push(Rule { host, below, port });
        Ok(())
    }

    /// Adds one host with one port.
    pub fn add_host(&mut self, host: Host, port: u16) {
        self.0.push(Rule {
            host,
            below: false,
            port: Some(port),
        });
    }

    /// Whether a command may ask for this host at all.
    #[must_use]
    pub fn allows(&self, host: &Host, port: u16) -> bool {
        self.0.iter().any(|rule| rule.covers(host, port))
    }

    /// Whether a connection for `host`, which [`HostList::allows`], may go to
    /// `address`.
    ///
    /// Anyone can point a name at an address of this machine or its network,
    /// so such an address has to be on the list itself.
    #[must_use]
    pub fn leads_to(&self, host: &Host, address: IpAddr, port: u16) -> bool {
        let address = address.to_canonical();
        !is_inward(address)
            || (host.is_localhost() && address.is_loopback())
            || self.allows(&Host::Address(address), port)
    }

    /// Whether anything on this machine is on the list.
    #[must_use]
    pub fn names_this_machine(&self) -> bool {
        self.0.iter().any(|rule| {
            rule.host.is_localhost()
                || matches!(rule.host, Host::Address(address) if address.is_loopback())
        })
    }
}

/// Whether an address is this machine, a private network or otherwise not one
/// on the public internet.
#[must_use]
pub const fn is_inward(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => is_inward_v4(address),
        IpAddr::V6(address) => is_inward_v6(address),
    }
}

const fn is_inward_v4(address: Ipv4Addr) -> bool {
    match address.octets() {
        [0 | 10 | 127, ..] => true,
        // Shared between a provider's customers.
        [100, 64..=127, ..] => true,
        // Link local, where a cloud's metadata service sits.
        [169, 254, ..] => true,
        [172, 16..=31, ..] => true,
        [192, 168, ..] | [192, 0, 0, _] => true,
        // Benchmarking.
        [198, 18 | 19, ..] => true,
        // Multicast and reserved.
        [224..=255, ..] => true,
        _ => false,
    }
}

const fn is_inward_v6(address: Ipv6Addr) -> bool {
    match address.segments() {
        // Unspecified, loopback and the old form that holds an IPv4 address.
        [0, 0, 0, 0, 0, 0, ..] => true,
        // Forms that carry an IPv4 address to where it is reached from.
        [0, 0, 0, 0, 0, 0xffff, high, low] | [0x64, 0xff9b, 0, 0, 0, 0, high, low] => {
            is_inward_v4(joined(high, low))
        }
        [0x2002, high, low, ..] => is_inward_v4(joined(high, low)),
        // Unique local, link local, the older site local, and multicast.
        [first, ..] => {
            first & 0xfe00 == 0xfc00 || first & 0xff80 == 0xfe80 || first & 0xff00 == 0xff00
        }
    }
}

const fn joined(high: u16, low: u16) -> Ipv4Addr {
    let ([a, b], [c, d]) = (high.to_be_bytes(), low.to_be_bytes());
    Ipv4Addr::new(a, b, c, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(entries: &[&str]) -> HostList {
        let mut list = HostList::default();
        for entry in entries {
            list.add(entry).expect("an entry");
        }
        list
    }

    fn allows(list: &HostList, host: &str, port: u16) -> bool {
        Host::parse(host).is_some_and(|host| list.allows(&host, port))
    }

    #[test]
    fn a_name_allows_itself_and_nothing_near_it() {
        let list = list(&["Example.com", "*.wide.test", "git.corp.test:8443"]);
        for (host, port, expected) in [
            ("example.com", 443, true),
            ("EXAMPLE.com.", 80, true),
            ("example.com", 22, false),
            ("www.example.com", 443, false),
            ("notexample.com", 443, false),
            ("example.com.evil.test", 443, false),
            ("a.wide.test", 443, true),
            ("a.b.wide.test", 443, true),
            ("wide.test", 443, false),
            ("nowide.test", 443, false),
            ("git.corp.test", 8443, true),
            ("git.corp.test", 443, false),
        ] {
            assert_eq!(allows(&list, host, port), expected, "{host}:{port}");
        }
    }

    #[test]
    fn what_is_no_host_is_refused() {
        for entry in [
            "",
            "*",
            "*.com",
            "*.10.0.0.1",
            "a b",
            "http://example.com",
            "example.com/x",
            "example.com:",
            "example.com:0",
            "example.com:70000",
            "example.com:+80",
            "a..b",
            "user@example.com",
            "ex*mple.com",
            "*.*.example.com",
        ] {
            assert!(HostList::default().add(entry).is_err(), "{entry}");
        }
        for text in ["a\nb", "a b", "a%2eb", "bücher.example", "", ".", "a/b"] {
            assert_eq!(Host::parse(text), None, "{text:?}");
        }
    }

    #[test]
    fn presets_stand_for_their_registries() {
        let list = list(&["npm", "cargo"]);
        assert!(allows(&list, "registry.npmjs.org", 443));
        assert!(allows(&list, "static.crates.io", 443));
        assert!(!allows(&list, "npm", 443));
        assert!(!allows(&list, "pypi.org", 443));
        for (name, _) in PRESETS {
            assert_eq!(HostList::default().add(name), Ok(()));
        }
    }

    #[test]
    fn a_name_cannot_lead_inward_unless_the_address_is_listed() {
        let address = |text: &str| text.parse::<IpAddr>().expect("an address");
        let host = Host::Name("example.com".to_owned());
        let names = list(&["example.com"]);
        for inward in [
            "127.0.0.1",
            "0.0.0.0",
            "10.1.2.3",
            "172.31.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "198.18.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "::1",
            "::",
            "fe80::1",
            "fd00::1",
            "ff02::1",
            "::ffff:10.0.0.1",
            "::10.0.0.1",
            "64:ff9b::a00:1",
            "2002:a00:1::1",
        ] {
            assert!(!names.leads_to(&host, address(inward), 443), "{inward}");
        }
        for public in [
            "93.184.216.34",
            "172.32.0.1",
            "2606:4700::1111",
            "64:ff9b::808:808",
        ] {
            assert!(names.leads_to(&host, address(public), 443), "{public}");
        }
        let both = list(&["example.com", "10.1.2.3"]);
        assert!(both.leads_to(&host, address("10.1.2.3"), 443));
        assert!(both.leads_to(&host, address("::ffff:10.1.2.3"), 443));
        assert!(!both.leads_to(&host, address("10.1.2.3"), 8080));
        assert!(!both.leads_to(&host, address("10.1.2.4"), 443));
        // `localhost` is this machine and nothing else.
        let local = list(&["localhost:5000", "example.com"]);
        let localhost = Host::parse("localhost").expect("a host");
        assert!(local.leads_to(&localhost, address("127.0.0.1"), 5000));
        assert!(!local.leads_to(&localhost, address("10.0.0.1"), 5000));
        assert!(!local.leads_to(&host, address("127.0.0.1"), 5000));
        assert!(local.names_this_machine() && !both.names_this_machine());
    }

    #[test]
    fn addresses_and_ports_are_split() {
        assert_eq!(split_port("a.test:80"), Some(("a.test", Some(80))));
        assert_eq!(split_port("[::1]:80"), Some(("[::1]", Some(80))));
        assert_eq!(split_port("[::1]"), Some(("[::1]", None)));
        assert_eq!(split_port("::1"), Some(("::1", None)));
        assert_eq!(split_port("a.test:x"), None);
        let shown = |text: &str| Host::parse(text).map(|host| host.to_string());
        assert_eq!(shown("[::ffff:1.2.3.4]").as_deref(), Some("1.2.3.4"));
        assert_eq!(shown("[2606::1]").as_deref(), Some("[2606::1]"));
    }
}

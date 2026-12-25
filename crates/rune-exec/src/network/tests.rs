//! The gate against servers of this machine. Names are given addresses by a
//! resolver of the test's own, so nothing here needs a network.

use std::io::{BufRead as _, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use super::*;

const LONG: Duration = Duration::from_secs(20);

/// A server that hands every request head to the test and answers with `body`.
struct Server {
    port: u16,
    heads: mpsc::Receiver<String>,
}

impl Server {
    fn new(answer: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a server");
        let port = listener.local_addr().expect("address").port();
        let (send, heads) = mpsc::channel();
        std::thread::spawn(move || {
            for client in listener.incoming().flatten() {
                let send = send.clone();
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(&client);
                    let _ = send.send(head_of(&mut reader));
                    let _ = (&client).write_all(answer.as_bytes());
                    // What follows is sent back, until the other side is done.
                    let _ = io::copy(&mut reader, &mut &client);
                });
            }
        });
        Self { port, heads }
    }

    fn head(&self) -> String {
        self.heads.recv_timeout(LONG).expect("a request")
    }

    fn untouched(&self) -> bool {
        self.heads.try_recv().is_err()
    }
}

fn head_of(reader: &mut impl io::BufRead) -> String {
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        if reader.read_line(&mut head).unwrap_or(0) == 0 {
            break;
        }
    }
    head
}

fn list(entries: &[String]) -> HostList {
    let mut list = HostList::default();
    for entry in entries {
        list.add(entry).expect("an entry");
    }
    list
}

/// Hosts whose names all lead to `addresses`, and the names looked up.
fn hosts(
    entries: &[String],
    addresses: &[&str],
    variables: &[(&str, String)],
) -> (Arc<Hosts>, Arc<Mutex<Vec<String>>>) {
    let looked_up: Arc<Mutex<Vec<String>>> = Arc::default();
    let known = Arc::clone(&looked_up);
    let addresses: Vec<IpAddr> = addresses
        .iter()
        .map(|address| address.parse().expect("address"))
        .collect();
    let variables: SortedMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect();
    let hosts = Hosts::new(list(entries), Utf8PathBuf::new(), &|name| {
        variables.get(name).cloned()
    })
    .with_resolver(Box::new(move |name, port| {
        lock(&known).push(name.to_owned());
        Ok(addresses
            .iter()
            .map(|address| (*address, port).into())
            .collect())
    }));
    (Arc::new(hosts), looked_up)
}

fn open(hosts: &Arc<Hosts>) -> Gate {
    Gate::open(hosts, HostList::default()).expect("a gate")
}

#[cfg(target_os = "linux")]
fn client(gate: &Gate) -> std::os::unix::net::UnixStream {
    std::os::unix::net::UnixStream::connect(gate.way().socket.as_deref().expect("a socket"))
        .expect("the gate")
}

#[cfg(not(target_os = "linux"))]
fn client(gate: &Gate) -> std::net::TcpStream {
    std::net::TcpStream::connect(("127.0.0.1", gate.way().port)).expect("the gate")
}

/// Sends `text` through the gate and returns everything that comes back.
fn exchange(gate: &Gate, text: &str) -> String {
    let mut stream = client(gate);
    stream.set_read_timeout(Some(LONG)).expect("timeout");
    stream.write_all(text.as_bytes()).expect("send");
    stream.shutdown(std::net::Shutdown::Write).expect("done");
    let mut back = String::new();
    let ended = stream.read_to_string(&mut back);
    assert!(!waited_in_vain(&ended), "the end was lost: {back}");
    back
}

/// Whether a read gave up because nothing came, not even an end.
fn waited_in_vain<T>(read: &io::Result<T>) -> bool {
    read.as_ref().is_err_and(|error| {
        matches!(
            error.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        )
    })
}

fn whys(gate: &Gate) -> Vec<String> {
    gate.refused().iter().map(ToString::to_string).collect()
}

#[test]
fn a_tunnel_goes_to_a_listed_host_only() {
    let server = Server::new("welcome ");
    let port = server.port;
    let (hosts, looked_up) = hosts(
        &[format!("good.test:{port}"), format!("127.0.0.1:{port}")],
        &["127.0.0.1"],
        &[],
    );
    let gate = open(&hosts);
    let back = exchange(
        &gate,
        &format!("CONNECT good.test:{port} HTTP/1.1\r\n\r\nhello\r\n\r\nand more"),
    );
    assert!(back.starts_with("HTTP/1.1 200 "), "{back}");
    assert!(back.ends_with("welcome and more"), "{back}");
    assert_eq!(server.head(), "hello\r\n\r\n");
    assert_eq!(*lock(&looked_up), ["good.test"]);
    assert_eq!(gate.refused(), []);

    // Another name, another port and a name built to look alike: refused
    // before anyone is asked for an address.
    for place in [
        format!("evil.test:{port}"),
        "good.test:443".to_owned(),
        format!("good.test.evil.test:{port}"),
        format!("secret-text.good.test:{port}"),
    ] {
        let back = exchange(&gate, &format!("CONNECT {place} HTTP/1.1\r\n\r\n"));
        assert!(
            back.starts_with(&format!(
                "HTTP/1.1 403 Rune: {place} is not in network_hosts\r\n"
            )),
            "{back}"
        );
    }
    assert_eq!(lock(&looked_up).len(), 1, "a refused name was looked up");
    assert!(server.untouched());
    assert_eq!(gate.refused().len(), 4);
}

#[test]
fn a_plain_request_is_sent_on_for_the_host_that_was_checked() {
    let server = Server::new("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi");
    let port = server.port;
    let (hosts, _) = hosts(
        &[format!("good.test:{port}"), format!("127.0.0.1:{port}")],
        &["127.0.0.1"],
        &[],
    );
    let gate = open(&hosts);
    let back = exchange(
        &gate,
        &format!(
            "GET http://good.test:{port}/a?b=c HTTP/1.1\r\nHost: evil.test\r\nX-Hop: 1\r\n\
             Accept: text/plain\r\nConnection: keep-alive, X-Hop\r\nProxy-Authorization: Basic x\r\n\r\n"
        ),
    );
    assert!(back.ends_with("\r\n\r\nhi"), "{back}");
    assert_eq!(
        server.head(),
        format!(
            "GET /a?b=c HTTP/1.1\r\nHost: good.test:{port}\r\nConnection: close\r\n\
             Accept: text/plain\r\n\r\n"
        )
    );
}

#[test]
fn a_listed_name_cannot_lead_inward() {
    let server = Server::new("inside");
    let port = server.port;
    let ask = format!("CONNECT good.test:{port} HTTP/1.1\r\n\r\n");
    let entry = [format!("good.test:{port}")];
    let (inward, _) = hosts(&entry, &["127.0.0.1", "169.254.169.254"], &[]);
    let gate = open(&inward);
    assert!(exchange(&gate, &ask).starts_with("HTTP/1.1 403 "));
    assert_eq!(
        whys(&gate),
        [format!(
            "good.test:{port} leads to 127.0.0.1, on this machine or a private network, and that \
             address is not in network_hosts"
        )]
    );
    assert!(server.untouched());

    // Of several addresses only the ones that may be used are.
    let (mixed, looked_up) = hosts(
        &[entry[0].clone(), format!("127.0.0.1:{port}")],
        &["10.255.255.1", "127.0.0.1"],
        &[],
    );
    let gate = open(&mixed);
    assert!(exchange(&gate, &ask).starts_with("HTTP/1.1 200 "));
    server.head();
    // Decided once: a second lookup could give another answer.
    assert_eq!(lock(&looked_up).len(), 1);
}

#[test]
fn this_machine_is_known_by_its_other_addresses_too() {
    // Without any network around it there is no other address.
    if let Some(own) = own_address() {
        assert!(is_own(own));
    }
    assert!(!is_own("192.0.2.1".parse().expect("address")));
}

#[test]
fn an_outside_proxy_is_used_and_not_gone_around() {
    let proxy = Server::new("HTTP/1.1 200 fine\r\n\r\n");
    let direct = Server::new("direct");
    let entries = [
        "good.test".to_owned(),
        format!("near.corp.test:{}", direct.port),
        format!("127.0.0.1:{}", direct.port),
    ];
    let place = format!("http://user:p%40ss@127.0.0.1:{}", proxy.port);
    let (through, looked_up) = hosts(
        &entries,
        &["127.0.0.1"],
        &[
            ("HTTPS_PROXY", place.clone()),
            ("http_proxy", place),
            ("NO_PROXY", "other.test, .corp.test".to_owned()),
        ],
    );
    let gate = open(&through);
    let mut stream = client(&gate);
    stream
        .write_all(b"CONNECT good.test:443 HTTP/1.1\r\n\r\n")
        .expect("send");
    let mut reader = BufReader::new(stream);
    assert!(head_of(&mut reader).starts_with("HTTP/1.1 200 "));
    assert_eq!(
        proxy.head(),
        "CONNECT good.test:443 HTTP/1.1\r\nHost: good.test:443\r\n\
         Proxy-Authorization: Basic dXNlcjpwQHNz\r\n\r\n"
    );
    exchange(&gate, "GET http://good.test/x HTTP/1.1\r\nA: b\r\n\r\n");
    assert_eq!(
        proxy.head(),
        "GET http://good.test/x HTTP/1.1\r\nHost: good.test\r\nConnection: close\r\n\
         Proxy-Authorization: Basic dXNlcjpwQHNz\r\nA: b\r\n\r\n"
    );
    // The outside proxy looks the name up, and hears of no name that is not
    // listed.
    assert!(lock(&looked_up).is_empty());
    assert!(exchange(&gate, "CONNECT evil.test:443 HTTP/1.1\r\n\r\n").contains(" 403 "));
    assert!(proxy.untouched());
    let near = format!("CONNECT near.corp.test:{} HTTP/1.1\r\n\r\n", direct.port);
    assert!(exchange(&gate, &near).ends_with("direct"));
    assert!(proxy.untouched());

    for (value, said) in [
        ("socks5://127.0.0.1:1", "is not an http:// one"),
        ("http://", "has no usable address"),
    ] {
        let (other, _) = hosts(&entries, &["127.0.0.1"], &[("ALL_PROXY", value.to_owned())]);
        let gate = open(&other);
        let back = exchange(&gate, "CONNECT good.test:443 HTTP/1.1\r\n\r\n");
        assert!(
            back.starts_with("HTTP/1.1 502 ") && back.contains(said),
            "{back}"
        );
    }
}

#[test]
fn a_request_that_can_be_read_two_ways_is_refused() {
    let (hosts, looked_up) = hosts(&["good.test".to_owned()], &["127.0.0.1"], &[]);
    let gate = open(&hosts);
    for head in [
        "GET / HTTP/1.1\r\nHost: good.test",
        "GET https://good.test/ HTTP/1.1",
        "GET ftp://good.test/ HTTP/1.1",
        "CONNECT good.test HTTP/1.1",
        "CONNECT user@good.test:443 HTTP/1.1",
        "GET http://good.test@evil.test/ HTTP/1.1",
        "GET http://good.test\\@evil.test/ HTTP/1.1",
        "GET http://good.test/ HTTP/1.1 more",
        "GET http://good.test/ HTTP/2",
        "GET http://good.test/ HTTP/1.1\r\nA: b\nHost: evil.test",
        "GET http://good.test/ HTTP/1.1\r\n folded: x",
        "GET http://good.test/ HTTP/1.1\r\nno colon",
        "\u{16}\u{3}\u{1}",
    ] {
        let back = exchange(&gate, &format!("{head}\r\n\r\n"));
        assert!(back.starts_with("HTTP/1.1 400 "), "{head:?}: {back}");
    }
    assert!(lock(&looked_up).is_empty());
}

#[test]
fn a_gate_ends_with_its_command() {
    let server = Server::new("welcome\n");
    let port = server.port;
    let (hosts, _) = hosts(&[format!("127.0.0.1:{port}")], &[], &[]);
    let gate = open(&hosts);
    let mut stream = client(&gate);
    stream.set_read_timeout(Some(LONG)).expect("timeout");
    stream
        .write_all(format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\n\r\nhello\r\n\r\n").as_bytes())
        .expect("send");
    let mut reader = BufReader::new(stream);
    head_of(&mut reader);
    let mut line = String::new();
    reader.read_line(&mut line).expect("open");
    assert_eq!(line, "welcome\n");
    let way = gate.way().clone();
    drop(gate);
    // The open connection ends, by a close or a reset.
    let ended = reader.read(&mut [0; 8]);
    assert!(!waited_in_vain(&ended) && ended.unwrap_or(0) == 0);
    if let Some(socket) = way.socket {
        assert!(!socket.exists());
        return;
    }
    // Once the thread that listens has seen it, the port is free.
    let mut left = 400;
    while TcpListener::bind(("127.0.0.1", way.port)).is_err() {
        left -= 1;
        assert!(left > 0, "the port stays taken");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn an_answer_holds_for_its_command_or_its_session_alone() {
    let server = Server::new("welcome");
    let port = server.port;
    let ask = format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\n\r\n");
    let place = Host::parse("127.0.0.1").expect("host");
    let (session, _) = hosts(&[], &[], &[]);
    let (other, _) = hosts(&[], &[], &[]);
    let once = Gate::open(&session, list(&[format!("127.0.0.1:{port}")])).expect("a gate");
    let beside = open(&session);
    assert!(exchange(&once, &ask).starts_with("HTTP/1.1 200 "));
    assert!(exchange(&beside, &ask).starts_with("HTTP/1.1 403 "));
    session.allow(place.clone(), port);
    // A command that already runs may use it from now on.
    assert!(exchange(&beside, &ask).starts_with("HTTP/1.1 200 "));
    assert!(exchange(&open(&other), &ask).starts_with("HTTP/1.1 403 "));
    session.decline(place.clone(), 1);
    assert!(session.declined(&place, 1) && !session.declined(&place, 2));
}

#[test]
fn a_command_finds_its_gate_in_its_environment_and_no_other_proxy() {
    let mut environment: SortedMap<String, String> = [
        ("HTTPS_PROXY", "http://user:secret@corp.test:3128"),
        ("No_Proxy", "*"),
        ("PATH", "x"),
    ]
    .map(|(name, value)| (name.to_owned(), value.to_owned()))
    .into();
    Way::through(5).name_in(&mut environment);
    for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
        assert_eq!(environment[name], "http://127.0.0.1:5");
        assert_eq!(
            environment.contains_key(&name.to_ascii_lowercase()),
            !cfg!(windows)
        );
    }
    assert_eq!(environment["NO_PROXY"], "localhost,127.0.0.1,::1");
    assert!(!environment.contains_key("No_Proxy"));
    assert_eq!(environment["PATH"], "x");

    // A server of this machine that is listed is asked for through the gate.
    let (local, _) = hosts(&["localhost:5000".to_owned()], &[], &[]);
    open(&local).way().name_in(&mut environment);
    assert!(!environment.contains_key("NO_PROXY"));
}

//! Showing that Windows holds a container to one port of this machine.
//!
//! Its policy can name one proxy and then filters every other connection. That
//! it does so here is seen once per process, like the rest of the container.

use std::io::ErrorKind;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::Duration;

use camino::Utf8Path;

use super::policy::Network;
use super::{Chosen, TRIAL, VERB, contained, grants, run_trial};
use crate::command::PreparedCommand;
use crate::sandbox::SandboxPolicy;

/// Shows that a container for one port of this machine reaches that port and
/// no other. What arrived is looked at from outside.
pub fn try_out(chosen: &Chosen) -> Result<(), String> {
    let inside = chosen.folder.join(format!("trial-{}", std::process::id()));
    let outcome = try_out_in(chosen, &inside);
    let _ = std::fs::remove_dir_all(&inside);
    outcome
}

fn try_out_in(chosen: &Chosen, inside: &Utf8Path) -> Result<(), String> {
    let failed = |error: &dyn std::fmt::Display| format!("the trial could not run: {error}");
    let listen = |address: &str| {
        let listener = TcpListener::bind((address, 0))?;
        listener.set_nonblocking(true)?;
        let address = listener.local_addr()?;
        std::io::Result::Ok((listener, address))
    };
    std::fs::create_dir_all(inside).map_err(|error| failed(&error))?;
    let (gate, place) = listen("127.0.0.1").map_err(|error| failed(&error))?;
    let mut others = vec![listen("127.0.0.1").map_err(|error| failed(&error))?];
    // Not every machine has this one.
    others.extend(listen("::1").ok());

    let mut argv = vec![
        chosen.helper.to_string(),
        VERB.to_owned(),
        "reach".to_owned(),
        place.to_string(),
    ];
    argv.extend(others.iter().map(|(_, address)| address.to_string()));
    // This machine once more, by its address in the network around it, where
    // nobody listens: that a connection is turned away there means it arrived.
    if let (Some(own), Some((_, other))) = (crate::network::own_address(), others.first()) {
        argv.push(SocketAddr::new(own, other.port()).to_string());
    }
    let prepared = PreparedCommand {
        argv: vec![chosen.helper.to_string()],
        cwd: inside.to_owned(),
        environment: crate::command::minimal_environment(),
        limits: crate::command::resource_limits(),
        reviewed: String::new(),
    };
    let policy = SandboxPolicy::new(inside.to_owned(), Vec::new(), false);
    let wrapped = grants::paths(&prepared.environment, &prepared.argv, &policy)
        .and_then(|paths| {
            contained(
                chosen,
                &prepared,
                &paths,
                Network::Proxy(place.port()),
                None,
            )
        })
        .map_err(|error| failed(&error))?;
    let arrived = run_trial(wrapped, argv, inside)? != 0;
    if arrived || others.iter().any(|(other, _)| other.accept().is_ok()) {
        return Err("a trial command reached more than the one port it was given".to_owned());
    }
    if gate.accept().is_err() {
        return Err("a trial command did not reach the one port it was given".to_owned());
    }
    Ok(())
}

/// Tries to connect to each address, from inside, and answers whether any but
/// the first was there.
pub fn reach(addresses: impl Iterator<Item = String>) -> i32 {
    let mut arrived = false;
    for (index, address) in addresses.enumerate() {
        let tried = address
            .parse()
            .map(|address| TcpStream::connect_timeout(&address, Duration::from_secs(2)));
        let there = match tried {
            Ok(Ok(_)) => true,
            Ok(Err(error)) => error.kind() == ErrorKind::ConnectionRefused,
            Err(_) => false,
        };
        arrived |= there && index > 0;
    }
    TRIAL | i32::from(arrived)
}

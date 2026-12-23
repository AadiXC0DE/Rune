//! Test fixtures shared by every tier of the suite.
//!
//! One mock endpoint and one repository fixture are used everywhere, so a test
//! never has to build its own harness and two tiers cannot drift apart.

#![forbid(unsafe_code)]
// This crate exists only for tests, so it asserts by panicking throughout. The
// guards that forbid panicking exist for shipped code, where a panic on user
// input is a defect.
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

pub mod garble;
pub mod mock;
pub mod routes;
pub mod scenario;
pub mod scripted;

/// Ends an answer so that all of it arrives.
///
/// A connection closed right behind its last bytes can lose them on a busy
/// machine. So the end is said first, and the client's own is waited for.
pub(crate) fn finish(mut stream: &std::net::TcpStream) -> std::io::Result<()> {
    use std::io::{Read as _, Write as _};
    stream.flush()?;
    stream.shutdown(std::net::Shutdown::Write)?;
    stream.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
    let mut rest = [0; 512];
    while stream.read(&mut rest)? > 0 {}
    Ok(())
}

pub use mock::{MockEndpoint, Script};
pub use scripted::{RecordedRequest, ScriptedProvider, Turn};

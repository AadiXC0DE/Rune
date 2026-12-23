//! What a process that is about to exit does with the commands it started.
//!
//! A test program of its own, since it ends every command of the process.

#![cfg(unix)]
#![allow(clippy::expect_used)]

use std::time::{Duration, Instant};

use rune_exec::session::{Input, Leftovers, Process, SpawnOptions, end_all};

fn start(script: &str, leftovers: Leftovers) -> Process {
    let argv = ["/bin/sh", "-c", script].map(str::to_owned);
    let options = SpawnOptions {
        leftovers,
        ..SpawnOptions::default()
    };
    Process::start_argv_with(
        &argv,
        None,
        4096,
        &rune_exec::minimal_environment(),
        Input::Closed,
        options,
    )
    .expect("started")
}

#[test]
fn every_command_ends_the_polite_and_the_stubborn() {
    let polite = start("sleep 300", Leftovers::End);
    let stubborn = start(
        "trap '' TERM; echo ready; while :; do sleep 1; done",
        Leftovers::End,
    );
    let left = start("sleep 300 & echo ready", Leftovers::Keep);
    let deadline = Instant::now() + Duration::from_secs(10);
    let ready = |process: &Process| process.stdout().since(0).bytes.starts_with(b"ready");
    while !(ready(&stubborn) && ready(&left) && left.exit().is_some()) {
        assert!(Instant::now() < deadline, "the commands did not start");
        std::thread::sleep(Duration::from_millis(10));
    }
    let all = [polite, stubborn, left];
    assert!(all.iter().all(Process::group_alive));

    let began = Instant::now();
    end_all();
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "{:?}",
        began.elapsed()
    );
    // A killed process is there until it is waited for.
    while all.iter().any(Process::group_alive) {
        assert!(Instant::now() < deadline, "a command is still running");
        std::thread::sleep(Duration::from_millis(10));
    }
}

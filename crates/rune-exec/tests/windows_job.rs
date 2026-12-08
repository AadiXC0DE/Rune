//! A stopped Windows command takes every process it started with it.
#![cfg(windows)]
#![allow(clippy::expect_used, clippy::panic)]

use std::process::Command;
use std::time::{Duration, Instant};

use rune_exec::Process;
use rune_exec::session::Input;

/// Held by each test while it counts `PING.EXE` processes, so one test's
/// pings are never taken for the other's.
static PINGS: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Ids of the running `PING.EXE` processes.
fn running_pings() -> Vec<u32> {
    let output = Command::new("tasklist")
        .args(["/FI", "IMAGENAME eq PING.EXE", "/FO", "CSV", "/NH"])
        .output()
        .expect("tasklist");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split("\",\"");
            let image = fields.next()?.trim_start_matches('"');
            let id = fields.next()?;
            image
                .eq_ignore_ascii_case("PING.EXE")
                .then(|| id.parse().ok())
                .flatten()
        })
        .collect()
}

#[test]
fn a_tied_tree_ends_when_its_guard_drops() {
    let _pings = PINGS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // An MCP server or a plugin started by `npx` is a launcher with a child of
    // its own. When this process ends without closing it, as in a crash, the
    // job's last handle closes and takes the whole tree.
    let before = running_pings();
    let root = std::env::var("SystemRoot").expect("SystemRoot is set");
    let mut child = Command::new(format!(r"{root}\System32\cmd.exe"))
        .args(["/C", "start /b ping -t 127.0.0.1 & ping -t 127.0.0.1"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("start");
    let guard = rune_exec::TreeGuard::tie(&child).expect("tie");
    let deadline = Instant::now() + Duration::from_secs(20);
    let started = loop {
        let ours: Vec<u32> = running_pings()
            .into_iter()
            .filter(|id| !before.contains(id))
            .collect();
        if ours.len() >= 2 {
            break ours;
        }
        assert!(
            Instant::now() < deadline,
            "the ping processes did not start"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    drop(guard);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let left: Vec<u32> = running_pings()
            .into_iter()
            .filter(|id| started.contains(id))
            .collect();
        if left.is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "ping processes outlived their guard: {left:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(child.wait().is_ok());
}

#[test]
fn stopping_a_command_stops_its_children() {
    let _pings = PINGS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let before = running_pings();
    // The job holds the tree whichever shell starts it; `cmd.exe` is named so
    // the command means the same on every host.
    let root = std::env::var("SystemRoot").expect("SystemRoot is set");
    let cmd = format!(r"{root}\System32\cmd.exe");
    let process = Process::start_argv(
        &rune_exec::shell_argv(&cmd, "start /b ping -t 127.0.0.1 & ping -t 127.0.0.1"),
        None,
        4096,
        &rune_exec::minimal_environment(),
        Input::Closed,
    )
    .expect("start");
    let deadline = Instant::now() + Duration::from_secs(20);
    let started = loop {
        let pings: Vec<u32> = running_pings()
            .into_iter()
            .filter(|id| !before.contains(id))
            .collect();
        let in_job = process.job_process_ids();
        let ours: Vec<u32> = pings.into_iter().filter(|id| in_job.contains(id)).collect();
        if ours.len() >= 2 {
            break ours;
        }
        assert!(
            Instant::now() < deadline,
            "both ping processes did not start in the job: {in_job:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    drop(process);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let left: Vec<u32> = running_pings()
            .into_iter()
            .filter(|id| started.contains(id))
            .collect();
        if left.is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "ping processes outlived the command: {left:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

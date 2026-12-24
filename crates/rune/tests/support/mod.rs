//! Child environments shared by the Rust and embedded Python fixtures.

// Each integration test is a separate crate and uses only part of this module.
#![allow(dead_code, clippy::expect_used)]

#[cfg(windows)]
pub mod conpty;
#[cfg(any(windows, unix))]
pub mod terminal;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::process::Command;

/// Preserve only the OS dependencies of an otherwise stripped environment.
///
/// Winsock expands variables in provider DLL paths before loading them:
/// https://learn.microsoft.com/en-us/windows/win32/api/ws2spi/nf-ws2spi-wscgetproviderpath
/// The combined 32/64-bit provider API also documents `%windir%` paths:
/// https://learn.microsoft.com/en-us/windows/win32/api/ws2spi/nf-ws2spi-wscinstallproviderandchains64_32
/// These absolute paths need no PATH lookup. Fixtures that run external programs
/// opt in with `with_external_programs`; do not inherit Rune settings,
/// credentials, proxies, or user configuration directories here.
fn os_environment() -> BTreeMap<&'static str, OsString> {
    #[cfg(windows)]
    {
        let system_root = std::env::var_os("SystemRoot").expect("Windows SystemRoot");
        let windir = std::env::var_os("windir").unwrap_or_else(|| system_root.clone());
        BTreeMap::from([("SystemRoot", system_root), ("windir", windir)])
    }
    #[cfg(not(windows))]
    BTreeMap::new()
}

/// A release lookup address that fails before any connection, for a debug
/// build's `RUNE_RELEASES_API`, so `rune doctor` in a test never reaches GitHub.
#[allow(dead_code)]
pub const NO_RELEASE_LOOKUP: &str = "file:///no-release-lookup-in-tests";

pub trait CommandExt {
    /// Deliberately strip the environment to test Rune in isolation, restoring
    /// only Windows' OS requirements. On Unix this remains an empty environment.
    fn isolated_env(&mut self) -> &mut Self;

    /// Add executable lookup to an isolated child by copying only the real PATH.
    /// Call after `isolated_env`; explicit fixture settings remain intact, and
    /// no parent Rune settings, credentials, proxies, or config directories leak.
    fn with_external_programs(&mut self) -> &mut Self;
}

impl CommandExt for Command {
    fn isolated_env(&mut self) -> &mut Self {
        // Not what the test runner happens to have: a pipe nobody writes to would
        // be waited for. A test with input sets its own.
        self.stdin(std::process::Stdio::null());
        // A debug build reads the release lookup's address from here, and an
        // address that is not http fails before any connection is attempted.
        self.env_clear()
            .envs(os_environment())
            .env("RUNE_RELEASES_API", NO_RELEASE_LOOKUP)
    }

    fn with_external_programs(&mut self) -> &mut Self {
        self.env("PATH", std::env::var_os("PATH").unwrap_or_default())
    }
}

/// Types these lines to a session that reads whole lines, and returns what it
/// printed once it ended. A line that is `y` or `n` answers an approval, so it is
/// typed once the next one is shown.
pub fn answered(mut child: std::process::Child, input: &str) -> std::process::Output {
    use std::io::{BufRead as _, Read as _, Write as _};

    let mut typed = child.stdin.take().expect("standard input");
    let output = std::io::BufReader::new(child.stdout.take().expect("standard output"));
    let mut errors = child.stderr.take().expect("standard error");
    let (sender, lines) = std::sync::mpsc::channel();
    let printed = std::thread::spawn(move || {
        for line in output.split(b'\n').map_while(Result::ok) {
            let _ = sender.send([line, vec![b'\n']].concat());
        }
    });
    let failed = std::thread::spawn(move || {
        let mut text = Vec::new();
        let _ = errors.read_to_end(&mut text);
        text
    });
    let mut stdout = Vec::new();
    for line in input.split_inclusive('\n') {
        if matches!(line.trim(), "y" | "n") {
            loop {
                let shown = lines
                    .recv_timeout(std::time::Duration::from_secs(60))
                    .expect("an approval to answer");
                stdout.extend_from_slice(&shown);
                if String::from_utf8_lossy(&shown).contains("type y to run once") {
                    break;
                }
            }
        }
        typed.write_all(line.as_bytes()).expect("typed");
        typed.flush().expect("typed");
    }
    drop(typed);
    printed.join().expect("the output was read");
    stdout.extend(lines.try_iter().flatten());
    std::process::Output {
        status: child.wait().expect("ended"),
        stdout,
        stderr: failed.join().expect("the errors were read"),
    }
}

/// Waits for a PTY child to exit, or for a fixture event, while reading what
/// the child still writes.
///
/// A child that prints more at exit than the PTY buffer holds blocks on that
/// write until someone reads; macOS buffers far less than Linux, so a harness
/// that only waited never saw the exit there. What is read joins the sink.
const DRAIN_WAIT: &str = "\
def drain_wait(child, master, timeout, sink):
    import os, select, time
    deadline = time.monotonic() + timeout
    while child.poll() is None:
        if time.monotonic() >= deadline:
            return child.wait(timeout=0.01)
        try:
            ready = select.select([master], [], [], 0.05)[0]
            data = os.read(master, 65536) if ready else b''
        except OSError:
            data = b''
            time.sleep(0.01)
        sink.extend(data)
    return child.returncode

# Reads until the newest window title says the session is idle, so a line
# typed next reaches the prompt rather than a turn still closing. Returns
# whether it did.
def idle_wait(master, timeout, sink):
    import os, select, time
    deadline = time.monotonic() + timeout
    idle = ' \\u00b7 idle'.encode()
    working = ' \\u00b7 working'.encode()
    while sink.rfind(idle) <= sink.rfind(working):
        if time.monotonic() >= deadline:
            return False
        if select.select([master], [], [], 0.05)[0]:
            try:
                sink.extend(os.read(master, 65536))
            except OSError:
                time.sleep(0.01)
    return True

def event_wait(event, master, timeout, sink):
    import os, select, time
    deadline = time.monotonic() + timeout
    while not event.is_set():
        if time.monotonic() >= deadline:
            return False
        if select.select([master], [], [], 0.05)[0]:
            try:
                sink.extend(os.read(master, 65536))
            except OSError:
                time.sleep(0.01)
    return True
";

/// The Python interpreter to run fixtures with. Windows installs it as
/// `python`; `python3` there is often only a placeholder that opens the store.
pub fn python() -> &'static str {
    if cfg!(windows) { "python" } else { "python3" }
}

/// Give embedded Python fixtures the same OS allowlist without a second copy.
/// The Python helper leaves each fixture's Linux environment exactly intact.
pub fn python_script(script: &str) -> String {
    let environment: BTreeMap<_, _> = os_environment()
        .into_iter()
        .map(|(key, value)| {
            (
                key,
                value.into_string().expect("Unicode Windows OS directory"),
            )
        })
        .collect();
    let environment = serde_json::to_string(&environment).expect("OS environment JSON");
    format!(
        "def child_environment(environment):\n    environment.update({environment})\n    return environment\n\n{DRAIN_WAIT}\n{script}"
    )
}

/// Approves some of a workspace's project MCP servers the way `rune projects
/// approve` records an approval: the server names in the trust records, and
/// the digest of each definition in `.mcp.json` as it is now, so a later
/// change to a definition needs approval again.
pub fn approve_project_servers(
    state_root: &camino::Utf8Path,
    workspace: &camino::Utf8Path,
    names: &[&str],
) {
    use sha2::Digest as _;

    fn sorted(value: &serde_json::Value) -> serde_json::Value {
        match value {
            serde_json::Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                serde_json::Value::Object(
                    keys.into_iter()
                        .map(|key| (key.clone(), sorted(&map[key])))
                        .collect(),
                )
            }
            serde_json::Value::Array(items) => {
                serde_json::Value::Array(items.iter().map(sorted).collect())
            }
            other => other.clone(),
        }
    }

    let workspace = workspace.canonicalize_utf8().expect("canonical workspace");
    let paths = rune_core::paths::Paths {
        state_root: state_root.to_owned(),
        config_root: state_root.join("unused-config"),
        data_root: state_root.join("unused-data"),
    };
    // The state directory is private, as Rune creates it, before anything
    // is written into it.
    rune_core::paths::create_dir_private(state_root).expect("state root");
    let mut store = rune_policy::trust::TrustStore::new();
    store.approve_entries(
        &workspace,
        &names
            .iter()
            .map(|name| format!("server:{name}"))
            .collect::<Vec<_>>(),
    );
    store.save(&paths.trust_file()).expect("save trust");

    let document: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(workspace.join(".mcp.json")).expect("read .mcp.json"),
    )
    .expect("parse .mcp.json");
    let servers: serde_json::Map<String, serde_json::Value> = names
        .iter()
        .filter_map(|name| {
            let definition = document["mcpServers"].get(*name)?;
            let digest = format!("{:x}", sha2::Sha256::digest(sorted(definition).to_string()));
            Some(((*name).to_owned(), serde_json::Value::String(digest)))
        })
        .collect();
    let approvals = serde_json::json!({ workspace.as_str(): { "servers": servers } });
    // Written as Rune writes it: private, which Rune checks on Unix.
    rune_core::paths::write_private(
        &state_root.join("project-approvals.json"),
        &approvals.to_string(),
    )
    .expect("write approvals");
}

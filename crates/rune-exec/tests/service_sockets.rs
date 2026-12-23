//! A sandboxed command cannot reach the services of the host by their sockets.
#![cfg(target_os = "linux")]
#![allow(clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::time::Duration;

use camino::Utf8PathBuf;
use rune_exec::{SandboxPolicy, detect, prepare_shell, run};

#[test]
fn the_folder_of_the_users_own_services_is_empty_in_the_sandbox() {
    let backend = detect();
    let listed = |sandboxed: bool| {
        let workspace = Utf8PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        let environment = BTreeMap::from([("PATH".to_owned(), "/usr/bin:/bin".to_owned())]);
        let mut command = prepare_shell(
            "ls -A \"/run/user/$(id -u)\"; echo listed",
            &workspace,
            None,
            environment,
        )
        .expect("prepare");
        if sandboxed {
            let policy = SandboxPolicy::new(workspace, Vec::new(), false);
            command = backend.wrap(&command, &policy, false).expect("wrap");
        }
        run(&command, Duration::from_secs(30), &|| false)
            .expect("run")
            .stdout
    };
    if !backend.support().is_full() || listed(false).lines().count() < 2 {
        eprintln!("skipped: no sandbox here, or no services to hide");
        return;
    }
    assert_eq!(listed(true), "listed\n");
}

//! What a changed file is called in the result the model reads: every later
//! request carries it again, so it is the short name wherever that is enough.
#![allow(clippy::expect_used, clippy::panic)]

mod support;
use support::CommandExt as _;

use std::process::Command;

use rune_testkit::scripted::{ScriptedCall, ScriptedProvider, Turn};
use serde_json::{Value, json};

#[test]
fn a_change_names_its_file_from_the_workspace_and_others_in_full() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().canonicalize().expect("root");
    let (home, project, shared) = (root.join("home"), root.join("project"), root.join("shared"));
    for path in [&home, &project.join("src"), &shared] {
        std::fs::create_dir_all(path).expect("directory");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).expect("private");
    }
    // Windows spells a canonical path with a prefix no person types.
    let plain = |path: &std::path::Path| {
        path.to_str()
            .expect("utf8")
            .trim_start_matches(r"\\?\")
            .to_owned()
    };
    let outside = format!("{}/notes.txt", plain(&shared).replace('\\', "/"));
    let call = |id: &str, name: &str, arguments: Value| Turn {
        tool_calls: vec![ScriptedCall {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments,
        }],
        ..Turn::default()
    };
    let provider = ScriptedProvider::start(vec![
        call(
            "c1",
            "write_file",
            json!({"path": "src/a.txt", "content": "one\n"}),
        ),
        call(
            "c2",
            "edit_file",
            json!({"path": "src/a.txt", "old_string": "one", "new_string": "two"}),
        ),
        call(
            "c3",
            "rename_file",
            json!({"path": "src/a.txt", "new_path": "src/b.txt"}),
        ),
        call(
            "c4",
            "write_file",
            json!({"path": outside, "content": "kept\n"}),
        ),
        // The reminder to check the change is answered too.
        Turn::text("Done."),
        Turn::text("Nothing to check."),
    ]);
    let output = Command::new(env!("CARGO_BIN_EXE_rune"))
        .isolated_env()
        .env("HOME", &home)
        .env("RUNE_HOME", home.join("state"))
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("RUNE_PROVIDER", "chat_completions")
        .env("RUNE_BASE_URL", provider.base_url())
        .env("RUNE_MODEL", "scripted")
        .env("RUNE_API_KEY_ENV", "RUNE_FIXTURE_KEY")
        .env("RUNE_FIXTURE_KEY", "fixture-key")
        .current_dir(plain(&project))
        .args(["--permission-mode", "full-access", "--allow-unsandboxed"])
        .args(["--add-dir", &plain(&shared)])
        .args(["ask", "--json", "--no-save", "Change the files."])
        .output()
        .expect("ask");
    assert!(output.status.success(), "{output:?}");

    let requests = provider.requests();
    let last: Value = serde_json::from_str(&requests.last().expect("request").body).expect("JSON");
    let results: Vec<&str> = last["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| message["content"].as_str().expect("text"))
        .collect();
    let [wrote, edited, renamed, other] = results[..] else {
        panic!("four results: {results:?}");
    };
    assert!(wrote.starts_with("Wrote `src/a.txt` ("), "{wrote}");
    assert!(edited.starts_with("Edited `src/a.txt` ("), "{edited}");
    assert_eq!(renamed, "Renamed `src/a.txt` to `src/b.txt`");
    // A short name here would be looked for in the workspace.
    assert!(
        other.starts_with(&format!("Wrote `{outside}` (")),
        "{other}"
    );
}

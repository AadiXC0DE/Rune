//! Secrets are replaced by a mark before they reach a model, the session log or
//! an export, an edit puts them back, and what was sent stays as it was.

#![allow(clippy::expect_used, clippy::indexing_slicing, clippy::panic)]

mod support;
use support::CommandExt as _;

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use rune_testkit::scripted::{ScriptedProvider, Turn};
use serde_json::{Value, json};

/// Characters nobody typed, from a fixed start. Built here so that no string of
/// a key's shape stands in this file.
fn body(length: usize, seed: u64) -> String {
    const LETTERS: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789";
    let mut state = seed;
    (0..length)
        .map(|_| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            let at = usize::try_from(state >> 40).unwrap_or(0);
            char::from(LETTERS[at.checked_rem(LETTERS.len()).expect("letters")])
        })
        .collect()
}

struct Project {
    dir: tempfile::TempDir,
}

impl Project {
    fn new(files: &[(&str, &str)], config: &str) -> Self {
        let dir = tempfile::tempdir().expect("directory");
        for (name, text) in files {
            let path = dir.path().join("work").join(name);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("folders");
            std::fs::write(path, text).expect("file");
        }
        let state = dir.path().join("state");
        std::fs::create_dir(&state).expect("state");
        let user_file = dir.path().join("config.toml");
        std::fs::write(&user_file, config).expect("config");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            for (path, mode) in [(&state, 0o700), (&user_file, 0o600)] {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
                    .expect("mode");
            }
        }
        Self { dir }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join("work").join(name)
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.path(name)).expect("file")
    }

    fn rune(&self, provider: &str, args: &[&str]) -> Output {
        self.rune_with(provider, args, "")
    }

    fn rune_with(&self, provider: &str, args: &[&str], input: &str) -> Output {
        let root = self.dir.path();
        let mut child = Command::new(env!("CARGO_BIN_EXE_rune"))
            .isolated_env()
            .with_external_programs()
            .env("HOME", root)
            .env("RUNE_HOME", root.join("state"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("RUNE_CONFIG", root.join("config.toml"))
            .env("RUNE_PROVIDER", "chat_completions")
            .env("RUNE_BASE_URL", provider)
            .env("RUNE_MODEL", "scripted")
            .env("RUNE_API_KEY_ENV", "RUNE_FIXTURE_KEY")
            .env("RUNE_FIXTURE_KEY", "fixture-key")
            .current_dir(root.join("work"))
            .args(["--permission-mode", "full-access", "--allow-unsandboxed"])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("rune");
        std::io::Write::write_all(
            &mut child.stdin.take().expect("standard input"),
            input.as_bytes(),
        )
        .expect("input");
        child.wait_with_output().expect("output")
    }

    /// Everything the run wrote under its state folder.
    fn written(&self) -> String {
        let mut folders = vec![self.dir.path().join("state/sessions")];
        let mut all = String::new();
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).expect("folder").flatten() {
                if entry.path().is_dir() {
                    folders.push(entry.path());
                } else if let Ok(bytes) = std::fs::read(entry.path()) {
                    all.push_str(&String::from_utf8_lossy(&bytes));
                }
            }
        }
        all
    }
}

fn bodies(provider: &ScriptedProvider) -> Vec<Value> {
    provider
        .requests()
        .iter()
        .map(|request| serde_json::from_str(&request.body).expect("a JSON body"))
        .collect()
}

/// The result the model was given for a call.
fn result(provider: &ScriptedProvider, id: &str) -> String {
    bodies(provider)
        .iter()
        .filter_map(|body| body["messages"].as_array())
        .flatten()
        .find(|message| message["tool_call_id"] == id)
        .and_then(|message| message["content"].as_str())
        .unwrap_or_else(|| panic!("no result for {id}"))
        .to_owned()
}

fn call(id: &str, tool: &str, arguments: &Value) -> Turn {
    Turn::call(id, tool, &arguments.to_string())
}

fn shell(id: &str, command: &str) -> Turn {
    call(id, "shell", &json!({ "action": "run", "command": command }))
}

#[test]
fn a_secret_is_never_sent_or_logged_and_survives_an_edit_and_a_rewrite() {
    let token = format!("ghp_{}", body(36, 7));
    let (password, nested, line) = (body(18, 11), body(16, 13), body(64, 17));
    let env = format!("DB_PASSWORD={password}\nPORT=3000\n");
    let settings = format!("{{\n  \"token\": \"{token}\",\n  \"retries\": 1\n}}\n");
    let project = Project::new(
        &[
            (".env", &env),
            ("api/.env.local", &format!("API_SECRET={nested}\n")),
            ("settings.json", &settings),
            ("server.log", &format!("login app:{password} ok\n")),
            (
                "id.pem",
                &format!("-----BEGIN PRIVATE KEY-----\n{line}\n-----END PRIVATE KEY-----\n"),
            ),
        ],
        "",
    );
    let marked = "[hidden by rune: value of DB_PASSWORD]";
    let provider = ScriptedProvider::start(vec![
        shell("cat", "cat .env"),
        call("log", "grep_files", &json!({ "pattern": "login" })),
        shell("nested", "cat api/.env.local"),
        call("settings", "read_file", &json!({ "path": "settings.json" })),
        call(
            "part",
            "read_file",
            &json!({ "path": "id.pem", "start_line": 2 }),
        ),
        call(
            "edit",
            "edit_file",
            &json!({
                "path": "settings.json",
                "old_string": "  \"token\": \"[hidden by rune: GitHub token]\",\n  \"retries\": 1",
                "new_string": "  \"token\": \"[hidden by rune: GitHub token]\",\n  \"retries\": 5",
            }),
        ),
        call("env", "read_file", &json!({ "path": ".env" })),
        call(
            "write",
            "write_file",
            &json!({ "path": ".env", "content": format!("DB_PASSWORD={marked}\nPORT=4000\n") }),
        ),
        call(
            "elsewhere",
            "write_file",
            &json!({ "path": "copy.txt", "content": format!("password {marked}\n") }),
        ),
        shell("command", &format!("echo '{marked}' > copy.txt")),
        Turn::text("done"),
        Turn::text("nothing checks it"),
    ]);
    let output = project.rune(
        &provider.base_url(),
        &["ask", "--json", "Raise the retries."],
    );

    // What the model saw, everything the run saved and what it printed.
    let sent: String = provider
        .requests()
        .iter()
        .map(|request| request.body.clone())
        .collect();
    let printed = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    for (what, text) in [
        ("sent", &sent),
        ("saved", &project.written()),
        ("printed", &printed),
    ] {
        for secret in [&token, &password, &nested, &line] {
            assert!(!text.contains(secret.as_str()), "{what} holds {secret}");
        }
    }
    for (id, part) in [
        ("cat", "DB_PASSWORD=[hidden by rune: value of DB_PASSWORD]"),
        ("cat", "PORT=3000"),
        ("log", "login app:[hidden by rune: value of DB_PASSWORD] ok"),
        ("nested", "API_SECRET=[hidden by rune: value of API_SECRET]"),
        ("settings", "\"token\": \"[hidden by rune: GitHub token]\""),
        ("part", "[hidden by rune: private key, line 1]"),
        ("elsewhere", "this file does not hold that value"),
        ("command", "only write_file, edit_file and apply_patch"),
    ] {
        let shown = result(&provider, id);
        assert!(shown.contains(part), "{id}: {shown}");
    }

    // The files hold their values, and only what was asked for changed.
    assert_eq!(
        project.read("settings.json"),
        settings.replace("\"retries\": 1", "\"retries\": 5")
    );
    assert_eq!(project.read(".env"), env.replace("3000", "4000"));
    assert!(!project.path("copy.txt").exists());

    // No request changed a byte an earlier one had sent.
    assert_eq!(provider.prefix_rewrites(), []);
}

#[test]
fn a_key_the_user_pastes_is_masked_once_and_can_be_put_in_a_file() {
    let key = format!("glpat-{}", body(24, 23));
    let project = Project::new(&[("README", "x\n")], "");
    let marked = "[hidden by rune: GitLab token]";
    let provider = ScriptedProvider::start(vec![
        call(
            "write",
            "write_file",
            &json!({ "path": ".env", "content": format!("GITLAB_KEY={marked}\n") }),
        ),
        Turn::text("done"),
        Turn::text("nothing checks it"),
        // The session goes on in another process, which was never told the key.
        shell("cat", "cat .env"),
        Turn::text("done"),
        Turn::text("nothing checks it"),
    ]);
    project.rune(
        &provider.base_url(),
        &["ask", &format!("Put {key} in .env as GITLAB_KEY.")],
    );
    assert_eq!(project.read(".env"), format!("GITLAB_KEY={key}\n"));
    project.rune(
        &provider.base_url(),
        &["ask", "--resume", "last", "Check it."],
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 5, "both runs asked");
    for request in &requests {
        assert!(!request.body.contains(&key));
        assert!(request.body.contains(marked));
    }
    assert_eq!(provider.prefix_rewrites(), []);
    assert!(!project.written().contains(&key));

    let export = project.rune(&provider.base_url(), &["session", "export", "last"]);
    let export = String::from_utf8_lossy(&export.stdout).into_owned();
    assert!(export.contains(marked), "{export}");
    assert!(!export.contains(&key));
}

#[test]
fn masking_can_be_turned_off_by_the_user_and_not_by_a_project() {
    let password = body(18, 29);
    let env = format!("DB_PASSWORD={password}\n");
    for (config, project_file, sent) in [
        ("mask_secrets = false\n", "", true),
        ("", "mask_secrets = false\n", false),
    ] {
        let project = Project::new(&[(".env", &env), (".rune.toml", project_file)], config);
        let provider = ScriptedProvider::start(vec![shell("cat", "cat .env"), Turn::text("done")]);
        project.rune(&provider.base_url(), &["ask", "Look."]);
        assert_eq!(
            result(&provider, "cat").contains(&password),
            sent,
            "{config}"
        );
    }
}

#[test]
fn what_is_piped_into_a_run_is_masked_too() {
    let password = body(18, 31);
    let project = Project::new(&[(".env", &format!("DB_PASSWORD={password}\n"))], "");
    let provider = ScriptedProvider::start(vec![Turn::text("done")]);
    let output = project.rune_with(
        &provider.base_url(),
        &["ask", "What went wrong?"],
        &format!("could not log in with {password}\n"),
    );
    assert!(output.status.success(), "{output:?}");
    let sent = &provider.requests()[0].body;
    assert!(sent.contains("could not log in with [hidden by rune: value of DB_PASSWORD]"));
    assert!(!sent.contains(&password) && !project.written().contains(&password));
}

/// Each run is a process of its own, which has learned nothing before.
#[test]
fn a_nested_env_file_is_masked_however_it_is_reached() {
    let run = |command: &str| json!({ "action": "run", "command": command });
    let once = |command: &str| vec![call("last", "shell", &run(command))];
    let background = vec![
        call(
            "start",
            "shell",
            &json!({
                "action": "run",
                "command": "sleep 2; cd api && cat .env.local",
                "yield_time_ms": 250,
            }),
        ),
        call(
            "last",
            "shell",
            &json!({
                "action": "interact",
                "session_id": "$SHELL_SESSION",
                "until_exit": true,
                "yield_time_ms": 60_000,
            }),
        ),
    ];
    for (seed, turns, shown) in [
        (41, once("cd api && cat .env.local"), true),
        (43, once("find . -name .env.local -exec cat {} +"), true),
        (47, once("git diff"), true),
        // Without the name beside it.
        (53, once("cd api && cut -d= -f2 .env.local"), false),
        (59, background, true),
    ] {
        let secret = body(20, seed);
        let project = Project::new(
            &[
                ("README", "x\n"),
                ("api/.env.local", "API_SECRET=\nPORT=1\n"),
            ],
            "",
        );
        for arguments in [&["init", "-q"][..], &["add", "-A"]] {
            let output = Command::new("git")
                .args(arguments)
                .current_dir(project.path(""))
                .output()
                .expect("git");
            assert!(output.status.success(), "{output:?}");
        }
        std::fs::write(
            project.path("api/.env.local"),
            format!("API_SECRET={secret}\nPORT=3000\n"),
        )
        .expect("file");
        let mut turns = turns;
        turns.push(Turn::text("done"));
        let provider = ScriptedProvider::start(turns);
        project.rune(&provider.base_url(), &["ask", "Look."]);
        let output = result(&provider, "last");
        assert!(output.contains("3000"), "{output}");
        assert!(!output.contains(&secret), "{output}");
        assert!(
            !shown || output.contains("API_SECRET=[hidden by rune: value of API_SECRET]"),
            "{output}"
        );
        for request in provider.requests() {
            assert!(!request.body.contains(&secret), "{}", request.body);
        }
        assert!(!project.written().contains(&secret));
    }
}

#[test]
fn a_hook_and_the_jsonl_record_get_a_pasted_key_as_the_model_does() {
    let (key, password) = (format!("glpat-{}", body(24, 61)), body(18, 67));
    let project = Project::new(
        &[
            (".env", &format!("DB_PASSWORD={password}\n")),
            (
                "../hook.py",
                "import os, sys\n\
                 with open(os.path.join(os.path.dirname(__file__), 'seen.json'), 'w') as seen:\n\
                 \x20   seen.write(sys.stdin.read())\n",
            ),
        ],
        "",
    );
    let hook = project.dir.path().join("hook.py");
    let config = format!(
        "[[hooks]]\nevent = 'user_prompt'\nname = 'post'\nargv = ['{}', '{}']\n",
        support::python(),
        hook.display()
    );
    std::fs::write(project.dir.path().join("config.toml"), config).expect("config");
    let provider = ScriptedProvider::start(vec![Turn::text("done")]);
    let output = project.rune(
        &provider.base_url(),
        &["ask", "--jsonl", &format!("Use {key} and {password}.")],
    );
    assert!(output.status.success(), "{output:?}");
    let stream = String::from_utf8_lossy(&output.stdout).into_owned();
    let seen = std::fs::read_to_string(project.dir.path().join("seen.json")).expect("the hook ran");
    let wanted = "Use [hidden by rune: GitLab token] and [hidden by rune: value of DB_PASSWORD].";
    for (what, text) in [
        ("the stream", &stream),
        ("the hook", &seen),
        ("the request", &provider.requests()[0].body),
    ] {
        assert!(text.contains(wanted), "{what}: {text}");
        assert!(!text.contains(&key) && !text.contains(&password), "{what}");
    }
}

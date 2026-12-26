//! What `site/pages/trust.md` says Rune does without asking: a whole session in
//! a terminal, watched from outside, and a test behind each point of the page.

#![allow(clippy::expect_used, clippy::panic)]

mod support;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use rune_testkit::routes::{Reply, RouteServer};
use rune_testkit::scripted::{ScriptedProvider, Turn};
use serde_json::json;

/// Longest something is waited for on a slow machine.
const WAIT: Duration = Duration::from_secs(60);

/// Every point of the page, by how it begins, and the tests that hold it.
const POINTS: &[(&str, &[(&str, &str)])] = &[
    (
        "Rune reads files, and changes those of the project, without asking.",
        &[
            (
                "crates/rune/src/permissions.rs",
                "a_fresh_install_allows_reading_without_asking",
            ),
            (
                "crates/rune/src/permissions.rs",
                "a_file_rename_is_allowed_by_default_and_can_be_denied_by_user_policy",
            ),
            (
                "crates/rune/src/permissions.rs",
                "writes_to_files_that_run_on_their_own_ask_in_every_checked_mode",
            ),
            (
                "crates/rune/tests/private_files.rs",
                "reading_any_private_file_is_asked_about_and_the_reviewer_is_told",
            ),
        ],
    ),
    (
        "In `auto`, the default, three kinds of commands run at once:",
        &[
            (
                "crates/rune/src/permissions.rs",
                "routine_read_only_commands_run_without_asking_in_auto_mode",
            ),
            (
                "crates/rune/src/permissions.rs",
                "routine_verification_runs_in_auto_mode_but_not_what_is_chained_to_it",
            ),
            (
                "crates/rune/tests/auto_undo.rs",
                "a_session_removes_a_file_without_a_prompt_and_undo_brings_it_back",
            ),
            (
                "crates/rune/tests/auto_review.rs",
                "where_a_sandbox_holds_it_a_command_that_only_adds_needs_no_review",
            ),
        ],
    ),
    (
        "Any other command is first read by a second model,",
        &[
            (
                "crates/rune/tests/auto_review.rs",
                "a_session_asks_about_a_held_action_and_runs_it_once_when_approved",
            ),
            (
                "crates/rune/tests/auto_review.rs",
                "a_headless_run_refuses_a_held_action",
            ),
        ],
    ),
    (
        "A command that publishes something, or destroys what undo cannot bring back,",
        &[
            (
                "crates/rune/tests/auto_review.rs",
                "a_session_asks_about_a_removal_without_asking_the_reviewer",
            ),
            (
                "crates/rune/tests/auto_undo.rs",
                "a_session_still_asks_about_an_ignored_file_and_a_typed_removal",
            ),
        ],
    ),
    (
        "In `ask` mode every command is put to you,",
        &[(
            "crates/rune/src/permissions.rs",
            "ask_mode_leaves_the_shell_unanswered",
        )],
    ),
    (
        "What a project brings to run by itself",
        &[(
            "crates/rune/tests/project_trust.rs",
            "rejecting_a_project_withdraws_everything_its_approval_gave",
        )],
    ),
    (
        "Rune installs no service and starts nothing at login.",
        &[
            (
                THIS,
                "a_session_contacts_two_places_and_leaves_nothing_running",
            ),
            (
                "crates/rune/tests/background.rs",
                "a_background_run_goes_on_by_itself",
            ),
        ],
    ),
    (
        "Rune never installs an update by itself.",
        &[(THIS, "a_newer_version_is_named_and_not_installed")],
    ),
    (
        "\"Always allow in this project\" saves the first words",
        &[
            (
                "crates/rune-policy/src/command_pattern.rs",
                "a_subcommand_is_kept_with_its_program",
            ),
            (
                "crates/rune-policy/src/command_pattern.rs",
                "an_interpreter_keeps_the_script_it_ran",
            ),
        ],
    ),
    (
        "Your messages, and the files and output the model reads,",
        &[(
            "crates/rune/tests/connect.rs",
            "an_exported_key_is_offered_first_and_nothing_is_sent_before_the_choice",
        )],
    ),
    (
        "By itself Rune contacts two other places.",
        &[(
            THIS,
            "a_session_contacts_two_places_and_leaves_nothing_running",
        )],
    ),
    (
        "`auto_upgrade = \"off\"` turns the first off,",
        &[(THIS, "each_of_the_two_places_can_be_turned_off")],
    ),
    (
        "When the model searches the web,",
        &[
            (
                "crates/rune/src/permissions.rs",
                "a_default_configuration_offers_search_and_asks_before_a_fetch",
            ),
            (
                "crates/rune/src/permissions.rs",
                "the_web_tools_are_refused_when_the_setting_is_off",
            ),
            (
                "crates/rune/tests/auto_review.rs",
                "a_fetch_of_the_address_the_user_wrote_needs_no_review_and_any_other_does",
            ),
        ],
    ),
    (
        "Rune has no account and no telemetry.",
        &[(
            THIS,
            "a_session_contacts_two_places_and_leaves_nothing_running",
        )],
    ),
    (
        "[Network](network.html)",
        &[("scripts/test_check_network_hosts.py", "")],
    ),
    (
        "The second model is paid for like any other request.",
        &[(
            "crates/rune/src/session/costs.rs",
            "helper_usage_appears_under_its_label_in_cost",
        )],
    ),
    (
        "`rune prompt --show`",
        &[(
            "crates/rune/tests/cli.rs",
            "prompt_reports_the_built_in_source",
        )],
    ),
    (
        "`--trace DIR`",
        &[("crates/rune/tests/cli.rs", "traces_redact_the_key")],
    ),
];

const THIS: &str = "crates/rune/tests/without_asking.rs";

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

#[test]
fn each_point_of_the_page_is_held_by_a_test() {
    let read = |path: &str| std::fs::read_to_string(repository().join(path)).expect("readable");
    let page = read("site/pages/trust.md");
    let points: Vec<&str> = page
        .lines()
        .filter_map(|line| line.strip_prefix("- "))
        .collect();
    assert_eq!(points.len(), POINTS.len(), "{points:#?}");
    for (point, (begins, tests)) in points.iter().zip(POINTS) {
        assert!(
            point.starts_with(begins),
            "no test is named for `{point}`; expected `{begins}`"
        );
        assert!(!tests.is_empty(), "{begins}");
        for (file, name) in *tests {
            assert!(
                name.is_empty() || read(file).contains(&format!("fn {name}(")),
                "{file} has no test {name}"
            );
        }
    }
}

/// Rune in a terminal: what is typed goes in, what it draws comes out.
struct Terminal {
    #[cfg(windows)]
    console: support::conpty::ConPty,
    #[cfg(unix)]
    child: std::process::Child,
    #[cfg(unix)]
    drawn: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
}

#[cfg(windows)]
impl Terminal {
    fn open(program: &Path, environment: &[(String, String)], folder: &Path) -> Self {
        let environment: Vec<(&str, &str)> = environment
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        let program = program.to_str().expect("utf8");
        Self {
            console: support::conpty::ConPty::spawn(&[program], &environment, folder, 120, 30)
                .expect("the console starts"),
        }
    }

    fn wait_for(&mut self, text: &str) {
        if let Err(message) = self.console.wait_for(text, WAIT) {
            panic!("{message}");
        }
    }

    fn write(&mut self, text: &str) {
        self.console.write(text.as_bytes()).expect("typed");
    }

    fn ends(&mut self) {
        let code = self.console.wait_exit(WAIT);
        assert_eq!(code, Some(0), "{}", self.console.screen());
    }
}

/// Runs a program in a pseudo terminal and passes on what goes in and out.
#[cfg(unix)]
const RELAY: &str = "
import fcntl, os, pty, select, struct, sys, termios
pid, terminal = pty.fork()
if pid == 0:
    os.execv(sys.argv[1], sys.argv[1:])
fcntl.ioctl(terminal, termios.TIOCSWINSZ, struct.pack('HHHH', 30, 120, 0, 0))
sources = [terminal, 0]
while True:
    for source in select.select(sources, [], [])[0]:
        try:
            data = os.read(source, 65536)
        except OSError:
            data = b''
        if data:
            os.write(1 if source == terminal else terminal, data)
        elif source == terminal:
            sys.exit(os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1]) & 255)
        else:
            sources.remove(0)
";

#[cfg(unix)]
impl Terminal {
    fn open(program: &Path, environment: &[(String, String)], folder: &Path) -> Self {
        use std::io::Read as _;
        use std::process::Stdio;

        let mut child = Command::new(support::python())
            .args(["-c", RELAY])
            .arg(program)
            .env_clear()
            .envs(environment.iter().map(|(name, value)| (name, value)))
            .current_dir(folder)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("python runs");
        let drawn = std::sync::Arc::<std::sync::Mutex<Vec<u8>>>::default();
        let mut output = child.stdout.take().expect("output");
        let sink = std::sync::Arc::clone(&drawn);
        std::thread::spawn(move || {
            let mut piece = [0_u8; 4096];
            while let Ok(read) = output.read(&mut piece) {
                if read == 0 {
                    break;
                }
                sink.lock().expect("lock").extend_from_slice(&piece[..read]);
            }
        });
        Self { child, drawn }
    }

    fn wait_for(&mut self, text: &str) {
        let drawn = std::sync::Arc::clone(&self.drawn);
        until(&format!("{text:?} on the screen"), || {
            String::from_utf8_lossy(&drawn.lock().expect("lock")).contains(text)
        });
    }

    fn write(&mut self, text: &str) {
        use std::io::Write as _;
        let input = self.child.stdin.as_mut().expect("input");
        input.write_all(text.as_bytes()).expect("typed");
        input.flush().expect("typed");
    }

    fn ends(&mut self) {
        let started = Instant::now();
        let code = loop {
            if let Some(code) = self.child.try_wait().expect("child") {
                break code;
            }
            assert!(
                started.elapsed() < WAIT,
                "the session did not end: {:?}",
                String::from_utf8_lossy(&self.drawn.lock().expect("lock"))
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(code.success(), "{code:?}");
    }
}

#[cfg(unix)]
impl Drop for Terminal {
    fn drop(&mut self) {
        // The terminal goes with the relay, and hangs up what runs in it.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Terminal {
    /// Types a line, and presses Enter once it is drawn.
    fn enter(&mut self, line: &str) {
        self.write(line);
        self.wait_for(line);
        self.write("\r");
    }
}

fn until(what: &str, mut holds: impl FnMut() -> bool) {
    let started = Instant::now();
    while !holds() {
        assert!(started.elapsed() < WAIT, "waited too long for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A machine with Rune on it: a home, a program in a folder of its own, a model,
/// and a proxy every connection to another machine goes through. It lets none pass.
struct Machine {
    root: tempfile::TempDir,
    provider: ScriptedProvider,
    outside: RouteServer,
    extra: Vec<(String, String)>,
}

impl Machine {
    fn new(config: &str, turns: Vec<Turn>) -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        for folder in ["bin", "config", "project"] {
            std::fs::create_dir(root.path().join(folder)).expect("folder");
        }
        std::fs::copy(
            env!("CARGO_BIN_EXE_rune"),
            root.path().join("bin").join(NAME),
        )
        .expect("copy");
        std::fs::write(root.path().join("config/config.toml"), config).expect("config");
        Self {
            root,
            provider: ScriptedProvider::start(turns),
            outside: RouteServer::start(|_| Reply::missing()),
            extra: Vec::new(),
        }
    }

    fn open(&self) -> Terminal {
        let root = self.root.path();
        let text = |relative: &str| root.join(relative).to_string_lossy().into_owned();
        let mut environment: Vec<(String, String)> = [
            ("HOME", text("")),
            ("USERPROFILE", text("")),
            ("APPDATA", text("appdata")),
            ("LOCALAPPDATA", text("localappdata")),
            ("XDG_CONFIG_HOME", text("xdg-config")),
            ("XDG_DATA_HOME", text("data")),
            ("XDG_STATE_HOME", text("xdg-state")),
            ("RUNE_HOME", text("state")),
            ("RUNE_CONFIG", text("config/config.toml")),
            // A preset the published price list describes, at another address.
            ("RUNE_PROVIDER", "mistral".to_owned()),
            ("RUNE_BASE_URL", self.provider.base_url()),
            ("RUNE_MODEL", "scripted".to_owned()),
            ("RUNE_API_KEY_ENV", "RUNE_TRUST_TEST_KEY".to_owned()),
            ("RUNE_TRUST_TEST_KEY", "fixture-key".to_owned()),
            ("HTTPS_PROXY", self.outside.address()),
            ("TERM", "xterm-256color".to_owned()),
            ("NO_COLOR", "1".to_owned()),
            // What is typed here is never a paste, however fast it arrives.
            ("RUNE_PASTE_BURST", "0".to_owned()),
        ]
        .map(|(name, value)| (name.to_owned(), value))
        .to_vec();
        if cfg!(windows) {
            environment.push(("RUNE_SHELL".to_owned(), "powershell".to_owned()));
        } else {
            environment.push(("RUNE_ALLOW_UNSANDBOXED".to_owned(), "1".to_owned()));
        }
        for name in ["PATH", "SystemRoot", "windir"] {
            if let Ok(value) = std::env::var(name) {
                environment.push((name.to_owned(), value));
            }
        }
        environment.extend(self.extra.iter().cloned());
        Terminal::open(
            &root.join("bin").join(NAME),
            &environment,
            &root.join("project"),
        )
    }

    /// The addresses asked for outside this machine, sorted, each once.
    fn contacted(&self) -> Vec<String> {
        let mut hosts: Vec<String> = self
            .outside
            .lines()
            .iter()
            .map(|line| line.split(' ').nth(1).unwrap_or(line).to_owned())
            .collect();
        hosts.sort();
        hosts.dedup();
        hosts
    }

    /// Whether the folder of the program holds the program alone, unchanged.
    fn program_is_untouched(&self) -> bool {
        let folder = self.root.path().join("bin");
        let names: Vec<_> = std::fs::read_dir(&folder)
            .expect("folder")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        names == [NAME]
            && std::fs::read(folder.join(NAME)).expect("program")
                == std::fs::read(env!("CARGO_BIN_EXE_rune")).expect("program")
    }
}

const NAME: &str = if cfg!(windows) { "rune.exe" } else { "rune" };

/// Whether a process with `mark` in its command line is there.
fn is_there(mark: &str) -> bool {
    let output = if cfg!(windows) {
        // The mark is split, so this command does not find itself.
        let (head, tail) = mark.split_at(4);
        Command::new("powershell")
            .args(["-NoProfile", "-Command"])
            .arg(format!(
                "@(Get-CimInstance Win32_Process | Where-Object {{ $_.CommandLine -like \
                 ('*' + '{head}' + '{tail}' + '*') }}).Count"
            ))
            .output()
            .expect("powershell")
    } else {
        Command::new("pgrep")
            .args(["-f", mark])
            .output()
            .expect("pgrep")
    };
    !matches!(String::from_utf8_lossy(&output.stdout).trim(), "" | "0")
}

#[test]
fn a_session_contacts_two_places_and_leaves_nothing_running() {
    let mark = format!("trust{}", std::process::id());
    let command = if cfg!(windows) {
        format!("Set-Content running {mark}; Start-Sleep 120; echo {mark}")
    } else {
        format!("echo {mark} > running; sleep 120; echo {mark}")
    };
    let call = json!({ "action": "run", "command": command, "yield_time_ms": 100 });
    let machine = Machine::new(
        "permission_mode = \"full-access\"\n",
        vec![
            Turn::call("c1", "shell", &call.to_string()),
            Turn::text("It is running."),
            // Asked for when the command had written its file before the answer came.
            Turn::text("Nothing to check."),
        ],
    );
    let mut terminal = machine.open();
    terminal.wait_for("/ commands");
    terminal.enter("start the server");
    terminal.wait_for("It is running.");
    until("the command", || {
        machine.root.path().join("project/running").exists()
    });
    assert!(is_there(&mark));
    until("both addresses", || machine.contacted().len() >= 2);

    terminal.enter("/quit");
    terminal.ends();
    until("the command to end with its session", || !is_there(&mark));
    assert_eq!(
        machine.contacted(),
        ["api.github.com:443", "models.dev:443"],
        "{:?}",
        machine.outside.lines()
    );
    assert!(machine.program_is_untouched());
}

#[test]
fn each_of_the_two_places_can_be_turned_off() {
    for (config, left) in [
        ("auto_upgrade = \"off\"\n", vec!["models.dev:443"]),
        ("model_catalog = false\n", vec!["api.github.com:443"]),
        ("offline = true\n", vec![]),
    ] {
        let machine = Machine::new(config, vec![Turn::text("ANSWERED")]);
        let mut terminal = machine.open();
        terminal.wait_for("/ commands");
        terminal.enter("say something");
        terminal.wait_for("ANSWERED");
        until("what is left on", || {
            machine.contacted().len() >= left.len()
        });
        terminal.enter("/quit");
        terminal.ends();
        assert_eq!(machine.contacted(), left, "{config}");
    }
}

#[test]
fn a_newer_version_is_named_and_not_installed() {
    let releases =
        RouteServer::start(|_| Reply::json(&json!({ "tag_name": "v99.0.0", "assets": [] })));
    let mut machine = Machine::new(
        "model_catalog = false\n",
        vec![Turn::text("ANSWERED"), Turn::text("ANSWERED")],
    );
    machine.extra = vec![(
        "RUNE_RELEASES_API".to_owned(),
        format!("{}/latest", releases.address()),
    )];
    // Found by one session and named again by the next, which has no need to ask.
    let answer = machine.root.path().join("state/update-check.json");
    for _ in 0..2 {
        let mut terminal = machine.open();
        terminal.wait_for("/ commands");
        // It is named before the next message is typed, not in the middle of one.
        until("the answer about the newest version", || answer.exists());
        terminal.enter("say something");
        terminal.wait_for("rune 99.0.0 is available; run rune upgrade");
        terminal.enter("/quit");
        terminal.ends();
        assert!(machine.program_is_untouched());
    }
    assert_eq!(releases.lines(), ["GET /latest"]);
    assert_eq!(machine.contacted(), Vec::<String>::new());
}

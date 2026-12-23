//! Commands held to the hosts of `network_hosts`, through the real binary, a
//! scripted provider and servers of this machine.
//!
//! A machine without a sandbox that works skips the tests that need one and
//! says so; `RUNE_REQUIRE_NETWORK_HOSTS=1` makes that a failure. No test needs a
//! network: a name that has to lead somewhere is given to a proxy of the
//! test's own, which Rune passes it on to.

#![allow(clippy::expect_used, clippy::panic)]

#[path = "support/editor.rs"]
mod editor;
mod support;

use std::io::{BufRead as _, BufReader, Write as _};
use std::net::TcpListener;
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};

use camino::Utf8PathBuf;
use rune_core::hosts::HostList;
use rune_exec::network::Hosts;
use rune_testkit::scripted::{ScriptedProvider, Turn};
use rune_tools::hosts::HostAnswer;
use rune_tools::shell::Shell;
use rune_tools::{ExecutionContext, Tool as _, ToolOutput};
use serde_json::{Value, json};
use support::CommandExt as _;

/// PowerShell has another program under the short name.
const CURL: &str = if cfg!(windows) { "curl.exe" } else { "curl" };

/// A server that answers every request with one word and remembers what was
/// asked of it.
struct Server {
    port: u16,
    asked: Arc<Mutex<Vec<String>>>,
}

impl Server {
    fn start(word: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a server");
        let port = listener.local_addr().expect("address").port();
        let asked: Arc<Mutex<Vec<String>>> = Arc::default();
        let known = Arc::clone(&asked);
        std::thread::spawn(move || {
            for mut client in listener.incoming().flatten() {
                let mut line = String::new();
                let mut reader = BufReader::new(client.try_clone().expect("clone"));
                let _ = reader.read_line(&mut line);
                known.lock().expect("lock").push(line.trim().to_owned());
                while reader.read_line(&mut line).is_ok_and(|read| read > 2) {}
                let _ = write!(
                    client,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{word}",
                    word.len()
                );
            }
        });
        Self { port, asked }
    }

    fn asked(&self) -> Vec<String> {
        self.asked.lock().expect("lock").clone()
    }
}

struct Fixture {
    root: tempfile::TempDir,
    variables: Vec<(&'static str, String)>,
}

impl Fixture {
    /// A home whose configuration is `config`, and an empty project.
    fn new(config: &str) -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        for folder in ["home", "project"] {
            std::fs::create_dir(root.path().join(folder)).expect("folder");
        }
        std::fs::write(root.path().join("home/config.toml"), config).expect("config");
        Self {
            root,
            variables: Vec::new(),
        }
    }

    fn with(mut self, name: &'static str, value: String) -> Self {
        self.variables.push((name, value));
        self
    }

    fn rune(&self) -> Command {
        let home = self.root.path().join("home");
        let mut command = Command::new(env!("CARGO_BIN_EXE_rune"));
        command
            .isolated_env()
            .with_external_programs()
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("RUNE_HOME", home.join("state"))
            .env("RUNE_CONFIG", home.join("config.toml"))
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_DATA_HOME", home.join("data"))
            .env("RUNE_SANDBOX", "windows")
            .envs(self.variables.iter().map(|(name, value)| (name, value)))
            .current_dir(self.root.path().join("project"));
        for name in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        command
    }

    fn explain(&self, flags: &[&str]) -> Value {
        let output = self
            .rune()
            .args(flags)
            .args(["sandbox", "explain", "--json"])
            .output()
            .expect("explain");
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice(&output.stdout).expect("JSON")
    }

    /// Whether commands can be held here; says so when a test is skipped.
    fn holds(&self) -> bool {
        let report = self.explain(&[]);
        if ["enforced", "partial"].contains(&report["enforcement"].as_str().unwrap_or_default()) {
            return true;
        }
        assert!(
            std::env::var_os("RUNE_REQUIRE_NETWORK_HOSTS").is_none(),
            "a sandbox is required: {report}"
        );
        eprintln!(
            "SKIPPED: no sandbox here holds a command: {}",
            report["reason"]
        );
        false
    }

    /// Has the scripted model make these shell calls, and returns what each
    /// gave back and the first request.
    fn run_calls(&self, flags: &[&str], calls: &[Value]) -> (Vec<String>, String) {
        let mut turns: Vec<Turn> = calls
            .iter()
            .enumerate()
            .map(|(index, call)| Turn::call(&format!("c{index}"), "shell", &call.to_string()))
            .collect();
        turns.extend([Turn::text("Done."), Turn::text("Done.")]);
        let provider = ScriptedProvider::start(turns);
        let output = self
            .rune()
            .env("RUNE_PROVIDER", "chat_completions")
            .env("RUNE_BASE_URL", provider.base_url())
            .env("RUNE_MODEL", "scripted")
            .env("RUNE_API_KEY_ENV", "RUNE_FIXTURE_KEY")
            .env("RUNE_FIXTURE_KEY", "fixture-key")
            .args(["--permission-mode", "full-access"])
            .args(flags)
            .args(["ask", "--json", "--no-save", "Run them."])
            .output()
            .expect("ask");
        assert!(output.status.success(), "{output:?}");
        let requests = provider.requests();
        let last: Value =
            serde_json::from_str(&requests.last().expect("request").body).expect("JSON");
        let results = last["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .filter(|message| message["role"] == "tool")
            .map(|message| message["content"].as_str().expect("text").to_owned())
            .collect::<Vec<_>>();
        assert_eq!(results.len(), calls.len(), "{results:?}");
        (results, requests[0].body.clone())
    }

    fn run(&self, flags: &[&str], commands: &[String]) -> Vec<String> {
        let calls: Vec<Value> = commands
            .iter()
            .map(|command| json!({"action": "run", "command": command}))
            .collect();
        self.run_calls(flags, &calls).0
    }
}

/// Fetches an address the way the environment says.
fn fetch(url: &str) -> String {
    format!("{CURL} -sS -f --max-time 20 {url}")
}

/// Fetches it past any proxy.
fn fetch_directly(url: &str) -> String {
    format!("{CURL} -sS -f --max-time 20 --noproxy '*' {url}")
}

#[test]
fn a_command_reaches_a_listed_host_and_no_other() {
    let listed = Server::start("welcome-inside");
    let other = Server::start("not-this-one");
    let fixture = Fixture::new(&format!(
        "network_hosts = [\"127.0.0.1:{}\"]\n",
        listed.port
    ));
    if !fixture.holds() {
        return;
    }
    let at = |server: &Server| format!("http://127.0.0.1:{}/x", server.port);
    let results = fixture.run(
        &[],
        &[
            fetch(&at(&listed)),
            fetch(&at(&other)),
            fetch_directly(&at(&other)),
            fetch_directly(&at(&listed)),
        ],
    );
    assert!(results[0].contains("welcome-inside"), "{}", results[0]);
    assert!(!results[0].contains("[network"), "{}", results[0]);
    let said = format!(
        "[network: 127.0.0.1:{} is not in network_hosts. Only the user can allow more, in \
         network_hosts of their own configuration]",
        other.port
    );
    assert!(results[1].contains(&said), "{}", results[1]);
    // A program that does not ask the gate gets nowhere, a listed host included.
    for result in &results[2..] {
        assert!(!result.contains("[exited with status 0]"), "{result}");
    }
    assert_eq!(other.asked(), [""; 0]);
    assert_eq!(listed.asked(), ["GET /x HTTP/1.1"]);
}

#[test]
fn a_name_is_passed_on_to_the_proxy_the_machine_has() {
    let outside = Server::start("from-the-registry");
    let proxy = format!("http://127.0.0.1:{}", outside.port);
    let fixture = Fixture::new("network_hosts = [\"registry.test\", \"*.wide.test\"]\n")
        .with("HTTP_PROXY", proxy.clone())
        .with("HTTPS_PROXY", proxy);
    if !fixture.holds() {
        return;
    }
    let results = fixture.run(
        &[],
        &[
            fetch("http://registry.test/a"),
            fetch("http://deep.wide.test/b"),
            fetch("http://elsewhere.test/c"),
        ],
    );
    for result in &results[..2] {
        assert!(result.contains("from-the-registry"), "{result}");
    }
    assert!(
        results[2].contains("elsewhere.test:80 is not in network_hosts"),
        "{}",
        results[2]
    );
    assert_eq!(
        outside.asked(),
        [
            "GET http://registry.test/a HTTP/1.1",
            "GET http://deep.wide.test/b HTTP/1.1"
        ]
    );
}

/// What a session with `entries` may reach, where every name leads to this
/// machine and `names` are the ones that were looked up.
fn hosts(entries: &[String], names: &Arc<Mutex<Vec<String>>>) -> Arc<Hosts> {
    let mut list = HostList::default();
    for entry in entries {
        list.add(entry).expect("an entry");
    }
    let names = Arc::clone(names);
    let hosts = Hosts::new(list, env!("CARGO_BIN_EXE_rune").into(), &|_| None).with_resolver(
        Box::new(move |name, port| {
            names.lock().expect("lock").push(name.to_owned());
            Ok(vec![([127, 0, 0, 1], port).into()])
        }),
    );
    Arc::new(hosts)
}

/// A project and the shell tool, used in this process as a session does.
struct Session {
    _root: tempfile::TempDir,
    context: ExecutionContext,
    shell: Shell,
}

impl Session {
    /// `None` where no sandbox holds a command, which is said.
    fn new(hosts: Arc<Hosts>) -> Option<Self> {
        static FOLDER: OnceLock<tempfile::TempDir> = OnceLock::new();
        if !Fixture::new("").holds() {
            return None;
        }
        let path = |folder: &tempfile::TempDir| {
            Utf8PathBuf::from_path_buf(folder.path().canonicalize().expect("path")).expect("utf8")
        };
        if cfg!(windows) {
            let folder = FOLDER.get_or_init(|| tempfile::tempdir().expect("tempdir"));
            rune_exec::sandbox::choose_windows_container(
                env!("CARGO_BIN_EXE_rune").into(),
                path(folder),
            );
        }
        let root = tempfile::tempdir().expect("tempdir");
        Some(Self {
            context: ExecutionContext::new(path(&root)).with_hosts(Some(hosts)),
            _root: root,
            shell: Shell::default(),
        })
    }

    fn call(&self, arguments: &Value) -> ToolOutput {
        self.shell.call(arguments, &self.context).expect("a call")
    }

    /// Runs a command, with the user answering about hosts by `answer`, and
    /// returns what the model gets and what the user was asked.
    fn run_asking(
        &self,
        command: &str,
        answer: impl Fn(&str) -> HostAnswer,
    ) -> (ToolOutput, Vec<String>) {
        let asked = Mutex::new(Vec::new());
        let arguments = json!({"action": "run", "command": command});
        let output = rune_tools::hosts::run_asking(
            &self.context,
            &arguments,
            |context| self.shell.call(&arguments, context),
            |host| {
                asked.lock().expect("lock").push(host.to_owned());
                answer(host)
            },
        );
        (
            output.expect("a call"),
            asked.into_inner().expect("questions"),
        )
    }
}

#[test]
fn a_command_that_runs_on_keeps_its_way_out() {
    let listed = Server::start("welcome-later");
    let names = Arc::default();
    let entry = format!("127.0.0.1:{}", listed.port);
    let Some(session) = Session::new(hosts(&[entry], &names)) else {
        return;
    };
    // Both PowerShell and bash read this.
    let command = format!(
        "sleep 3; {}",
        fetch(&format!("http://127.0.0.1:{}/x", listed.port))
    );
    let started = session.call(&json!({"action": "run", "command": command, "yield_time_ms": 250}));
    let id = started
        .text
        .split_whitespace()
        .find(|word| word.starts_with("shell-"))
        .expect("a session")
        .to_owned();
    // Another command comes and goes meanwhile.
    assert!(
        !session
            .call(&json!({"action": "run", "command": "echo x"}))
            .is_error
    );
    let mut ended = String::new();
    while !ended.contains("status") {
        let wait = json!({"action": "interact", "session_id": id, "until": "exit"});
        ended = session.call(&wait).text;
    }
    assert!(ended.contains("welcome-later"), "{ended}");
}

/// The step that stands between the sandbox and the command leaves the command
/// its terminal, and no child it did not start.
#[cfg(target_os = "linux")]
#[test]
fn a_command_at_a_terminal_reaches_out_and_has_no_strange_child() {
    let listed = Server::start("welcome-terminal");
    let entry = format!("127.0.0.1:{}", listed.port);
    let Some(session) = Session::new(hosts(&[entry], &Arc::default())) else {
        return;
    };
    let command = format!(
        "test -t 0 && echo at-a-$(basename \"$(dirname \"$(tty)\")\"); \
         echo \"children:$(ps -o pid= --ppid $$ | wc -l)\"; {}",
        fetch(&format!("http://127.0.0.1:{}/x", listed.port))
    );
    let output = session.call(&json!({"action": "run", "command": command, "pty": true}));
    assert!(output.text.contains("at-a-pts"), "{}", output.text);
    assert!(output.text.contains("welcome-terminal"), "{}", output.text);
    // The substitution's own shell is one.
    assert!(output.text.contains("children:1"), "{}", output.text);
}

#[test]
fn a_listed_name_that_leads_to_this_machine_is_refused() {
    let server = Server::start("inside");
    let names = Arc::default();
    let entry = format!("good.test:{}", server.port);
    let Some(session) = Session::new(hosts(&[entry], &names)) else {
        return;
    };
    let command = fetch(&format!("http://good.test:{}/", server.port));
    let (output, asked) = session.run_asking(&command, |_| HostAnswer::Session);
    assert!(output.is_error);
    assert!(
        output.text.contains("leads to 127.0.0.1, on this machine"),
        "{}",
        output.text
    );
    // Yes to the name would not help, so there is no question about it.
    assert_eq!(asked, [""; 0]);
    assert_eq!(server.asked(), [""; 0]);
}

#[test]
fn a_refused_host_is_asked_about_and_the_command_runs_again() {
    let server = Server::start("welcome-now");
    let names: Arc<Mutex<Vec<String>>> = Arc::default();
    let Some(session) = Session::new(hosts(&[], &names)) else {
        return;
    };
    let place = format!("127.0.0.1:{}", server.port);
    let command = fetch(&format!("http://{place}/"));
    // The list names nothing here, so a server of this machine is not asked
    // for through the gate on its own.
    let command = command.replace("--max-time", "--noproxy nothing.test --max-time");

    let (no, asked) = session.run_asking(&command, |_| HostAnswer::No);
    assert!(
        no.is_error && no.text.contains("is not in network_hosts"),
        "{}",
        no.text
    );
    assert_eq!(asked, [place.as_str()]);
    // A no holds for the session: nobody is asked twice.
    let (again, asked) = session.run_asking(&command, |_| HostAnswer::Session);
    assert!(again.is_error);
    assert_eq!(asked, [""; 0]);
    assert_eq!(server.asked(), [""; 0]);

    let session = Session::new(hosts(&[], &names)).expect("held before");
    let (once, asked) = session.run_asking(&command, |_| HostAnswer::Once);
    assert!(once.text.contains("welcome-now"), "{}", once.text);
    assert!(!once.text.contains("[network"), "{}", once.text);
    assert_eq!(asked, [place.as_str()]);
    // Once was that command.
    let (_, asked) = session.run_asking(&command, |_| HostAnswer::Session);
    assert_eq!(asked, [place.as_str()]);
    let (after, asked) = session.run_asking(&command, |_| HostAnswer::No);
    assert!(after.text.contains("welcome-now"), "{}", after.text);
    assert_eq!(asked, [""; 0]);
    assert_eq!(server.asked().len(), 3);
}

#[test]
fn offline_and_the_whole_network_come_before_the_list() {
    let listed = Server::start("welcome-inside");
    let other = Server::start("welcome-outside");
    let fixture = Fixture::new(&format!(
        "network_hosts = [\"127.0.0.1:{}\"]\n",
        listed.port
    ));
    if !fixture.holds() {
        return;
    }
    let at = |server: &Server| fetch(&format!("http://127.0.0.1:{}/x", server.port));
    let offline = fixture.run(&["--offline"], &[at(&listed)]);
    assert!(!offline[0].contains("welcome"), "{}", offline[0]);
    assert_eq!(listed.asked(), [""; 0]);
    let all = fixture.run(&["--network"], &[at(&other)]);
    assert!(all[0].contains("welcome-outside"), "{}", all[0]);
}

/// The model is told nothing about hosts until one is refused, so the cached
/// start of a conversation does not depend on the setting.
#[test]
fn the_first_request_is_the_same_with_and_without_the_setting() {
    let without = Fixture::new("");
    let first = |hosts: &str| {
        let config = without.root.path().join("home/config.toml");
        std::fs::write(config, hosts).expect("config");
        // Not a run: nothing has to be held.
        let stop = json!({"action": "stop", "session_id": "none"});
        without.run_calls(&[], &[stop]).1
    };
    assert_eq!(first(""), first("network_hosts = [\"npm\"]\n"));
}

#[test]
fn without_a_sandbox_a_list_refuses_the_command() {
    // Without the search path Linux has no sandbox, and Windows none by choice.
    let mut fixture = Fixture::new("network_hosts = [\"npm\"]\nallow_unsandboxed = true\n");
    fixture.variables = vec![
        ("RUNE_SANDBOX", "auto".to_owned()),
        ("PATH", "/nowhere".to_owned()),
    ];
    if cfg!(target_os = "macos") {
        return;
    }
    let results = fixture.run(&[], &["echo ran > ran.txt".to_owned()]);
    assert!(
        results[0].contains("nothing here can hold it to network_hosts"),
        "{}",
        results[0]
    );
    assert!(results[0].contains("--network lets commands reach every host"));
    assert!(!fixture.root.path().join("project/ran.txt").exists());
    // The user can still say that every host is fine.
    let results = fixture.run(&["--network"], &["echo ran > ran.txt".to_owned()]);
    assert!(
        results[0].contains("exited with status 0"),
        "{}",
        results[0]
    );
}

/// Two sessions of one server: what the user allows in one says nothing about
/// the other.
#[test]
fn an_editor_asks_about_a_host_and_each_session_has_its_own_answers() {
    let outside = Server::start("from-the-registry");
    let config = "network_hosts = []\npermission_mode = 'full-access'\n";
    if !Fixture::new(config).holds() {
        return;
    }
    let root = tempfile::tempdir().expect("tempdir");
    let command = fetch("http://registry.test/");
    let call = json!({"action": "run", "command": command}).to_string();
    let turn = || [Turn::call("c", "shell", &call), Turn::text("Done.")];
    let provider = ScriptedProvider::start([turn(), turn(), turn()].concat());
    let proxy = format!("http://127.0.0.1:{}", outside.port);
    let mut variables = vec![("HTTP_PROXY", proxy.as_str()), ("RUNE_SANDBOX", "windows")];
    let programs = std::env::var("ProgramFiles").unwrap_or_default();
    if cfg!(windows) {
        variables.push(("ProgramFiles", &programs));
    }
    let mut editor = editor::Editor::start_with(root.path(), &provider, config, &variables);
    editor.answer = "allow_always";
    let project = |name: &str| {
        let path = root.path().join(name);
        std::fs::create_dir(&path).expect("project");
        path
    };
    let first = editor.open(&project("first"));
    editor.prompt(3, &first);
    assert_eq!(editor.permissions.len(), 1, "{:?}", editor.permissions);
    let question = editor.permissions[0].to_string();
    assert!(
        question.contains("Let the command reach registry.test:80?"),
        "{question}"
    );
    assert_eq!(outside.asked(), ["GET http://registry.test/ HTTP/1.1"]);
    editor.prompt(4, &first);
    assert_eq!(editor.permissions.len(), 1, "asked twice in one session");
    assert_eq!(outside.asked().len(), 2);

    editor.answer = "reject_once";
    let second = editor.open(&project("second"));
    editor.prompt(5, &second);
    assert_eq!(editor.permissions.len(), 2);
    assert_eq!(outside.asked().len(), 2);
}

/// A child that writes runs its commands in its copy, held to the same hosts, and
/// the user is asked about others by its name.
#[test]
fn a_child_in_its_copy_is_asked_about_too() {
    let outside = Server::start("from-the-registry");
    let config = "network_hosts = [\"listed.test\"]
permission_mode = 'full-access'
";
    let fixture = Fixture::new(config);
    if !fixture.holds() {
        return;
    }
    let root = tempfile::tempdir().expect("tempdir");
    let project = root.path().join("project");
    std::fs::create_dir(&project).expect("project");
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(&project)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.path().join("no-such-config"))
            .output()
            .expect("git runs");
        assert!(output.status.success(), "{output:?}");
    };
    git(&["init", "-q"]);
    std::fs::write(
        project.join("one.txt"),
        "one
",
    )
    .expect("file");
    git(&["add", "."]);
    git(&["commit", "-qm", "init"]);
    // The parent holds the task too, but escaped.
    let child = |turn: Turn| Turn {
        match_text: Some(":\"CHILD".to_owned()),
        ..turn
    };
    let get = |id: &str, url: &str| {
        let run = json!({"action": "run", "command": fetch(url)});
        child(Turn::call(id, "shell", &run.to_string()))
    };
    let start = json!({"action": "run", "task": "CHILD fetch", "write": true});
    let provider = ScriptedProvider::start(vec![
        Turn::call("start", "subagent", &start.to_string()),
        get("listed", "http://listed.test/a"),
        get("other", "http://other.test/b"),
        get("again", "http://other.test/c"),
        child(Turn::text("CHILD-DONE")),
        Turn::text("Done."),
    ]);
    let proxy = format!("http://127.0.0.1:{}", outside.port);
    let mut variables = vec![("HTTP_PROXY", proxy.as_str()), ("RUNE_SANDBOX", "windows")];
    let programs = std::env::var("ProgramFiles").unwrap_or_default();
    if cfg!(windows) {
        variables.push(("ProgramFiles", &programs));
    }
    let mut editor = editor::Editor::start_with(root.path(), &provider, config, &variables);
    editor.answer = "allow_always";
    let session = editor.open(&project);
    editor.prompt(3, &session);
    assert_eq!(
        outside.asked(),
        [
            "GET http://listed.test/a HTTP/1.1",
            "GET http://other.test/b HTTP/1.1",
            "GET http://other.test/c HTTP/1.1"
        ],
        "{:?}",
        provider.requests().last().map(|request| &request.body)
    );
    // Only the host no list names, once, and by the child's name.
    assert_eq!(editor.permissions.len(), 1, "{:?}", editor.permissions);
    let question = &editor.permissions[0]["toolCall"];
    let title = question["title"].as_str().expect("title");
    assert!(title.starts_with("Agent child-1: "), "{title}");
    assert!(
        question
            .to_string()
            .contains("Let the command reach other.test:80?"),
        "{question}"
    );
}

#[test]
fn the_reports_say_what_commands_reach() {
    let fixture = Fixture::new("network_hosts = [\"npm\", \"a.test:8080\"]\n");
    std::fs::write(
        fixture.root.path().join("project/.rune.toml"),
        "network_hosts = [\"b.test\"]\n",
    )
    .expect("project file");
    if !fixture.holds() {
        return;
    }
    let report = fixture.explain(&[]);
    assert_eq!(report["effective_network"], "network_hosts");
    assert_eq!(
        report["network_hosts"]["value"],
        json!(["npm", "a.test:8080"])
    );
    assert_eq!(report["network_hosts"]["source"], "user network_hosts");
    assert_eq!(report["project_network_hosts"], json!(["b.test"]));
    assert_eq!(
        fixture.explain(&["--offline"])["effective_network"],
        "denied"
    );
    assert_eq!(
        fixture.explain(&["--network"])["effective_network"],
        "allowed"
    );
    let text = |args: &[&str]| {
        let output = fixture.rune().args(args).output().expect("report");
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    let explained = text(&["sandbox", "explain"]);
    for part in [
        "network hosts: npm, a.test:8080 (source: user network_hosts)",
        "network hosts this project asks for: b.test (.rune.toml; allows nothing)",
        "what is sent to a listed host is not looked at",
    ] {
        assert!(explained.contains(part), "{explained}");
    }
    let doctor = text(&["doctor"]);
    assert!(
        doctor.contains("commands reach only npm, a.test:8080 (user network_hosts)"),
        "{doctor}"
    );
}

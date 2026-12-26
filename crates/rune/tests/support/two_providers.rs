//! A profile that is connected to two providers.

#![allow(dead_code, clippy::expect_used, clippy::panic)]

use std::io::Write as _;
use std::process::{Command, Stdio};

use rune_testkit::routes::RouteServer;
use serde_json::json;

use crate::support::CommandExt as _;

/// A profile connected to two providers: `first`, in use, with the model
/// `large`, and `second` with `small`.
pub struct Home {
    pub root: tempfile::TempDir,
}

impl Home {
    pub fn new(first: &RouteServer, second: &RouteServer, more: &str) -> Self {
        let root = tempfile::tempdir().expect("temporary directory");
        // The choice of a model is saved beside the configuration, in a folder
        // that has to be private.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))
                .expect("private profile");
        }
        let state = camino::Utf8PathBuf::from_path_buf(root.path().join("state")).expect("utf8");
        std::fs::create_dir(root.path().join("project")).expect("project");
        for index in 0..6 {
            std::fs::write(
                root.path().join(format!("project/f{index}.txt")),
                format!("some words of file {index} to read\n").repeat(500),
            )
            .expect("file");
        }
        let provider = |server: &RouteServer, model: &str, window: u64| {
            json!({
                "base_url": format!("{}/v1", server.address()),
                "anonymous": true,
                "models": [{"id": model, "context_window": window}],
            })
        };
        let known = json!({"version": 1, "providers": {
            "first": provider(first, "large", 200_000),
            "second": provider(second, "small", 20_000),
        }});
        rune_core::paths::create_dir_private(&state).expect("state");
        rune_core::paths::write_private(&state.join("connections.json"), &known.to_string())
            .expect("connections");
        rune_core::paths::write_private(
            &state.with_file_name("config.toml"),
            &format!(
                "provider = 'first'\nbase_url = '{}/v1'\nanonymous = true\n{more}\n\
                 [models.first]\nid = 'large'\ncontext_window = 200000\n\
                 prices = {{ input = 10000000, output = 10000000 }}\n\
                 [models.second]\nid = 'small'\ncontext_window = 20000\n\
                 prices = {{ input = 1000000, output = 1000000 }}\n",
                first.address()
            ),
        )
        .expect("configuration");
        Self { root }
    }

    pub fn command(&self) -> Command {
        let root = self.root.path();
        let mut command = Command::new(env!("CARGO_BIN_EXE_rune"));
        command
            .isolated_env()
            .with_external_programs()
            .env("HOME", root)
            .env("RUNE_HOME", root.join("state"))
            .env("RUNE_CONFIG", root.join("config.toml"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("RUNE_ALLOW_UNSANDBOXED", "1")
            .current_dir(root.join("project"));
        command
    }

    /// Types these lines into a session and returns what it showed.
    pub fn session(&self, lines: &str) -> String {
        let mut child = self
            .command()
            .arg("--accessible")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("rune");
        child
            .stdin
            .take()
            .expect("input")
            .write_all(lines.as_bytes())
            .expect("typed");
        let output = child.wait_with_output().expect("output");
        [output.stdout, output.stderr]
            .map(|shown| String::from_utf8_lossy(&shown).into_owned())
            .concat()
    }
}

/// The key [`Home::store_key`] stores.
pub const STORED_KEY: &str = "stored-fixture-key";

impl Home {
    /// Stores a key for a provider, as `rune connect` does.
    pub fn store_key(&self, provider: &str) {
        let state = self.root.path().join("state");
        rune_net::auth::store(
            &rune_core::paths::Paths::resolve(state.to_str(), None, None, None, state.to_str()),
            provider,
            STORED_KEY,
        )
        .expect("a stored key");
    }
}

/// A session of such a profile in a console, for what needs keys.
#[cfg(windows)]
pub struct Keys(crate::support::conpty::ConPty);

#[cfg(windows)]
impl Keys {
    /// Starts it and waits for the prompt.
    pub fn start(home: &Home) -> Self {
        Self::start_as(&home.command(), home)
    }

    /// The same with a command that has more in its environment.
    pub fn start_as(command: &Command, home: &Home) -> Self {
        let mut variables: Vec<(String, String)> = command
            .get_envs()
            .filter_map(|(name, value)| {
                Some((name.to_str()?.to_owned(), value?.to_str()?.to_owned()))
            })
            .collect();
        for name in ["SystemRoot", "PATH"] {
            variables.push((name.to_owned(), std::env::var(name).unwrap_or_default()));
        }
        let variables: Vec<(&str, &str)> = variables
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        let console = crate::support::conpty::ConPty::spawn(
            &[env!("CARGO_BIN_EXE_rune")],
            &variables,
            &home.root.path().join("project"),
            110,
            36,
        )
        .expect("the console starts");
        let mut keys = Self(console);
        keys.see("/ commands");
        keys
    }

    /// Waits until the screen shows this.
    pub fn see(&mut self, what: &str) {
        self.0
            .wait_for(what, std::time::Duration::from_secs(30))
            .unwrap_or_else(|message| panic!("{message}"));
    }

    /// Every byte the console was sent.
    pub fn sent(&self) -> String {
        self.0.transcript()
    }

    /// Waits until the program has ended.
    pub fn end(&mut self) -> Option<u32> {
        self.0.wait_exit(std::time::Duration::from_secs(30))
    }

    pub fn press(&mut self, keys: &str) {
        self.0.write(keys.as_bytes()).expect("typed");
    }

    /// Types a line and sends it.
    pub fn submit(&mut self, line: &str) {
        self.type_then(line, "\r");
    }

    /// Types a line, then this key once the keys no longer look like a paste.
    pub fn type_then(&mut self, line: &str, key: &str) {
        self.press(line);
        self.see(&format!("> {line}"));
        std::thread::sleep(std::time::Duration::from_millis(300));
        self.press(key);
    }
}

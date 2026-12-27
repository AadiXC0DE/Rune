//! The binary in a real terminal, the same on every system: a pseudo console on
//! Windows, a pseudo terminal elsewhere. What it draws is read as a screen.

#![allow(dead_code, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use rune_testkit::scripted::{ScriptedProvider, Turn};

/// Long enough for a cold start on a loaded machine.
pub const WAIT: Duration = Duration::from_secs(40);

/// A project in a home of its own, connected to a scripted provider.
pub struct Place {
    pub root: tempfile::TempDir,
    pub provider: ScriptedProvider,
}

impl Place {
    pub fn new(turns: Vec<Turn>) -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(root.path().join("project")).expect("project");
        std::fs::create_dir_all(root.path().join("config/rune")).expect("config folder");
        std::fs::write(
            root.path().join("config/rune/config.toml"),
            "auto_upgrade = false\n",
        )
        .expect("config");
        Self {
            root,
            provider: ScriptedProvider::start(turns),
        }
    }

    pub fn project(&self) -> PathBuf {
        self.root.path().join("project")
    }

    /// Everything the binary is given of the environment.
    pub fn environment(&self) -> Vec<(&'static str, String)> {
        let text = |name: &str| self.root.path().join(name).to_string_lossy().into_owned();
        let mut variables = vec![
            ("PATH", std::env::var("PATH").unwrap_or_default()),
            ("HOME", text("")),
            ("USERPROFILE", text("")),
            ("XDG_CONFIG_HOME", text("config")),
            ("XDG_DATA_HOME", text("data")),
            ("XDG_STATE_HOME", text("xdg-state")),
            ("RUNE_HOME", text("state")),
            ("RUNE_RELEASES_API", super::NO_RELEASE_LOOKUP.to_owned()),
            ("RUNE_PROVIDER", "chat_completions".to_owned()),
            ("RUNE_BASE_URL", self.provider.base_url()),
            ("RUNE_MODEL", "scripted".to_owned()),
            ("RUNE_API_KEY_ENV", "RUNE_TERMINAL_TEST_KEY".to_owned()),
            ("RUNE_TERMINAL_TEST_KEY", "fixture-key".to_owned()),
            ("RUNE_ALLOW_UNSANDBOXED", "1".to_owned()),
            ("NO_COLOR", "1".to_owned()),
            ("TERM", "xterm-256color".to_owned()),
        ];
        if cfg!(windows) {
            let system_root = std::env::var("SystemRoot").expect("SystemRoot");
            variables.push(("windir", system_root.clone()));
            variables.push(("SystemRoot", system_root));
            variables.push(("RUNE_SHELL", "powershell".to_owned()));
        }
        variables
    }

    /// Starts the binary in the project.
    pub fn start(&self, arguments: &[&str], cols: u16, rows: u16) -> Terminal {
        self.start_in(&self.project(), arguments, cols, rows)
    }

    /// Starts the binary in `folder`.
    pub fn start_in(&self, folder: &Path, arguments: &[&str], cols: u16, rows: u16) -> Terminal {
        Terminal::start(arguments, &self.environment(), folder, cols, rows)
    }

    /// Runs the binary without a terminal and returns what it printed.
    pub fn run(&self, arguments: &[&str], input: &str) -> std::process::Output {
        let child = std::process::Command::new(env!("CARGO_BIN_EXE_rune"))
            .env_clear()
            .envs(self.environment())
            .current_dir(self.project())
            .args(arguments)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("rune");
        super::answered(child, input)
    }
}

/// A program in a terminal, with the screen it has drawn.
pub struct Terminal {
    #[cfg(windows)]
    console: super::conpty::ConPty,
    #[cfg(unix)]
    console: relayed::Relayed,
}

impl Terminal {
    /// Starts the binary with this environment and no other.
    pub fn start(
        arguments: &[&str],
        variables: &[(&'static str, String)],
        folder: &Path,
        cols: u16,
        rows: u16,
    ) -> Self {
        let mut argv = vec![env!("CARGO_BIN_EXE_rune")];
        argv.extend_from_slice(arguments);
        #[cfg(windows)]
        let console = {
            let variables: Vec<(&str, &str)> = variables
                .iter()
                .map(|(name, value)| (*name, value.as_str()))
                .collect();
            super::conpty::ConPty::spawn(&argv, &variables, folder, cols, rows)
                .expect("the console starts")
        };
        #[cfg(unix)]
        let console = relayed::Relayed::spawn(&argv, variables, folder, cols, rows);
        Self { console }
    }

    /// Returns the screen once `accept` holds for it.
    pub fn until(&mut self, what: &str, accept: impl Fn(&str) -> bool) -> String {
        self.console
            .wait_until(what, WAIT, accept)
            .unwrap_or_else(|message| panic!("{message}"))
    }

    /// Returns the screen once it shows this.
    pub fn see(&mut self, what: &str) -> String {
        self.until(what, |screen| screen.contains(what))
    }

    pub fn press(&mut self, keys: &str) {
        self.console.write(keys.as_bytes()).expect("typed");
    }

    /// Answers a question once it takes keys for an answer: those that come right after it
    /// opened were typed for something else.
    pub fn answer(&mut self, key: &str) {
        std::thread::sleep(Duration::from_millis(1_000));
        self.press(key);
    }

    /// Types a line and sends it once the keys no longer look like a paste.
    pub fn submit(&mut self, line: &str) {
        self.press(line);
        self.see(&format!("> {line}"));
        std::thread::sleep(Duration::from_millis(300));
        self.press("\r");
    }

    /// Waits for the end of the program and returns its status.
    pub fn ended(&mut self) -> Option<u32> {
        let code = self.console.wait_exit(WAIT);
        if code.is_none() {
            println!("it did not end:\n{}", self.console.screen());
        }
        code
    }

    pub fn screen(&mut self) -> String {
        self.console.screen()
    }
}

#[cfg(unix)]
mod relayed {
    //! A pseudo terminal held by a few lines of Python, which pass its bytes on.

    use std::io::{self, Read as _, Write as _};
    use std::path::Path;
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc::{Receiver, channel};
    use std::time::{Duration, Instant};

    use rune_term::Grid;

    const RELAY: &str = "\
import fcntl, os, pty, select, struct, sys, termios
cols, rows = int(sys.argv[1]), int(sys.argv[2])
pid, master = pty.fork()
if pid == 0:
    fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack('HHHH', rows, cols, 0, 0))
    os.execve(sys.argv[3], sys.argv[3:], os.environ)
fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack('HHHH', rows, cols, 0, 0))
open_ends = [master, 0]
while True:
    ready = select.select(open_ends, [], [])[0]
    if 0 in ready:
        keys = os.read(0, 65536)
        if keys:
            os.write(master, keys)
        else:
            open_ends.remove(0)
    if master in ready:
        try:
            drawn = os.read(master, 65536)
        except OSError:
            drawn = b''
        if not drawn:
            break
        os.write(1, drawn)
sys.exit(os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1]) & 255)
";

    pub struct Relayed {
        child: Child,
        output: Receiver<Vec<u8>>,
        grid: Grid,
        /// The first screen, while a second one is shown over it.
        under: Option<Grid>,
        /// The start of a sequence whose end has not arrived.
        kept: Vec<u8>,
    }

    /// Shows a second screen, and gives the first one back.
    const SECOND: &[u8] = b"\x1b[?1049h";
    const FIRST: &[u8] = b"\x1b[?1049l";

    impl Relayed {
        pub fn spawn(
            argv: &[&str],
            variables: &[(&'static str, String)],
            folder: &Path,
            cols: u16,
            rows: u16,
        ) -> Self {
            let mut child = Command::new("python3")
                .args(["-c", RELAY, &cols.to_string(), &rows.to_string()])
                .args(argv)
                .env_clear()
                .envs(variables.iter().map(|(name, value)| (*name, value)))
                .current_dir(folder)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .expect("python3 is required for the terminal tests");
            let mut drawn = child.stdout.take().expect("output");
            let (sender, output) = channel();
            std::thread::spawn(move || {
                let mut buffer = [0_u8; 8192];
                while let Ok(read @ 1..) = drawn.read(&mut buffer) {
                    if sender.send(buffer[..read].to_vec()).is_err() {
                        break;
                    }
                }
            });
            Self {
                child,
                output,
                grid: Grid::new(cols, rows).expect("grid"),
                under: None,
                kept: Vec::new(),
            }
        }

        pub fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
            let keys = self.child.stdin.as_mut().expect("input");
            keys.write_all(bytes)?;
            keys.flush()
        }

        pub fn screen(&mut self) -> String {
            self.kept.extend(self.output.try_iter().flatten());
            loop {
                let find = |sign: &[u8]| self.kept.windows(sign.len()).position(|at| at == sign);
                let (second, first) = (find(SECOND), find(FIRST));
                let Some(at) = second.into_iter().chain(first).min() else {
                    break;
                };
                self.grid
                    .feed(&self.kept[..at])
                    .expect("the screen is drawn");
                if second == Some(at) {
                    self.under = Some(self.grid.clone());
                } else if let Some(under) = self.under.take() {
                    self.grid = under;
                }
                self.kept.drain(..at.saturating_add(SECOND.len()));
            }
            let whole = (1..SECOND.len())
                .rev()
                .find(|part| self.kept.ends_with(&SECOND[..*part]))
                .map_or(self.kept.len(), |part| self.kept.len().saturating_sub(part));
            let drawn: Vec<u8> = self.kept.drain(..whole).collect();
            self.grid.feed(&drawn).expect("the screen is drawn");
            self.grid.text()
        }

        pub fn wait_until(
            &mut self,
            what: &str,
            timeout: Duration,
            accept: impl Fn(&str) -> bool,
        ) -> Result<String, String> {
            let started = Instant::now();
            loop {
                let screen = self.screen();
                if accept(&screen) {
                    return Ok(screen);
                }
                if started.elapsed() > timeout {
                    return Err(format!("waited for {what:?} on:\n{screen}"));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        pub fn wait_exit(&mut self, timeout: Duration) -> Option<u32> {
            let started = Instant::now();
            while started.elapsed() < timeout {
                if let Some(status) = self.child.try_wait().expect("status") {
                    return status.code().and_then(|code| u32::try_from(code).ok());
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            None
        }
    }

    impl Drop for Relayed {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

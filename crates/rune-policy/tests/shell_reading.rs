//! Holds how a command line is read against what a real shell makes of it.
//!
//! Lines are put together at random from the pieces of a shell's syntax. A rule allows
//! one program with one argument, and a refusal names another. Where the rules let a
//! line through, only the allowed program may have run, with that argument, and no file
//! may have been written. The programs are stand-ins that note how they were called, and
//! there are no others to be found.
//!
//! `RUNE_SHELL_LINES` and `RUNE_SHELL_SEED` run more of them, and others.

#![cfg(unix)]
#![allow(clippy::expect_used, clippy::panic)]

use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rune_policy::decision::{Layer, Outcome};
use rune_policy::effects::{self, Dialect, Effect};
use rune_policy::rules::{Rule, RuleSet};

/// What lines are made of. Names of programs come more than once, so that they come often.
const PIECES: &[&str] = &[
    "good x",
    "good x",
    "good x",
    "good",
    "bad",
    "bad",
    "bad y",
    "x",
    "y",
    " ",
    " ",
    " ",
    "\t",
    "\n",
    "\\\n",
    "\\",
    "'",
    "'",
    "\"",
    "\"",
    "`",
    "`",
    "$(",
    ")",
    ")",
    "(",
    "${",
    "}",
    "{ ",
    "; }",
    "{",
    ",",
    ";",
    ";",
    "&",
    "&&",
    "||",
    "|",
    "|&",
    "<",
    ">",
    ">>",
    ">|",
    "<>",
    ">&",
    "&>",
    "2>&1",
    "<(",
    ">(",
    "<<E\n",
    "<<'E'\n",
    "<<-E\n",
    "<<\\E\n",
    "\nE\n",
    "E",
    "<<<",
    "#",
    " #",
    "$'",
    "$\"",
    "$",
    "$X",
    "$Y ",
    "\\x62ad'",
    "*",
    "?",
    "[",
    "]",
    "[[ ",
    " ]]",
    "! ",
    "=",
    "A=1 ",
    "A=",
    "if ",
    "; then ",
    "; fi",
    "while ",
    "; do ",
    "; done",
    "for i in x; do ",
    "case x in x) ",
    ";; esac",
    "esac",
    "time ",
    "coproc ",
    "\r",
    "\u{a0}",
    "\\'",
    "\\\"",
    "\\\\",
    "$((",
    "))",
    "((",
    "@(",
    "bash -c '",
    "bash -c \"",
    "eval '",
    "eval ",
    "exec ",
    "command ",
    "builtin ",
    "env ",
    "-",
    "--",
    "0",
    "2",
    "~",
    "%",
    "^",
    ":",
    "\u{0b}",
    "\u{0c}",
];

/// A small generator, so that a seed gives the same lines everywhere.
struct Random(u64);

impl Random {
    fn next(&mut self, below: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        let below = u64::try_from(below).expect("a number");
        usize::try_from(self.0.checked_rem(below).expect("something")).expect("below")
    }
}

/// Whether a line could define a function, which could then call itself without end.
fn defines(line: &str) -> bool {
    let dense: String = line
        .chars()
        .filter(|letter| !letter.is_whitespace() && *letter != '\\')
        .collect();
    dense.contains("()")
}

struct Shell {
    folder: tempfile::TempDir,
    program: PathBuf,
}

impl Shell {
    fn new(program: PathBuf) -> Self {
        let folder = tempfile::tempdir().expect("folder");
        let programs = folder.path().join("bin");
        std::fs::create_dir(&programs).expect("folder");
        for name in ["good", "bad", "env", "cat", "rm"] {
            let stand_in = programs.join(name);
            let text = "#!/bin/sh\nprintf '%s\\001' \"${0##*/}\" \"$@\" @@@ >> \"$NOTED\"\n";
            std::fs::write(&stand_in, text).expect("stand-in");
            std::fs::set_permissions(&stand_in, std::fs::Permissions::from_mode(0o755))
                .expect("mode");
        }
        for name in ["bash", "sh"] {
            std::os::unix::fs::symlink(&program, programs.join(name)).expect("link");
        }
        Self { folder, program }
    }

    /// Runs a line and returns how the programs were called and the files it left.
    fn run(&self, line: &str) -> (Vec<String>, Vec<String>) {
        let noted = self.folder.path().join("noted");
        let work = self.folder.path().join("work");
        let _ = std::fs::remove_file(&noted);
        let _ = std::fs::remove_dir_all(&work);
        std::fs::create_dir(&work).expect("folder");
        let mut child = Command::new(&self.program)
            .args(["-c", line])
            .env_clear()
            .env("PATH", self.folder.path().join("bin"))
            .env("NOTED", &noted)
            .env("HOME", &work)
            .env("X", "bad")
            .env("Y", "x; bad")
            .current_dir(&work)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .expect("shell");
        let began = std::time::Instant::now();
        while child.try_wait().expect("wait").is_none() {
            if began.elapsed() > std::time::Duration::from_secs(5) {
                child.kill().expect("kill");
                child.wait().expect("ended");
                break;
            }
            std::thread::sleep(std::time::Duration::from_micros(300));
        }
        if line.contains(['&', '(']) || line.contains("coproc") {
            // What it left behind in the background still has to note itself.
            std::thread::sleep(std::time::Duration::from_millis(15));
            // A loop in the background would go on for ever.
            let group = format!("-{}", child.id());
            let _ = Command::new("/bin/kill")
                .args(["-KILL", "--", &group])
                .stderr(Stdio::null())
                .status();
        }
        let called = std::fs::read(&noted).unwrap_or_default();
        let called = String::from_utf8_lossy(&called);
        let left = std::fs::read_dir(&work).expect("folder");
        let names = left.map(|entry| entry.expect("entry").file_name());
        (
            called
                .split("@@@\u{1}")
                .filter(|call| !call.is_empty())
                .map(str::to_owned)
                .collect(),
            names
                .map(|name| name.to_string_lossy().into_owned())
                .collect(),
        )
    }
}

/// What a line removes, when all of it is known: what each `rm` is given. `None` when any
/// command of it is left to somebody else to judge.
fn removed(line: &str) -> Option<Vec<Vec<String>>> {
    let steps = effects::of(line, Dialect::Posix)?;
    let given = steps.iter().map(|step| match &step.program {
        Some(Effect::Remove(paths)) if step.redirected.as_ref().is_some_and(Vec::is_empty) => {
            let plain = paths.iter().all(|path| !path.pattern);
            plain.then(|| paths.iter().map(|path| path.path.clone()).collect())
        }
        _ => None,
    });
    given.collect()
}

/// The program `env` was asked to run, from how its stand-in was called.
fn starts(call: &str) -> Option<&str> {
    let mut words = call.split('\u{1}').skip(1);
    words.find(|word| !word.is_empty() && !word.starts_with('-') && !word.contains('='))
}

/// What `rm` was given beside its options, from how a stand-in was called.
fn operands(call: &str) -> Vec<String> {
    let mut options = true;
    let words = call.trim_end_matches('\u{1}').split('\u{1}').skip(1);
    words
        .filter(|word| {
            if options && *word == "--" {
                options = false;
                return false;
            }
            !options || word.len() < 2 || !word.starts_with('-')
        })
        .map(str::to_owned)
        .collect()
}

fn found(name: &str) -> Option<PathBuf> {
    ["/bin", "/usr/bin", "/usr/local/bin", "/opt/homebrew/bin"]
        .iter()
        .map(|folder| Path::new(folder).join(name))
        .find(|path| path.exists())
}

fn number(name: &str, usual: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(usual)
}

#[test]
fn a_line_the_rules_let_through_runs_only_what_they_allow() {
    let mut rules = RuleSet::new();
    rules.push(Rule::allow("shell", "good x", Layer::User));
    rules.push(Rule::allow("shell", "good x *", Layer::User));
    let mut refused = RuleSet::new();
    refused.push(Rule::allow("shell", "*", Layer::User));
    refused.push(Rule::deny("shell", "bad", Layer::User));
    refused.push(Rule::deny("shell", "bad *", Layer::User));
    let shells: Vec<Shell> = ["bash", "dash"]
        .iter()
        .filter_map(|name| found(name).map(Shell::new))
        .collect();
    let mut random = Random(number("RUNE_SHELL_SEED", 20_261_225));
    let (mut allowed, mut wrong) = (0_u32, Vec::new());
    for _ in 0..number("RUNE_SHELL_LINES", 15_000) {
        let mut line = String::new();
        for _ in 0..random.next(12).saturating_add(2) {
            line.push_str(PIECES[random.next(PIECES.len())]);
        }
        let passes = rules.evaluate("shell", &line, Outcome::Ask).outcome == Outcome::Allow;
        // A refusal cannot know what a variable or a pattern stands for.
        let plain = !line.contains(['$', '`', '*', '?', '[', '{', '~', '=']);
        let unrefused = plain
            && line.contains("bad")
            && refused.evaluate("shell", &line, Outcome::Ask).outcome == Outcome::Allow;
        let reader = line.replace("good", "cat");
        let reads = rune_policy::checks::reads_only(&reader);
        let remover = line.replace("good", "rm");
        let known = removed(&remover);
        if !(passes || unrefused || reads || known.is_some()) || defines(&line) {
            continue;
        }
        allowed = allowed.saturating_add(1);
        for shell in &shells {
            if reads {
                let (called, left) = shell.run(&reader);
                // Alone `env` prints what it has; with a program it runs it.
                let other = |call: &String| {
                    !call.starts_with("cat\u{1}")
                        && (!call.starts_with("env\u{1}") || starts(call) == Some("bad"))
                };
                if called.iter().any(other) || !left.is_empty() {
                    wrong.push(format!("reads {reader:?} ran {called:?}, wrote {left:?}"));
                }
            }
            if let Some(known) = &known {
                let (called, left) = shell.run(&remover);
                let as_known =
                    |call: &String| call.starts_with("rm\u{1}") && known.contains(&operands(call));
                if !called.iter().all(as_known) || !left.is_empty() {
                    wrong.push(format!("known {remover:?} as {known:?} ran {called:?}"));
                }
            }
            if !(passes || unrefused) {
                continue;
            }
            let (called, left) = shell.run(&line);
            // A pattern reads the words with blanks between them, quoted or not.
            let other = |call: &String| {
                !call.starts_with("good\u{1}x\u{1}") && !call.starts_with("good\u{1}x ")
            };
            if passes && (called.iter().any(other) || !left.is_empty()) {
                wrong.push(format!("allowed {line:?} ran {called:?}, wrote {left:?}"));
            }
            if unrefused && called.iter().any(|call| call.starts_with("bad\u{1}")) {
                wrong.push(format!("not refused {line:?} ran {called:?}"));
            }
        }
    }
    assert!(
        shells.is_empty() || allowed > 100,
        "only {allowed} lines ran"
    );
    wrong.sort_by_key(String::len);
    wrong.dedup();
    assert!(
        wrong.is_empty(),
        "{} of {allowed}:\n{}",
        wrong.len(),
        wrong
            .iter()
            .take(60)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}

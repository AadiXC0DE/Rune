//! A syntax check of the files an edit has just written, so the model learns
//! in the same step that it broke one.
//!
//! JSON and TOML are parsed here. Other languages are read by a parser already
//! on the machine, from standard input: none of them runs the text, and none
//! is taken from the project or started inside it, where a version manager
//! could follow the project to another version and fetch it. Only a new
//! failure is told; anything unclear stays silent.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::contract::{ExecutionContext, ToolOutput};
use crate::mutation::Applied;
use crate::syntax_diagnostics::{EmptyConfig, rustfmt_environment, supervise};
use crate::workspace::display_path;

/// Longest one call waits for its checks, all files together.
const LIMIT: Duration = Duration::from_secs(3);
/// Largest file checked.
const MAX_BYTES: usize = 1024 * 1024;
/// Output kept of a checker.
const OUTPUT_BYTES: usize = 16 * 1024;
/// Longest message passed on.
const MESSAGE_CHARS: usize = 200;

/// Prints `line N: message` for a syntax error and `ok` for none.
const PYTHON: &str = "import sys
try:
    compile(sys.stdin.buffer.read(), '<edit>', 'exec', 0, True)
except SyntaxError as e:
    print('line %s: %s' % (e.lineno, e.msg))
else:
    print('ok')";

/// Checkers that did not answer in time, which are not started again.
static SLOW: Mutex<Vec<&str>> = Mutex::new(Vec::new());

/// The first thing wrong with a file.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Fault {
    line: usize,
    message: String,
    /// What found it.
    by: &'static str,
}

/// What a checker made of a text.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Verdict {
    Clean,
    Broken(Fault),
    /// No checker, no time, or an answer that says nothing about the syntax.
    Unknown,
}

/// Adds one line to an edit's result for each written file that no longer
/// parses and did not fail in the same way before, and nothing otherwise.
pub(crate) fn add_note(output: &mut ToolOutput, written: &[Applied], context: &ExecutionContext) {
    let note = note(written, context, LIMIT);
    output.text.push_str(&note);
    output.produced_bytes = output.produced_bytes.saturating_add(note.len() as u64);
}

fn note(written: &[Applied], context: &ExecutionContext, limit: Duration) -> String {
    let mut note = String::new();
    if !context.check_edits {
        return note;
    }
    let started = Instant::now();
    for file in written {
        let judge = |bytes: &[u8]| {
            let left = limit.saturating_sub(started.elapsed());
            check(file.path().as_std_path(), bytes, context, left)
        };
        let (before, after) = file.contents();
        let Verdict::Broken(fault) = judge(after) else {
            continue;
        };
        let new = before.is_empty()
            || match judge(before) {
                Verdict::Clean => true,
                Verdict::Broken(old) => kind(&old.message) != kind(&fault.message),
                Verdict::Unknown => false,
            };
        if new {
            let _ = write!(
                note,
                "\n\n`{}` has a syntax error since this edit: line {}: {} ({})",
                display_path(context, file.path()),
                fault.line,
                fault.message,
                fault.by
            );
        }
    }
    note
}

/// A message without its numbers, which move with the text around an error.
fn kind(message: &str) -> String {
    message.chars().filter(|ch| !ch.is_ascii_digit()).collect()
}

/// Checks `bytes` as the file at `path`, whose name says the language.
fn check(path: &Path, bytes: &[u8], context: &ExecutionContext, left: Duration) -> Verdict {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Verdict::Unknown;
    };
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    if text.trim().is_empty() || text.len() > MAX_BYTES {
        return Verdict::Unknown;
    }
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default();
    let run = Run {
        text,
        context,
        left,
    };
    match extension {
        "json" if !allows_comments(path, text) => json(text),
        "toml" => toml(text),
        "py" | "pyi" => run.python(),
        "js" | "mjs" | "cjs" => run.javascript(extension),
        "rs" => run.rust(),
        "sh" | "bash" if cfg!(unix) => run.shell(),
        _ => Verdict::Unknown,
    }
}

/// Whether a `.json` file is one of those whose readers take comments and
/// trailing commas.
fn allows_comments(path: &Path, text: &str) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    name.starts_with("tsconfig")
        || name.starts_with("jsconfig")
        || path.iter().any(|part| part == ".vscode")
        || text.lines().any(|line| {
            let line = line.trim_start();
            line.starts_with("//") || line.starts_with("/*")
        })
}

fn broken(line: usize, message: &str, by: &'static str) -> Verdict {
    Verdict::Broken(Fault {
        line,
        message: message.trim().chars().take(MESSAGE_CHARS).collect(),
        by,
    })
}

fn json(text: &str) -> Verdict {
    match serde_json::from_str::<serde::de::IgnoredAny>(text) {
        Ok(_) => Verdict::Clean,
        Err(error) => {
            let message = error.to_string();
            let message = message.split(" at line ").next().unwrap_or_default();
            // Nested deeper than this parser goes, which other parsers may.
            if message.starts_with("recursion limit") {
                return Verdict::Unknown;
            }
            broken(error.line(), message, "JSON")
        }
    }
}

fn toml(text: &str) -> Verdict {
    match text.parse::<toml::Table>() {
        Ok(_) => Verdict::Clean,
        Err(error) => {
            let at = error.span().map_or(0, |span| span.start);
            let before = text.get(..at).unwrap_or(text);
            let line = before.matches('\n').count().saturating_add(1);
            broken(line, &error.message().replace('\n', ", "), "TOML")
        }
    }
}

/// One text on its way to a checker.
#[derive(Clone, Copy)]
struct Run<'a> {
    text: &'a str,
    context: &'a ExecutionContext,
    left: Duration,
}

impl Run<'_> {
    /// Runs `name` over the text and returns whether it succeeded and what it
    /// printed; `None` when there is no such program or no answer.
    fn output(
        &self,
        name: &'static str,
        arguments: &[&str],
        environment: &BTreeMap<String, String>,
    ) -> Option<(bool, String)> {
        let slow = || SLOW.lock().unwrap_or_else(PoisonError::into_inner);
        if slow().contains(&name) || self.left.is_zero() {
            return None;
        }
        let program = find(name, environment.get("PATH")?, self.context)?;
        let mut argv = vec![program.to_str()?.to_owned()];
        argv.extend(arguments.iter().map(|&argument| argument.to_owned()));
        let started = Instant::now();
        let ran = supervise(
            &argv,
            &std::env::temp_dir(),
            Some(self.text),
            OUTPUT_BYTES,
            environment,
            self.context,
            self.left,
        );
        let Ok((exit, stdout, stderr)) = ran else {
            // Too slow with most of the time there is, so slow every time.
            let most = self.left.saturating_mul(2) >= LIMIT;
            if most && started.elapsed() >= self.left {
                slow().push(name);
            }
            return None;
        };
        let mut printed = String::from_utf8_lossy(&stdout.bytes).into_owned();
        printed.push('\n');
        printed.push_str(&String::from_utf8_lossy(&stderr.bytes));
        Some((exit.is_success(), printed))
    }

    fn python(&self) -> Verdict {
        const NAMES: [&str; 2] = ["python3", "python"];
        // Isolated and without `site`, so no path file or start-up module of an
        // environment runs.
        let arguments = ["-I", "-S", "-B", "-W", "ignore", "-c", PYTHON];
        for name in NAMES {
            let Some((_, printed)) = self.output(name, &arguments, &plain_environment()) else {
                continue;
            };
            let first = printed.lines().next().unwrap_or_default().trim();
            if first == "ok" {
                return Verdict::Clean;
            }
            if let Some((line, message)) = numbered(first, "line ") {
                return broken(line, message, name);
            }
        }
        Verdict::Unknown
    }

    /// Reads a `.js` file as the kind it looks like and then as the other: its
    /// name does not say which it is.
    fn javascript(&self, extension: &str) -> Verdict {
        const MODULE: &str = "--input-type=module";
        const SCRIPT: &str = "--input-type=commonjs";
        let module = self
            .text
            .lines()
            .any(|line| line.starts_with("import ") || line.starts_with("export "));
        let kinds: &[&str] = match extension {
            "mjs" => &[MODULE],
            "cjs" => &[SCRIPT],
            _ if module => &[MODULE, SCRIPT],
            _ => &[SCRIPT, MODULE],
        };
        let mut first = Verdict::Unknown;
        for kind in kinds {
            let arguments = ["--check", kind, "-"];
            let Some((passed, printed)) = self.output("node", &arguments, &plain_environment())
            else {
                return Verdict::Unknown;
            };
            if passed {
                return Verdict::Clean;
            }
            let line = printed
                .lines()
                .find_map(|line| line.strip_prefix("[stdin]:"));
            let message = printed
                .lines()
                .find_map(|line| line.strip_prefix("SyntaxError: "));
            let (Some(Ok(line)), Some(message)) = (line.map(str::parse), message) else {
                return Verdict::Unknown;
            };
            // Markup and type annotations in a `.js` file are for a build step.
            if extension == "js"
                && (message.starts_with("Unexpected token '<'") || self.text.contains("@flow"))
            {
                return Verdict::Unknown;
            }
            if first == Verdict::Unknown {
                first = broken(line, message, "node");
            }
        }
        first
    }

    /// Newer editions reserve more words, so a file fails only when it fails
    /// in an older one too.
    fn rust(&self) -> Verdict {
        let (Ok(config), Ok(environment)) = (EmptyConfig::create(), rustfmt_environment()) else {
            return Verdict::Unknown;
        };
        let mut last = Verdict::Unknown;
        for edition in ["2024", "2021"] {
            let arguments = [
                "--emit",
                "stdout",
                "--color",
                "never",
                "--edition",
                edition,
                "--config-path",
                config.0.as_str(),
            ];
            let Some((passed, printed)) = self.output("rustfmt", &arguments, &environment) else {
                return Verdict::Unknown;
            };
            if passed {
                return Verdict::Clean;
            }
            let mut lines = printed.lines();
            let message = lines.find_map(|line| line.strip_prefix("error: "));
            let place = lines.find_map(|line| line.trim_start().strip_prefix("--> <stdin>:"));
            last = match (message, place.and_then(|place| numbered(place, ""))) {
                (Some(message), Some((line, _))) => broken(line, message, "rustfmt"),
                _ => Verdict::Unknown,
            };
        }
        last
    }

    fn shell(&self) -> Verdict {
        let first = self.text.lines().next().unwrap_or_default();
        let other_shell = first.starts_with("#!") && !first.contains("bash") && {
            let program = first.split_whitespace().next_back().unwrap_or_default();
            program.rsplit(['/', '!']).next() != Some("sh")
        };
        // Such patterns parse only once the option is on, and nothing is run.
        if other_shell || self.text.contains("extglob") {
            return Verdict::Unknown;
        }
        let mut environment = plain_environment();
        environment.insert("LC_ALL".to_owned(), "C".to_owned());
        match self.output("bash", &["--norc", "-n"], &environment) {
            Some((true, _)) => Verdict::Clean,
            Some((false, printed)) => printed
                .lines()
                .find_map(|line| numbered(line.split_once(": ")?.1, "line "))
                .map_or(Verdict::Unknown, |(line, message)| {
                    broken(line, message, "bash")
                }),
            None => Verdict::Unknown,
        }
    }
}

/// Splits `<prefix>12: message` into the number and the message.
fn numbered<'a>(text: &'a str, prefix: &str) -> Option<(usize, &'a str)> {
    let (number, message) = text.strip_prefix(prefix)?.split_once(':')?;
    Some((number.trim().parse().ok()?, message.trim()))
}

fn plain_environment() -> BTreeMap<String, String> {
    rune_exec::command::minimal_environment()
}

/// Finds an installed program, never one the project brings along.
fn find(name: &str, path: &str, context: &ExecutionContext) -> Option<PathBuf> {
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    std::env::split_paths(path)
        .filter(|directory| {
            directory.is_absolute()
                // Placeholders that open a store page instead of a program.
                && !directory.ends_with("Microsoft/WindowsApps")
                && !std::iter::once(&context.workspace)
                    .chain(&context.additional_roots)
                    .any(|root| directory.starts_with(root))
        })
        .map(|directory| directory.join(&file))
        .find(|program| program.is_file())
}

#[cfg(test)]
mod tests {
    use camino::Utf8PathBuf;
    use serde_json::json;

    use super::*;
    use crate::contract::Tool;

    /// Long enough for a checker on a loaded machine.
    const PATIENT: Duration = Duration::from_secs(60);

    fn workspace() -> (tempfile::TempDir, ExecutionContext) {
        let dir = tempfile::tempdir().expect("workspace");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_owned()).expect("utf8");
        (dir, ExecutionContext::new(root).with_edit_checks())
    }

    fn write(context: &ExecutionContext, path: &str, content: &str) -> String {
        crate::write_file::WriteFile
            .call(&json!({"path": path, "content": content}), context)
            .expect("write")
            .text
    }

    #[test]
    fn a_file_an_edit_broke_is_named_with_the_line() {
        let (_dir, context) = workspace();
        write(&context, "a.json", "{\n  \"a\": 1\n}\n");
        let output = crate::edit_file::EditFile
            .call(
                &json!({"path": "a.json", "old_string": "1\n", "new_string": "1,\n"}),
                &context,
            )
            .expect("edit");
        assert!(!output.is_error, "the edit itself was made");
        assert!(
            output.text.ends_with(
                "\n\n`a.json` has a syntax error since this edit: line 3: key must be a string (JSON)"
            ),
            "{}",
            output.text
        );
        let text = write(&context, "new.toml", "a = 1\nb = \n");
        assert!(text.contains("`new.toml` has a syntax error"), "{text}");
        assert!(text.contains("line 2: "), "{text}");
    }

    #[test]
    fn nothing_is_added_without_a_new_failure() {
        let (dir, context) = workspace();
        let silent = ExecutionContext::new(context.workspace.clone());
        for (path, content) in [
            ("a.json", "{\"a\": [1, 2]}"),
            ("a.toml", "a = 1\n"),
            ("a.py", "x = 1\n"),
            ("a.txt", "{"),
            ("empty.json", ""),
            ("tsconfig.build.json", "{\"a\": 1,}"),
            ("settings.json", "// why\n{\"a\": 1}"),
        ] {
            let with = write(&context, path, content);
            std::fs::remove_file(dir.path().join(path)).expect("remove");
            assert_eq!(with, write(&silent, path, content), "{path}");
        }
        // Off unless the host asks, even for a broken file.
        assert!(!write(&silent, "off.json", "{").contains("syntax error"));
    }

    #[test]
    fn a_file_that_failed_in_the_same_way_before_is_not_told_again() {
        let (_dir, context) = workspace();
        assert!(write(&context, "a.json", "{\"a\": 1,}").contains("syntax error"));
        let moved = write(&context, "a.json", "{\n\n\"b\": 1,}");
        assert!(!moved.contains("syntax error"), "{moved}");
        let other = write(&context, "a.json", "{\"b\" 1}");
        assert!(other.contains("expected `:`"), "{other}");
    }

    #[test]
    fn a_patch_names_each_file_it_broke() {
        let (_dir, context) = workspace();
        let patch = "*** Begin Patch\n*** Add File: good.json\n+{}\n*** Add File: bad.json\n+{\n*** Add File: bad.toml\n+a =\n*** End Patch";
        let text = crate::apply_patch::ApplyPatch::new(false)
            .call(&json!({"input": patch}), &context)
            .expect("patch")
            .text;
        assert_eq!(text.matches("syntax error").count(), 2, "{text}");
        assert!(text.contains("`bad.json`") && text.contains("`bad.toml`"));
    }

    #[test]
    fn installed_parsers_find_the_line_and_never_run_the_text() {
        let (dir, context) = workspace();
        let ran = dir.path().join("ran");
        let quoted = serde_json::to_string(&ran.to_string_lossy()).expect("path");
        let python = format!("open({quoted}, 'w').close()\n");
        let script = format!("require('fs').writeFileSync({quoted}, '');\n");
        let shell = format!("touch {quoted}\n");
        for (program, path, clean, bad) in [
            ("rustfmt", "a.rs", "mod missing;\n", "let value = ;\n"),
            ("rustfmt", "old.rs", "fn gen() {}\n", "fn f( {\n"),
            ("python3", "a.py", python.as_str(), "def f(:\n"),
            ("node", "a.js", script.as_str(), "let a = ;\n"),
            ("node", "b.js", "import a from 'a';\n", "export let a = ;\n"),
            ("node", "a.mjs", "import a from 'a';\n", "let a = ;\n"),
            ("bash", "a.sh", shell.as_str(), "echo )\n"),
        ] {
            let judge = |text: &str| check(Path::new(path), text.as_bytes(), &context, PATIENT);
            let verdict = judge(clean);
            if verdict == Verdict::Unknown && program != "rustfmt" {
                eprintln!("skipped: no {program} to check {path}");
                continue;
            }
            assert_eq!(verdict, Verdict::Clean, "{path}");
            match judge(&format!("{clean}{bad}")) {
                Verdict::Broken(fault) => {
                    assert_eq!(fault.line, 2, "{path}: {fault:?}");
                    assert!(!fault.message.is_empty(), "{path}");
                }
                other => panic!("{path}: {other:?}"),
            }
        }
        assert!(!ran.exists(), "a checked file must not run");
    }

    #[test]
    fn a_language_the_parser_only_half_reads_is_left_alone() {
        let (_dir, context) = workspace();
        for (path, text) in [
            ("a.js", "const a = <b>hi</b>;\n"),
            ("a.sh", "#!/usr/bin/env fish\nif test 1\n  echo\nend\n"),
            ("b.sh", "shopt -s extglob\nls !(a|b)\n"),
        ] {
            let verdict = check(Path::new(path), text.as_bytes(), &context, PATIENT);
            assert_eq!(verdict, Verdict::Unknown, "{path}");
        }
    }

    #[test]
    fn a_program_the_project_brings_is_not_used() {
        let (project, context) = workspace();
        let outside = tempfile::tempdir().expect("outside");
        let name = format!("tool{}", std::env::consts::EXE_SUFFIX);
        let inside = project.path().join("bin");
        std::fs::create_dir(&inside).expect("bin");
        for directory in [inside.as_path(), outside.path()] {
            std::fs::write(directory.join(&name), "").expect("program");
        }
        let path = |directories: &[&Path]| {
            let joined = std::env::join_paths(directories).expect("path");
            joined.into_string().expect("utf8")
        };
        let both = path(&[Path::new("bin"), &inside, outside.path()]);
        assert_eq!(
            find("tool", &both, &context),
            Some(outside.path().join(&name))
        );
        assert_eq!(find("tool", &path(&[&inside]), &context), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_checker_that_hangs_is_given_up() {
        use std::os::unix::fs::PermissionsExt as _;
        let (_dir, context) = workspace();
        let tools = tempfile::tempdir().expect("tools");
        let program = tools.path().join("hangs");
        std::fs::write(&program, "#!/bin/sh\nwhile :; do :; done\n").expect("program");
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).expect("mode");
        let environment = BTreeMap::from([(
            "PATH".to_owned(),
            tools.path().to_string_lossy().into_owned(),
        )]);
        let run = Run {
            text: "x",
            context: &context,
            left: Duration::from_millis(100),
        };
        let started = Instant::now();
        assert_eq!(run.output("hangs", &[], &environment), None);
        assert!(started.elapsed() < PATIENT);
    }
}

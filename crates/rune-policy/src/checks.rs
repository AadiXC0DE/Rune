//! The commands that check a project: its tests, build, type checker and linter.
//!
//! One list serves the default permission rules, the verification state of a
//! turn and the guard that answers a repeated check without running it again.

use crate::command::{is_assignment, program_name, script_argument};
use crate::command_line::{Command, Next, split};

/// Commands that run a project's tests, build, type checker or linter, as leading words.
pub const CHECK_COMMANDS: &[&[&str]] = &[
    &["cargo", "test"],
    &["cargo", "build"],
    &["cargo", "check"],
    &["cargo", "clippy"],
    &["cargo", "nextest"],
    &["npm", "test"],
    &["npm", "run", "test"],
    &["npm", "run", "build"],
    &["npm", "run", "lint"],
    &["npm", "run", "typecheck"],
    &["npm", "run", "check"],
    &["pnpm", "test"],
    &["pnpm", "run", "test"],
    &["pnpm", "run", "build"],
    &["pnpm", "run", "lint"],
    &["pnpm", "run", "typecheck"],
    &["pnpm", "run", "check"],
    &["yarn", "test"],
    &["yarn", "run", "test"],
    &["yarn", "run", "build"],
    &["yarn", "run", "lint"],
    &["yarn", "run", "typecheck"],
    &["yarn", "run", "check"],
    &["bun", "test"],
    &["bun", "run", "test"],
    &["bun", "run", "build"],
    &["bun", "run", "lint"],
    &["bun", "run", "typecheck"],
    &["bun", "run", "check"],
    &["deno", "test"],
    &["node", "--test"],
    &["npx", "vitest"],
    &["npx", "jest"],
    &["npx", "tsc"],
    &["npx", "eslint"],
    &["npx", "mocha"],
    &["pnpx", "vitest"],
    &["pnpx", "jest"],
    &["pnpx", "tsc"],
    &["pnpx", "eslint"],
    &["pnpx", "mocha"],
    &["bunx", "vitest"],
    &["bunx", "jest"],
    &["bunx", "tsc"],
    &["bunx", "eslint"],
    &["bunx", "mocha"],
    &["vitest"],
    &["jest"],
    &["tsc"],
    &["eslint"],
    &["mocha"],
    &["pytest"],
    &["python", "-m", "pytest"],
    &["python3", "-m", "pytest"],
    &["python", "-m", "unittest"],
    &["python3", "-m", "unittest"],
    &["python", "-m", "mypy"],
    &["python3", "-m", "mypy"],
    &["mypy"],
    &["uv", "run", "pytest"],
    &["tox"],
    &["ruff", "check"],
    &["go", "test"],
    &["go", "build"],
    &["go", "vet"],
    &["make", "test"],
    &["make", "check"],
    &["make", "lint"],
    &["just", "test"],
    &["mvn", "test"],
    &["gradle", "test"],
    &["./gradlew", "test"],
    &["dotnet", "test"],
    &["ctest"],
    &["bazel", "test"],
    &["phpunit"],
    &["vendor/bin/phpunit"],
    &["rspec"],
    &["bundle", "exec", "rspec"],
    &["mix", "test"],
];

/// Programs a check's output may be piped into without the line doing more.
const READERS: &[&str] = &[
    "cat", "column", "cut", "egrep", "fgrep", "grep", "head", "less", "more", "nl", "rg", "sort",
    "tail", "tr", "uniq", "wc",
];

/// Shells that run a script file named as their first argument.
const SCRIPT_SHELLS: &[&str] = &["sh", "bash", "zsh"];

/// True when any command the line runs starts with a CHECK_COMMANDS entry,
/// after leading `NAME=value` assignments.
#[must_use]
pub fn runs_check(line: &str) -> bool {
    split(line).iter().any(is_check)
}

/// True when the line runs a workspace script whose file name contains `test` or `check`, or that
/// is in a folder of tests:
/// `sh X`, `bash X`, `zsh X` or `./X`. Never used for permissions.
#[must_use]
pub fn runs_check_script(line: &str) -> bool {
    split(line).iter().any(is_check_script)
}

fn is_check_script(command: &Command) -> bool {
    let words = program_words(command);
    let Some((program, arguments)) = words.split_first() else {
        return false;
    };
    let script = if program.starts_with("./") {
        Some(program.as_str())
    } else if SCRIPT_SHELLS.contains(&program.as_str()) && script_argument(arguments).is_none() {
        arguments
            .iter()
            .find(|argument| !argument.starts_with('-'))
            .map(String::as_str)
    } else {
        None
    };
    script.is_some_and(|script| {
        let script = script.to_lowercase();
        let (folders, name) = script.rsplit_once('/').unwrap_or(("", &script));
        name.contains("test")
            || name.contains("check")
            || folders
                .split('/')
                .any(|folder| matches!(folder, "test" | "tests"))
    })
}

/// True when the last thing the line does, reading aside, is a check, so that
/// the check saw whatever the line changed before it.
#[must_use]
pub fn ends_with_check(line: &str) -> bool {
    split(line)
        .iter()
        .rev()
        // A shell handed a script is listed beside the commands of the script.
        .filter(|command| command.scripts().is_empty())
        .find(|command| is_check(command) || is_check_script(command) || !only_reads(command))
        .is_some_and(|command| is_check(command) || is_check_script(command))
}

/// Whose the exit status of a line with a check is.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Status {
    /// The check's, or nobody can tell: a line that failed is a check that failed.
    Check,
    /// That of a look at something after the check, such as a `grep`, which fails
    /// when it finds nothing. It says nothing of the check.
    Look,
    /// The check's own is printed by an `echo` right after it, behind this text.
    Printed(String),
    /// `check || something`: the line goes well either way. With an `echo` this is
    /// what it prints when the check failed.
    Caught(Option<String>),
}

/// Says whose the exit status of a line with a check is.
///
/// Anything but [`Status::Check`] is only for a plain line with a single check in
/// it, where what follows is known for certain. A line that sets shell options,
/// ends itself, tests a condition or has a group in it is not one.
#[must_use]
pub fn status_of(line: &str) -> Status {
    /// Programs that fail for want of what they look for.
    const LOOKS: [&str; 10] = [
        "[", "command", "diff", "egrep", "fgrep", "grep", "ls", "rg", "test", "which",
    ];
    /// Words after which the commands of a line are not simply run in turn.
    const DECIDE: [&str; 20] = [
        "!", "[[", "break", "case", "continue", "do", "elif", "else", "eval", "exec", "exit",
        "for", "if", "return", "set", "source", "then", "trap", "until", "while",
    ];
    let commands = split(line);
    let checks = |command: &Command| is_check(command) || is_check_script(command);
    let plain = !line.contains(['(', '{', '`'])
        && commands.iter().all(|command| {
            command.scripts().is_empty()
                && !command.unread
                && !command
                    .words
                    .first()
                    .is_some_and(|word| DECIDE.contains(&word.as_str()))
        });
    let mut found = commands.iter().enumerate().filter(|(_, one)| checks(one));
    let (Some((at, check)), None, true) = (found.next(), found.next(), plain) else {
        return Status::Check;
    };
    let Some((last, after)) = commands
        .get(at.saturating_add(1)..)
        .and_then(<[Command]>::split_last)
    else {
        return Status::Check;
    };
    let follower = after.first().unwrap_or(last);
    let echoed = follower
        .words
        .split_first()
        .filter(|(program, _)| *program == "echo")
        .map(|(_, words)| words.join(" "));
    match check.next {
        Next::Then => {
            if let Some((before, _)) = echoed.as_deref().and_then(|text| text.split_once("$?")) {
                return Status::Printed(before.to_owned());
            }
        }
        // Whatever comes after it, the check is not heard any more.
        Next::Or => return Status::Caught(echoed.filter(|text| !text.contains('$'))),
        _ => {}
    }
    let program = program_words(last).first().cloned().unwrap_or_default();
    let before = after.last().map_or(check.next, |command| command.next);
    if LOOKS.contains(&program.as_str()) && matches!(before, Next::Then | Next::Pipe) {
        Status::Look
    } else {
        Status::Check
    }
}

/// True when a check comes after a command that can have changed files, and what
/// follows it is not one of the ways files are usually changed.
///
/// Weaker than [`ends_with_check`]: `python edit.py && pytest; python -c 'import x'`
/// most likely tested what it changed, and is no proof of it.
#[must_use]
pub fn check_follows_change(line: &str) -> bool {
    let commands = split(line);
    let checks = |command: &Command| is_check(command) || is_check_script(command);
    let Some(last) = commands.iter().rposition(checks) else {
        return false;
    };
    let (before, after) = commands.split_at(last);
    // The code handed to a program after the check stands in the line only.
    let rest = commands
        .get(last)
        .and_then(|check| line.rfind(&check.raw))
        .and_then(|at| line.get(at..))
        .unwrap_or(line);
    before
        .iter()
        .any(|command| !checks(command) && !only_reads(command))
        && after
            .iter()
            .all(|command| checks(command) || only_reads(command) || only_asks(command))
        && !WRITES_IN_CODE.iter().any(|call| rest.contains(call))
}

/// How the code of a script writes, moves or removes a file.
const WRITES_IN_CODE: &[&str] = &[
    ".write(",
    ".writelines(",
    ".write_text(",
    ".write_bytes(",
    "writeFile",
    "appendFile",
    "shutil.",
    "os.remove(",
    "os.rename(",
    "os.replace(",
    ".unlink(",
    "unlinkSync(",
    "renameSync(",
    "File.write",
];

/// Whether a command looks at a result or tidies up after itself, and seldom changes
/// a file of the project: code given on the line, on standard input or in a script in
/// the temporary folder, a module of the project, notes in that folder.
fn only_asks(command: &Command) -> bool {
    let words = program_words(command);
    let Some((program, arguments)) = words.split_first() else {
        return true;
    };
    if !command.writes.iter().all(|file| is_temporary(&file.text)) {
        return false;
    }
    let first = arguments.first().map(String::as_str);
    let is_option = |word: &&str| word.starts_with('-') && *word != "-";
    // The script a program runs, after the options that stand before it.
    let script = arguments
        .iter()
        .map(String::as_str)
        .find(|word| !is_option(word));
    let given = |options: &[&str]| {
        arguments
            .iter()
            .map(String::as_str)
            .take_while(is_option)
            .any(|word| options.contains(&word))
    };
    let handed = || match script {
        Some("-") | None => command.unread,
        Some(script) => is_temporary(script),
    };
    match program_name(program) {
        "python" | "python3" | "py" => {
            let module = first == Some("-m")
                && arguments
                    .get(1)
                    .is_some_and(|module| !REWRITES.contains(&module.as_str()));
            given(&["-c", "-V", "--version"]) || module || handed()
        }
        "node" | "ruby" | "perl" => {
            given(&["-e", "-p", "-v", "--eval", "--version"]) && !given(&["-i"]) || handed()
        }
        // Whatever their patterns hold: that decides what may run unasked, not
        // what they do.
        "awk" | "cut" | "diff" | "egrep" | "fgrep" | "grep" | "head" | "jq" | "ls" | "rg"
        | "sort" | "tail" | "tr" | "uniq" | "wc" => true,
        "rm" => arguments
            .iter()
            .filter(|word| !word.starts_with('-'))
            .all(|file| is_temporary(file) || is_lock_file(file)),
        "cat" | "printf" | "tee" => !command.writes.is_empty(),
        "which" | "type" | "for" | "done" | "if" | "fi" | "echo" | "true" | "sleep" => true,
        _ => false,
    }
}

/// Modules of Python that rewrite source files or install something.
const REWRITES: &[&str] = &["autopep8", "black", "isort", "pip", "ruff", "yapf"];

/// Whether a path is in a folder for temporary files, or nowhere at all.
fn is_temporary(path: &str) -> bool {
    path == "/dev/null"
        || [
            "/tmp/",
            "/var/tmp/",
            "/private/tmp/",
            "$TMPDIR/",
            "${TMPDIR",
            "$TEMP/",
        ]
        .iter()
        .any(|folder| path.starts_with(folder))
            && !path.contains("..")
}

/// Whether a file is one a build writes by itself to note versions.
fn is_lock_file(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name == "package-lock.json"
        || std::path::Path::new(name)
            .extension()
            .is_some_and(|extension| extension == "lock")
}

/// True when every command the line runs is known only to read, so running it
/// cannot have changed a file.
#[must_use]
pub fn reads_only(line: &str) -> bool {
    let commands = split(line);
    !commands.is_empty() && commands.iter().all(only_reads)
}

fn only_reads(command: &Command) -> bool {
    let argv = command.argv();
    // A line that only changes directory or says how it ended writes nothing.
    let passive = argv
        .first()
        .is_some_and(|program| matches!(program.as_str(), "cd" | "exit" | ":"));
    !command.needs_exact && (passive || crate::command::only_reads(command))
}

/// True for a line that is exactly one check, optionally piped into readers, with no
/// `&&`, `||`, `;`, `>`, backtick, `$(` or ` tee `: running it again with nothing changed
/// cannot have another effect.
#[must_use]
pub fn is_repeatable_check(line: &str) -> bool {
    let plain = line.replace("2>&1", "");
    if ["&&", "||", ";", ">", "`", "$(", " tee "]
        .iter()
        .any(|operator| plain.contains(operator))
    {
        return false;
    }
    let commands = split(line);
    let Some((first, rest)) = commands.split_first() else {
        return false;
    };
    is_check(first)
        && rest.iter().all(|command| {
            program_words(command)
                .first()
                .is_some_and(|program| READERS.contains(&program.as_str()))
        })
}

/// Checks that still count as verification but are not allowed by default.
///
/// Without a local TypeScript install, the package runners fetch the npm
/// package named `tsc`, which is not TypeScript, and run it.
const NOT_ALLOWED_BY_DEFAULT: &[&[&str]] = &[&["npx", "tsc"], &["pnpx", "tsc"], &["bunx", "tsc"]];

/// Package managers whose `run` entries name project scripts.
const SCRIPT_RUNNERS: &[&str] = &["npm", "pnpm", "yarn", "bun"];

/// The allow patterns for the default rules, `"{words joined by spaces} *"`, in
/// table order. The space keeps a pattern to its words: `npx jest *` covers
/// `npx jest --ci`, never a package named `jestx` that the runner would fetch.
#[must_use]
pub fn allow_patterns() -> Vec<String> {
    CHECK_COMMANDS
        .iter()
        .filter(|words| !NOT_ALLOWED_BY_DEFAULT.contains(words))
        .map(|words| format!("{} *", words.join(" ")))
        .collect()
}

/// Extra allow patterns for the scripts the package managers run, which are
/// often named in parts: `npm run test:*` covers `npm run test:unit`.
#[must_use]
pub fn script_patterns() -> Vec<String> {
    CHECK_COMMANDS
        .iter()
        .filter(|words| words.len() == 3 && SCRIPT_RUNNERS.contains(&words[0]) && words[1] == "run")
        .map(|words| format!("{}:*", words.join(" ")))
        .collect()
}

/// Flags that pick part of a suite: a test name pattern or one test target.
const FILTER_FLAGS: &[&str] = &[
    "-k",
    "-t",
    "--test",
    "--testNamePattern",
    "--testPathPattern",
    "-run",
    "--run",
    "--filter",
    "--grep",
    "-g",
    "--only",
    "--exact",
    "--skip",
    "-m",
];

/// Flags whose next word is their value, not a test to run.
const VALUE_FLAGS: &[&str] = &[
    "-j",
    "--jobs",
    "-p",
    "--package",
    "--features",
    "-F",
    "--target",
    "--target-dir",
    "--manifest-path",
    "--color",
    "--profile",
    "--config",
    "-Z",
    "-c",
    "--tb",
    "-n",
    "--maxfail",
    "--timeout",
    "-o",
    "--rootdir",
    "--reporter",
    "--workers",
    "-count",
    "-timeout",
    "-tags",
    "--test-threads",
    "--format",
    "--logfile",
    "--shuffle-seed",
    "--cov",
    "--cov-report",
    "--cov-config",
    "--durations",
    "--junitxml",
    "--basetemp",
    "--log-level",
    "-W",
];

/// Values of unittest's file pattern that every test file matches.
const EVERY_TEST_FILE: &[&str] = &[
    "*",
    "*.py",
    "test*.py",
    "test_*.py",
    "*_test.py",
    "*test*.py",
];

/// Positional words that name the whole suite rather than part of it.
const WHOLE_SUITE: &[&str] = &[
    ".", "./...", "...", "tests", "tests/", "test", "test/", "spec", "spec/",
];

/// True when the line's check runs only part of the suite: it names a test,
/// a file or a package, or passes a filter such as `-k` or `--test`.
///
/// A check with no such words, like `cargo test` or `pytest -q`, runs the
/// whole suite and returns false, as does a line with no check at all.
#[must_use]
pub fn runs_filtered_check(line: &str) -> bool {
    split(line).iter().any(|command| {
        let words = program_words(command);
        let Some(entry) = CHECK_COMMANDS.iter().find(|entry| {
            words.len() >= entry.len()
                && entry
                    .iter()
                    .zip(&words)
                    .all(|(expected, word)| expected == word)
        }) else {
            return false;
        };
        let cargo = entry.first() == Some(&"cargo");
        let vitest = entry.last() == Some(&"vitest");
        let unittest = entry.last() == Some(&"unittest");
        let mut rest = words.iter().skip(entry.len()).map(String::as_str);
        while let Some(word) = rest.next() {
            let (flag, value) = word
                .split_once('=')
                .map_or((word, None), |(flag, value)| (flag, Some(value)));
            if unittest && word == "discover" {
                // The subcommand that looks for every test.
                continue;
            }
            if unittest && matches!(flag, "-p" | "--pattern") {
                // The pattern picks the files that hold tests, which is all of
                // them unless it names some.
                if value
                    .or_else(|| rest.next())
                    .is_some_and(|pattern| !EVERY_TEST_FILE.contains(&pattern))
                {
                    return true;
                }
                continue;
            }
            if unittest && matches!(flag, "-t" | "--top-level-directory") {
                // Where imports start, not which tests run.
                if value.is_none() {
                    rest.next();
                }
                continue;
            }
            if FILTER_FLAGS.contains(&flag) {
                return true;
            }
            if cargo && (word == "-p" || word == "--package" || word.starts_with("--package=")) {
                // One package of a workspace is part of its suite.
                return true;
            }
            if vitest && word == "run" {
                // The subcommand that runs once instead of watching.
                continue;
            }
            if VALUE_FLAGS.contains(&word) {
                rest.next();
                continue;
            }
            if word == "--" || word.starts_with('-') {
                continue;
            }
            if !WHOLE_SUITE.contains(&word) {
                return true;
            }
        }
        false
    })
}

/// Returns true when a command starts with a CHECK_COMMANDS entry.
fn is_check(command: &Command) -> bool {
    let words = program_words(command);
    CHECK_COMMANDS.iter().any(|entry| {
        words.len() >= entry.len()
            && entry
                .iter()
                .zip(&words)
                .all(|(expected, word)| expected == word)
    })
}

/// Returns a command's allow form as words, from the program on, with leading
/// assignments passed over and a program named from a system directory
/// reduced to its name.
fn program_words(command: &Command) -> Vec<String> {
    let form = command.allow_form();
    let mut words: Vec<String> = form
        .split_whitespace()
        .skip_while(|word| is_assignment(word))
        .map(str::to_owned)
        .collect();
    if let Some(program) = words.first_mut() {
        *program = if is_project_python(program) {
            "python".to_owned()
        } else {
            program_name(program).to_owned()
        };
    }
    words
}

/// Whether a program is the Python of an environment in the project. What it runs
/// counts as a check like any Python's; it is allowed nothing for that.
fn is_project_python(program: &str) -> bool {
    let path = program.replace('\\', "/");
    let parts: Vec<&str> = path.trim_start_matches("./").split('/').collect();
    matches!(
        parts.as_slice(),
        [
            ".venv" | "venv",
            "bin" | "Scripts",
            "python" | "python3" | "python.exe"
        ]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_entry_matches_its_own_words() {
        for entry in CHECK_COMMANDS {
            let line = entry.join(" ");
            assert!(runs_check(&line), "{line}");
            assert!(is_repeatable_check(&line), "{line}");
            assert!(runs_check(&format!("{line} --verbose")), "{line}");
        }
        assert_eq!(
            allow_patterns().len(),
            CHECK_COMMANDS.len() - NOT_ALLOWED_BY_DEFAULT.len()
        );
        assert_eq!(
            allow_patterns().first().map(String::as_str),
            Some("cargo test *")
        );
        assert!(script_patterns().contains(&"npm run test:*".to_owned()));
        assert!(!allow_patterns().contains(&"npx tsc *".to_owned()));
        assert!(allow_patterns().contains(&"tsc *".to_owned()));
    }

    #[test]
    fn a_status_is_the_checks_unless_it_is_certain_that_it_is_not() {
        let printed = |text: &str| Status::Printed(text.to_owned());
        for (line, expected) in [
            (
                "npm test > out.txt; cat out.txt; grep -c warning out.txt",
                Status::Look,
            ),
            ("npm test 2>&1 | tail -12; which tsc npx", Status::Look),
            ("cd app && npm test 2>&1 | grep -i error", Status::Look),
            ("npm test\nls missing", Status::Look),
            (
                "npm test > o.txt 2>&1; echo \"exit=$?\"; grep -c x o.txt",
                printed("exit="),
            ),
            ("npx tsc --noEmit; echo exit $?", printed("exit ")),
            (
                "cargo build || echo failed",
                Status::Caught(Some("failed".to_owned())),
            ),
            ("cargo build || true", Status::Caught(None)),
        ] {
            assert_eq!(status_of(line), expected, "{line}");
        }
        for line in [
            "cargo test",
            "cargo test && cargo clippy && git status",
            "npm test && npm run lint && git add -A",
            "npm test && npm run build && node dist/a.js",
            "set -e; cargo test; ls",
            "set -o pipefail; npm run lint | grep -v note",
            "cargo test; cargo build 2>&1 | grep -c warning",
            "cargo clippy > l.txt 2>&1; c=$?; tail -5 l.txt; exit $c",
            "npx vitest run; c=$?; exit $c",
            "go test -v ./... ; exit $?",
            "cargo clippy 2>&1 | grep nothing; exit ${PIPESTATUS[0]}",
            "npm test && grep -c x out.txt",
            "npm test; cd app && ls missing",
            "npm test; ./deploy.sh",
            "if cargo test; then ls missing; fi",
            "bash -c 'cargo test; ls missing'",
            "(cargo test; exit 1); ls",
            "ls missing",
        ] {
            assert_eq!(status_of(line), Status::Check, "{line}");
        }
    }

    #[test]
    fn a_check_that_names_tests_or_filters_runs_part_of_the_suite() {
        for line in [
            "cargo test",
            "cargo test --workspace",
            "cargo test -j 4 --no-fail-fast",
            "pytest -q",
            "python -m pytest tests/",
            "go test ./...",
            "npm test",
            "cargo test -- --nocapture",
            "pytest -x --tb short",
            "npx vitest run",
            "pnpx vitest run --reporter dot",
            "cargo test -- --test-threads 1",
            "cargo test -- --nocapture --format pretty",
            "pytest -p no:cacheprovider",
            "pytest --cov src",
            "python -m unittest",
            ".venv/bin/python -m pytest",
            "./venv/Scripts/python.exe -m unittest",
            "uv run pytest",
            "node --test",
            "python3 -m unittest discover -s tests",
            "python -m unittest discover",
            "python -m unittest discover -p \"*.py\"",
            "python3 -m unittest discover -s tests -t . -p 'test_*.py' -v",
            "python -m unittest discover --pattern=*_test.py",
        ] {
            assert!(runs_check(line), "{line}");
            assert!(!runs_filtered_check(line), "{line} is the whole suite");
        }
        for line in [
            "cargo test parse_header",
            "cargo test --test cli",
            "cargo test -p rune-core",
            "pytest -k overflow",
            "pytest tests/test_tax.py",
            "python -m pytest tests/test_tax.py::test_rounding",
            "go test -run TestParse ./...",
            "go test ./internal/parse",
            "npx jest src/merge.test.ts",
            "npm test -- --testNamePattern merge",
            "cd sub && cargo test one_case",
            "cargo test -- --exact parse_header",
            "cargo test -- --skip slow",
            "npx vitest run src/merge.test.ts",
            "python -m unittest discover -p \"test_tax*.py\"",
            "python -m unittest discover -s tests/unit",
            "python -m unittest tests.test_tax",
            "python -m unittest discover -k rounding",
        ] {
            assert!(runs_filtered_check(line), "{line} runs part of the suite");
        }
        assert!(!runs_filtered_check("ls -la"));
        assert!(!runs_check("/tmp/.venv/bin/python -m pytest"));
        let allowed = allow_patterns();
        assert!(!allowed.iter().any(|pattern| pattern.contains("venv")));
    }

    #[test]
    fn a_check_covers_the_line_only_when_nothing_writes_after_it() {
        for line in [
            "cargo test",
            "sed -i s/a/b/ src/a.rs && cargo test",
            "sed -i s/a/b/ src/a.rs; cargo test 2>&1 | tail -20",
            "cat > a.py <<'EOF'\nx = 1\nEOF\npython -m pytest -q",
            "cd sub && gofmt -w . && go test ./...; echo done",
            "bash -c 'sed -i s/a/b/ a.txt; npm test'",
            "echo x > a.txt && sh check.sh",
        ] {
            assert!(ends_with_check(line), "{line}");
        }
        for line in [
            "cargo test; sed -i s/a/b/ src/a.rs",
            "cargo test && cargo fmt",
            "cargo test; echo x > notes.txt",
            "bash -c 'npm test; sed -i s/a/b/ a.txt'",
            "sed -i s/a/b/ src/a.rs",
            "cat src/a.rs",
        ] {
            assert!(!ends_with_check(line), "{line}");
        }
    }

    #[test]
    fn a_check_can_follow_a_change_in_the_same_line() {
        for line in [
            "python /tmp/edit.py && python -m pytest -q 2>&1 | tail -15; git diff --stat\n\
             for m in mypy ruff; do python -c \"import $m\" 2>/dev/null && echo have $m || echo no $m; done; which ruff\n\
             PYTHONPATH=src python -c \"import a; print(a.x)\"",
            "sed -i s/a/b/ src/a.rs && cargo test",
            "node build.js; npm test; node -e 'require(\"./x\")'",
            // As models write it: the change, the tests and a look of their own.
            "cat > src/a.py <<'EOF'\nx = 1\nEOF\npython3 -m unittest 2>&1\npython3 - <<'EOF'\nfrom a import x\nprint(x)\nEOF\ngit diff --stat",
            "cat > /tmp/fix.py <<'E'\nopen('a.py','w').write('x')\nE\npython3 /tmp/fix.py; rm /tmp/fix.py\npython3 -m unittest 2>&1 | tail -20\ncat > /tmp/check.py <<'E'\nimport a\nprint(a.x)\nE\npython3 /tmp/check.py; git status --short",
            "python3 /tmp/c.py && rm /tmp/c.py && npm test 2>&1 | tail -30\ncat > /tmp/f.mjs <<'EOF'\nconsole.log(1)\nEOF\nnode --experimental-strip-types /tmp/f.mjs; rm /tmp/f.mjs; which tsc; ls node_modules",
            "python3 - <<'EOF'\nopen('a.py','w').write('x')\nEOF\npython3 -m unittest 2>&1 | tail; python3 -m logtool.cli --level Trace </dev/null; echo \"exit $?\"; git status --short",
            "sed -i s/a/b/ src/a.rs; cargo test -q 2>&1 | grep -E '^test result'; rm Cargo.lock; git status --short",
            "sed -i s/a/b/ a.ts; npm test > /tmp/t.log 2>&1; echo $?; grep -c ok /tmp/t.log; git diff --stat",
            "sed -i s/a/b/ a.ts; npm test 2>&1 | grep -E '^(not )?ok|^# (pass|fail)'; git diff --stat\nnode --experimental-strip-types -e 'import(\"./a.ts\")'",
            "sed -i s/a/b/ a.sh; sh tests/visible.sh; echo rc=$?; git status --short",
        ] {
            assert!(check_follows_change(line), "{line}");
        }
        for line in [
            // The check comes first, or something can change files after it.
            "cargo test; cargo fmt",
            "npm test && node build.js",
            "sed -i s/a/b/ a.py && pytest; python more.py",
            "sed -i s/a/b/ a.py && pytest; python -c 'print(1)' > b.py",
            "sed -i s/a/b/ a.py && pytest; git checkout -- a.py",
            "sed -i s/a/b/ a.py && pytest; cat > b.py <<'E'\nx = 1\nE",
            "sed -i s/a/b/ a.py && pytest; python3 - <<'E'\nopen('a.py','w').write('x')\nE",
            "sed -i s/a/b/ a.py && pytest; python3 /tmp/../src/fix.py",
            "sed -i s/a/b/ a.py && pytest; python3 -m black .",
            "sed -i s/a/b/ a.py && pytest; rm a.py",
            "sed -i s/a/b/ a.py && pytest; perl -i -pe s/a/b/ a.py",
            "sed -i s/a/b/ a.py && pytest; grep x a.py > b.py",
            "sed -i s/a/b/ a.py && pytest; rm /tmp/x a.py",
            "sed -i s/a/b/ a.py && pytest; node --experimental-strip-types migrate.ts",
            // Nothing before it can have changed anything.
            "cd src && cargo test; python -c 'import x'",
            "sed -i s/a/b/ a.py",
        ] {
            assert!(!check_follows_change(line), "{line}");
        }
    }

    #[test]
    fn a_line_only_reads_when_every_command_in_it_does() {
        for line in [
            "ls -la",
            "cd src && cat a.rs | head -20",
            "git status && git diff",
            "grep -n main src/a.rs; wc -l src/a.rs",
        ] {
            assert!(reads_only(line), "{line}");
        }
        for line in [
            "",
            "cat a > b",
            "ls; rm a",
            "sed -i s/a/b/ a.rs",
            "python script.py",
            "git checkout -- a.rs",
            "sort -o a a",
            "echo $(touch a)",
            "find . -delete",
        ] {
            assert!(!reads_only(line), "{line}");
        }
    }

    #[test]
    fn a_chained_line_is_a_check_but_not_repeatable() {
        for line in [
            "cd sub && cargo test",
            "cargo fmt; cargo test",
            "cargo test || true",
            "cargo test > out.txt",
            "bash -c 'cargo test'",
        ] {
            assert!(runs_check(line), "{line}");
            assert!(!is_repeatable_check(line), "{line}");
        }
    }

    #[test]
    fn assignments_before_the_program_are_skipped() {
        assert!(runs_check("RUST_BACKTRACE=1 cargo test"));
        assert!(runs_check("CI=1 NODE_ENV=test npm test"));
        assert!(is_repeatable_check("RUST_BACKTRACE=1 cargo test -p core"));
        assert!(runs_check("/usr/bin/make test"));
    }

    #[test]
    fn word_boundaries_are_respected() {
        for line in [
            "cargo testing",
            "cargo",
            "echo cargo test",
            "jester",
            "npm run tests",
            "gotest",
            "python -m pytester",
            "",
        ] {
            assert!(!runs_check(line), "{line}");
        }
    }

    #[test]
    fn check_scripts_are_named_for_tests_or_checks() {
        for yes in [
            "sh scripts/run_tests.sh",
            "bash -e ci/check.sh",
            "zsh Test.zsh",
            "./run-tests",
            "cd sub && ./scripts/check_all.sh",
            "/bin/sh check.sh",
        ] {
            assert!(runs_check_script(yes), "{yes}");
        }
        for no in [
            "sh setup.sh",
            "./build.sh",
            "bash -c 'echo test'",
            "python test_x.py",
            "sh",
            "cat check.sh",
        ] {
            assert!(!runs_check_script(no), "{no}");
        }
    }

    #[test]
    fn plain_test_build_and_lint_commands_are_repeatable() {
        for yes in [
            "cargo test -p core",
            "cargo test 2>&1 | tail -40",
            "npm test",
            "npm run lint",
            "npx vitest run",
            "python -m pytest -q",
            "go test ./...",
            "node --test test/",
            "npm run check",
            "pnpm run build",
            "yarn run test",
            "bun run test",
            "npx eslint .",
            "uv run pytest -x",
            "ruff check src",
            "make lint",
            "just test",
            "ctest --output-on-failure",
            "bazel test //...",
            "vendor/bin/phpunit",
            "rspec spec/a_spec.rb",
            "tox -e py39",
            "python3 -m mypy src",
            "cargo test | grep FAILED | head",
        ] {
            assert!(is_repeatable_check(yes), "{yes}");
        }
        for no in [
            "sed -i 's/a/b/' x",
            "cargo fmt && cargo test",
            "cargo test > out.txt",
            "npm install",
            "npm run deploy",
            "cargo test | tee log",
            "make install",
            "cargo test | sh",
            "echo $(cargo test)",
        ] {
            assert!(!is_repeatable_check(no), "{no}");
        }
    }
}

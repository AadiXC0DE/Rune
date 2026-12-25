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

/// True when the line runs a workspace script named for tests or checks, or the one that runs
/// a folder of tests: `sh X`, `bash X`, `zsh X` or `./X`. Never used for permissions.
///
/// Other scripts in a folder of tests can do anything, such as put its files back.
#[must_use]
pub fn runs_check_script(line: &str) -> bool {
    split(line).iter().any(is_check_script)
}

fn is_check_script(command: &Command) -> bool {
    script_of(command).is_some_and(|script| {
        let (folders, name) = script.rsplit_once('/').unwrap_or(("", &script));
        // Words that hold one of the two and mean something else.
        let name = ["latest", "contest", "attest", "checkout", "checkpoint"]
            .iter()
            .fold(name.to_owned(), |name, other| name.replace(other, ""));
        let folder = folders.rsplit('/').next().unwrap_or(folders);
        let stem = name.split('.').next().unwrap_or(&name);
        name.contains("test")
            || name.contains("check")
            || matches!(folder, "test" | "tests")
                && matches!(stem, "all" | "run" | "run-all" | "run_all")
    })
}

/// True for a script in a folder of tests, unless its name says that it prepares
/// something. Most of them test, which is enough not to ask for another check, and too
/// little to call anything verified.
fn is_in_test_folder(command: &Command) -> bool {
    /// What scripts beside tests do when they do not test.
    const PREPARES: [&str; 14] = [
        "build", "clean", "deploy", "fix", "format", "gen", "install", "make", "prepare",
        "release", "reset", "seed", "setup", "update",
    ];
    script_of(command).is_some_and(|script| {
        let mut parts = script.rsplit('/');
        let name = parts.next().unwrap_or_default();
        matches!(parts.next(), Some("test" | "tests"))
            && !PREPARES.iter().any(|word| name.contains(word))
    })
}

/// The path of the script a command runs, in lower case. None when the script only says
/// what it is.
fn script_of(command: &Command) -> Option<String> {
    let words = program_words(command);
    let (program, arguments) = words.split_first()?;
    let script = if program.starts_with("./") {
        program
    } else if SCRIPT_SHELLS.contains(&program.as_str()) && script_argument(arguments).is_none() {
        arguments
            .iter()
            .find(|argument| !argument.starts_with('-'))?
    } else {
        return None;
    };
    (!says_what_it_is(&words)).then(|| script.to_lowercase())
}

/// Whether a command is asked what it is or can do, or what it would run, in place of
/// doing it.
fn says_what_it_is(words: &[String]) -> bool {
    words.iter().skip(1).any(|word| {
        matches!(
            word.as_str(),
            "--help" | "--version" | "--collect-only" | "--co" | "--listTests"
        )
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
/// follows it is not one of the ways files are usually changed. `changed` names the
/// files of the project that the line changed.
///
/// Weaker than [`ends_with_check`]: `python edit.py && pytest; python -c 'import x'`
/// most likely tested what it changed, and is no proof of it.
#[must_use]
pub fn check_follows_change(line: &str, changed: &[String]) -> bool {
    let commands = split(line);
    let checks = |command: &Command| {
        is_check(command) || is_check_script(command) || is_in_test_folder(command)
    };
    let Some(last) = commands.iter().rposition(checks) else {
        return false;
    };
    let (before, after) = commands.split_at(last);
    // The code handed to a program after the check stands in the line only. The check
    // is looked for behind what precedes it, as its words can occur again.
    let mut at = 0;
    for command in commands.iter().take(last.saturating_add(1)) {
        let rest = line.get(at..).unwrap_or_default();
        at = at.saturating_add(rest.find(&command.raw).unwrap_or(0));
    }
    let rest = line.get(at..).unwrap_or(line);
    let scratch = Scratch { after, changed };
    before
        .iter()
        .any(|command| !checks(command) && !only_reads(command))
        && after
            .iter()
            .all(|command| checks(command) || only_reads(command) || scratch.only_asks(command))
        && !code_writes(rest)
}

/// True when a line runs a check or some program after a command that can have changed
/// files. Reading and writing files, tidying up and formatting do not count.
#[must_use]
pub fn tries_after_change(line: &str) -> bool {
    /// Programs and words of the shell that try nothing.
    const TRIES_NOTHING: &[&str] = &[
        ":", "[", "apt", "apt-get", "awk", "black", "brew", "cat", "cd", "chmod", "chown", "cp",
        "done", "echo", "export", "false", "fi", "for", "git", "gofmt", "if", "isort", "ln",
        "mkdir", "mktemp", "mv", "patch", "pip", "pip3", "prettier", "printf", "rm", "rmdir",
        "rustfmt", "sed", "set", "sleep", "tee", "test", "touch", "true", "type", "unset", "wait",
        "which",
    ];
    let commands = split(line);
    let changes = commands.iter().position(|command| !only_reads(command));
    let after = changes.map_or(0, |at| at.saturating_add(1));
    commands.iter().skip(after).any(|command| {
        if is_check(command) || is_check_script(command) {
            return true;
        }
        let words = program_words(command);
        let Some((program, arguments)) = words.split_first() else {
            return false;
        };
        let second = arguments.first().map(String::as_str);
        let in_place = matches!(program.as_str(), "ruby" | "perl")
            && arguments.iter().any(|word| edits_in_place(word));
        let formats = arguments
            .iter()
            .take(3)
            .any(|word| matches!(word.as_str(), "black" | "isort" | "pip" | "prettier"))
            || matches!(second, Some("fmt" | "format" | "install" | "add" | "i"));
        let nothing = TRIES_NOTHING.contains(&program_name(program));
        !(nothing || in_place || formats || only_reads(command))
    })
}

/// How the code of a script writes, moves or removes a file, or runs another program.
const WRITES_IN_CODE: &[&str] = &[
    ".write(",
    ".writelines(",
    ".write_text(",
    ".write_bytes(",
    ".dump(",
    ".extractall(",
    ".rename(",
    ".save(",
    ".touch(",
    ".unlink(",
    "file=open(",
    "os.remove(",
    "os.replace(",
    "os.system(",
    "os.truncate(",
    "rmtree(",
    "shutil.copy",
    "shutil.move(",
    "subprocess",
    "File.write",
    "FileUtils",
    "appendFile",
    "child_process",
    "copyFile",
    "cpSync(",
    "createWriteStream(",
    "renameSync(",
    "rmSync(",
    "unlinkSync(",
    "writeFile",
];

/// Whether code in a text seems to change files.
fn code_writes(text: &str) -> bool {
    let text = text
        .replace("stdout.write(", "")
        .replace("stderr.write(", "");
    WRITES_IN_CODE.iter().any(|call| text.contains(call))
        || text.lines().any(|line| {
            // `open(path, "w")`, whatever stands between.
            line.split_once("open(").is_some_and(|(_, rest)| {
                rest.split(['\'', '"']).any(|quoted| {
                    quoted.len() <= 3
                        && quoted.contains(['w', 'a', 'x', '+'])
                        && quoted.chars().all(|letter| "rwaxbt+".contains(letter))
                })
            })
        })
}

/// What a line did after its last check, and which files of the project it changed.
struct Scratch<'a> {
    after: &'a [Command],
    changed: &'a [String],
}

impl Scratch<'_> {
    /// Whether a command looks at a result or tidies up after itself, and seldom changes
    /// a file of the project: code given on the line, on standard input or in a script
    /// written just before to the temporary folder, notes in that folder, a program that
    /// is asked what it can do.
    fn only_asks(&self, command: &Command) -> bool {
        let words = program_words(command);
        let Some((program, arguments)) = words.split_first() else {
            return true;
        };
        if !command
            .writes
            .iter()
            .all(|file| self.is_temporary(&file.text))
        {
            return false;
        }
        if matches!(
            words.last().map(String::as_str),
            Some("--help" | "--version")
        ) || only_compares_format(&words)
        {
            return true;
        }
        let first = arguments.first().map(String::as_str);
        let is_option = |word: &&str| word.starts_with('-') && *word != "-";
        let mut operands = arguments
            .iter()
            .map(String::as_str)
            .filter(|word| !is_option(word));
        let given = |options: &[&str]| {
            arguments
                .iter()
                .map(String::as_str)
                .take_while(is_option)
                .any(|word| options.contains(&word))
        };
        // The script a program runs, after the options that stand before it.
        let handed = || match operands.clone().next() {
            Some("-") | None => command.unread,
            Some(script) => {
                self.is_temporary(script)
                    && self
                        .after
                        .iter()
                        .any(|one| one.writes.iter().any(|file| file.text == script))
            }
        };
        match program_name(program) {
            "python" | "python3" | "py" => {
                if first == Some("-m") {
                    module_only_looks(arguments.get(1..).unwrap_or_default())
                } else {
                    given(&["-c", "-V"]) || handed()
                }
            }
            "node" => given(&["-e", "-p", "-v", "--eval", "--print"]) || handed(),
            "ruby" | "perl" => {
                !arguments.iter().any(|word| edits_in_place(word))
                    && (given_code(arguments) || handed())
            }
            // Whatever their patterns hold: that decides what may run unasked, not
            // what they do.
            "awk" | "cut" | "diff" | "egrep" | "fgrep" | "grep" | "head" | "jq" | "ls" | "rg"
            | "sort" | "tail" | "tr" | "uniq" | "wc" => {
                !crate::command::does_more_than_read(&command.stripped())
            }
            "rm" => operands.all(|file| {
                let name = file.trim_end_matches('/').rsplit('/').next();
                self.is_temporary(file)
                    || is_lock_file(file)
                    || name.is_some_and(|name| CACHES.contains(&name))
            }),
            "mkdir" | "tee" => operands.all(|file| self.is_temporary(file)),
            "cp" => {
                !arguments
                    .iter()
                    .any(|word| word.starts_with("-t") || word.starts_with("--t"))
                    && operands.next_back().is_some_and(|to| self.is_temporary(to))
            }
            "cat" | "printf" => !command.writes.is_empty(),
            // What is committed is what was tested.
            "git" => matches!(first, Some("add" | "commit")),
            "[" | "which" | "type" | "for" | "done" | "if" | "fi" | "echo" | "true" | "sleep" => {
                true
            }
            _ => false,
        }
    }

    /// Whether a path is in a folder for temporary files, or nowhere at all. A project can
    /// be in such a folder too: then the path ends like one of the files that changed.
    fn is_temporary(&self, path: &str) -> bool {
        let of_project = |changed: &String| {
            let changed = changed.trim_start_matches("./");
            std::iter::successors(Some(changed), |path| Some(path.rsplit_once('/')?.0)).any(
                |part| {
                    path.trim_end_matches('/')
                        .strip_suffix(part)
                        .is_some_and(|before| before.ends_with('/'))
                },
            )
        };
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
                && !self.changed.iter().any(of_project)
    }
}

/// Folders that tools fill by themselves and can do without.
const CACHES: &[&str] = &[
    "__pycache__",
    ".mypy_cache",
    ".pytest_cache",
    ".ruff_cache",
    ".coverage",
];

/// Whether an option has `perl` or `ruby` write files in place: `-i`, `-pi`, `-0pi.bak`.
fn edits_in_place(word: &str) -> bool {
    word.strip_prefix('-').is_some_and(|options| {
        !options.starts_with('-')
            && options
                .chars()
                // What follows these is their value.
                .take_while(|letter| !matches!(letter, 'e' | 'E' | 'I' | 'm' | 'M' | 'r'))
                .any(|letter| letter == 'i')
    })
}

/// Whether `perl` or `ruby` is given its code on the line: `-e`, `-ne`, `-lane`.
fn given_code(arguments: &[String]) -> bool {
    arguments
        .iter()
        .take_while(|word| word.starts_with('-') && *word != "-")
        .any(|word| *word == "-v" || !word.starts_with("--") && word.ends_with(['e', 'E']))
}

/// Whether a module of Python, with its arguments, only looks. Others, those of the
/// project too, can change anything.
fn module_only_looks(words: &[String]) -> bool {
    let Some((module, arguments)) = words.split_first() else {
        return false;
    };
    let first = arguments.first().map(String::as_str);
    match module.as_str() {
        "calendar" | "compileall" | "dis" | "flake8" | "platform" | "py_compile" | "pyflakes"
        | "pylint" | "site" | "sysconfig" | "timeit" => true,
        // A second name is a file it writes.
        "json.tool" => {
            arguments
                .iter()
                .filter(|word| !word.starts_with('-'))
                .count()
                < 2
        }
        "pip" => matches!(first, Some("check" | "freeze" | "list" | "show")),
        _ => false,
    }
}

/// Whether a command has a formatter say which files it would change.
fn only_compares_format(words: &[String]) -> bool {
    let has = |options: &[&str]| words.iter().any(|word| options.contains(&word.as_str()));
    if words.first().is_some_and(|program| program == "gofmt") {
        return has(&["-l", "-d"]) && !has(&["-w"]);
    }
    let formats = words.iter().take(4).any(|word| {
        matches!(
            word.as_str(),
            "black" | "fmt" | "format" | "isort" | "prettier" | "rustfmt" | "yapf"
        )
    });
    formats
        && has(&["--check", "--check-only", "-c", "--diff"])
        && !has(&["--write", "-w", "--fix", "-i"])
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
    !says_what_it_is(&words)
        && CHECK_COMMANDS.iter().any(|entry| {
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
            "sed -i s/a/b/ a.py; bash tests/reset_fixtures.sh",
            "sed -i s/a/b/ a.py; pytest --version",
            "sed -i s/a/b/ a.py; pytest --collect-only",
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
            "python3 - <<'EOF'\nopen('a.py','w').write('x')\nEOF\npython3 -m unittest 2>&1 | tail; python3 -m logtool.cli --help </dev/null; echo \"exit $?\"; git status --short",
            "sed -i s/a/b/ src/a.rs; cargo test -q 2>&1 | grep -E '^test result'; rm Cargo.lock; git status --short",
            "sed -i s/a/b/ a.ts; npm test > /tmp/t.log 2>&1; echo $?; grep -c ok /tmp/t.log; git diff --stat",
            "sed -i s/a/b/ a.ts; npm test 2>&1 | grep -E '^(not )?ok|^# (pass|fail)'; git diff --stat\nnode --experimental-strip-types -e 'import(\"./a.ts\")'",
            "sed -i s/a/b/ a.sh; sh tests/visible.sh; echo rc=$?; git status --short",
            // Looks of all kinds.
            "sed -i s/a/b/ a.py && pytest; python3 -c \"import sys; sys.stdout.write('x')\"",
            "sed -i s/a/b/ a.ts && npm test; node -e 'process.stdout.write(\"x\")'",
            "sed -i s/a/b/ a.py && pytest; python3 - <<'E'\nimport shutil\nprint(shutil.which('x'))\nprint(open('a.py').read())\nE",
            "sed -i s/a/b/ a.py && pytest; [ -f a.py ] && echo yes",
            "sed -i s/a/b/ a.py && pytest; if [ -f a.py ]; then echo yes; else echo no; fi",
            "sed -i s/a/b/ a.py && pytest; python3 app.py --help | head",
            "sed -i s/a/b/ a.rs && cargo test; cargo run -- --help; ./target/debug/app --version",
            "sed -i s/a/b/ a.rs && cargo test; cargo fmt --check",
            "sed -i s/a/b/ a.ts && npm test; npx prettier --check .",
            "sed -i s/a/b/ a.go && go test ./...; gofmt -l .",
            "sed -i s/a/b/ a.py && pytest; python3 -m json.tool c.json; python3 -m pip list",
            "sed -i s/a/b/ a.py && pytest; rm -rf .pytest_cache src/__pycache__/",
            "sed -i s/a/b/ a.py && pytest; mkdir -p /tmp/x && cp a.py /tmp/x/",
            "sed -i s/a/b/ a.py && pytest | tee /tmp/log; tail -5 /tmp/log",
            "sed -i s/a/b/ a.py && pytest; git add -A && git commit -m x",
            "sed -i s/a/b/ a.py && pytest; awk '{print $1}' a.txt | sort -u; perl -ne 'print if /x/' a.py",
        ] {
            assert!(check_follows_change(line, &[]), "{line}");
        }
        // A project can lie in the folder for temporary files.
        let changed = ["a.py".to_owned(), "src/b.py".to_owned()];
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
            "sed -i s/a/b/ a.py && pytest; perl -pi -e 's/a/b/' a.py",
            "sed -i s/a/b/ a.py && pytest; perl -0pi -e 's/a/b/' a.py",
            "sed -i s/a/b/ a.py && pytest; perl -pi.bak -e 's/a/b/' a.py",
            "sed -i s/a/b/ a.py && pytest; ruby -pi -e 'gsub(/a/,\"b\")' a.py",
            "sed -i s/a/b/ a.py && pytest; sort -u -o a.txt a.txt",
            "sed -i s/a/b/ a.py && pytest; uniq a.txt b.txt",
            "sed -i s/a/b/ a.py && pytest; awk -i inplace '{print}' a.py",
            "sed -i s/a/b/ a.py && pytest; awk '{print > \"b.py\"}' a.py",
            "sed -i s/a/b/ a.py && pytest; python3 -c \"import json; json.dump({}, open('c.json','w'))\"",
            "sed -i s/a/b/ a.py && pytest; python3 - <<'E'\nf = open('a.py', mode='a+')\nE",
            "sed -i s/a/b/ a.py && pytest; python3 - <<'E'\nimport os\nos.system('git checkout -- .')\nE",
            "sed -i s/a/b/ a.py && pytest; python3 - <<'E'\nimport subprocess\nsubprocess.run(['sed','-i','s/a/b/','a.py'])\nE",
            "sed -i s/a/b/ a.py && pytest; python3 - <<'E'\nopen('a.py','w').write('x')\nE\necho 'pytest passed'",
            "sed -i s/a/b/ a.ts && npm test; node -e 'require(\"fs\").rmSync(\"src/old.ts\")'",
            "sed -i s/a/b/ a.ts && npm test; node -e 'require(\"fs\").copyFileSync(\"a.ts\",\"b.ts\")'",
            "sed -i s/a/b/ a.py && pytest; python3 -m alembic upgrade head",
            "sed -i s/a/b/ a.py && pytest; python3 -m tools.generate",
            "sed -i s/a/b/ a.py && pytest; python3 -m json.tool c.json c.json",
            // What this script does was written in another call.
            "python3 /tmp/one.py && pytest; python3 /tmp/two.py",
            "sed -i s/a/b/ a.py && pytest; rm /tmp/project/a.py",
            "sed -i s/a/b/ a.py && pytest; rm -rf /tmp/project/src",
            "sed -i s/a/b/ a.py && pytest; cat > /tmp/project/src/b.py <<'E'\nx = 1\nE",
            "sed -i s/a/b/ a.go && go test ./...; gofmt -l -w .",
            "sed -i s/a/b/ a.py && pytest; cp /tmp/x/a.py a.py",
            "sed -i s/a/b/ a.py; bash tests/reset_fixtures.sh",
            "sed -i s/a/b/ a.py && pytest; rm /tmp/x a.py",
            "sed -i s/a/b/ a.py && pytest; node --experimental-strip-types migrate.ts",
            // Nothing before it can have changed anything.
            "cd src && cargo test; python -c 'import x'",
            "sed -i s/a/b/ a.py",
        ] {
            assert!(!check_follows_change(line, &changed), "{line}");
        }
    }

    #[test]
    fn a_program_can_be_tried_after_a_change_in_the_same_line() {
        for line in [
            "python3 fix.py; python3 -m app.cli --level x",
            "cat > /tmp/c.py <<'E'\nx\nE\npython3 /tmp/c.py",
            "sed -i s/a/b/ a.sh; d=$(mktemp -d); printf x > $d/i; sh render.sh $d/i",
            "sed -i s/a/b/ a.rs && cargo test",
        ] {
            assert!(tries_after_change(line), "{line}");
        }
        for line in [
            "python3 fix.py; git diff --stat",
            "sed -i s/a/b/ a.py; cat a.py; echo done",
            "sed -i s/a/b/ a.py; perl -pi -e 's/a/b/' b.py; ls",
            "python3 fix.py; npm install; npx prettier --write .",
            "cat > a.py <<'E'\nx\nE\nchmod +x a.py; rm b.py",
            "python3 -c 'print(1)'",
            "",
        ] {
            assert!(!tries_after_change(line), "{line}");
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
            "bash tests/run.sh",
            "./test/run_all.sh",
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
            // Beside the tests, and no test.
            "bash tests/reset_fixtures.sh",
            "sh tests/fixtures/build.sh",
            "./tests/tools/format.sh",
            "bash test/release.sh",
            "bash /home/me/tests/app/deploy.sh",
            "bash scripts/latest.sh",
            "./checkout.sh",
            "./run-tests --help",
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

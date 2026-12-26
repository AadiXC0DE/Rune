//! Command classification by argument vector.
//!
//! Classification reads argv and never re-parses a shell string. A command that
//! arrives as argv also runs as argv, so a shell function or alias defined in a
//! user rc file cannot change what runs. A command string handed to a shell,
//! POSIX or Windows, is read too, so a destructive program inside it is seen.
//!
//! A command carrying a shell operator is never read-only. The argv may have
//! come from a shell, and a pipe or a redirect means the visible program is not
//! everything the command line does.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::command_line::{Command, Word};
use crate::text_tools;

/// What a command can do to the machine.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandKind {
    /// Changes nothing.
    ReadOnly,
    /// Changes state that can be put back.
    Reversible,
    /// Destroys data or changes the machine in a way that cannot be undone.
    Consequential,
}

impl CommandKind {
    /// Returns the wire representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::Reversible => "reversible",
            Self::Consequential => "consequential",
        }
    }

    /// Returns true when the command changes nothing.
    #[must_use]
    pub const fn is_read_only(self) -> bool {
        matches!(self, Self::ReadOnly)
    }
}

impl fmt::Display for CommandKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The classification of one command, with the rule that produced it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Classification {
    /// What the command can do.
    pub kind: CommandKind,
    /// The rule that decided it, shown when a user asks why.
    pub reason: &'static str,
}

impl Classification {
    fn new(kind: CommandKind, reason: &'static str) -> Self {
        Self { kind, reason }
    }

    /// Returns true when the command changes nothing.
    #[must_use]
    pub const fn is_read_only(self) -> bool {
        self.kind.is_read_only()
    }
}

const REASON_EMPTY_ARGV: &str = "argv is empty";
const REASON_PIPE: &str = "argv carries a pipe";
const REASON_REDIRECT: &str = "argv carries a redirect";
const REASON_SUBSTITUTION: &str = "argv carries a command or variable substitution";
const REASON_SEPARATOR: &str = "argv carries a command separator";
const REASON_READ_ONLY_PROGRAM: &str = "the program only reads";
const REASON_READ_ONLY_GIT: &str = "the git subcommand only reads";
const REASON_WRITING_FLAG: &str = "a flag makes the program write";
const REASON_OUTPUT_OPERAND: &str = "a second operand names a file the program writes";
/// The reason for a program that destroys data or changes the machine.
pub const REASON_DESTRUCTIVE_PROGRAM: &str = "the program destroys data or the machine";
/// The reason for a subcommand that destroys something or publishes it.
pub const REASON_DESTRUCTIVE_SUBCOMMAND: &str =
    "the subcommand destroys state or publishes an artifact";
/// The reason for an argument that is the root of a file system.
pub const REASON_FILESYSTEM_ROOT: &str = "an argument names a filesystem root";
/// The reason for a script handed to a shell that destroys data.
pub const REASON_SHELL_SCRIPT: &str = "the shell script names a destructive program";
/// The reason for a script nobody can read.
pub const REASON_ENCODED_SCRIPT: &str =
    "the shell was handed an encoded command that cannot be read";
const REASON_SPLIT_STRING: &str = "the command splits a string into a command of its own";
const REASON_GIT_OPTION: &str = "a git option can run a configured program";
const REASON_CREATES_BRANCH: &str = "a name without a listing option creates a branch";
const REASON_DEFAULT: &str = "no rule matched, so the command is treated as reversible";

/// Programs that only read, when they appear on the path or by bare name.
const READ_ONLY_PROGRAMS: &[&str] = &[
    "basename",
    "b3sum",
    "cat",
    "cksum",
    "cmp",
    "column",
    "comm",
    "cut",
    "date",
    "df",
    "diff",
    "dirname",
    "du",
    "echo",
    "env",
    "fd",
    "file",
    "find",
    "false",
    "getconf",
    "grep",
    "head",
    "hexdump",
    "hostname",
    "id",
    "jq",
    "locale",
    "ls",
    "md5sum",
    "nl",
    "nproc",
    "od",
    "printenv",
    "printf",
    "pwd",
    "readlink",
    "realpath",
    "rev",
    "rg",
    "seq",
    "sha1sum",
    "sha256sum",
    "shasum",
    "sort",
    "stat",
    "tac",
    "tail",
    "test",
    "tr",
    "tree",
    "true",
    "tty",
    "type",
    "uname",
    "uniq",
    "wc",
    "which",
    "whoami",
    "xxd",
];

/// Read-only programs that write their output to a second operand when one is
/// given: `uniq in out` and `xxd in out` both create `out`.
const OUTPUT_OPERAND_PROGRAMS: &[&str] = &["uniq", "xxd"];

/// Returns the programs a built-in rule may allow by name: every program the
/// classifier knows only reads, except wrappers such as `env`, which run the
/// rest of their line.
pub fn default_allowed_readers() -> impl Iterator<Item = &'static str> {
    READ_ONLY_PROGRAMS
        .iter()
        .copied()
        .filter(|program| !WRAPPERS.contains(program))
}

/// Programs that print what a program of their own makes of the input. They
/// only read when that program does, which [`does_more_than_read`] decides.
pub const TEXT_TOOLS: &[&str] = &["awk", "gawk", "mawk", "nawk", "sed"];

/// Returns true for a program that only reads, given arguments that do not
/// make it write.
pub(crate) fn is_reader(program: &str) -> bool {
    program == "git"
        || TEXT_TOOLS.contains(&program)
        || default_allowed_readers().any(|reader| reader == program)
}

/// Returns the git subcommands the classifier knows only read.
#[must_use]
pub const fn git_read_only_subcommands() -> &'static [&'static str] {
    GIT_READ_ONLY
}

/// Programs that destroy data or change the machine itself.
const DESTRUCTIVE_PROGRAMS: &[&str] = &[
    "blkdiscard",
    "chattr",
    "chgrp",
    "chmod",
    "chown",
    "crontab",
    "dd",
    "diskpart",
    "diskutil",
    "doas",
    "fdisk",
    "format",
    "groupadd",
    "groupdel",
    "halt",
    "iptables",
    "kill",
    "killall",
    "launchctl",
    "mkfs",
    "mkswap",
    "mount",
    "mv",
    "nft",
    "parted",
    "passwd",
    "pfctl",
    "pkill",
    "poweroff",
    "reboot",
    "rm",
    "rmdir",
    "setfacl",
    "shred",
    "shutdown",
    "su",
    "sudo",
    "swapoff",
    "swapon",
    "systemctl",
    "truncate",
    "umount",
    "unlink",
    "useradd",
    "userdel",
    "usermod",
    "wipefs",
];

/// Program names whose dotted forms are the same tool, such as `mkfs.ext4`.
const DESTRUCTIVE_FAMILIES: &[&str] = &["mkfs"];

/// PowerShell commands and `cmd.exe` builtins that destroy or move data or
/// end processes, in lower case.
///
/// Both shells ignore letter case in these names, so they are matched without
/// it. Short aliases that name unrelated programs elsewhere, such as `ri`
/// (Ruby's documentation reader), are left out.
const WINDOWS_DESTRUCTIVE: &[&str] = &[
    "clear-content",
    "clear-disk",
    "clear-item",
    "del",
    "erase",
    "format-volume",
    "initialize-disk",
    "move",
    "move-item",
    "rd",
    "remove-item",
    "remove-itemproperty",
    "remove-partition",
    "restart-computer",
    "stop-computer",
    "stop-process",
];

/// Returns true for a program that destroys data or changes the machine.
fn destroys(program: &str) -> bool {
    DESTRUCTIVE_PROGRAMS.contains(&program)
        || DESTRUCTIVE_FAMILIES
            .iter()
            .any(|family| in_family(program, family))
        || WINDOWS_DESTRUCTIVE
            .iter()
            .any(|name| name.eq_ignore_ascii_case(program))
}

/// Programs whose arguments begin with the name of a subcommand.
const PUBLISHERS: &[(&str, &[&str])] = &[
    ("bun", &["publish"]),
    ("cargo", &["publish"]),
    ("docker", &["push"]),
    ("gem", &["push"]),
    ("kubectl", &["delete"]),
    ("npm", &["publish"]),
    ("pnpm", &["publish"]),
    ("podman", &["push"]),
    ("poetry", &["publish"]),
    ("twine", &["upload"]),
    ("yarn", &["publish"]),
];

/// Git subcommands that rewrite or publish history.
const GIT_DESTRUCTIVE: &[&str] = &["clean", "filter-branch", "push"];

/// Git subcommands that only read.
const GIT_READ_ONLY: &[&str] = &[
    "blame",
    "branch",
    "cat-file",
    "check-ignore",
    "count-objects",
    "describe",
    "diff",
    "diff-tree",
    "log",
    "ls-files",
    "ls-remote",
    "merge-base",
    "name-rev",
    "rev-parse",
    "shortlog",
    "show",
    "status",
];

/// Flags that turn `git branch` from a listing into a mutation.
const GIT_BRANCH_WRITES: &[&str] = &[
    "-C",
    "-D",
    "-M",
    "-c",
    "-d",
    "-f",
    "-m",
    "-u",
    "--copy",
    "--delete",
    "--edit-description",
    "--force",
    "--move",
    "--set-upstream-to",
    "--unset-upstream",
];

/// Short `git branch` flags that write, as they appear inside a cluster.
const GIT_BRANCH_WRITE_LETTERS: &[char] = &['C', 'D', 'M', 'c', 'd', 'f', 'm', 'u'];

/// Options that make `git branch` list, so a name after them is a pattern.
const GIT_BRANCH_LISTS: &[&str] = &[
    "--all",
    "--contains",
    "--list",
    "--merged",
    "--no-contains",
    "--no-merged",
    "--points-at",
    "--remotes",
];

/// Short `git branch` flags that list, as they appear inside a cluster.
const GIT_BRANCH_LIST_LETTERS: &[char] = &['a', 'l', 'r'];

/// Git global options that consume the argument after them.
const GIT_VALUE_OPTIONS: &[&str] = &[
    "-C",
    "-c",
    "--attr-source",
    "--config-env",
    "--exec-path",
    "--git-dir",
    "--namespace",
    "--super-prefix",
    "--work-tree",
];

/// Programs that only forward to the command that follows them.
const WRAPPERS: &[&str] = &["env", "nice", "nohup", "time"];

/// Wrapper flags that consume the argument after them.
const WRAPPER_VALUE_FLAGS: &[&str] = &[
    "-C",
    "-S",
    "-c",
    "-n",
    "-u",
    "--adjustment",
    "--chdir",
    "--class",
    "--split-string",
    "--unset",
];

/// Flags that make an otherwise read-only program write. A trailing `*` marks
/// a prefix, which is how `find -fprint` and `find -fprintf` are covered.
const WRITING_FLAGS: &[(&str, &[&str])] = &[
    ("date", &["--se*", "-s"]),
    ("fd", &["--exec*"]),
    (
        "find",
        &[
            "-delete", "-exec", "-execdir", "-fls*", "-fprint*", "-ok", "-okdir",
        ],
    ),
    ("jq", &["--in-place", "-i"]),
    ("rg", &["--pre", "--hostname-bin"]),
    (
        "sort",
        &[
            // Any beginning of a long option stands for it.
            "--co*", "--o*", "-o", "/o", "/O", "/output", "/OUTPUT",
        ],
    ),
    ("tree", &["--output", "-o"]),
];

/// Interpreters that run a script string given to `-c`.
pub(crate) const SHELLS: &[&str] = &["bash", "dash", "fish", "ksh", "sh", "zsh"];

/// Directories whose contents are the system's own programs.
const SYSTEM_BIN_DIRS: &[&str] = &[
    "/bin/",
    "/opt/homebrew/bin/",
    "/opt/homebrew/sbin/",
    "/sbin/",
    "/usr/bin/",
    "/usr/local/bin/",
    "/usr/local/sbin/",
    "/usr/sbin/",
];

/// Characters a shell gives meaning to that plain argument passing does not.
///
/// `#` starts a comment at the beginning of a word and a newline ends the
/// command, so both change what runs and neither survives whitespace splitting.
/// Classifies a command from its argument vector.
///
/// The result is derived from argv alone. Nothing here consults a shell, a rc
/// file, or an alias, so the classification and the program that runs are the
/// same decision.
#[must_use]
pub fn classify(argv: &[String]) -> Classification {
    if argv.is_empty() {
        return Classification::new(CommandKind::Reversible, REASON_EMPTY_ARGV);
    }
    if let Some(classification) = consequential(argv) {
        return classification;
    }
    if split_string(argv).is_some() {
        // The string is split into a command of its own, so the program named
        // in front of it is not what runs.
        return Classification::new(CommandKind::Reversible, REASON_SPLIT_STRING);
    }
    match shell_operator(argv) {
        // The visible program is not the whole command line, so the read-only
        // allowlist does not apply to what the shell would do with it.
        Some(reason) => Classification::new(CommandKind::Reversible, reason),
        None => read_only_verdict(argv)
            .unwrap_or_else(|reason| Classification::new(CommandKind::Reversible, reason)),
    }
}

/// Returns the operator that makes a command line more than one program.
fn shell_operator(argv: &[String]) -> Option<&'static str> {
    for token in argv {
        if token.contains('|') {
            return Some(REASON_PIPE);
        }
        if token.contains(['<', '>']) {
            return Some(REASON_REDIRECT);
        }
        if token.contains(['$', '`']) {
            return Some(REASON_SUBSTITUTION);
        }
        if token.contains(['&', ';', '\n']) {
            return Some(REASON_SEPARATOR);
        }
    }
    None
}

/// Returns true when the classifier knows a command writes, destroys, or runs
/// something other than the program it names.
///
/// This answers a narrower question than [`classify`]: an unknown program and
/// a mere root argument are not counted, because the question is whether a
/// command does more than a rule written for its program would expect. `git
/// diff --output=file` writes a file, `git -c core.pager=... log` runs a
/// configured program, and `env -S '...'` runs a command line of its own.
#[must_use]
pub fn known_to_write(argv: &[String]) -> bool {
    if destructive(argv).is_some() || split_string(argv).is_some() {
        return true;
    }
    matches!(
        read_only_verdict(argv),
        Err(REASON_WRITING_FLAG
            | REASON_OUTPUT_OPERAND
            | REASON_GIT_OPTION
            | REASON_CREATES_BRANCH)
    )
}

/// Returns true when a command does more than a rule this build ships for its
/// program would expect: [`known_to_write`] for a whole command, which also
/// reads the programs `sed` and `awk` are given.
#[must_use]
pub fn does_more_than_read(command: &Command) -> bool {
    let words = command.shaped();
    let Some((program, arguments)) = words.split_first() else {
        return false;
    };
    match program_name(&program.text) {
        "sed" => text_tools::sed(arguments).is_none_or(|sed| sed.in_place),
        "awk" | "gawk" | "mawk" | "nawk" => !text_tools::awk_only_prints(arguments),
        _ => known_to_write(command.argv()),
    }
}

/// Returns true for a command that only reads, by its program and arguments.
/// Whether its output goes to a file is not looked at.
#[must_use]
pub fn only_reads(command: &Command) -> bool {
    let command = command.stripped();
    let program = command
        .argv()
        .first()
        .map_or("", |program| program_name(program));
    if TEXT_TOOLS.contains(&program) {
        return !does_more_than_read(&command);
    }
    classify(command.argv()).is_read_only()
}

/// Returns why only a person may approve a command, when that is so: what it
/// destroys, publishes or changes the machine with, whatever stands before it.
#[must_use]
pub fn consequence(command: &Command) -> Option<&'static str> {
    [command.argv(), command.behind_prefixes()]
        .into_iter()
        .map(classify)
        .find(|class| class.kind == CommandKind::Consequential)
        .map(|class| class.reason)
}

/// Returns the destructive classification, when one applies.
fn consequential(argv: &[String]) -> Option<Classification> {
    // A root argument is destructive wherever it appears: `rm -rf /` and
    // `find / -delete` both start there.
    if argv.iter().any(|argument| is_filesystem_root(argument)) {
        return Some(Classification::new(
            CommandKind::Consequential,
            REASON_FILESYSTEM_ROOT,
        ));
    }
    destructive(argv)
}

/// Returns the classification for a program that destroys data or publishes,
/// whatever its arguments name.
fn destructive(argv: &[String]) -> Option<Classification> {
    if let Some(script) = split_string(argv) {
        return script_verdict(script);
    }

    let effective = effective_argv(argv);
    let program = program_name(effective.first()?);
    let arguments = effective.get(1..).unwrap_or_default();

    if destroys(program) {
        return Some(Classification::new(
            CommandKind::Consequential,
            REASON_DESTRUCTIVE_PROGRAM,
        ));
    }

    if let Some((_, subcommands)) = PUBLISHERS.iter().find(|(name, _)| *name == program)
        && arguments
            .iter()
            .filter(|argument| !argument.starts_with('-'))
            .take(3)
            .any(|argument| subcommands.contains(&argument.as_str()))
    {
        return Some(Classification::new(
            CommandKind::Consequential,
            REASON_DESTRUCTIVE_SUBCOMMAND,
        ));
    }

    if program == "git" {
        return git_destructive(arguments);
    }

    if SHELLS.contains(&program) {
        return shell_script(arguments);
    }

    if let Some(shell) = windows_shell(program) {
        return match windows_script(shell, arguments) {
            WindowsScript::Text(script) => script_verdict(&script),
            WindowsScript::Encoded => Some(Classification::new(
                CommandKind::Consequential,
                REASON_ENCODED_SCRIPT,
            )),
            WindowsScript::Unread => None,
        };
    }

    None
}

/// Returns true when `date`'s arguments hold an operand that sets the clock.
///
/// The value of `-d`, `-r` or `-f` names a time or a file to read, so it is
/// passed over; any other argument that is not a flag, a `+format` or `/t` is
/// a new time.
fn date_sets_the_clock(arguments: &[String]) -> bool {
    const VALUE_FLAGS: &[&str] = &["-d", "--date", "-r", "--reference", "-f", "--file"];
    let mut index = 0_usize;
    while let Some(argument) = arguments.get(index) {
        if VALUE_FLAGS.contains(&argument.as_str()) {
            index = index.saturating_add(2);
            continue;
        }
        if !argument.starts_with(['+', '-']) && !argument.eq_ignore_ascii_case("/t") {
            return true;
        }
        index = index.saturating_add(1);
    }
    false
}

/// A Windows shell whose command string can be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WindowsShell {
    /// PowerShell 7, whose first positional argument is a script file.
    Pwsh,
    /// Windows PowerShell 5.1, whose positional arguments are a command.
    WindowsPowerShell,
    /// `cmd.exe`.
    Cmd,
}

/// Returns the Windows shell a program names, with or without a directory or
/// `.exe`, in any letter case.
pub(crate) fn windows_shell(program: &str) -> Option<WindowsShell> {
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
    let lower = name.to_ascii_lowercase();
    match lower.strip_suffix(".exe").unwrap_or(&lower) {
        "pwsh" => Some(WindowsShell::Pwsh),
        "powershell" => Some(WindowsShell::WindowsPowerShell),
        "cmd" => Some(WindowsShell::Cmd),
        _ => None,
    }
}

/// What a Windows shell was asked to run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WindowsScript {
    /// A command string, as the shell will interpret it.
    Text(String),
    /// A base64 command, which says nothing until decoded.
    Encoded,
    /// A script file, an interactive shell, or arguments this reader does not know.
    Unread,
}

/// PowerShell switches that take no value, as their full names.
const POWERSHELL_SWITCHES: &[&str] = &[
    "noprofile",
    "nologo",
    "noninteractive",
    "noexit",
    "sta",
    "mta",
    "interactive",
    "login",
    "noprofileloadtime",
];

/// PowerShell parameters that take the next argument as their value.
const POWERSHELL_VALUES: &[&str] = &[
    "executionpolicy",
    "ep",
    "ex",
    "windowstyle",
    "inputformat",
    "outputformat",
    "workingdirectory",
    "wd",
    "version",
    "configurationname",
    "custompipename",
    "settingsfile",
    "psconsolefile",
];

/// Reads the command a Windows shell was handed.
///
/// PowerShell accepts any unambiguous prefix of a parameter name, so `-c`,
/// `-Com` and `-Command` all name the command, and everything after it is the
/// command, joined with spaces as PowerShell joins it. `cmd.exe` runs what
/// follows `/c` or `/k`.
pub(crate) fn windows_script(shell: WindowsShell, args: &[String]) -> WindowsScript {
    let rest = |index: usize| args.get(index..).unwrap_or_default().join(" ");
    match shell {
        WindowsShell::Cmd => {
            for (index, argument) in args.iter().enumerate() {
                let lower = argument.to_ascii_lowercase();
                if lower == "/c" || lower == "/k" {
                    return WindowsScript::Text(rest(index.saturating_add(1)));
                }
                if !lower.starts_with('/') {
                    return WindowsScript::Unread;
                }
            }
            WindowsScript::Unread
        }
        WindowsShell::Pwsh | WindowsShell::WindowsPowerShell => {
            let mut index = 0_usize;
            while let Some(argument) = args.get(index) {
                let lower = argument.to_ascii_lowercase();
                let Some(name) = lower.strip_prefix('-').or_else(|| lower.strip_prefix('/')) else {
                    return if shell == WindowsShell::WindowsPowerShell {
                        WindowsScript::Text(rest(index))
                    } else {
                        WindowsScript::Unread
                    };
                };
                let names = |full: &str| !name.is_empty() && full.starts_with(name);
                if name == "ec" || (name.len() >= 2 && names("encodedcommand")) || name == "e" {
                    return WindowsScript::Encoded;
                }
                if names("command") {
                    return WindowsScript::Text(rest(index.saturating_add(1)));
                }
                if names("file") || name == "f" {
                    return WindowsScript::Unread;
                }
                if POWERSHELL_VALUES.contains(&name)
                    || POWERSHELL_VALUES
                        .iter()
                        .any(|full| full.len() > 2 && name.len() >= 3 && full.starts_with(name))
                {
                    index = index.saturating_add(2);
                    continue;
                }
                if POWERSHELL_SWITCHES
                    .iter()
                    .any(|full| name.len() >= 3 && full.starts_with(name))
                {
                    index = index.saturating_add(1);
                    continue;
                }
                return WindowsScript::Unread;
            }
            WindowsScript::Unread
        }
    }
}

/// Returns the read-only classification, or why the command is not read-only.
fn read_only_verdict(argv: &[String]) -> Result<Classification, &'static str> {
    let effective = effective_argv(argv);
    let program = program_name(effective.first().ok_or(REASON_DEFAULT)?);
    if program == "git" {
        return git_read_only(effective.get(1..).unwrap_or_default());
    }
    if !READ_ONLY_PROGRAMS.contains(&program) {
        return Err(REASON_DEFAULT);
    }
    let arguments = effective.get(1..).unwrap_or_default();
    if arguments
        .iter()
        .any(|argument| is_writing_flag(program, argument))
    {
        return Err(REASON_WRITING_FLAG);
    }
    // An operand that is not a flag names a file, and `-` alone names standard
    // input. A flag's value counts as an operand too, which errs towards asking.
    // `date 0101` and cmd.exe's `date 01-01-2026` set the clock; a `+format`,
    // a flag, or cmd.exe's `/t` only reads it.
    if program == "date" && date_sets_the_clock(arguments) {
        return Err(REASON_WRITING_FLAG);
    }
    if OUTPUT_OPERAND_PROGRAMS.contains(&program)
        && arguments
            .iter()
            .filter(|argument| *argument == "-" || !argument.starts_with('-'))
            .count()
            >= 2
    {
        return Err(REASON_OUTPUT_OPERAND);
    }
    Ok(Classification::new(
        CommandKind::ReadOnly,
        REASON_READ_ONLY_PROGRAM,
    ))
}

/// Returns the destructive git cases.
fn git_destructive(args: &[String]) -> Option<Classification> {
    let (subcommand, arguments) = git_subcommand(args)?;
    let hard_reset = subcommand == "reset" && arguments.iter().any(|argument| argument == "--hard");
    if GIT_DESTRUCTIVE.contains(&subcommand) || hard_reset {
        return Some(Classification::new(
            CommandKind::Consequential,
            REASON_DESTRUCTIVE_SUBCOMMAND,
        ));
    }
    None
}

/// Returns the read-only git cases.
fn git_read_only(args: &[String]) -> Result<Classification, &'static str> {
    if runs_configured_program(args) {
        return Err(REASON_GIT_OPTION);
    }
    let Some((subcommand, arguments)) = git_subcommand(args) else {
        return Err(REASON_DEFAULT);
    };
    if !GIT_READ_ONLY.contains(&subcommand) {
        return Err(REASON_DEFAULT);
    }
    if arguments.iter().any(|argument| {
        // git takes any beginning of a long option for it.
        argument.starts_with("--ext-")
            || argument.starts_with("--ou")
            || (subcommand == "ls-remote"
                && (argument.starts_with("--u") || argument.starts_with("--exe")))
    }) {
        return Err(REASON_WRITING_FLAG);
    }
    if subcommand == "branch" {
        return git_branch_verdict(arguments);
    }
    Ok(Classification::new(
        CommandKind::ReadOnly,
        REASON_READ_ONLY_GIT,
    ))
}

/// Returns true when a git global option can run a program of its own.
///
/// `-c` and `--config-env` set any configuration value, a pager or a hook
/// among them, and `--exec-path` chooses where git's own programs are found.
fn runs_configured_program(args: &[String]) -> bool {
    let mut index = 0_usize;
    while let Some(argument) = args.get(index) {
        if argument == "--" || !argument.starts_with('-') {
            return false;
        }
        if (argument.starts_with("-c") && !argument.starts_with("--"))
            || argument.starts_with("--config-env")
            || argument.starts_with("--exec-path")
        {
            return true;
        }
        let glued = argument.starts_with("--") && argument.contains('=');
        let step = if glued || !GIT_VALUE_OPTIONS.contains(&argument.as_str()) {
            1
        } else {
            2
        };
        index = index.saturating_add(step);
    }
    false
}

/// Returns the verdict for `git branch`, which lists unless told to write.
///
/// A name with no listing option creates a branch, and a short cluster such
/// as `-df` carries a writing flag as surely as `-d` alone.
fn git_branch_verdict(arguments: &[String]) -> Result<Classification, &'static str> {
    let short_cluster = |argument: &str, letters: &[char]| {
        argument.starts_with('-')
            && !argument.starts_with("--")
            && argument
                .chars()
                .skip(1)
                .any(|letter| letters.contains(&letter))
    };
    let writes = arguments.iter().any(|argument| {
        GIT_BRANCH_WRITES.contains(&argument.as_str())
            || GIT_BRANCH_WRITES
                .iter()
                .any(|flag| flag.starts_with("--") && argument.starts_with(&format!("{flag}=")))
            || short_cluster(argument, GIT_BRANCH_WRITE_LETTERS)
    });
    if writes {
        return Err(REASON_WRITING_FLAG);
    }
    let lists = arguments.iter().any(|argument| {
        GIT_BRANCH_LISTS
            .iter()
            .any(|flag| argument == flag || argument.starts_with(&format!("{flag}=")))
            || short_cluster(argument, GIT_BRANCH_LIST_LETTERS)
    });
    let names = arguments.iter().any(|argument| !argument.starts_with('-'));
    if names && !lists {
        return Err(REASON_CREATES_BRANCH);
    }
    Ok(Classification::new(
        CommandKind::ReadOnly,
        REASON_READ_ONLY_GIT,
    ))
}

/// A git command taken apart.
pub(crate) struct GitWords {
    /// The directories it is told to go to first, one after the other.
    pub(crate) enters: Vec<Word>,
    pub(crate) subcommand: String,
    /// What follows the subcommand.
    pub(crate) rest: Vec<Word>,
}

/// Takes the words after `git` apart, or returns `None` without a subcommand.
/// A git directory named by an option counts as one it goes to.
pub(crate) fn git_words(words: &[Word]) -> Option<GitWords> {
    let texts: Vec<String> = words.iter().map(|word| word.text.clone()).collect();
    let (subcommand, rest) = git_subcommand(&texts)?;
    let rest = words.get(words.len().saturating_sub(rest.len())..)?;
    let options = words.get(..words.len().saturating_sub(rest.len()))?;
    let mut enters = Vec::new();
    for (at, word) in options.iter().enumerate() {
        if word.text == "-C" || word.text == "--git-dir" {
            enters.push(options.get(at.saturating_add(1))?.clone());
        } else if let Some(path) = word.text.strip_prefix("--git-dir=") {
            enters.push(Word {
                text: path.to_owned(),
                shape: word.shape,
            });
        }
    }
    Some(GitWords {
        enters,
        subcommand: subcommand.to_owned(),
        rest: rest.to_vec(),
    })
}

/// Returns the git subcommand and the arguments after it.
fn git_subcommand(args: &[String]) -> Option<(&str, &[String])> {
    let mut index = 0_usize;
    while let Some(argument) = args.get(index) {
        if argument == "--" {
            index = index.saturating_add(1);
            break;
        }
        if argument.starts_with('-') {
            let glued = argument.starts_with("--") && argument.contains('=');
            let step = if glued || !GIT_VALUE_OPTIONS.contains(&argument.as_str()) {
                1
            } else {
                2
            };
            index = index.saturating_add(step);
            continue;
        }
        break;
    }
    let subcommand = args.get(index)?.as_str();
    Some((
        subcommand,
        args.get(index.saturating_add(1)..).unwrap_or_default(),
    ))
}

/// Returns the destructive classification for a shell script argument.
///
/// Reading the script to escalate is safe in one direction only: it can make a
/// command more restricted, never more trusted. The read-only path never looks
/// inside it.
fn shell_script(args: &[String]) -> Option<Classification> {
    script_verdict(script_argument(args)?)
}

/// Returns the destructive classification for a command line in one string.
fn script_verdict(script: &str) -> Option<Classification> {
    let mut tokens = script.split_whitespace();
    let first = tokens.next()?;
    let program = program_name(first);
    let destructive = destroys(program) || script.split_whitespace().any(is_filesystem_root);
    if destructive {
        return Some(Classification::new(
            CommandKind::Consequential,
            REASON_SHELL_SCRIPT,
        ));
    }
    None
}

/// Returns the string a shell was asked to interpret.
///
/// Only `-c` and its combined short forms take a string. Anything else, such as
/// a script path, is not a command line this module can read.
pub(crate) fn script_argument(args: &[String]) -> Option<&str> {
    let mut index = 0_usize;
    while let Some(argument) = args.get(index) {
        let inline =
            argument.starts_with('-') && !argument.starts_with("--") && argument.contains('c');
        if inline || argument == "-c" || argument == "--command" {
            return args.get(index.saturating_add(1)).map(String::as_str);
        }
        if !argument.starts_with('-') {
            return None;
        }
        index = index.saturating_add(1);
    }
    None
}

/// Returns the string `env -S` or `env --split-string` splits into a command.
///
/// The string is a command line in its own right, so whatever `env` appears to
/// run after it is not the whole of what runs.
fn split_string(argv: &[String]) -> Option<&str> {
    let mut args = argv;
    while let Some(program) = args.first() {
        let name = program_name(program);
        if !WRAPPERS.contains(&name) {
            return None;
        }
        let rest = args.get(1..).unwrap_or_default();
        if name == "env" {
            let mut index = 0_usize;
            while let Some(argument) = rest.get(index) {
                if argument == "--" || !argument.starts_with('-') {
                    break;
                }
                let next = || rest.get(index.saturating_add(1)).map_or("", String::as_str);
                if argument == "--split-string" {
                    return Some(next());
                }
                if let Some(value) = argument.strip_prefix("--split-string=") {
                    return Some(value);
                }
                if !argument.starts_with("--")
                    && let Some(offset) = argument.find('S')
                {
                    let value = &argument[offset.saturating_add(1)..];
                    return Some(if value.is_empty() { next() } else { value });
                }
                let step = if WRAPPER_VALUE_FLAGS.contains(&argument.as_str()) {
                    2
                } else {
                    1
                };
                index = index.saturating_add(step);
            }
        }
        let next = skip_wrapper(name, rest)?;
        if next.is_empty() || next.len() == args.len() {
            return None;
        }
        args = next;
    }
    None
}

/// Strips the wrapper programs that only forward to the real one.
fn effective_argv(argv: &[String]) -> &[String] {
    let mut args = argv;
    while let Some(program) = args.first() {
        if !WRAPPERS.contains(&program_name(program)) {
            return args;
        }
        let Some(rest) = skip_wrapper(program_name(program), args.get(1..).unwrap_or_default())
        else {
            return args;
        };
        // A wrapper with nothing left to run is the program: `env` alone prints
        // the environment while `env ls` lists.
        if rest.is_empty() || rest.len() == args.len() {
            return args;
        }
        args = rest;
    }
    args
}

/// Returns the arguments after a wrapper's own options.
fn skip_wrapper<'a>(program: &str, args: &'a [String]) -> Option<&'a [String]> {
    let mut index = 0_usize;
    while let Some(argument) = args.get(index) {
        if argument.starts_with('-') {
            let step = if WRAPPER_VALUE_FLAGS.contains(&argument.as_str()) {
                2
            } else {
                1
            };
            index = index.saturating_add(step);
            continue;
        }
        if program == "env" && is_assignment(argument) {
            index = index.saturating_add(1);
            continue;
        }
        break;
    }
    args.get(index..)
}

/// Returns true for an `env` style `NAME=value` argument.
pub(crate) fn is_assignment(argument: &str) -> bool {
    match argument.split_once('=') {
        Some((name, _)) => {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        }
        None => false,
    }
}

/// Returns true when a flag makes one program write.
fn is_writing_flag(program: &str, argument: &str) -> bool {
    let Some((_, flags)) = WRITING_FLAGS.iter().find(|(name, _)| *name == program) else {
        return false;
    };
    let hidden = WRITING_LETTERS
        .iter()
        .find(|(name, ..)| *name == program)
        .is_some_and(|(_, letters, valued)| holds_letter(argument, letters, valued));
    hidden
        || flags.iter().any(|flag| {
            if let Some(prefix) = flag.strip_suffix('*') {
                return argument.starts_with(prefix);
            }
            if argument == *flag {
                return true;
            }
            match argument.strip_prefix(flag) {
                // `--output=file` and its short form `-ofile` both carry a value
                // without a separating space, so an attached value still writes.
                Some(rest) => rest.starts_with('=') || is_short_attached(flag, rest),
                None => false,
            }
        })
}

/// Letters that make a program write or start another one when they stand in a
/// group of short options, and the letters whose value is the rest of the group:
/// `sort -uo a a` writes, `sort -t o` and `fd -tx` do not.
const WRITING_LETTERS: &[(&str, &str, &str)] = &[
    ("date", "s", "dfrI"),
    ("fd", "xX", "deEtSojc"),
    ("sort", "o", "kStT"),
    ("tree", "o", "HILPT"),
];

fn holds_letter(argument: &str, letters: &str, valued: &str) -> bool {
    argument
        .strip_prefix('-')
        .filter(|group| !group.starts_with('-'))
        .is_some_and(|group| {
            group
                .chars()
                .take_while(|letter| !valued.contains(*letter))
                .any(|letter| letters.contains(letter))
        })
}

/// Returns true when a short flag carries its value with no separating space.
fn is_short_attached(flag: &str, rest: &str) -> bool {
    let mut characters = flag.chars();
    matches!(characters.next(), Some('-'))
        && characters
            .next()
            .is_some_and(|_| characters.next().is_none())
        && !rest.is_empty()
}

/// Returns true when a program name belongs to a dotted family.
fn in_family(program: &str, family: &str) -> bool {
    program == family
        || program
            .strip_prefix(family)
            .is_some_and(|rest| rest.starts_with('.'))
}

/// Returns true when an argument names the root of a filesystem.
///
/// `rm -rf /` erases the machine, and the same argument reaches any program, so
/// the check does not care which one it is.
fn is_filesystem_root(argument: &str) -> bool {
    if argument.is_empty() {
        return false;
    }
    let trimmed = argument.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return true;
    }
    let bytes = trimmed.as_bytes();
    bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// Returns the program name an argv element names.
///
/// A path is reduced to its base name only inside a system binary directory.
/// `./ls` and `/tmp/ls` stay as written, so a file in the workspace cannot
/// borrow the name of an allowlisted program.
pub(crate) fn program_name(argument: &str) -> &str {
    for prefix in SYSTEM_BIN_DIRS {
        if let Some(base) = argument.strip_prefix(prefix) {
            return base;
        }
    }
    argument
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|part| (*part).to_owned()).collect()
    }

    fn kind(parts: &[&str]) -> CommandKind {
        classify(&argv(parts)).kind
    }

    #[test]
    fn an_allowlisted_command_with_no_operator_is_read_only() {
        for parts in [
            vec!["ls", "-la"],
            vec!["cat", "Cargo.toml"],
            vec!["grep", "-rn", "pattern", "src"],
            vec!["git", "status"],
            vec!["git", "log", "--oneline"],
            vec!["git", "diff", "HEAD"],
            vec!["git", "show", "HEAD"],
            vec!["git", "branch"],
            vec!["wc", "-l", "README.md"],
            vec!["jq", ".name", "package.json"],
            vec!["/bin/ls", "-l"],
            vec!["/usr/bin/git", "status"],
        ] {
            let classification = classify(&argv(&parts));
            assert_eq!(
                classification.kind,
                CommandKind::ReadOnly,
                "{parts:?}: {}",
                classification.reason
            );
        }
    }

    #[test]
    fn an_allowlisted_command_with_a_pipe_or_redirect_is_not_read_only() {
        for (parts, reason) in [
            (vec!["ls", "|", "wc"], REASON_PIPE),
            (vec!["grep", "x", "f.txt", "|", "sort"], REASON_PIPE),
            (vec!["ls", ">", "out.txt"], REASON_REDIRECT),
            (vec!["ls>out.txt"], REASON_REDIRECT),
            (vec!["cat", "file", ">>", "log"], REASON_REDIRECT),
            (vec!["cat", "<", "file"], REASON_REDIRECT),
            (vec!["echo", "$HOME"], REASON_SUBSTITUTION),
            (vec!["echo", "`whoami`"], REASON_SUBSTITUTION),
            (vec!["ls", "&&", "ls"], REASON_SEPARATOR),
            (vec!["ls", ";", "ls"], REASON_SEPARATOR),
            (vec!["ls", "&"], REASON_SEPARATOR),
        ] {
            let classification = classify(&argv(&parts));
            assert_eq!(classification.kind, CommandKind::Reversible, "{parts:?}");
            assert_eq!(classification.reason, reason, "{parts:?}");
        }
    }

    #[test]
    fn a_shell_route_to_an_allowlisted_program_is_never_read_only() {
        assert_eq!(kind(&["sh", "-c", "ls"]), CommandKind::Reversible);
        assert_eq!(kind(&["bash", "-c", "cat x"]), CommandKind::Reversible);
        // A string route is classified from the argv that runs it, so the
        // operator inside the script keeps it out of the read-only class.
        for script in ["ls > out.txt", "ls | wc -l", "git status"] {
            assert_eq!(
                classify(&argv(&["/bin/sh", "-c", script])).kind,
                CommandKind::Reversible,
                "{script}"
            );
        }
    }

    #[test]
    fn destructive_programs_are_consequential() {
        for parts in [
            vec!["rm", "-rf", "src"],
            vec!["rm", "-rf", "/"],
            vec!["mv", "a", "b"],
            vec!["dd", "if=/dev/zero", "of=/dev/disk0"],
            vec!["mkfs.ext4", "/dev/disk1"],
            vec!["shutdown", "-h", "now"],
            vec!["reboot"],
            vec!["kill", "-9", "1234"],
            vec!["chmod", "777", "script.sh"],
            vec!["chown", "root", "file"],
            vec!["sudo", "ls"],
            vec!["systemctl", "stop", "nginx"],
            // PowerShell and cmd.exe names, in any letter case.
            vec!["Remove-Item", "-Recurse", "-Force", "build"],
            vec!["remove-item", "build"],
            vec!["del", "/s", "/q", "build"],
            vec!["erase", "notes.txt"],
            vec!["rd", "/s", "build"],
            vec!["Move-Item", "a", "b"],
            vec!["move", "a", "b"],
            vec!["Clear-Content", "notes.txt"],
            vec!["Stop-Process", "-Id", "1234"],
            vec!["Format-Volume", "-DriveLetter", "D"],
        ] {
            let classification = classify(&argv(&parts));
            assert_eq!(
                classification.kind,
                CommandKind::Consequential,
                "{parts:?}: {}",
                classification.reason
            );
        }
    }

    #[test]
    fn destructive_git_and_publish_subcommands_are_consequential() {
        for parts in [
            vec!["git", "push", "origin", "main"],
            vec!["git", "push"],
            vec!["git", "reset", "--hard", "HEAD~1"],
            vec!["git", "clean", "-fd"],
            vec!["git", "-C", "/repo", "push"],
            vec!["npm", "publish"],
            vec!["npm", "publish", "--access", "public"],
            vec!["npm", "--silent", "publish"],
            vec!["yarn", "npm", "publish"],
            vec!["pnpm", "publish"],
            vec!["bun", "publish"],
            vec!["cargo", "publish"],
            vec!["gem", "push", "gem.gem"],
        ] {
            let classification = classify(&argv(&parts));
            assert_eq!(
                classification.kind,
                CommandKind::Consequential,
                "{parts:?}: {}",
                classification.reason
            );
        }
    }

    #[test]
    fn a_bare_root_argument_is_consequential_whatever_the_program_is() {
        for parts in [vec!["echo", "/"], vec!["ls", "/"], vec!["du", "//"]] {
            let classification = classify(&argv(&parts));
            assert_eq!(classification.kind, CommandKind::Consequential, "{parts:?}");
            assert_eq!(classification.reason, REASON_FILESYSTEM_ROOT);
        }
        // A path that merely starts at the root is not the root.
        assert_eq!(kind(&["cat", "/etc/hosts"]), CommandKind::ReadOnly);
        assert_eq!(kind(&["ls", "./"]), CommandKind::ReadOnly);
    }

    #[test]
    fn a_shell_script_naming_a_destructive_program_is_consequential() {
        for parts in [
            vec!["sh", "-c", "rm -rf /"],
            vec!["bash", "-c", "sudo rm -rf build"],
            vec!["bash", "-lc", "dd if=/dev/zero of=/dev/disk0"],
            vec!["zsh", "-c", "echo /"],
        ] {
            let classification = classify(&argv(&parts));
            assert_eq!(
                classification.kind,
                CommandKind::Consequential,
                "{parts:?}: {}",
                classification.reason
            );
        }
        assert_eq!(kind(&["sh", "-c", "ls src"]), CommandKind::Reversible);
        // A script path is a file whose contents are not read here, and the
        // argument after `--` is not a command string either.
        assert_eq!(kind(&["bash", "deploy.sh"]), CommandKind::Reversible);
        assert_eq!(
            kind(&["bash", "--", "rm", "-rf", "src"]),
            CommandKind::Reversible
        );
    }

    #[test]
    fn wrappers_do_not_hide_the_program() {
        assert_eq!(
            kind(&["env", "rm", "-rf", "src"]),
            CommandKind::Consequential
        );
        assert_eq!(
            kind(&["nice", "-n", "5", "rm", "src"]),
            CommandKind::Consequential
        );
        assert_eq!(kind(&["nohup", "git", "push"]), CommandKind::Consequential);
        assert_eq!(kind(&["env", "FOO=1", "ls"]), CommandKind::ReadOnly);
        assert_eq!(kind(&["env", "-i", "ls", "-l"]), CommandKind::ReadOnly);
        assert_eq!(kind(&["/usr/bin/env", "true"]), CommandKind::ReadOnly);
    }

    #[test]
    fn a_writing_flag_removes_the_read_only_classification() {
        for parts in [
            vec!["find", ".", "-delete"],
            vec!["find", ".", "-exec", "rm", "{}", "+"],
            vec!["find", ".", "-fprint0", "out"],
            vec!["sort", "-o", "out", "in"],
            vec!["sort", "--output=out", "in"],
            vec!["sort", "-oout", "in"],
            vec!["date", "-s", "2026-01-01"],
            vec!["date", "--set=2026-01-01"],
            vec!["date", "-s2026-01-01"],
            vec!["git", "branch", "-D", "feature"],
            vec!["git", "branch", "--delete", "feature"],
        ] {
            let classification = classify(&argv(&parts));
            assert_ne!(classification.kind, CommandKind::ReadOnly, "{parts:?}");
            assert_eq!(classification.reason, REASON_WRITING_FLAG, "{parts:?}");
        }
        assert_eq!(kind(&["find", ".", "-name", "*.rs"]), CommandKind::ReadOnly);
        assert_eq!(kind(&["git", "branch", "--list"]), CommandKind::ReadOnly);
        // A file argument that merely starts with the same letters is not a flag.
        assert_eq!(kind(&["cat", "-output.txt"]), CommandKind::ReadOnly);
    }

    #[test]
    fn a_second_operand_that_names_an_output_file_is_a_write() {
        for parts in [
            vec!["uniq", "in.txt", "out.txt"],
            vec!["uniq", "-c", "in.txt", "out.txt"],
            vec!["uniq", "-", "out.txt"],
            vec!["xxd", "-r", "dump.hex", "binary"],
            vec!["xxd", "in.bin", "out.hex"],
        ] {
            let classification = classify(&argv(&parts));
            assert_ne!(classification.kind, CommandKind::ReadOnly, "{parts:?}");
            assert_eq!(classification.reason, REASON_OUTPUT_OPERAND, "{parts:?}");
            assert!(known_to_write(&argv(&parts)), "{parts:?}");
        }
        assert_eq!(kind(&["uniq", "-c", "in.txt"]), CommandKind::ReadOnly);
        assert_eq!(kind(&["uniq"]), CommandKind::ReadOnly);
        assert_eq!(kind(&["xxd", "in.bin"]), CommandKind::ReadOnly);
    }

    #[test]
    fn a_destructive_command_handed_to_a_windows_shell_is_seen() {
        for parts in [
            vec![
                "powershell",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Remove-Item -Recurse build",
            ],
            vec!["pwsh", "-c", "remove-item", "build"],
            vec!["pwsh.exe", "-nop", "-Com", "Remove-Item build"],
            vec![
                "powershell.exe",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                "Stop-Process -Name node",
            ],
            // Windows PowerShell reads positional arguments as the command.
            vec![
                r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
                "rm",
                "-r",
                "build",
            ],
            vec!["cmd", "/c", "rd /s /q build"],
            vec![r"C:\Windows\System32\cmd.exe", "/S", "/C", "del", "out.txt"],
        ] {
            let classification = classify(&argv(&parts));
            assert_eq!(
                classification.kind,
                CommandKind::Consequential,
                "{parts:?}: {}",
                classification.reason
            );
        }
        // An encoded command cannot be read, so it is never treated as harmless.
        for flag in ["-EncodedCommand", "-ec", "-e", "-Enc"] {
            let classification = classify(&argv(&["pwsh", flag, "ZQBjAGgAbwA="]));
            assert_eq!(classification.kind, CommandKind::Consequential, "{flag}");
            assert_eq!(classification.reason, REASON_ENCODED_SCRIPT, "{flag}");
        }
        for parts in [
            vec!["pwsh", "-NoProfile", "-Command", "Get-ChildItem"],
            vec!["cmd", "/c", "dir"],
            // PowerShell 7 reads a positional argument as a script file.
            vec!["pwsh", "Remove-Item.ps1"],
            vec!["powershell", "-File", "clean.ps1"],
        ] {
            assert_ne!(kind(&parts), CommandKind::Consequential, "{parts:?}");
        }
    }

    #[test]
    fn windows_shell_scripts_are_read_like_their_shell_reads_them() {
        let read = |shell, parts: &[&str]| windows_script(shell, &argv(parts));
        assert_eq!(
            read(WindowsShell::Pwsh, &["-NonInteractive", "-c", "a", "b"]),
            WindowsScript::Text("a b".to_owned())
        );
        assert_eq!(
            read(WindowsShell::Pwsh, &["-wd", "C:\\x", "-Command", "ls"]),
            WindowsScript::Text("ls".to_owned())
        );
        assert_eq!(
            read(WindowsShell::Pwsh, &["-w", "x"]),
            WindowsScript::Unread
        );
        assert_eq!(read(WindowsShell::Pwsh, &[]), WindowsScript::Unread);
        assert_eq!(
            read(WindowsShell::Cmd, &["/d", "/k", "echo", "hi"]),
            WindowsScript::Text("echo hi".to_owned())
        );
        assert_eq!(
            read(WindowsShell::Cmd, &["script.bat"]),
            WindowsScript::Unread
        );
        assert_eq!(windows_shell("PWSH.EXE"), Some(WindowsShell::Pwsh));
        assert_eq!(windows_shell("/usr/bin/pwsh"), Some(WindowsShell::Pwsh));
        assert_eq!(windows_shell("cmdx"), None);
    }

    #[test]
    fn cmd_sort_output_and_a_date_operand_are_writes() {
        for parts in [
            vec!["sort", "/O", "out.txt", "in.txt"],
            vec!["sort", "/output", "out.txt", "in.txt"],
            vec!["date", "01-01-2026"],
            vec!["date", "0101120026"],
        ] {
            assert!(known_to_write(&argv(&parts)), "{parts:?}");
        }
        for parts in [
            vec!["date"],
            vec!["date", "+%Y-%m-%d"],
            vec!["date", "-u"],
            vec!["date", "/t"],
            vec!["date", "/T"],
            vec!["date", "-d", "next week", "+%F"],
            vec!["date", "-r", "Cargo.toml"],
            vec!["date", "--date=2026-01-01"],
            vec!["sort", "in.txt"],
        ] {
            assert_eq!(kind(&parts), CommandKind::ReadOnly, "{parts:?}");
        }
    }

    #[test]
    fn the_readers_a_default_rule_may_allow_leave_out_wrappers() {
        let readers: Vec<&str> = default_allowed_readers().collect();
        for program in ["echo", "ls", "cat", "pwd", "which", "uname", "true"] {
            assert!(readers.contains(&program), "{program}");
        }
        for wrapper in WRAPPERS {
            assert!(!readers.contains(wrapper), "{wrapper}");
        }
        assert!(git_read_only_subcommands().contains(&"rev-parse"));
        assert!(!git_read_only_subcommands().contains(&"push"));
    }

    #[test]
    fn a_string_split_by_env_is_run_like_a_shell_script() {
        for parts in [
            vec!["env", "-S", "rm -rf build"],
            vec!["env", "--split-string=rm -rf build"],
            vec!["env", "-iS", "rm -rf build"],
            vec!["/usr/bin/env", "-S", "sudo ls"],
        ] {
            let classification = classify(&argv(&parts));
            assert_eq!(
                classification.kind,
                CommandKind::Consequential,
                "{parts:?}: {}",
                classification.reason
            );
        }
        for parts in [
            vec!["env", "-S", "ls -la"],
            vec!["env", "--split-string", "cat x"],
            vec!["nice", "env", "-S", "ls"],
        ] {
            let classification = classify(&argv(&parts));
            assert_eq!(classification.kind, CommandKind::Reversible, "{parts:?}");
            assert_eq!(classification.reason, REASON_SPLIT_STRING, "{parts:?}");
        }
    }

    #[test]
    fn a_git_option_that_runs_a_configured_program_is_not_read_only() {
        for parts in [
            vec!["git", "-c", "core.pager=sh", "log"],
            vec!["git", "-C", "/repo", "-c", "core.pager=sh", "log"],
            vec!["git", "--config-env=core.pager=PAGER", "status"],
            vec!["git", "--exec-path=/tmp/bin", "status"],
            vec!["git", "--exec-path", "status"],
        ] {
            let classification = classify(&argv(&parts));
            assert_eq!(classification.kind, CommandKind::Reversible, "{parts:?}");
            assert_eq!(classification.reason, REASON_GIT_OPTION, "{parts:?}");
        }
        assert_eq!(
            kind(&["git", "-C", "/repo", "status"]),
            CommandKind::ReadOnly
        );
    }

    #[test]
    fn a_git_diff_that_writes_a_file_or_runs_a_program_is_not_read_only() {
        for parts in [
            vec!["git", "diff", "--output=out.patch"],
            vec!["git", "diff", "--output", "out.patch"],
            vec!["git", "log", "-p", "--output=out.patch"],
            vec!["git", "show", "--output=out.patch", "HEAD"],
            vec!["git", "diff", "--ext-diff"],
        ] {
            let classification = classify(&argv(&parts));
            assert_eq!(classification.kind, CommandKind::Reversible, "{parts:?}");
            assert_eq!(classification.reason, REASON_WRITING_FLAG, "{parts:?}");
        }
        assert_eq!(kind(&["git", "diff", "--stat"]), CommandKind::ReadOnly);
    }

    #[test]
    fn git_branch_with_a_name_creates_a_branch() {
        for parts in [
            vec!["git", "branch", "feature"],
            vec!["git", "branch", "feature", "main"],
            vec!["git", "branch", "-df", "feature"],
            vec!["git", "branch", "--set-upstream-to=origin/main"],
        ] {
            assert_ne!(kind(&parts), CommandKind::ReadOnly, "{parts:?}");
        }
        assert_eq!(
            classify(&argv(&["git", "branch", "feature"])).reason,
            REASON_CREATES_BRANCH
        );
        for parts in [
            vec!["git", "branch"],
            vec!["git", "branch", "--list", "feat*"],
            vec!["git", "branch", "-a"],
            vec!["git", "branch", "-av"],
            vec!["git", "branch", "--contains", "abc123"],
            vec!["git", "branch", "--merged=main"],
        ] {
            assert_eq!(kind(&parts), CommandKind::ReadOnly, "{parts:?}");
        }
    }

    #[test]
    fn a_command_known_to_write_is_told_apart_from_an_unknown_one() {
        for parts in [
            vec!["git", "diff", "--output=x"],
            vec!["git", "-c", "core.pager=sh", "log"],
            vec!["git", "branch", "feature"],
            vec!["env", "-S", "ls"],
            vec!["rm", "-rf", "build"],
            vec!["git", "push"],
            vec!["sort", "-o", "out", "in"],
        ] {
            assert!(known_to_write(&argv(&parts)), "{parts:?}");
        }
        for parts in [
            vec!["ls", "/"],
            vec!["cargo", "test"],
            vec!["git", "status"],
            vec!["npm", "run", "build"],
        ] {
            assert!(!known_to_write(&argv(&parts)), "{parts:?}");
        }
    }

    #[test]
    fn a_mutating_git_subcommand_is_reversible() {
        for parts in [
            vec!["git", "commit", "-m", "x"],
            vec!["git", "add", "."],
            vec!["git", "checkout", "main"],
            vec!["git", "reset", "HEAD~1"],
            vec!["git", "pull"],
            vec!["git", "fetch"],
            vec!["git", "unknown-subcommand"],
        ] {
            let classification = classify(&argv(&parts));
            assert_eq!(classification.kind, CommandKind::Reversible, "{parts:?}");
        }
    }

    #[test]
    fn a_path_outside_the_system_directories_keeps_its_name() {
        assert_eq!(kind(&["./ls"]), CommandKind::Reversible);
        assert_eq!(kind(&["/tmp/ls"]), CommandKind::Reversible);
        assert_eq!(kind(&["scripts/ls"]), CommandKind::Reversible);
        assert_eq!(kind(&["/bin/../ls"]), CommandKind::Reversible);
    }

    #[test]
    fn an_unknown_program_is_reversible() {
        for parts in [
            vec!["python3", "-c", "print(1)"],
            vec!["npm", "test"],
            vec!["cargo", "test"],
            vec!["make", "build"],
            vec!["xargs", "rm"],
            vec!["sed", "-n", "1p", "f"],
            vec!["tee", "out"],
        ] {
            let classification = classify(&argv(&parts));
            assert_eq!(classification.kind, CommandKind::Reversible, "{parts:?}");
            assert_eq!(classification.reason, REASON_DEFAULT, "{parts:?}");
        }
        let empty = classify(&[]);
        assert_eq!(empty.kind, CommandKind::Reversible);
        assert_eq!(empty.reason, REASON_EMPTY_ARGV);
    }

    #[test]
    fn command_kinds_render_their_wire_names() {
        assert_eq!(CommandKind::ReadOnly.as_str(), "read_only");
        assert_eq!(CommandKind::Reversible.as_str(), "reversible");
        assert_eq!(CommandKind::Consequential.as_str(), "consequential");
        assert_eq!(CommandKind::Consequential.to_string(), "consequential");
        assert!(CommandKind::ReadOnly.is_read_only());
        assert!(!CommandKind::Reversible.is_read_only());
    }
}

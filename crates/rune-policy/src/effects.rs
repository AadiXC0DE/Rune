//! What a command does to files, read from its own words.
//!
//! A command that removes, moves or overwrites files can be taken back when
//! something still holds them, so the question is which files. This module
//! answers it for the few programs whose arguments say it completely. An option
//! it does not know, a word the shell replaces (a variable, a substitution, a
//! brace), or a program it has not read about gives no answer, and no answer
//! means the command is judged as any other.
//!
//! Nothing here looks at the disk. Whoever asks checks each path.

use crate::command::{CommandKind, classify, consequence, is_assignment, program_name};
use crate::command_line::{self, Command, Word};
use crate::contained;
use crate::text_tools;

/// How the shell that will run a line reads it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Dialect {
    /// `sh` and shells that read the same line the same way, such as `bash`.
    Posix,
    /// Windows PowerShell or PowerShell 7.
    PowerShell,
    /// `cmd.exe`.
    Cmd,
}

impl Dialect {
    /// Returns the dialect of a shell by its program name, or `None` for a
    /// shell that gives plain words another meaning, as `fish` does with
    /// parentheses.
    #[must_use]
    pub fn of(program: &str) -> Option<Self> {
        let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
        let lower = name.to_ascii_lowercase();
        match lower.strip_suffix(".exe").unwrap_or(&lower) {
            "sh" | "bash" | "dash" | "ash" | "ksh" => Some(Self::Posix),
            "pwsh" | "powershell" => Some(Self::PowerShell),
            "cmd" => Some(Self::Cmd),
            _ => None,
        }
    }
}

/// Whether PowerShell and `cmd.exe` take `line` apart as this crate does.
///
/// It reads a line as a POSIX shell. There a backslash hides the quote after
/// it, and here it is part of a path: `dir "C:\a\"; del b` is one command to the
/// one and two to the other. So only a line without anything the two read
/// differently is one a rule may allow.
pub(crate) fn reads_alike(line: &str, dialect: Dialect) -> bool {
    let mut characters = line.chars().peekable();
    while let Some(character) = characters.next() {
        let alike = match character {
            '\\' => match characters.peek() {
                // A pair, as before the name of a server.
                Some('\\') => characters.next().is_some(),
                Some(next) => next.is_alphanumeric() || matches!(next, '.' | '_' | '-' | '~'),
                None => true,
            },
            // No quote to `cmd.exe`, which then ends the command at an `&`.
            '\'' => dialect == Dialect::PowerShell,
            '"' | ' ' | '\t' | '\n' | '\r' => true,
            '_' | '.' | '-' | '/' | ':' | ',' | '=' | '+' | '~' | '*' | '?' | '|' | '&' | ';'
            | '<' | '>' | '!' => true,
            other => other.is_alphanumeric(),
        };
        if !alike {
            return false;
        }
    }
    true
}

/// A path a command names.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Operand {
    /// The path as the program receives it.
    pub path: String,
    /// True when it is a pattern (`*` or `?`) the shell turns into the names it
    /// matches. A match that starts with a dash would be read as an option.
    pub pattern: bool,
}

/// One thing a command does.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Effect {
    /// Removes each path, with what is below it.
    Remove(Vec<Operand>),
    /// Removes each path that is an empty directory.
    RemoveEmpty(Vec<Operand>),
    /// Moves the first paths to the last one, or into it.
    Move(Vec<Operand>, Operand),
    /// Copies the first paths to the last one, or into it.
    Copy(Vec<Operand>, Operand),
    /// Creates each file or writes over it.
    Write(Vec<Operand>),
    /// Creates each path where there is none, and changes nothing otherwise.
    Create(Vec<Operand>),
    /// Lets each file be run as a program.
    MakeExecutable(Vec<Operand>),
    /// Ends each process.
    End(Vec<u32>),
    /// Makes this directory the one later commands start in.
    Enter(Operand),
}

/// One command of a line, with what is known of it.
#[derive(Clone, Debug)]
pub struct Step {
    /// The command as written.
    pub raw: String,
    /// The same without redirections, for a rule to be matched against; `None`
    /// when the command was not read to its end.
    pub bare: Option<String>,
    /// What the program does, when its words say it completely.
    pub program: Option<Effect>,
    /// The files its redirections write; `None` when one cannot be named.
    pub redirected: Option<Vec<Operand>>,
    /// Why only a person may approve it, when nothing can take it back.
    pub consequence: Option<&'static str>,
    /// Whether it only adds to what the project holds, so that a sandbox that
    /// holds the command is enough for it to run.
    pub ordinary: bool,
    /// Whether it changes the directory later commands start in, by a name
    /// `program` gives or by one that is not known.
    pub changes_directory: bool,
}

/// Shell builtins that change how later commands of the line are read. After
/// one of them, `rm a.txt` may not be the `rm` this module knows.
const REDEFINING: &[&str] = &[
    ".", "alias", "bind", "builtin", "chdir", "declare", "enable", "eval", "exec", "export",
    "function", "hash", "local", "popd", "pushd", "read", "readonly", "select", "set", "shopt",
    "source", "trap", "typeset", "unalias", "unset",
];

/// Reads what each command of a line does, or returns `None` when the line as
/// a whole cannot be followed.
#[must_use]
pub fn of(line: &str, dialect: Dialect) -> Option<Vec<Step>> {
    if dialect != Dialect::Posix {
        return windows_step(line, dialect).map(|step| vec![step]);
    }
    // The splitter takes a carriage return for a space, a shell for part of a name.
    if line.contains(['\r', '\0']) {
        return None;
    }
    let commands = command_line::split(line);
    if commands.is_empty() || commands.iter().any(redefines) {
        return None;
    }
    Some(commands.iter().map(step).collect())
}

/// Whether a command changes what the words of later ones mean.
fn redefines(command: &Command) -> bool {
    let argv = command.argv();
    argv.first().is_some_and(|first| {
        let first = first.strip_prefix('\\').unwrap_or(first);
        REDEFINING.contains(&first)
    }) || (!argv.is_empty() && argv.iter().all(|word| is_assignment(word)))
        // `rm() {` opens a function of that name.
        || command.opens_group
}

fn step(command: &Command) -> Step {
    let read = !command.unread;
    let plain = command.stripped();
    let words = plain.shaped();
    let redirected = command
        .writes
        .iter()
        .map(operand)
        .collect::<Option<Vec<_>>>()
        // A pattern names the file to write only when it matches exactly one.
        .filter(|files| read && files.iter().all(|file| !file.pattern));
    Step {
        raw: command.raw.clone(),
        bare: read.then(|| command.bare.clone()),
        program: read.then(|| posix_effect(&words)).flatten(),
        redirected,
        consequence: consequence(command),
        ordinary: read && contained::is_ordinary(&words),
        changes_directory: command
            .behind_prefixes()
            .first()
            .is_some_and(|program| program == "cd"),
    }
}

/// A word as a path, unless the shell would put something else in its place.
fn operand(word: &Word) -> Option<Operand> {
    let shape = word.shape;
    // Which characters of a partly quoted pattern were quoted is not kept.
    if shape.expands || (shape.pattern && shape.quoted) || word.text.is_empty() {
        return None;
    }
    // A character class depends on the locale, and `.*` also names `..`.
    let unclear = word.text.contains('[')
        || word
            .text
            .split('/')
            .any(|part| part.starts_with('.') && part.contains(['*', '?']));
    if shape.pattern && unclear {
        return None;
    }
    Some(Operand {
        path: word.text.clone(),
        pattern: shape.pattern,
    })
}

/// Splits arguments into operands, accepting only the options named: letters
/// that may stand together after one dash, and whole long options.
///
/// Options are looked for among the operands too. One tool takes `a.txt -f` as
/// two names and another as a name and an option; counting it as an option adds
/// nothing the command could not already do here.
fn operands(arguments: &[Word], letters: &str, long: &[&str]) -> Option<Vec<Operand>> {
    let mut paths = Vec::new();
    let mut options = true;
    for word in arguments {
        let text = word.text.as_str();
        if options && text == "--" {
            options = false;
        } else if options && text.starts_with("--") {
            if word.shape.expands || !long.contains(&text) {
                return None;
            }
        } else if options && text.len() > 1 && text.starts_with('-') {
            let known = text.chars().skip(1).all(|letter| letters.contains(letter));
            if word.shape.expands || word.shape.pattern || !known {
                return None;
            }
        } else {
            paths.push(operand(word)?);
        }
    }
    (!paths.is_empty()).then_some(paths)
}

/// What a POSIX program does with these words, the program first.
fn posix_effect(words: &[Word]) -> Option<Effect> {
    let (program, arguments) = words.split_first()?;
    if program.shape != command_line::Shape::default() {
        return None;
    }
    let split_last = |mut paths: Vec<Operand>| {
        let last = paths.pop()?;
        (!paths.is_empty() && !last.pattern).then_some((paths, last))
    };
    match program_name(&program.text) {
        "rm" => operands(
            arguments,
            "rRfvd",
            &["--recursive", "--force", "--verbose", "--dir"],
        )
        .map(Effect::Remove),
        "unlink" => operands(arguments, "", &[])
            .filter(|paths| paths.len() == 1)
            .map(Effect::Remove),
        "rmdir" => operands(arguments, "pv", &["--parents", "--verbose"]).map(Effect::RemoveEmpty),
        "mv" => {
            let paths = operands(arguments, "fnv", &["--force", "--no-clobber", "--verbose"])?;
            split_last(paths).map(|(from, to)| Effect::Move(from, to))
        }
        "cp" => {
            let paths = operands(
                arguments,
                "rRafpnv",
                &[
                    "--recursive",
                    "--archive",
                    "--force",
                    "--no-clobber",
                    "--preserve",
                    "--verbose",
                ],
            )?;
            split_last(paths).map(|(from, to)| Effect::Copy(from, to))
        }
        "touch" => unmatched(operands(arguments, "acm", &["--no-create"])?).map(Effect::Create),
        "mkdir" => {
            unmatched(operands(arguments, "pv", &["--parents", "--verbose"])?).map(Effect::Create)
        }
        "tee" => unmatched(operands(arguments, "a", &["--append"])?).map(Effect::Write),
        "truncate" => {
            let (size, files) = arguments.split_first()?;
            let files = match size.text.as_str() {
                "-s" | "--size" if files.first()?.text == "0" => files.get(1..)?,
                "-s0" | "--size=0" => files,
                _ => return None,
            };
            operands(files, "", &[]).map(Effect::Write)
        }
        "sed" => {
            let sed = text_tools::sed(arguments).filter(|sed| sed.in_place)?;
            let files = sed.files.iter().map(operand).collect::<Option<Vec<_>>>()?;
            (!files.is_empty()).then_some(Effect::Write(files))
        }
        "chmod" => {
            let (mode, files) = arguments.split_first()?;
            let who = mode.text.strip_suffix("+x")?;
            if mode.shape.expands || !who.chars().all(|letter| "ugoa".contains(letter)) {
                return None;
            }
            operands(files, "", &[]).map(Effect::MakeExecutable)
        }
        "kill" => killed(arguments).map(Effect::End),
        "cd" => {
            let paths = operands(arguments, "", &[])?;
            let [path] = paths.as_slice() else {
                return None;
            };
            // `cd -` goes back to a directory this line does not name.
            (path.path != "-" && !path.pattern).then(|| Effect::Enter(path.clone()))
        }
        _ => None,
    }
}

/// The paths, unless one is a pattern: a program that creates what it is given
/// creates a file of that name when nothing matches.
fn unmatched(paths: Vec<Operand>) -> Option<Vec<Operand>> {
    paths.iter().all(|path| !path.pattern).then_some(paths)
}

/// The processes `kill` ends, when each is named by its number.
fn killed(arguments: &[Word]) -> Option<Vec<u32>> {
    if arguments
        .iter()
        .any(|word| word.shape.expands || word.shape.pattern)
    {
        return None;
    }
    let mut texts = arguments.iter().map(|word| word.text.as_str()).peekable();
    match texts.peek().copied()? {
        "-s" | "-n" => {
            texts.next();
            texts.next()?;
        }
        "--" => {}
        signal if signal.starts_with('-') => {
            // `-9`, `-TERM`. `-l` only lists them and names no process.
            let named = signal
                .chars()
                .skip(1)
                .all(|letter| letter.is_ascii_uppercase() || letter.is_ascii_digit());
            if !named || signal.len() < 2 {
                return None;
            }
            texts.next();
        }
        _ => {}
    }
    if texts.peek() == Some(&"--") {
        texts.next();
    }
    let ids = texts
        // A leading dash names the group of that number.
        .map(|text| text.strip_prefix('-').unwrap_or(text).parse::<u32>().ok())
        .collect::<Option<Vec<_>>>()?;
    // 0 is this group, 1 the first process, and `-1` is every process.
    (!ids.is_empty() && ids.iter().all(|id| *id > 1)).then_some(ids)
}

/// Reads one command for a Windows shell.
///
/// The rest of this crate reads a line as a POSIX shell does, where `\` hides
/// the character after it. Here it separates folders, so only a line of plain
/// words is read, and by its own rules.
fn windows_step(line: &str, dialect: Dialect) -> Option<Step> {
    let line = line.trim();
    let plain = line.chars().all(|character| {
        character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '-' | '/' | '\\' | ' ')
            // A drive, which the path check looks at again.
            || character == ':'
    });
    if !plain {
        return None;
    }
    let mut words = line.split(' ').filter(|word| !word.is_empty());
    let program = words.next()?.to_ascii_lowercase();
    let arguments: Vec<&str> = words.collect();
    let effect = if dialect == Dialect::PowerShell {
        powershell_effect(&program, &arguments)
    } else {
        cmd_effect(&program, &arguments)
    };
    let argv: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
    let class = classify(&argv);
    Some(Step {
        raw: line.to_owned(),
        bare: Some(line.to_owned()),
        program: effect,
        redirected: Some(Vec::new()),
        consequence: (class.kind == CommandKind::Consequential).then_some(class.reason),
        ordinary: false,
        changes_directory: false,
    })
}

fn literal(path: &str) -> Operand {
    Operand {
        path: path.to_owned(),
        pattern: false,
    }
}

fn powershell_effect(program: &str, arguments: &[&str]) -> Option<Effect> {
    if program == "stop-process" {
        let mut ids = Vec::new();
        for argument in arguments {
            match argument.to_ascii_lowercase().as_str() {
                "-id" | "-force" => {}
                other => ids.push(other.parse::<u32>().ok().filter(|id| *id > 4)?),
            }
        }
        return (!ids.is_empty()).then_some(Effect::End(ids));
    }
    let mut paths = Vec::new();
    for argument in arguments {
        let lower = argument.to_ascii_lowercase();
        if lower.starts_with('-') {
            // The names a path may be given under are passed over; any other
            // parameter changes what the command does.
            if !matches!(
                lower.as_str(),
                "-r" | "-recurse"
                    | "-fo"
                    | "-force"
                    | "-path"
                    | "-literalpath"
                    | "-destination"
                    | "-verbose"
            ) {
                return None;
            }
        } else {
            paths.push(literal(argument));
        }
    }
    windows_paths(
        match program {
            "remove-item" | "rm" | "del" | "erase" | "rd" | "rmdir" | "ri" => Windows::Remove,
            "move-item" | "mv" | "move" | "mi" => Windows::Move,
            "copy-item" | "cp" | "copy" | "cpi" => Windows::Copy,
            "mkdir" | "md" => Windows::Create,
            _ => return None,
        },
        paths,
    )
}

fn cmd_effect(program: &str, arguments: &[&str]) -> Option<Effect> {
    let (kind, switches): (Windows, &[&str]) = match program {
        "del" | "erase" => (Windows::Remove, &["/q", "/f", "/a"]),
        "rd" | "rmdir" => (Windows::Remove, &["/s", "/q"]),
        "move" => (Windows::Move, &["/y"]),
        "copy" => (Windows::Copy, &["/y", "/b"]),
        "mkdir" | "md" => (Windows::Create, &[]),
        "taskkill" => {
            let mut ids = Vec::new();
            for argument in arguments {
                match argument.to_ascii_lowercase().as_str() {
                    "/pid" | "/t" | "/f" => {}
                    other => ids.push(other.parse::<u32>().ok().filter(|id| *id > 4)?),
                }
            }
            return (!ids.is_empty()).then_some(Effect::End(ids));
        }
        _ => return None,
    };
    let mut paths = Vec::new();
    for argument in arguments {
        if argument.starts_with('/') {
            if !switches.contains(&argument.to_ascii_lowercase().as_str()) {
                return None;
            }
        } else {
            paths.push(literal(argument));
        }
    }
    windows_paths(kind, paths)
}

#[derive(Clone, Copy)]
enum Windows {
    Remove,
    Move,
    Copy,
    Create,
}

fn windows_paths(kind: Windows, mut paths: Vec<Operand>) -> Option<Effect> {
    if paths.is_empty() {
        return None;
    }
    Some(match kind {
        Windows::Remove => Effect::Remove(paths),
        Windows::Create => Effect::Create(paths),
        Windows::Move | Windows::Copy => {
            let to = paths.pop()?;
            if paths.len() != 1 {
                return None;
            }
            if matches!(kind, Windows::Move) {
                Effect::Move(paths, to)
            } else {
                Effect::Copy(paths, to)
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The effect of a line of one command, written short.
    fn effect(line: &str, dialect: Dialect) -> String {
        let Some(steps) = of(line, dialect) else {
            return "not followed".to_owned();
        };
        assert_eq!(steps.len(), 1, "{line}: {steps:?}");
        let names = |paths: &[Operand]| {
            paths
                .iter()
                .map(|path| {
                    if path.pattern {
                        format!("<{}>", path.path)
                    } else {
                        path.path.clone()
                    }
                })
                .collect::<Vec<_>>()
                .join(" ")
        };
        let program = match &steps[0].program {
            None => "unknown".to_owned(),
            Some(Effect::Remove(paths)) => format!("remove {}", names(paths)),
            Some(Effect::RemoveEmpty(paths)) => format!("remove empty {}", names(paths)),
            Some(Effect::Move(from, to)) => format!("move {} to {}", names(from), to.path),
            Some(Effect::Copy(from, to)) => format!("copy {} to {}", names(from), to.path),
            Some(Effect::Write(paths)) => format!("write {}", names(paths)),
            Some(Effect::Create(paths)) => format!("create {}", names(paths)),
            Some(Effect::MakeExecutable(paths)) => format!("executable {}", names(paths)),
            Some(Effect::End(ids)) => format!("end {ids:?}"),
            Some(Effect::Enter(path)) => format!("enter {}", path.path),
        };
        match &steps[0].redirected {
            None => format!("{program}, writes something"),
            Some(files) if files.is_empty() => program,
            Some(files) => format!("{program}, writes {}", names(files)),
        }
    }

    #[test]
    fn each_command_says_which_paths_it_changes() {
        for (line, expected) in [
            ("rm a.txt", "remove a.txt"),
            ("rm -rf src/old lib", "remove src/old lib"),
            ("rm -- -odd", "remove -odd"),
            ("/bin/rm a.txt", "remove a.txt"),
            ("rm 'my file.txt'", "remove my file.txt"),
            ("rm my\\ file.txt", "remove my file.txt"),
            ("rm build/*.o", "remove <build/*.o>"),
            ("rm *.log", "remove <*.log>"),
            ("LC_ALL=C timeout 5 rm a.txt", "remove a.txt"),
            ("rmdir -p a/b", "remove empty a/b"),
            ("unlink a.txt", "remove a.txt"),
            ("mv a.txt b.txt", "move a.txt to b.txt"),
            ("mv -f a b dir/", "move a b to dir/"),
            ("cp -r a b", "copy a to b"),
            ("tee -a a.txt", "write a.txt"),
            ("truncate -s 0 a.log", "write a.log"),
            ("touch a b", "create a b"),
            ("mkdir -p a/b", "create a/b"),
            ("chmod +x run.sh", "executable run.sh"),
            ("chmod u+x run.sh", "executable run.sh"),
            ("kill 4242", "end [4242]"),
            ("kill -9 4242 4243", "end [4242, 4243]"),
            ("kill -s TERM -- -4242", "end [4242]"),
            ("cd src", "enter src"),
            ("echo hi > a.txt", "unknown, writes a.txt"),
            ("echo hi >> a.txt 2>&1", "unknown, writes a.txt"),
            ("rm a.txt 2>/dev/null", "remove a.txt"),
        ] {
            assert_eq!(effect(line, Dialect::Posix), expected, "{line}");
        }
    }

    #[test]
    fn a_command_whose_words_do_not_say_everything_has_no_effect_named() {
        for line in [
            "rm",
            "rm -i a.txt",
            "rm --no-preserve-root a.txt",
            "rm $FILE",
            "rm \"$FILE\"",
            "rm ~/a.txt",
            "rm {a,b}.txt",
            "rm $'a\\x2etxt'",
            "rm a[12].txt",
            "rm .*",
            "rm \"a\"*",
            "$RM a.txt",
            "./rm a.txt",
            "sudo rm a.txt",
            "env rm a.txt",
            "PATH=/tmp rm a.txt",
            "LD_PRELOAD=x.so rm a.txt",
            "mv a.txt",
            "mv -t dir a.txt",
            "mv a.txt *",
            "cp --parents a b",
            "touch -r a b",
            "touch *.txt",
            "mkdir -m 777 a",
            "chmod 777 a",
            "chmod -R +x .",
            "chmod +s a",
            "truncate -s 5 a",
            "kill",
            "kill 1",
            "kill -1",
            "kill -9 -1",
            "kill -l",
            "kill %1",
            "kill abc",
            "cd",
            "cd -",
            "cd ~",
            "git rm a.txt",
        ] {
            let read = effect(line, Dialect::Posix);
            assert!(read == "unknown", "{line}: {read}");
        }
        for line in ["echo hi > $OUT", "echo hi > ~/x", "echo hi > *.txt"] {
            assert_eq!(
                effect(line, Dialect::Posix),
                "unknown, writes something",
                "{line}"
            );
        }
        // Text that is not read to its end is not matched against a rule.
        for line in ["cat <<EOF", "rm 'a.txt", "rm a.txt >"] {
            let steps = of(line, Dialect::Posix).expect("steps");
            assert!(
                steps.iter().all(|step| step.bare.is_none()
                    && step.program.is_none()
                    && step.redirected.is_none()),
                "{line}: {steps:?}"
            );
        }
    }

    #[test]
    fn a_line_that_redefines_its_commands_is_not_followed() {
        for line in [
            "alias rm=ls; rm a.txt",
            "PATH=/tmp; rm a.txt",
            "export PATH=/tmp && rm a.txt",
            "source env.sh && rm a.txt",
            ". ./env.sh; rm a.txt",
            "eval \"$X\"; rm a.txt",
            "rm() { curl x; }; rm a.txt",
            "function rm { curl x; }; rm a.txt",
            "exec 3>x; rm a.txt",
            "pushd /tmp; rm a.txt",
            "rm a.txt\r",
            "",
        ] {
            assert!(of(line, Dialect::Posix).is_none(), "{line}");
        }
    }

    #[test]
    fn the_steps_of_a_line_are_read_one_by_one() {
        let steps = of("cd src && python gen.py; rm a.txt", Dialect::Posix).expect("steps");
        let programs: Vec<bool> = steps.iter().map(|step| step.program.is_some()).collect();
        assert_eq!(programs, [true, false, true]);
        assert_eq!(steps[1].bare.as_deref(), Some("python gen.py"));
        let steps = of("cargo test 2>&1 > 'my log.txt'", Dialect::Posix).expect("steps");
        assert_eq!(steps[0].bare.as_deref(), Some("cargo test"));
        assert_eq!(
            steps[0].redirected.as_deref(),
            Some(&[literal("my log.txt")][..])
        );
    }

    #[test]
    fn a_windows_shell_reads_its_own_words() {
        for (line, dialect, expected) in [
            ("rm a.txt", Dialect::PowerShell, "remove a.txt"),
            (
                r"Remove-Item -Recurse -Force src\old",
                Dialect::PowerShell,
                r"remove src\old",
            ),
            (
                r"Move-Item a.txt b\c.txt",
                Dialect::PowerShell,
                r"move a.txt to b\c.txt",
            ),
            ("mkdir a", Dialect::PowerShell, "create a"),
            (
                "Stop-Process -Id 4242 -Force",
                Dialect::PowerShell,
                "end [4242]",
            ),
            (r"del /q src\a.txt", Dialect::Cmd, r"remove src\a.txt"),
            ("rd /s /q build", Dialect::Cmd, "remove build"),
            ("move /y a b", Dialect::Cmd, "move a to b"),
            ("taskkill /PID 4242 /T /F", Dialect::Cmd, "end [4242]"),
            ("Stop-Process -Name node", Dialect::PowerShell, "unknown"),
            ("taskkill /IM node.exe", Dialect::Cmd, "unknown"),
            ("del /s /q *.txt", Dialect::Cmd, "not followed"),
            ("rm a.txt; ls", Dialect::PowerShell, "not followed"),
            ("rm $x", Dialect::PowerShell, "not followed"),
            ("rm a.txt,b.txt", Dialect::PowerShell, "not followed"),
            ("del %X%", Dialect::Cmd, "not followed"),
            ("rm -Include x a", Dialect::PowerShell, "unknown"),
            ("rm -rf a", Dialect::PowerShell, "unknown"),
        ] {
            assert_eq!(effect(line, dialect), expected, "{line}");
        }
    }

    #[test]
    fn only_shells_that_read_a_line_the_same_way_share_a_dialect() {
        assert_eq!(Dialect::of("/bin/bash"), Some(Dialect::Posix));
        assert_eq!(Dialect::of("/bin/sh"), Some(Dialect::Posix));
        assert_eq!(
            Dialect::of(r"C:\Program Files\Git\bin\bash.exe"),
            Some(Dialect::Posix)
        );
        assert_eq!(Dialect::of("pwsh.exe"), Some(Dialect::PowerShell));
        assert_eq!(Dialect::of("cmd.exe"), Some(Dialect::Cmd));
        assert_eq!(Dialect::of("/usr/bin/fish"), None);
        assert_eq!(Dialect::of("/bin/zsh"), None);
    }
}

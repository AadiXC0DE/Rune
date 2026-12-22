//! Commands that need nobody's approval where a sandbox holds them.
//!
//! A sandbox keeps a command's writes in the project, its credentials out of
//! sight and the network away. It does not stop the command from destroying
//! what lies in the project and in no checkpoint, such as uncommitted work, an
//! ignored database or git's own store, and on Linux it does not hide the
//! sockets of services on the same machine. So being held is not enough: the
//! command must also be one whose words say that it keeps what is there.
//!
//! A script, a build target or a package script says no such thing, whatever it
//! is called, and stays with whoever judges it elsewhere.

use crate::command::program_name;
use crate::command_line::Word;

/// Git subcommands that add to what is there, each with the options they may
/// take: letters that may stand together, long options, and options followed by
/// a value.
struct Git {
    words: &'static [&'static str],
    letters: &'static str,
    long: &'static [&'static str],
    valued: &'static [&'static str],
    /// How many further words may follow, options aside.
    operands: std::ops::RangeInclusive<usize>,
}

/// No limit that matters on the number of paths.
const ANY: usize = usize::MAX;

const GIT: &[Git] = &[
    Git {
        words: &["add"],
        letters: "Auvn",
        long: &["--all", "--update", "--verbose", "--dry-run"],
        valued: &[],
        operands: 0..=ANY,
    },
    Git {
        words: &["commit"],
        letters: "aqsv",
        long: &[
            "--all",
            "--quiet",
            "--signoff",
            "--verbose",
            "--allow-empty",
        ],
        valued: &["-m", "--message"],
        operands: 0..=0,
    },
    Git {
        words: &["stash", "push"],
        letters: "uq",
        long: &["--include-untracked", "--quiet"],
        valued: &["-m", "--message"],
        operands: 0..=0,
    },
    Git {
        words: &["stash", "list"],
        letters: "",
        long: &[],
        valued: &[],
        operands: 0..=0,
    },
    Git {
        words: &["stash"],
        letters: "uq",
        long: &["--include-untracked", "--quiet"],
        valued: &[],
        operands: 0..=0,
    },
    Git {
        words: &["checkout", "-b"],
        letters: "q",
        long: &["--quiet"],
        valued: &[],
        operands: 1..=1,
    },
    Git {
        words: &["switch", "-c"],
        letters: "q",
        long: &["--quiet"],
        valued: &[],
        operands: 1..=1,
    },
    Git {
        words: &["branch"],
        letters: "q",
        long: &["--quiet"],
        valued: &[],
        operands: 1..=2,
    },
    Git {
        words: &["tag"],
        letters: "a",
        long: &["--annotate"],
        valued: &["-m", "--message"],
        operands: 1..=2,
    },
];

/// Formatters, by the words they start with, and the options that say what they
/// do to the files they are given. They keep a file's meaning, so nothing is
/// lost with its old layout.
const FORMATTERS: &[(&[&str], &[&str])] = &[
    (&["cargo", "fmt"], &["--all", "--check", "--quiet", "-q"]),
    (&["go", "fmt"], &[]),
    (&["gofmt"], &["-w", "-l", "-s", "-d"]),
    (&["rustfmt"], &["--check", "--quiet", "-q"]),
    (&["black"], &["--check", "--diff", "--quiet", "-q"]),
    (&["isort"], &["--check", "--diff", "--quiet", "-q"]),
    (&["ruff", "format"], &["--check", "--diff", "--quiet", "-q"]),
    (&["prettier"], &["--write", "--check", "-w", "-c", "-l"]),
    (
        &["npx", "prettier"],
        &["--write", "--check", "-w", "-c", "-l"],
    ),
];

/// Whether a command, the program first, only adds to what the project holds.
///
/// The words are those left after its assignments and `timeout`, and none of
/// them may be one the shell replaces.
pub(crate) fn is_ordinary(words: &[Word]) -> bool {
    if words.is_empty() || words.iter().any(|word| word.shape.expands) {
        return false;
    }
    let mut texts: Vec<&str> = words.iter().map(|word| word.text.as_str()).collect();
    if let Some(program) = texts.first_mut() {
        *program = program_name(program);
    }
    if texts.first() == Some(&"git") {
        // An option before the subcommand can set what git runs.
        return git_adds(texts.get(1..).unwrap_or_default());
    }
    FORMATTERS.iter().any(|(start, options)| {
        texts.strip_prefix(*start).is_some_and(|rest| {
            rest.iter()
                .all(|text| !text.starts_with('-') || options.contains(text))
        })
    })
}

fn git_adds(arguments: &[&str]) -> bool {
    GIT.iter().any(|git| {
        let Some(rest) = arguments.strip_prefix(git.words) else {
            return false;
        };
        let mut operands = 0_usize;
        let mut rest = rest.iter();
        while let Some(text) = rest.next() {
            let known = if git.valued.contains(text) {
                rest.next().is_some()
            } else if let Some((option, _)) =
                text.split_once('=').filter(|_| text.starts_with("--"))
            {
                git.valued.contains(&option)
            } else if text.starts_with("--") {
                git.long.contains(text)
            } else if let Some(letters) = text.strip_prefix('-') {
                // `-am 'message'`: the last letter may take the next word.
                let (last_takes, letters) = match letters.strip_suffix('m') {
                    Some(before) if git.valued.contains(&"-m") => (true, before),
                    _ => (false, letters),
                };
                (last_takes || !letters.is_empty())
                    && letters.chars().all(|letter| git.letters.contains(letter))
                    && (!last_takes || rest.next().is_some())
            } else {
                operands = operands.saturating_add(1);
                true
            };
            if !known {
                return false;
            }
        }
        git.operands.contains(&operands)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command_line::split;

    fn ordinary(line: &str) -> bool {
        let commands = split(line);
        assert_eq!(commands.len(), 1, "{line}");
        is_ordinary(&commands[0].stripped().shaped())
    }

    #[test]
    fn a_command_that_only_adds_is_told_from_one_that_discards() {
        for (line, expected) in [
            ("git add a.txt src", true),
            ("git add -A", true),
            ("git add -f .env", false),
            ("git add --force .env", false),
            ("git commit -m 'x y'", true),
            ("git commit -am x", true),
            ("git commit --message=x --quiet", true),
            ("git commit --amend -m x", false),
            ("git commit --no-verify -m x", false),
            ("git commit -m \"$X\"", false),
            ("git commit -m", false),
            ("git stash", true),
            ("git stash push -u -m wip", true),
            ("git stash -a", false),
            ("git stash drop", false),
            ("git stash clear", false),
            ("git stash pop", false),
            ("git checkout -b topic", true),
            ("git checkout -b topic origin/main", false),
            ("git checkout main", false),
            ("git checkout -- .", false),
            ("git checkout HEAD~5 -- src", false),
            ("git switch -c topic", true),
            ("git switch --discard-changes main", false),
            ("git branch topic", true),
            ("git branch -D topic", false),
            ("git branch -f topic main", false),
            ("git tag -a v1 -m x", true),
            ("git tag -d v1", false),
            ("git restore .", false),
            ("git reset", false),
            ("git clean -fd", false),
            ("git push", false),
            ("git remote set-url origin x", false),
            ("git config user.name x", false),
            ("git -c core.hooksPath=/tmp/h commit -m x", false),
            ("git -C sub add .", false),
            ("cargo fmt", true),
            ("cargo fmt --all", true),
            ("cargo fmt --config-path /tmp/x", false),
            ("cargo run", false),
            ("black .", true),
            ("prettier --write .", true),
            ("prettier --plugin=x .", false),
            ("npx prettier --write src", true),
            ("npx something", false),
            // What a script does, its name does not say.
            ("python t.py", false),
            ("python -c 'print(1)'", false),
            ("bash build.sh", false),
            ("./build.sh", false),
            ("make", false),
            ("npm run format", false),
            ("docker ps", false),
        ] {
            assert_eq!(ordinary(line), expected, "{line}");
        }
    }
}

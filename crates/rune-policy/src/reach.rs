//! Whether a command may read what the user keeps in their home directory.
//!
//! The rules this build ships let a reading command run without a question.
//! That is right in the project and for the system's own files. In the home
//! directory it is not: `grep -r x ~` reads keys and passwords without naming
//! one, and a pattern can spell any name. Where a sandbox hides those files
//! nothing is lost. Where none does, a command that may reach into the home
//! directory is left to whoever judges what no rule covers.

use camino::{Utf8Component, Utf8Path, Utf8PathBuf};

use crate::command::program_name;
use crate::command_line::{Command, Word};

/// Programs whose arguments are text and not files to read.
const TEXT_ONLY: &[&str] = &[
    "basename",
    "date",
    "dirname",
    "echo",
    "expr",
    "get-command",
    "printf",
    "seq",
    "tr",
    "uname",
    "where",
    "which",
    "write-host",
    "write-output",
];

/// Programs whose first operand is an expression, unless an option gave one.
const EXPRESSION_FIRST: &[&str] = &[
    "awk",
    "egrep",
    "fgrep",
    "findstr",
    "gawk",
    "grep",
    "jq",
    "mawk",
    "nawk",
    "rg",
    "sed",
    "select-string",
];

/// Programs whose options begin with a slash on Windows.
const SLASH_OPTIONS: &[&str] = &["dir", "findstr", "more", "sort", "tree", "where"];

/// Folders of the home directory that hold downloaded sources and programs.
const OPEN_IN_HOME: &[&str] = &[
    ".cargo/registry",
    ".cargo/git",
    ".rustup/toolchains",
    "go/pkg/mod",
];

/// Where the home directory is, and what in it may be read all the same.
#[derive(Clone, Debug)]
pub struct Reach {
    home: Utf8PathBuf,
    /// The home directory as its user writes it, when a link leads there.
    written: Option<Utf8PathBuf>,
    open: Vec<Utf8PathBuf>,
}

impl Reach {
    /// Keeps readers out of `home`, except for `open` and the workspace.
    #[must_use]
    pub fn new(home: &Utf8Path, open: impl IntoIterator<Item = Utf8PathBuf>) -> Self {
        Self {
            home: tidy(home),
            written: rune_core::paths::by_written_home(home).map(|home| tidy(&home)),
            open: OPEN_IN_HOME
                .iter()
                .map(|folder| home.join(folder))
                .chain(open)
                .map(|path| tidy(&path))
                .collect(),
        }
    }

    /// Whether `command`, run in `workspace`, may read in the home directory.
    pub(crate) fn may_enter_home(&self, command: &Command, workspace: &Utf8Path) -> bool {
        let words = command.shaped();
        let Some((program, arguments)) = words.split_first() else {
            return false;
        };
        let workspace = tidy(workspace);
        if command
            .reads
            .iter()
            .any(|word| self.word_enters(&word.text, word, &workspace))
        {
            return true;
        }
        let name = program_name(&program.text).to_ascii_lowercase();
        if TEXT_ONLY.contains(&name.as_str()) {
            return false;
        }
        let gives_expression = arguments.iter().any(|word| {
            ["-e", "-f", "--regexp", "--file"]
                .iter()
                .any(|option| word.text.starts_with(option))
        });
        let mut expression = EXPRESSION_FIRST.contains(&name.as_str()) && !gives_expression;
        for word in arguments {
            let slash_option = SLASH_OPTIONS.contains(&name.as_str())
                && word
                    .text
                    .strip_prefix('/')
                    .is_some_and(|rest| !rest.contains(['/', '\\']) || rest.contains(':'));
            if slash_option {
                continue;
            }
            if word.text.starts_with('-') {
                if self.option_enters(word, &workspace) {
                    return true;
                }
                continue;
            }
            if std::mem::take(&mut expression) {
                continue;
            }
            if self.word_enters(&word.text, word, &workspace) {
                return true;
            }
        }
        false
    }

    /// Looks at the value an option carries: `--file=~/x` and `-f~/x`.
    fn option_enters(&self, word: &Word, workspace: &Utf8Path) -> bool {
        let value = match word.text.split_once('=') {
            Some((_, value)) => value,
            None if word.text.starts_with("--") => return false,
            None => word.text.get(2..).unwrap_or_default(),
        };
        let bytes = value.as_bytes();
        let names_a_place = value.starts_with(['~', '$', '/', '\\'])
            || matches!(bytes, [drive, b':', ..] if drive.is_ascii_alphabetic())
            || value.split(['/', '\\']).any(|part| part == "..");
        // A lone slash is a separator, as in `cut -d/`.
        names_a_place && value.len() > 1 && self.word_enters(value, word, workspace)
    }

    fn word_enters(&self, text: &str, word: &Word, workspace: &Utf8Path) -> bool {
        let text = text.replace('\\', "/");
        // The known part of the path: up to the first part that a pattern, a
        // variable or a brace leaves open.
        let mut known = String::new();
        let home_stands = word.shape.expands || !word.shape.quoted;
        let mut open = false;
        for (at, part) in text.split('/').enumerate() {
            let part = match part {
                "~" if at == 0 && home_stands => self.home.as_str(),
                "$HOME" | "${HOME}" | "$USERPROFILE" | "${USERPROFILE}" | "$env:USERPROFILE"
                | "%USERPROFILE%" => self.home.as_str(),
                "$PWD" | "${PWD}" => workspace.as_str(),
                _ => part,
            };
            if part.contains(['$', '`', '%']) || (at == 0 && part.starts_with('~') && home_stands) {
                // The output of a command is made of names that command was
                // judged for; any other variable can hold anything.
                return !part.contains("$(") && !part.contains('`');
            }
            if part.contains(['*', '?', '[', '{']) && (word.shape.pattern || word.shape.expands) {
                if at == 0 && part.contains('~') {
                    return true;
                }
                open = true;
                break;
            }
            if at > 0 {
                known.push('/');
            }
            known.push_str(part);
        }
        let mut path = tidy(&workspace.join(from_bash(&known)));
        if let Some(written) = &self.written {
            if let Ok(rest) = path.strip_prefix(written) {
                path = self.home.join(rest);
            } else if written.starts_with(&path) && !path.as_str().is_empty() {
                return true;
            }
        }
        if path.starts_with(workspace) || self.open.iter().any(|open| path.starts_with(open)) {
            return false;
        }
        // A folder above the home directory leads into it when what follows is
        // open, or when the program walks folders, which is not known here.
        path.starts_with(&self.home)
            || (self.home.starts_with(&path) && (open || !path.as_str().is_empty()))
    }
}

/// `/c/Users` as `C:/Users`, which is how bash on Windows writes a drive.
#[must_use]
pub fn from_bash(path: &str) -> String {
    let bytes = path.as_bytes();
    if cfg!(windows)
        && let [b'/', drive, rest @ ..] = bytes
        && drive.is_ascii_alphabetic()
        && matches!(rest.first(), None | Some(b'/'))
    {
        let rest = path.get(2..).unwrap_or_default();
        return format!(
            "{}:{}",
            char::from(drive.to_ascii_uppercase()),
            if rest.is_empty() { "/" } else { rest }
        );
    }
    path.to_owned()
}

/// A path without `.` and `..`, in one spelling: with `/`, and in lower case
/// where the file system does not tell cases apart.
fn tidy(path: &Utf8Path) -> Utf8PathBuf {
    let text = path.as_str().replace('\\', "/");
    let text = text
        .strip_prefix("//?/")
        .map_or(text.as_str(), |plain| plain);
    let text = if cfg!(any(windows, target_os = "macos")) {
        text.to_lowercase()
    } else {
        text.to_owned()
    };
    let mut out = Utf8PathBuf::new();
    for component in Utf8Path::new(&text).components() {
        match component {
            Utf8Component::CurDir => {}
            Utf8Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_str()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command_line::split;

    const HOME: &str = if cfg!(windows) {
        "C:/Users/ada"
    } else {
        "/home/ada"
    };

    fn enters(line: &str) -> bool {
        let home = Utf8Path::new(HOME);
        let reach = Reach::new(home, [Utf8PathBuf::from("/tmp")]);
        let workspace = home.join("work/app");
        split(line)
            .iter()
            .any(|command| reach.may_enter_home(command, &workspace))
    }

    #[test]
    fn a_reader_that_may_look_into_the_home_directory_is_known() {
        for line in [
            "grep -rn aws_secret_access_key ~",
            "rg --hidden token ~",
            "cat ~/.*/credentials",
            "cat ~/.AWS/credentials",
            "cat ~/.a?s/cred*",
            "cat ~/.{aws,x}/credentials",
            "cat {~/.aws,x}/credentials",
            "cat $HOME/.netrc",
            "cat \"$HOME/.netrc\"",
            "cat $X",
            "cat ../../.netrc",
            "cat ~/'.n'etrc",
            "cat ../../\".a\"*/credentials",
            "cat < ~/.netrc",
            "tr a b <~/.netrc",
            "cat <\"$HOME/.netrc\"",
            "cat ../other/notes.txt",
            "find ~ -name '*.pem'",
            "ls ~root",
            "head --lines=3 ~/.profile",
            "grep -f ~/.netrc x",
            "grep -f~/.netrc x",
            "git -C ~/other log",
            "cd ~ && ls",
            &format!("cat {HOME}/.netrc"),
            &format!("grep -r x {}", HOME.trim_end_matches("/ada")),
            &format!("cat \"{HOME}/.netrc\""),
        ] {
            assert!(enters(line), "{line}");
        }
        #[cfg(windows)]
        for line in [
            r"Get-Content C:\Users\ada\.netrc",
            "cat /c/Users/ada/.netrc",
            r"dir c:\users",
            r"type %USERPROFILE%\.netrc",
        ] {
            // As the rules hand on a line of PowerShell or `cmd.exe`.
            assert!(enters(&line.replace('\\', "/")), "{line}");
        }
    }

    /// Where `/home` is a link, the project is known by the real path and people write
    /// the other one.
    #[cfg(unix)]
    #[test]
    fn a_home_behind_a_link_is_known_by_both_names() {
        let home = Utf8Path::new("/var/home/ada");
        let reach = Reach {
            written: Some("/home/ada".into()),
            ..Reach::new(home, [])
        };
        let workspace = home.join("app");
        let enters = |line: &str| {
            let commands = split(line);
            let mut commands = commands.iter();
            commands.any(|command| reach.may_enter_home(command, &workspace))
        };
        for line in [
            "cat /home/ada/.netrc",
            "cat /var/home/ada/.netrc",
            "cat ~/.netrc",
            "cat ../.netrc",
            "grep -r x /home",
            "grep -r x /var/home",
        ] {
            assert!(enters(line), "{line}");
        }
        for line in ["cat /home/ada/app/a.rs", "cat a.rs", "cat /etc/hosts"] {
            assert!(!enters(line), "{line}");
        }
    }

    #[test]
    fn ordinary_reading_is_left_alone() {
        for line in [
            "ls",
            "ls -la src",
            "cat src/main.rs docs/../README.md",
            "grep -rn '/users' src",
            "grep -rn \"~/.config\" src",
            "rg -e /api/ src",
            "sed -n '1,20p' src/a.rs",
            "awk -F/ '{print $1}' a.txt",
            "cut -d/ -f1 a.txt",
            "cat /etc/os-release",
            "ls /usr/include/sys",
            "cat /tmp/out.log",
            "git log --oneline main..next",
            "git diff HEAD~2 -- src",
            "git show HEAD:src/a.rs",
            "find . -name '*.rs'",
            "wc -l src/*.rs",
            "cat $(git ls-files src)",
            "echo ~ $HOME",
            "cat <src/a.rs 2>/dev/null",
            "cat <<< ~",
            "cat '~/notes'",
            "ls ~/.cargo/registry/src",
            "node --test test/a.test.js 2>&1 | tail -20",
            &format!("cat {HOME}/work/app/src/a.rs"),
        ] {
            assert!(!enters(line), "{line}");
        }
        #[cfg(windows)]
        for line in ["dir /b", "dir /s /b src", "findstr /s /c:\"a b\" src"] {
            assert!(!enters(line), "{line}");
        }
    }
}

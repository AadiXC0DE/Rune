//! Where the git commands of a line run.
//!
//! The rules this build ships let git commands that only read run without a
//! question. What such a command starts is up to the settings of the repository
//! it runs in, so the repository has to be known: a line can go to another one
//! with `cd` or `-C`. Whether a repository names a program is for the host to
//! say, since it takes reading files.

use std::cell::RefCell;

use camino::{Utf8Path, Utf8PathBuf};

use crate::command::{git_words, only_reads, program_name};
use crate::command_line::{Command, Word};
use crate::reach::from_bash;

/// Names the program a git command that only reads would start by the settings of
/// the repository it runs in: given the directory, the subcommand and what
/// follows it.
pub type StartedBy = fn(&Utf8Path, &str, &[String]) -> Option<String>;

/// Commands that change the directory of those after them.
const ENTERS: &[&str] = &[
    "cd",
    "chdir",
    "pushd",
    "push-location",
    "set-location",
    "sl",
];

thread_local! {
    static DIRECTORY: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Says where the line about to be judged starts, until dropped.
#[derive(Debug)]
pub struct Starting(Option<String>);

impl Starting {
    /// The line starts in `directory`, or in the workspace without one.
    #[must_use]
    pub fn in_directory(directory: Option<&str>) -> Self {
        Self(DIRECTORY.with(|slot| slot.replace(directory.map(str::to_owned))))
    }
}

impl Drop for Starting {
    fn drop(&mut self) {
        DIRECTORY.with(|slot| slot.replace(self.0.take()));
    }
}

/// Every directory a command of the line may run in, or `None` when that cannot
/// be told. A `cd` may fail, or end with a subshell, so none is ever left out.
pub(crate) fn directories(commands: &[Command], workspace: &Utf8Path) -> Option<Vec<Utf8PathBuf>> {
    let start = DIRECTORY.with(|slot| slot.borrow().clone());
    let mut known = vec![start.map_or_else(
        || workspace.to_owned(),
        |start| workspace.join(from_bash(&start)),
    )];
    for command in commands {
        let words = command.stripped().shaped();
        let Some((program, arguments)) = words.split_first() else {
            continue;
        };
        if !ENTERS.contains(&program_name(&program.text).to_ascii_lowercase().as_str()) {
            continue;
        }
        // Without a target it goes home, and `-` leads back.
        let target = arguments
            .iter()
            .find(|word| !word.text.starts_with('-') && word.text != "/d");
        let Some(target) = target else {
            if arguments.is_empty() {
                known.push(rune_core::paths::home_directory()?);
            }
            continue;
        };
        if std::env::var_os("CDPATH").is_some() {
            return None;
        }
        let place = place(target)?;
        let entered: Vec<Utf8PathBuf> = known.iter().map(|from| from.join(&place)).collect();
        for path in entered {
            if !known.contains(&path) {
                known.push(path);
            }
        }
    }
    Some(known)
}

/// The path a word names, unless the shell makes another word of it.
fn place(word: &Word) -> Option<Utf8PathBuf> {
    if !word.shape.expands && !word.shape.pattern {
        return Some(Utf8PathBuf::from(from_bash(&word.text)));
    }
    // The top of the repository it is in already, and the folder it is in.
    if ["$(git rev-parse --show-toplevel)", "$(pwd)", "$PWD"].contains(&word.text.as_str()) {
        return Some(Utf8PathBuf::new());
    }
    let rest = word.text.strip_prefix('~')?;
    let plain = !rest.contains(['~', '$', '`', '{', '*', '?', '[']);
    (plain && (rest.is_empty() || rest.starts_with('/')))
        .then(|| Some(rune_core::paths::home_directory()?.join(rest.trim_start_matches('/'))))?
}

/// Why a git command that only reads would start a program, when it would.
/// `directories` is what [`directories`] found.
pub(crate) fn starts(
    command: &Command,
    directories: Option<&[Utf8PathBuf]>,
    started_by: StartedBy,
) -> Option<String> {
    if !only_reads(command) {
        return None;
    }
    let words = command.stripped().shaped();
    let (program, arguments) = words.split_first()?;
    if program_name(&program.text) != "git" {
        return None;
    }
    let git = git_words(arguments)?;
    let unknown = || Some("it is not known which repository git would run in".to_owned());
    let Some(directories) = directories else {
        return unknown();
    };
    let mut within = Utf8PathBuf::new();
    for word in git.enters {
        let Some(place) = place(&word) else {
            return unknown();
        };
        within.push(place);
    }
    let rest: Vec<String> = git.rest.iter().map(|word| word.text.clone()).collect();
    directories
        .iter()
        .map(|from| from.join(&within))
        .find_map(|directory| started_by(&directory, &git.subcommand, &rest))
        .map(|named| {
            format!("it would start a program that the repository's git settings name: `{named}`")
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decision::{Layer, Outcome};
    use crate::rules::{Rule, RuleSet};

    /// Says that the repository in a folder named `evil` starts something.
    fn evil(directory: &Utf8Path, subcommand: &str, _: &[String]) -> Option<String> {
        let path = directory.as_str().replace('\\', "/");
        let mut parts: Vec<&str> = Vec::new();
        for part in path.split('/') {
            match part {
                ".." => {
                    parts.pop();
                }
                "." => {}
                _ => parts.push(part),
            }
        }
        (subcommand != "rev-parse" && parts.contains(&"evil")).then(|| "x = y".to_owned())
    }

    fn rules() -> RuleSet {
        let mut rules = RuleSet::new();
        for pattern in ["git *", "git status", "cd *", "ls *", "head *"] {
            rules.push(Rule::allow("shell", pattern, Layer::Default));
        }
        rules.asking_what_git_starts(evil)
    }

    fn passes(rules: &RuleSet, line: &str) -> bool {
        rules
            .evaluate_in_workspace("shell", line, Outcome::Ask, Utf8Path::new("/work"))
            .outcome
            == Outcome::Allow
    }

    #[test]
    fn git_is_judged_by_the_repository_it_runs_in() {
        for line in [
            "cd evil && git status",
            "cd evil; ls; git log -p | head -3",
            "(cd evil && ls); git diff",
            "cd a && cd ../evil/src && git diff",
            "git -C evil status",
            "git -C a -C ../evil status",
            "git --git-dir evil/.git log",
            "git --git-dir=evil/.git log",
            "cd \"evil\" && timeout 5 git status",
            // Where it goes cannot be told.
            "cd ev* && git status",
            "cd $(cat where) && git status",
        ] {
            assert!(!passes(&rules(), line), "{line}");
        }
        for line in [
            "git status",
            "cd evil && ls",
            "cd evil && git rev-parse HEAD",
            "cd sub && git status",
            "cd evil/.. && git status",
            "cd \"$(git rev-parse --show-toplevel)\" && git status",
            "cd - && git status",
            "git log -- evil",
        ] {
            assert!(passes(&rules(), line), "{line}");
        }
    }

    #[test]
    fn a_line_starts_where_the_call_says() {
        assert!(passes(&rules(), "git status"));
        let within = Starting::in_directory(Some("evil"));
        assert!(!passes(&rules(), "git status"));
        {
            let _elsewhere = Starting::in_directory(Some("sub"));
            assert!(passes(&rules(), "git status"));
        }
        assert!(!passes(&rules(), "git status"));
        drop(within);
        assert!(passes(&rules(), "git status"));
    }

    #[test]
    fn a_rule_somebody_wrote_still_allows_it() {
        for pattern in ["git *", "git status"] {
            let mut rules = rules();
            rules.push(Rule::allow("shell", pattern, Layer::User));
            assert!(passes(&rules, "cd evil && git status"), "{pattern}");
            let _evil = Starting::in_directory(Some("evil"));
            assert!(passes(&rules, "git status"), "{pattern}");
        }
    }

    #[test]
    fn the_reason_names_the_setting() {
        let decision = rules().evaluate_in_workspace(
            "shell",
            "git -C evil status",
            Outcome::Ask,
            Utf8Path::new("/work"),
        );
        assert!(decision.explain().contains("`x = y`"), "{decision:?}");
        let started = |line: &str| rules().started_by_git(line, Utf8Path::new("/work"));
        assert!(started("make; git -C evil diff").is_some());
        assert!(started("git -C evil commit -m x").is_none());
        assert!(started("git diff").is_none());
    }
}

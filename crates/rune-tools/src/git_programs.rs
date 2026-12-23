//! Programs that a repository's own git settings name.
//!
//! Git starts programs its settings name, for commands that only read as well:
//! a file monitor, another diff program, a text converter, a filter. Settings in
//! the repository's own directory come along with a folder that was unpacked,
//! copied or shared, so they are not the user's word, as those in the user's own
//! files are. This module finds them, for whoever decides whether a command may
//! run, and switches them off for the git commands Rune runs itself.
//!
//! The files are read here and only searched for the names of such settings.
//! Git itself reads one that holds any, once for as long as it stays the same.

use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use camino::{Utf8Path, Utf8PathBuf};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::git_index::{self, SUBMODULE};

/// How long git may take to read a settings file or an index.
const LIMIT: Duration = Duration::from_secs(5);

/// Most repositories nested in one another that are followed.
const MAX_DEPTH: usize = 8;

/// Most characters of a setting's value shown.
const SHOWN: usize = 120;

/// Subcommands that only compare names and commits: they look at no file, start
/// no filter and check no signature.
const NAMES_ONLY: &[&str] = &["count-objects", "merge-base", "name-rev", "rev-parse"];

/// Parts of the names of all settings [`Setting::starts`] knows, of those that say
/// where more settings are, and of those that say which files belong to the
/// repository. The names cannot be written another way, except for their case.
const WORDS: &[&str] = &[
    "fsmonitor",
    "virtualfilesystem",
    "external",
    "command",
    "textconv",
    "clean",
    "smudge",
    "process",
    "program",
    "driver",
    "event",
    "cmd",
    "path",
    "gitproxy",
    "askpass",
    "helper",
    "uploadpack",
    "vcs",
    "allow",
    "include",
    "worktree",
];

/// What git clears away with a setting of its own, whatever else is set.
const OFF: &[&str] = &[
    "core.fsmonitor=false",
    "diff.autoRefreshIndex=false",
    "log.showSignature=false",
    "protocol.ext.allow=never",
];

/// One setting as git lists it.
#[derive(Clone, PartialEq, Eq, Debug)]
struct Setting {
    /// Its name; only what stands between the first and the last dot keeps its
    /// case.
    key: String,
    value: String,
}

/// What a git command does beyond reading files and commits.
#[derive(Clone, Copy, Debug)]
struct Reads {
    /// It may talk to a remote.
    network: bool,
    /// It merges again what a merge once joined.
    merges: bool,
}

impl Setting {
    /// Whether git starts what this setting names.
    fn starts(&self, reads: Reads) -> bool {
        let Some((section, rest)) = self.key.split_once('.') else {
            return false;
        };
        let (within, name) = rest.rsplit_once('.').unwrap_or(("", rest));
        let value = self.value.trim();
        match (section, name) {
            // `true` stands for the monitor that is part of git.
            ("core", "fsmonitor") => !is_boolean(value),
            ("core", "virtualfilesystem" | "alternaterefscommand")
            | ("diff", "external" | "command" | "textconv")
            | ("filter", "clean" | "smudge" | "process")
            | ("gpg", "program") => !value.is_empty() && !is_large_file_storage(value),
            ("man" | "browser", "cmd" | "path") => true,
            ("hook", "event") => value == INDEX_HOOK,
            ("lfs", _) => within.starts_with("extension.") || within.starts_with("customtransfer."),
            // What it brings in depends on more than the file.
            ("includeif", _) => true,
            ("merge", "driver") => reads.merges,
            ("core", "sshcommand" | "gitproxy" | "askpass")
            | ("remote", "uploadpack" | "vcs")
            // With this an address can hold a command. By itself git refuses one.
            | ("protocol", "allow") => reads.network,
            ("credential", "helper") => reads.network && !is_plain_helper(value),
            _ => false,
        }
    }

    fn shown(&self) -> String {
        let value: String = self
            .value
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .take(SHOWN)
            .collect();
        format!("{} = {value}", self.key)
    }
}

/// Whether git reads a value as yes or no.
fn is_boolean(value: &str) -> bool {
    ["", "true", "yes", "on", "false", "no", "off"]
        .iter()
        .any(|word| word.eq_ignore_ascii_case(value))
        || value.bytes().all(|byte| byte.is_ascii_digit())
}

/// What `git lfs install --local` writes, which names the program the user
/// installed for it.
fn is_large_file_storage(value: &str) -> bool {
    let words: Vec<&str> = value.split(' ').filter(|word| *word != "--skip").collect();
    matches!(
        words[..],
        ["git-lfs", "clean" | "smudge", "--", "%f"] | ["git-lfs", "filter-process"]
    )
}

/// A helper by its name alone, which git looks for among its own programs.
fn is_plain_helper(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b' ' | b'='))
}

/// The hook that runs when a command that reads notes what it saw in the index.
const INDEX_HOOK: &str = "post-index-change";

/// A repository on disk.
#[derive(Debug)]
struct Repository {
    /// Its git directory, which holds the index.
    directory: Utf8PathBuf,
    /// The directory all its work trees share, which holds the settings.
    common: Utf8PathBuf,
    /// The top of its files.
    root: Utf8PathBuf,
}

impl Repository {
    /// Finds the repository git finds from a directory: the first one whose git
    /// directory is `.git` there or the directory itself, going up. A directory
    /// that is not there is in none, since nothing can run in it.
    fn find(from: &Utf8Path) -> Option<Self> {
        let real = from.canonicalize_utf8().ok()?;
        // Git cannot open the other spelling Windows has for a real path.
        let real = rune_core::paths::plain_spelling(real.as_str()).map_or(real, Utf8PathBuf::from);
        real.ancestors()
            .find_map(|root| Self::within(root).or_else(|| Self::at(root.to_owned(), root)))
    }

    /// The repository whose files lie in `root`.
    fn within(root: &Utf8Path) -> Option<Self> {
        let git = root.join(".git");
        if git.is_dir() {
            return Self::at(git, root);
        }
        let text = std::fs::read_to_string(&git).ok()?;
        let directory = git_index::step_by_step(root, text.strip_prefix("gitdir:")?.trim());
        Self::at(directory, root)
    }

    fn at(directory: Utf8PathBuf, root: &Utf8Path) -> Option<Self> {
        let head = directory.join("HEAD");
        let names = match std::fs::read_to_string(&head) {
            Ok(head) => {
                head.strip_prefix("ref:")
                    .is_some_and(|name| name.trim_start().starts_with("refs/"))
                    || head.trim().len() >= 40
                        && head.trim().bytes().all(|it| it.is_ascii_hexdigit())
            }
            // An old form is a link to a branch, which may have no commit yet.
            Err(_) => head.is_symlink(),
        };
        let common = git_index::common_directory(&directory);
        let whole = names && common.join("objects").is_dir() && common.join("refs").is_dir();
        whole.then(|| Self {
            directory,
            common,
            root: root.to_owned(),
        })
    }

    /// The settings of this repository that matter here, or `None` when they
    /// could not be read.
    fn settings(&self) -> Option<Vec<Setting>> {
        let mut all = settings_in(&self.common.join("config"))?;
        all.extend(settings_in(&self.directory.join("config.worktree"))?);
        Some(all)
    }

    /// Adds what a command that reads this way starts here, and in the
    /// repositories within it, which git looks into as well.
    fn collect(&self, reads: Reads, depth: usize, found: &mut Vec<String>) {
        let Some(settings) = self.settings() else {
            found.push("git settings that could not be read".to_owned());
            return;
        };
        let partial = settings.iter().any(|it| {
            it.key.ends_with(".promisor")
                || it.key.ends_with(".partialclonefilter")
                || it.key == "extensions.partialclone"
        });
        let here = Reads {
            // A partial clone fetches what it lacks when it is looked at.
            network: reads.network || partial,
            ..reads
        };
        found.extend(
            settings
                .iter()
                .filter(|it| it.starts(here))
                .map(Setting::shown),
        );
        let last = |key: &str| settings.iter().rev().find(|it| it.key == key);
        let root = last("core.worktree").map_or_else(
            || self.root.clone(),
            |it| git_index::step_by_step(&self.directory, it.value.trim()),
        );
        let hooks = last("core.hookspath").map_or_else(
            || self.common.join("hooks"),
            |it| match (
                it.value.strip_prefix("~/"),
                rune_core::paths::home_directory(),
            ) {
                (Some(rest), Some(home)) => home.join(rest),
                _ => git_index::step_by_step(&root, &it.value),
            },
        );
        for name in [INDEX_HOOK, "post-index-change.exe"] {
            if hooks.join(name).exists() {
                found.push(format!("the hook {name}"));
            }
        }
        match nested(&self.directory, &root) {
            Some(paths) if depth >= MAX_DEPTH && !paths.is_empty() => {
                found.push("more repositories within one another than are looked at".to_owned());
            }
            Some(paths) => {
                for path in paths {
                    if let Some(inner) = Self::within(&git_index::step_by_step(&root, &path)) {
                        inner.collect(reads, depth.saturating_add(1), found);
                    }
                }
            }
            None => found.push("an index that could not be read".to_owned()),
        }
    }
}

/// Names what a git command that only reads would start by the settings of the
/// repository it is run in, if anything. What the user set for themselves does
/// not count, and neither does a program that is part of git.
#[must_use]
pub fn started_by(directory: &Utf8Path, subcommand: &str, arguments: &[String]) -> Option<String> {
    if NAMES_ONLY.contains(&subcommand) {
        return None;
    }
    let reads = Reads {
        network: subcommand == "ls-remote",
        merges: arguments
            .iter()
            .any(|argument| argument.contains("remerge")),
    };
    let mut found = Vec::new();
    Repository::find(directory)?.collect(reads, 0, &mut found);
    found.into_iter().next()
}

/// The options that keep a git command in `workspace` from starting anything
/// its repository names. They go before the subcommand. One that looks at files
/// also needs `--ignore-submodules=dirty`, since git does not hand them on to
/// what it runs in a repository within this one.
///
/// # Errors
///
/// Fails when the settings cannot be read, or cannot be switched off this way.
pub fn switched_off(workspace: &Utf8Path) -> Result<Vec<String>> {
    let mut options: Vec<String> = OFF.iter().map(|&off| off.to_owned()).collect();
    options.push(format!("core.hooksPath={}", crate::git_diff::null_device()));
    let refused = |why: &str| {
        RuneError::new(
            ErrorCode::InvalidState,
            format!("the git settings of this repository {why}"),
        )
        .with_hint("look at its `.git/config`; Rune starts no program that is named there")
    };
    if let Some(repository) = Repository::find(workspace) {
        let settings = repository
            .settings()
            .ok_or_else(|| refused("could not be read"))?;
        let everything = Reads {
            network: true,
            merges: true,
        };
        for setting in settings.iter().filter(|it| it.starts(everything)) {
            // Git takes what stands before the first `=` for the name.
            if setting.key.starts_with("includeif.") || setting.key.contains(['=', '\n']) {
                return Err(refused(&format!(
                    "hold `{}`, which Rune cannot switch off",
                    setting.shown()
                )));
            }
            options.push(format!("{}=", setting.key));
            if let Some(filter) = setting.key.strip_prefix("filter.")
                && let Some((filter, _)) = filter.rsplit_once('.')
            {
                options.push(format!("filter.{filter}.required=false"));
            }
        }
    }
    Ok(options
        .into_iter()
        .flat_map(|option| ["-c".to_owned(), option])
        .collect())
}

/// What was read of a file, for as long as the file is the same.
struct Kept<Seen, Read>(Mutex<Vec<(Utf8PathBuf, Seen, Read)>>);

impl<Seen: PartialEq, Read: Clone> Kept<Seen, Read> {
    const fn new() -> Self {
        Self(Mutex::new(Vec::new()))
    }

    fn or_read(
        &self,
        path: &Utf8Path,
        seen: Seen,
        read: impl FnOnce() -> Option<Read>,
    ) -> Option<Read> {
        let lock = || {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        if let Some((.., known)) = lock()
            .iter()
            .find(|(of, when, _)| of == path && *when == seen)
        {
            return Some(known.clone());
        }
        let fresh = read()?;
        let mut kept = lock();
        kept.retain(|(of, ..)| of != path);
        kept.push((path.to_owned(), seen, fresh.clone()));
        Some(fresh)
    }
}

/// Whether a line of a settings file, in lower case, sets something with one of
/// [`WORDS`] in its name. The name of a branch in a line of its own does not.
fn names_a_word(line: &str) -> bool {
    let line = line.trim();
    let name = line.split_once('=').map_or(line, |(name, _)| name);
    let only_a_section = line.starts_with('[') && line.ends_with(']') && name == line;
    !only_a_section && WORDS.iter().any(|word| name.contains(word))
}

/// The settings in one file, or none when no name in it is of interest. `None`
/// when it cannot be read.
fn settings_in(file: &Utf8Path) -> Option<Vec<Setting>> {
    static KNOWN: Kept<Vec<u8>, Vec<Setting>> = Kept::new();
    let bytes = match std::fs::read(file) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Some(Vec::new()),
        Err(_) => return None,
    };
    let text = String::from_utf8_lossy(&bytes).to_ascii_lowercase();
    if !text.lines().any(names_a_word) {
        return Some(Vec::new());
    }
    let read = || {
        let options = [
            "config",
            "--file",
            file.as_str(),
            "--includes",
            "--null",
            "--list",
        ];
        let listed = crate::git_diff::run_git(file.parent()?, &options, LIMIT)?;
        Some(
            listed
                .split('\0')
                .filter(|entry| !entry.is_empty())
                .map(|entry| {
                    let (key, value) = entry.split_once('\n').unwrap_or((entry, ""));
                    Setting {
                        key: key.to_owned(),
                        value: value.to_owned(),
                    }
                })
                .collect::<Vec<_>>(),
        )
    };
    // The other files are not watched.
    if text.contains("include") {
        return read();
    }
    KNOWN.or_read(file, bytes, read)
}

/// The paths of the other repositories an index lists, from the top of the
/// files. `None` when it cannot be read.
fn nested(directory: &Utf8Path, root: &Utf8Path) -> Option<Vec<String>> {
    static KNOWN: Kept<(u64, Option<SystemTime>), Vec<String>> = Kept::new();
    let index = directory.join("index");
    let Ok(about) = std::fs::metadata(&index) else {
        return Some(Vec::new());
    };
    KNOWN.or_read(&index, (about.len(), about.modified().ok()), || {
        let bytes = std::fs::read(&index).ok()?;
        if let Some(entries) = git_index::parse(&bytes, 20) {
            let inner = entries.into_iter().filter(|it| it.mode() == SUBMODULE);
            return Some(inner.map(|it| it.path).collect());
        }
        // A form this program does not read, such as one in two files or with
        // longer object names.
        let place = format!("--git-dir={directory}");
        let listed = crate::git_diff::run_git(root, &[&place, "ls-files", "-s", "-z"], LIMIT)?;
        Some(
            listed
                .split('\0')
                .filter(|entry| entry.starts_with("160000 "))
                .filter_map(|entry| Some(entry.split_once('\t')?.1.to_owned()))
                .collect(),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(at: &Utf8Path, arguments: &[&str]) {
        let null = crate::git_diff::null_device();
        let output = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["-c", "protocol.file.allow=always"])
            .args(arguments)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", null)
            .current_dir(at)
            .output()
            .expect("git");
        assert!(output.status.success(), "{arguments:?}: {output:?}");
    }

    /// A repository with one committed file and `more` in its settings.
    fn repository(more: &str) -> (tempfile::TempDir, Utf8PathBuf) {
        let directory = tempfile::tempdir().expect("directory");
        let root = Utf8PathBuf::from_path_buf(directory.path().to_owned()).expect("utf8");
        git(&root, &["init", "-q"]);
        std::fs::write(root.join("a.txt"), "a\n").expect("file");
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", "first"]);
        let config = root.join(".git/config");
        let had = std::fs::read_to_string(&config).expect("settings");
        std::fs::write(config, format!("{had}{more}")).expect("settings");
        (directory, root)
    }

    fn found(root: &Utf8Path, subcommand: &str) -> Option<String> {
        started_by(root, subcommand, &[])
    }

    #[test]
    fn a_program_named_by_the_repository_is_found() {
        for (settings, shown) in [
            (
                "[core]\n\tfsmonitor = sh ./m.sh\n",
                "core.fsmonitor = sh ./m.sh",
            ),
            ("[Core] FSMonitor = ./m\n", "core.fsmonitor = ./m"),
            ("[diff]\n\texternal = ./d\n", "diff.external = ./d"),
            (
                "[diff \"X y\"]\n\ttextconv = ./c\n",
                "diff.X y.textconv = ./c",
            ),
            (
                "[diff \"x\"]\n\tcommand = \"./c \\\n d\"\n",
                "diff.x.command = ./c  d",
            ),
            (
                "[filter \"a=b\"]\n\tclean = ./c\n",
                "filter.a=b.clean = ./c",
            ),
            (
                "[filter \"lfs\"]\n\tprocess = \"git-lfs filter-process; ./c\"\n",
                "filter.lfs.process",
            ),
            ("[gpg \"ssh\"]\n\tprogram = ./s\n", "gpg.ssh.program = ./s"),
            (
                "[lfs \"extension.x\"]\n\tclean = ./c\n",
                "lfs.extension.x.clean = ./c",
            ),
            (
                "[hook \"x\"]\n\tevent = post-index-change\n",
                "hook.x.event",
            ),
            (
                "[includeIf \"gitdir:/\"]\n\tpath = other\n",
                "includeif.gitdir:/.path = other",
            ),
            (
                "[core]\n\tfsmonitor = \"unfinished\n",
                "git settings that could not be read",
            ),
        ] {
            let (_directory, root) = repository(settings);
            let named = found(&root, "status").unwrap_or_default();
            assert!(named.starts_with(shown), "{settings}: {named}");
            assert_eq!(found(&root, "rev-parse"), None);
        }
    }

    #[test]
    fn what_ordinary_repositories_hold_is_not() {
        for settings in [
            "",
            "[core]\n\tfsmonitor = true\n\tuntrackedCache = true\n",
            "[core]\n\thooksPath = .husky/_\n",
            "[core]\n\tpager = less\n\teditor = vim\n\tsshCommand = ssh -i ~/.ssh/work\n",
            "[filter \"lfs\"]\n\tclean = git-lfs clean -- %f\n\tsmudge = git-lfs smudge -- %f\n\
             \tprocess = git-lfs filter-process\n\trequired = true\n",
            "[lfs \"https://example.test/info/lfs\"]\n\tlocksverify = true\n",
            "[merge \"npm\"]\n\tdriver = npx npm-merge-driver merge %A %O %B %P\n",
            "[credential]\n\thelper = store\n[merge]\n\ttool = meld\n",
            "[remote \"origin\"]\n\turl = https://example.test/clean/process.git\n",
            "[branch \"external-command\"]\n\tremote = origin\n",
            "[include]\n\tpath = missing\n",
        ] {
            let (_directory, root) = repository(settings);
            assert_eq!(found(&root, "status"), None, "{settings}");
        }
        let nowhere = tempfile::tempdir().expect("directory");
        let nowhere = Utf8Path::from_path(nowhere.path()).expect("utf8");
        assert_eq!(found(nowhere, "status"), None);
        assert_eq!(found(&nowhere.join("missing"), "status"), None);
    }

    #[test]
    fn a_program_for_the_network_counts_where_the_network_is_used() {
        for settings in [
            "[core]\n\tsshCommand = ./s\n",
            "[credential]\n\thelper = !./s\n",
            "[remote \"x\"]\n\tuploadpack = ./s\n",
            "[protocol \"ext\"]\n\tallow = always\n[remote \"x\"]\n\turl = ext::./s\n",
        ] {
            let (_directory, root) = repository(settings);
            assert_eq!(found(&root, "log"), None, "{settings}");
            assert!(found(&root, "ls-remote").is_some(), "{settings}");
            let (_directory, root) =
                repository(&format!("{settings}[remote \"y\"]\n\tpromisor = true\n"));
            assert!(found(&root, "log").is_some(), "{settings}");
        }
        let (_directory, root) = repository("[merge \"x\"]\n\tdriver = ./m\n");
        let again = ["--remerge-diff".to_owned()];
        assert!(started_by(&root, "log", &again).is_some());
    }

    #[test]
    fn settings_are_found_wherever_git_reads_them() {
        const MONITOR: &str = "[core]\n\tfsmonitor = ./m\n";
        // From a folder in it, and once more after the file changed.
        let (_directory, root) = repository("");
        std::fs::create_dir(root.join("sub")).expect("folder");
        assert_eq!(found(&root.join("sub"), "status"), None);
        std::fs::write(root.join("more"), MONITOR).expect("file");
        git(&root, &["config", "include.path", "../more"]);
        assert!(found(&root.join("sub"), "status").is_some());
        std::fs::write(root.join("more"), "").expect("file");
        assert_eq!(found(&root, "status"), None);

        // In a work tree of its own, and in the file for that tree alone.
        git(&root, &["worktree", "add", "-q", "tree"]);
        let tree = root.join("tree");
        assert_eq!(found(&tree, "status"), None);
        git(&root, &["config", "extensions.worktreeConfig", "true"]);
        git(&tree, &["config", "--worktree", "core.fsmonitor", "./m"]);
        assert!(found(&tree, "status").is_some());
        assert_eq!(found(&root, "status"), None);

        // In a git directory that lies open, as a clone can bring one along.
        let bare = root.join("sub/bare");
        git(&root, &["init", "-q", "--bare", "sub/bare"]);
        assert_eq!(found(&bare, "status"), None);
        git(&bare, &["config", "core.fsmonitor", "./m"]);
        assert!(found(&bare, "status").is_some());
        // A `.git` that is none does not hide it.
        std::fs::create_dir(bare.join(".git")).expect("folder");
        assert!(found(&bare, "status").is_some());

        // A hook git runs when it refreshes the index.
        let (_directory, root) = repository("");
        std::fs::create_dir_all(root.join(".git/hooks")).expect("folder");
        std::fs::write(root.join(".git/hooks/post-index-change"), "#!/bin/sh\n").expect("hook");
        assert!(found(&root, "status").is_some());
    }

    #[test]
    fn a_repository_within_the_repository_counts() {
        let (_inner, inner) = repository("");
        let (_directory, root) = repository("");
        git(&root, &["submodule", "add", "-q", inner.as_str(), "lib"]);
        assert_eq!(found(&root, "status"), None);
        git(&root.join("lib"), &["config", "core.fsmonitor", "./m"]);
        assert!(found(&root, "status").is_some());
        let off = switched_off(&root.join("lib")).expect("options");
        assert!(off.contains(&"core.fsmonitor=".to_owned()), "{off:?}");
        git(&root.join("lib"), &["config", "--unset", "core.fsmonitor"]);
        assert_eq!(found(&root, "status"), None);
        // An index in two files is one this program leaves to git.
        git(&root, &["update-index", "--split-index"]);
        git(&root.join("lib"), &["config", "diff.external", "./d"]);
        assert!(found(&root, "diff").is_some());
    }
}

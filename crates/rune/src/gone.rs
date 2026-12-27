//! What a command line is about to remove, replace or make, as far as its words say, so
//! that undo knows of it before the command runs.
//!
//! `undoable` looks at the same words to tell what needs no approval, and gives up at the
//! first thing it is not sure of. Here the command runs whatever is found. So all that is
//! named is listed, and what cannot be kept is listed with the reason.

use camino::{Utf8Component, Utf8Path, Utf8PathBuf};
use rune_policy::effects::{self, Dialect, Effect, Operand};
use rune_policy::rules::glob_match;
use rune_session::shadow::names_git_directory;

use crate::beside::Missed;
use crate::checkpoint::spelled;

/// Most files a line is followed through that no checkpoint holds.
const MOST_FILES: usize = crate::beside::MOST_FILES;
/// Most names looked at in the folders of a line.
const MOST_SEEN: usize = 50_000;
/// Most directories a line with several `cd` may turn out to run in.
const MOST_DIRECTORIES: usize = 16;
/// Folders that hold only what a tool can make again, by their name and by a file in them.
const MADE_AGAIN: &[&str] = &["node_modules", "__pycache__"];
const MADE_AGAIN_BY: &[&str] = &["CACHEDIR.TAG", "pyvenv.cfg"];
/// The reason such a folder is not kept.
pub const CAN_BE_MADE: &str = "it holds what a tool can make again";

/// What a line names, by paths from the workspace on or, for one elsewhere, whole ones.
#[derive(Default)]
pub struct Named {
    /// Files and links that are there, and those that will be.
    pub files: Vec<String>,
    /// Folders of which nothing is kept.
    pub missed: Vec<Missed>,
}

/// Where a line runs.
pub struct Place<'a> {
    /// The project, as it is spelled on disk.
    pub workspace: &'a Utf8Path,
    /// The directory the line starts in, when it is not that.
    pub directory: Option<&'a str>,
    pub dialect: Dialect,
    /// Whether a checkpoint has a file as it was before the turn.
    pub held: &'a dyn Fn(&str) -> bool,
}

/// What `line` removes, replaces or makes. A program whose words do not say it completely
/// is passed over.
pub fn named_by(line: &str, place: &Place<'_>) -> Named {
    let mut found = Finding {
        place,
        named: Named::default(),
        seen: 0,
    };
    let start = place.workspace.to_owned();
    let start = match place.directory {
        Some(directory) => found.resolve(&start, directory),
        None => start,
    };
    // A `cd` may fail or end with its subshell, so what comes after it may run in any of
    // the directories named so far.
    let mut directories = vec![start];
    for step in effects::of(line, place.dialect).unwrap_or_default() {
        let written = step.redirected.map(Effect::Write);
        for effect in step.program.iter().chain(&written) {
            for directory in directories.clone() {
                if let Effect::Enter(to) = effect {
                    directories.push(found.resolve(&directory, &to.path));
                } else {
                    found.effect(effect, &directory);
                }
            }
        }
        if step.changes_directory && !matches!(step.program, Some(Effect::Enter(_)))
            || directories.len() > MOST_DIRECTORIES
        {
            break;
        }
    }
    found.named
}

/// Whether a line may change files that its words do not name. Checks do not count: what
/// they write can be made again.
pub fn is_unclear(line: &str) -> bool {
    use rune_policy::checks::{reads_only, runs_check, runs_check_script};
    let steps = Dialect::of(&rune_exec::shell().0).and_then(|dialect| effects::of(line, dialect));
    let known = |step: &effects::Step| {
        let program = step.program.is_some() || step.ordinary;
        let bare = step.bare.as_deref();
        let checks = |bare: &str| runs_check(bare) || runs_check_script(bare);
        let waits = |bare: &str| bare.split_whitespace().next() == Some("sleep");
        let harmless = |bare: &str| reads_only(bare) || checks(bare) || waits(bare);
        step.redirected.is_some() && (program || bare.is_some_and(harmless))
    };
    !reads_only(line) && !steps.is_some_and(|steps| steps.iter().all(known))
}

struct Finding<'a> {
    place: &'a Place<'a>,
    named: Named,
    seen: usize,
}

impl Finding<'_> {
    /// Where a path leads, seen from a directory. What it names is not followed when it is
    /// a link; the folders before it are.
    fn resolve(&self, directory: &Utf8Path, raw: &str) -> Utf8PathBuf {
        let drive =
            (self.place.dialect == Dialect::Posix).then(|| rune_policy::reach::from_bash(raw));
        let mut path = Utf8PathBuf::new();
        for part in directory.join(drive.as_deref().unwrap_or(raw)).components() {
            match part {
                Utf8Component::CurDir => {}
                Utf8Component::ParentDir => {
                    path = spelled(&path);
                    path.pop();
                }
                part => path.push(part),
            }
        }
        if path.is_symlink()
            && let (Some(folder), Some(name)) = (path.parent(), path.file_name())
        {
            return spelled(folder).join(name);
        }
        spelled(&path)
    }

    /// The name a path has here.
    fn name(&self, path: &Utf8Path) -> String {
        path.strip_prefix(self.place.workspace).map_or_else(
            |_| path.to_string(),
            |inside| inside.as_str().replace('\\', "/"),
        )
    }

    /// The places the operands name, patterns replaced by what they match.
    fn each(&self, directory: &Utf8Path, operands: &[Operand]) -> Vec<Utf8PathBuf> {
        let mut found = Vec::new();
        for operand in operands {
            if !operand.pattern {
                found.push(self.resolve(directory, &operand.path));
                continue;
            }
            let mut folders = vec![directory.to_owned()];
            for part in operand.path.split('/').filter(|part| !part.is_empty()) {
                let mut next = Vec::new();
                for folder in &folders {
                    if !part.contains(['*', '?']) {
                        next.push(folder.join(part));
                        continue;
                    }
                    let names = folder.read_dir_utf8().into_iter().flatten().flatten();
                    next.extend(
                        names
                            .filter(|entry| {
                                let name = entry.file_name();
                                !name.starts_with('.') && glob_match(part, name)
                            })
                            .map(|entry| entry.path().to_owned())
                            .take(MOST_FILES),
                    );
                }
                folders = next;
            }
            let paths = folders
                .iter()
                .filter(|path| path.symlink_metadata().is_ok());
            found.extend(paths.map(|path| self.resolve(directory, path.as_str())));
        }
        found
    }

    fn effect(&mut self, effect: &Effect, directory: &Utf8Path) {
        match effect {
            Effect::Remove(paths) => {
                for path in self.each(directory, paths) {
                    self.goes(&path, None);
                }
            }
            Effect::Move(from, to) | Effect::Copy(from, to) => {
                let copied = matches!(effect, Effect::Copy(..));
                let target = self.resolve(directory, &to.path);
                // `cp -r a/. b` copies what is in the folder and not the folder.
                let content = copied && from.iter().any(|from| from.path.ends_with(['/', '.']));
                for source in self.each(directory, from) {
                    if let Some(name) = source.file_name().filter(|_| target.is_dir()) {
                        self.arrives(&source, &target.join(name), copied);
                    }
                    if content || !target.is_dir() {
                        self.arrives(&source, &target, copied);
                    }
                }
            }
            Effect::Write(paths) | Effect::Create(paths) => {
                for path in self.each(directory, paths) {
                    if !path.is_dir() {
                        // Through a link the file it leads to is written.
                        self.add(&spelled(&path));
                    }
                }
            }
            Effect::RemoveEmpty(_)
            | Effect::MakeExecutable(_)
            | Effect::End(_)
            | Effect::Enter(_) => {}
        }
    }

    /// Lists what a source that is moved or copied leaves behind, and what it becomes.
    fn arrives(&mut self, source: &Utf8Path, to: &Utf8Path, copied: bool) {
        let (files, missed) = (self.named.files.len(), self.named.missed.len());
        let arrivals = self.goes(source, Some(to));
        let why = self
            .named
            .missed
            .get(missed)
            .map(|missed| missed.why.clone());
        if copied {
            // It stays. Something changes only where it arrives.
            self.named.files.truncate(files);
            self.named.missed.truncate(missed);
        }
        self.named.files.extend(arrivals);
        if let Some(why) = why {
            self.miss(to, &why);
        }
    }

    fn add(&mut self, path: &Utf8Path) {
        self.named.files.push(self.name(path));
    }

    /// Lists what is at `path` and below it, and returns the names its files get when it
    /// goes `to` another place.
    fn goes(&mut self, path: &Utf8Path, to: Option<&Utf8Path>) -> Vec<String> {
        let mut arrive = Vec::new();
        let Ok(meta) = path.symlink_metadata() else {
            return arrive;
        };
        if !meta.is_dir() {
            self.add(path);
            arrive.extend(to.map(|to| self.name(to)));
            return arrive;
        }
        let of_git = |path: &Utf8Path| {
            path.components()
                .any(|part| names_git_directory(part.as_str()))
        };
        if of_git(Utf8Path::new(&self.name(path))) {
            self.miss(path, "git keeps its own files there");
            return arrive;
        }
        let mut waiting = vec![path.to_owned()];
        while let Some(folder) = waiting.pop() {
            let Ok(entries) = folder.read_dir_utf8() else {
                self.miss(&folder, "it could not be looked at");
                continue;
            };
            let mut inside = Vec::new();
            for entry in entries.flatten() {
                inside.push(entry);
                self.seen = self.seen.saturating_add(1);
                if self.seen > MOST_SEEN {
                    break;
                }
            }
            let names = || inside.iter().map(camino::Utf8DirEntry::file_name);
            if names().any(names_git_directory) {
                self.miss(&folder, "it is a repository of its own");
                continue;
            }
            // One that the project keeps itself is in a checkpoint.
            let held = || {
                let mut files = inside.iter().map(|entry| self.name(entry.path()));
                files.any(|name| (self.place.held)(&name))
            };
            let made = folder
                .file_name()
                .is_some_and(|name| MADE_AGAIN.contains(&name))
                || names().any(|name| MADE_AGAIN_BY.contains(&name));
            if made && !held() {
                self.miss(&folder, CAN_BE_MADE);
                continue;
            }
            for entry in inside {
                if self.seen > MOST_SEEN || self.named.files.len() >= MOST_FILES {
                    self.miss(path, &format!("it has more than {MOST_FILES} files"));
                    return arrive;
                }
                // A link to a folder is not one here.
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    waiting.push(entry.into_path());
                    continue;
                }
                // Of a whole folder, that is most of them.
                if !(self.place.held)(&self.name(entry.path())) {
                    self.add(entry.path());
                }
                if let Some(to) = to
                    && let Ok(below) = entry.path().strip_prefix(path)
                {
                    arrive.push(self.name(&to.join(below)));
                }
            }
        }
        arrive
    }

    /// Notes a folder of which nothing, or nothing more, is kept.
    fn miss(&mut self, folder: &Utf8Path, why: &str) {
        self.named.missed.push(Missed {
            path: format!("{}/", self.name(folder)),
            why: why.to_owned(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A project with a folder of each kind, and a file beside it.
    fn project() -> (tempfile::TempDir, Utf8PathBuf) {
        let dir = tempfile::tempdir().expect("directory");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_owned()).expect("utf8");
        let work = spelled(&root).join("work");
        for path in [
            "app.py",
            "a.local",
            "data/one.csv",
            "data/deep/two.csv",
            "data/repo/.git/config",
            "data/repo/work.py",
            "web/node_modules/x/index.js",
            "web/page.js",
            "cache/CACHEDIR.TAG",
            "vendored/node_modules/kept.js",
            "../top.txt",
        ] {
            let path = work.join(path);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("folders");
            std::fs::write(path, "x").expect("file");
        }
        (dir, work)
    }

    /// What a line names, the folders that cannot be kept after a bar.
    fn named(work: &Utf8Path, line: &str) -> String {
        let named = named_by(
            line,
            &Place {
                workspace: work,
                directory: None,
                dialect: Dialect::Posix,
                held: &|file| file == "vendored/node_modules/kept.js" || file == "web/page.js",
            },
        );
        let mut files = named.files;
        files.sort_unstable();
        files.dedup();
        let missed = named.missed.iter().map(|missed| format!("| {missed:?}"));
        let missed = missed.map(|missed| missed.replace("Missed ", ""));
        let all: Vec<String> = files.into_iter().chain(missed).collect();
        all.join(" ")
    }

    #[test]
    fn a_line_names_all_it_removes_replaces_and_makes() {
        let (_dir, work) = project();
        let top = work.with_file_name("top.txt");
        let missed = |path: &str, why: &str| format!("| {{ path: {path:?}, why: {why:?} }}");
        let repository = missed("data/repo/", "it is a repository of its own");
        for (line, expected) in [
            ("rm a.local", "a.local".to_owned()),
            (
                "cd web && rm page.js; echo x > out.log",
                "out.log web/out.log web/page.js".to_owned(),
            ),
            (
                "rm -rf data",
                format!("data/deep/two.csv data/one.csv {repository}"),
            ),
            ("rm data/*.csv", "data/one.csv".to_owned()),
            ("rm -rf web", missed("web/node_modules/", CAN_BE_MADE)),
            ("rm -rf cache", missed("cache/", CAN_BE_MADE)),
            // The project keeps these itself.
            ("rm -rf vendored", String::new()),
            ("rm -rf .git", String::new()),
            ("echo x > ../top.txt", top.to_string()),
            (
                "mv data/deep deeper",
                "data/deep/two.csv deeper/two.csv".to_owned(),
            ),
            ("cp a.local data", "data/a.local".to_owned()),
            (
                "cp -r data/deep/. data",
                "data/deep/two.csv data/two.csv".to_owned(),
            ),
            (
                if cfg!(target_os = "macos") {
                    "sed -i '' s/x/y/ a.local && touch b.local"
                } else {
                    "sed -i s/x/y/ a.local && touch b.local"
                },
                "a.local b.local".to_owned(),
            ),
            ("python gen.py; rm $X", String::new()),
        ] {
            assert_eq!(named(&work, line), expected, "{line}");
        }
        let lines = "rm -rf data/repo/.git; mv data/repo moved";
        let expected = [
            missed("data/repo/.git/", "git keeps its own files there"),
            missed("data/repo/", "it is a repository of its own"),
            missed("moved/", "it is a repository of its own"),
        ];
        assert_eq!(named(&work, lines), expected.join(" "));
    }

    #[test]
    fn a_script_may_do_what_its_line_does_not_say() {
        if Dialect::of(&rune_exec::shell().0) != Some(Dialect::Posix) {
            return;
        }
        for (line, expected) in [
            ("ls -la | grep x", false),
            ("cargo test && rm -f a.txt; echo x > b.txt", false),
            ("sleep 5; git add -A", false),
            ("cd web && mkdir out", false),
            ("python gen.py", true),
            ("git clean -fdx", true),
            ("rm $FILES", true),
            ("echo x > $FILE", true),
        ] {
            assert_eq!(is_unclear(line), expected, "{line}");
        }
    }

    #[test]
    fn of_a_folder_with_too_many_files_the_first_are_kept_and_it_is_named() {
        let (_dir, work) = project();
        for index in 0..MOST_FILES + 20 {
            std::fs::write(work.join(format!("data/deep/{index}")), "").expect("file");
        }
        let place = Place {
            workspace: &work,
            directory: None,
            dialect: Dialect::Posix,
            held: &|_| false,
        };
        let named = named_by("rm -rf data/deep", &place);
        assert_eq!(named.files.len(), MOST_FILES);
        assert_eq!(named.missed.len(), 1);
        assert_eq!(named.missed[0].path, "data/deep/");
        assert_eq!(named.missed[0].why, "it has more than 5000 files");
    }
}

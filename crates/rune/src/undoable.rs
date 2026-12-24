//! Which commands of a line need nobody's approval because undo can take them
//! back, or because there is nothing to take back.
//!
//! `rune_policy::effects` says which paths a command changes. This module looks
//! at those paths on disk and lists the files whose content the command would
//! destroy; a checkpoint must then hold each of them. Everything unclear leaves
//! the command to be approved as before: a path outside the project, a link, a
//! file a rule protects, a folder with too many files to look at.

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use camino::{Utf8Component, Utf8Path, Utf8PathBuf};
use rune_policy::decision::Outcome;
use rune_policy::effects::{self, Dialect, Effect, Operand, Step};
use rune_policy::rules::{RuleSet, glob_match};
use rune_session::shadow::names_git_directory;

/// Most files one line may touch. Beyond it nobody could say what undo would
/// have to bring back.
const MAX_FILES: usize = 2_000;

/// Most directories a line with several `cd` may turn out to run in.
const MAX_DIRECTORIES: usize = 16;

/// The files this process let commands write in the temporary folder, each with
/// the time. Models put their own scripts there, and take them away again.
static SCRATCH: Mutex<BTreeMap<Utf8PathBuf, SystemTime>> = Mutex::new(BTreeMap::new());

/// How far the clock of a file system may be behind ours.
const CLOCK_SLACK: Duration = Duration::from_secs(2);

/// Where a line would run and what applies there.
pub struct Place<'a> {
    /// The project directory.
    pub workspace: &'a Utf8Path,
    /// The directory the line starts in, when it is not the project's.
    pub directory: Option<&'a str>,
    /// The permission rules in force.
    pub rules: &'a RuleSet,
    /// How the shell reads the line.
    pub dialect: Dialect,
    /// Folders of this program's own, which hold the checkpoints among others.
    pub own: &'a [Utf8PathBuf],
    /// Whether this session started the process with this id.
    pub started: &'a dyn Fn(u32) -> bool,
}

/// What one command of a line is, as far as approving it goes.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Standing {
    /// A rule allows it.
    Allowed,
    /// There is nothing to take back, for this reason.
    Harmless(&'static str),
    /// Undo takes it back when a checkpoint holds these files, whose content it
    /// destroys. With none, it only creates files.
    Undoable(Vec<String>),
    /// It only adds to what the project holds, which is enough where a sandbox
    /// keeps it from everything else.
    Ordinary,
    /// It is to be judged as any other command. The reason says why it is not
    /// one of the above, when it could have been.
    Open(Option<String>),
}

/// One command of a line and its standing.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Judged {
    /// The command as written.
    pub raw: String,
    /// What it is.
    pub standing: Standing,
    /// Why only a person may approve it when its standing is open.
    pub consequence: Option<&'static str>,
}

/// Judges each command of a line, or returns `None` when the line cannot be
/// followed.
pub fn judge(line: &str, place: &Place<'_>) -> Option<Vec<Judged>> {
    let steps = effects::of(line, place.dialect)?;
    let mut directories = Vec::new();
    match place.directory {
        None => directories.push(String::new()),
        Some(raw) => match place.locate("", raw) {
            Ok(Located {
                path,
                kind: Kind::Directory,
            }) => directories.push(path),
            // The project itself, under some spelling.
            Err(Refused::Root) => directories.push(String::new()),
            _ => return None,
        },
    }
    // A `cd` may fail, or run in a subshell that ends before the next command,
    // so later commands may start in any of the directories named so far.
    let mut directories = Some(directories);
    let mut judged = Vec::with_capacity(steps.len());
    for step in &steps {
        let standing = place.standing(step, directories.as_deref());
        if step.changes_directory {
            directories = directories.and_then(|known| place.entered(step, known));
        }
        judged.push(Judged {
            raw: step.raw.clone(),
            standing,
            consequence: step.consequence,
        });
    }
    Some(judged)
}

/// What a path names.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Missing,
    File,
    Directory,
}

/// A path inside the project, relative to it, with `/` between its parts.
#[derive(Clone, PartialEq, Eq, Debug)]
struct Located {
    path: String,
    kind: Kind,
}

/// Why a path is not one undo can answer for.
#[derive(Clone, PartialEq, Eq, Debug)]
enum Refused {
    /// It is the project directory.
    Root,
    /// For this reason.
    Because(String),
}

impl From<Refused> for String {
    fn from(refused: Refused) -> Self {
        match refused {
            Refused::Root => "it names the project directory itself".to_owned(),
            Refused::Because(why) => why,
        }
    }
}

fn because<T>(why: String) -> Result<T, Refused> {
    Err(Refused::Because(why))
}

/// The files a command destroys, collected while its paths are looked at.
#[derive(Default)]
struct Lost {
    files: Vec<String>,
}

impl Lost {
    fn add(&mut self, file: String) -> Result<(), String> {
        if !self.files.contains(&file) {
            if self.files.len() >= MAX_FILES {
                return Err(too_many());
            }
            self.files.push(file);
        }
        Ok(())
    }
}

fn too_many() -> String {
    format!("it touches more than {MAX_FILES} files")
}

impl Place<'_> {
    fn standing(&self, step: &Step, directories: Option<&[String]>) -> Standing {
        let Some(bare) = &step.bare else {
            return Standing::Open(None);
        };
        // Without a redirection the program is all there is; with one, both
        // parts have to be answered for.
        let allowed = bare.is_empty()
            || self
                .rules
                .evaluate_in_workspace("shell", bare, Outcome::Ask, self.workspace)
                .outcome
                == Outcome::Allow;
        let writes = step
            .redirected
            .as_ref()
            .is_none_or(|files| !files.is_empty());
        if allowed && !writes {
            return Standing::Allowed;
        }
        let mut standing = match (&step.program, allowed) {
            (_, true) => Standing::Undoable(Vec::new()),
            (None, false) if step.ordinary && !writes => return Standing::Ordinary,
            (None, false) => return Standing::Open(None),
            (Some(effect), false) => match self.effect(effect, directories) {
                Ok(standing) => standing,
                Err(why) => return Standing::Open(Some(why)),
            },
        };
        if writes {
            let Some(files) = &step.redirected else {
                return Standing::Open(Some("the file it writes is not named plainly".to_owned()));
            };
            match self.effect(&Effect::Write(files.clone()), directories) {
                Ok(Standing::Undoable(more)) => {
                    let mut lost = match standing {
                        Standing::Undoable(lost) => lost,
                        _ => Vec::new(),
                    };
                    lost.extend(more);
                    standing = Standing::Undoable(lost);
                }
                Ok(_) => {}
                Err(why) => return Standing::Open(Some(why)),
            }
        }
        standing
    }

    /// The directories later commands may start in after `step`, or `None` when
    /// that is not known.
    fn entered(&self, step: &Step, mut known: Vec<String>) -> Option<Vec<String>> {
        let Some(Effect::Enter(target)) = &step.program else {
            return None;
        };
        // With it set, `cd src` may go to a `src` somewhere else.
        if std::env::var_os("CDPATH").is_some() {
            return None;
        }
        for from in known.clone() {
            let path = match self.locate(&from, &target.path) {
                // One that is missing now may be made by an earlier command.
                Ok(located) => located.path,
                Err(Refused::Root) => String::new(),
                Err(Refused::Because(_)) => return None,
            };
            if !known.contains(&path) {
                known.push(path);
            }
        }
        (known.len() <= MAX_DIRECTORIES).then_some(known)
    }

    fn effect(&self, effect: &Effect, directories: Option<&[String]>) -> Result<Standing, String> {
        if let Effect::End(ids) = effect {
            return match ids.iter().find(|id| !(self.started)(**id)) {
                Some(id) => Err(format!("this session did not start process {id}")),
                None => Ok(Standing::Harmless("it ends what this session started")),
            };
        }
        let Some(directories) = directories else {
            return Err("the directory it runs in is not known".to_owned());
        };
        let mut lost = Lost::default();
        for directory in directories {
            match effect {
                Effect::Remove(paths) => {
                    for located in self.each(directory, &self.beside_scratch(paths, false))? {
                        self.lose(&located, &mut lost)?;
                    }
                }
                Effect::RemoveEmpty(paths) => {
                    self.each(directory, paths)?;
                }
                Effect::Move(from, to) => {
                    for source in self.each(directory, from)? {
                        self.lose(&source, &mut lost)?;
                        self.arrives(directory, &source, to, false, &mut lost)?;
                    }
                }
                Effect::Copy(from, to) => {
                    for source in self.each(directory, from)? {
                        self.arrives(directory, &source, to, true, &mut lost)?;
                    }
                }
                Effect::Write(paths) => {
                    for located in self.each(directory, &self.beside_scratch(paths, true))? {
                        self.overwrite(&located, &mut lost)?;
                    }
                }
                Effect::Create(paths) => {
                    for located in self.each(directory, paths)? {
                        if located.kind == Kind::Missing {
                            self.permitted(&located.path)?;
                        }
                    }
                }
                Effect::MakeExecutable(paths) => {
                    for located in self.each(directory, paths)? {
                        if located.kind == Kind::Directory {
                            return Err(format!("`{}` is a folder", located.path));
                        }
                        self.permitted(&located.path)?;
                    }
                }
                Effect::Enter(_) | Effect::End(_) => {}
            }
        }
        Ok(match effect {
            Effect::RemoveEmpty(_) => Standing::Harmless("it removes only empty folders"),
            Effect::MakeExecutable(_) => Standing::Harmless("it only lets a project file be run"),
            Effect::Enter(_) => Standing::Harmless("it only changes directory"),
            _ => Standing::Undoable(lost.files),
        })
    }

    /// The operands but for files of this process in the temporary folder: with
    /// `writes` one that is new there becomes such a file, and one that is can be
    /// written again or removed. Nothing of anybody else is lost with it.
    fn beside_scratch(&self, operands: &[Operand], writes: bool) -> Vec<Operand> {
        let mut known = SCRATCH.lock().unwrap_or_else(PoisonError::into_inner);
        let mut others = Vec::new();
        for operand in operands {
            let Some(path) = self.temporary(operand) else {
                others.push(operand.clone());
                continue;
            };
            let own = match std::fs::symlink_metadata(&path) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    if writes {
                        known.insert(path, SystemTime::now());
                    }
                    true
                }
                Ok(meta) => known.get(&path).is_some_and(|since| {
                    let from = since.checked_sub(CLOCK_SLACK).unwrap_or(*since);
                    meta.is_file() && meta.modified().is_ok_and(|changed| changed >= from)
                }),
                Err(_) => false,
            };
            if !own {
                others.push(operand.clone());
            }
        }
        others
    }

    /// The file in the temporary folder that an absolute path names, unless it is
    /// in the project as well.
    fn temporary(&self, operand: &Operand) -> Option<Utf8PathBuf> {
        if operand.pattern || self.locate("", &operand.path).is_ok() {
            return None;
        }
        let folder = Utf8PathBuf::from_path_buf(std::env::temp_dir()).ok()?;
        // Git Bash has the user's temporary folder at `/tmp`.
        let path = match operand.path.strip_prefix("/tmp/") {
            Some(rest) if cfg!(windows) && self.dialect == Dialect::Posix => folder.join(rest),
            _ => Utf8PathBuf::from(rune_policy::reach::from_bash(&operand.path)),
        };
        let plain = path
            .components()
            .all(|part| !matches!(part, Utf8Component::ParentDir));
        if !plain || !path.is_absolute() {
            return None;
        }
        // Where the folder really is, so that no link leads out of it. A Mac has
        // one for each user, and commands name the common one all the same.
        let parent = path.parent()?.canonicalize_utf8().ok()?;
        let common = cfg!(unix).then(|| Utf8PathBuf::from("/tmp"));
        [Some(folder), common]
            .into_iter()
            .flatten()
            .filter_map(|folder| folder.canonicalize_utf8().ok())
            .any(|folder| parent.starts_with(folder))
            .then(|| parent.join(path.file_name().unwrap_or_default()))
    }

    /// Every path the operands name, patterns replaced by what they match.
    fn each(&self, directory: &str, operands: &[Operand]) -> Result<Vec<Located>, String> {
        let mut found = Vec::new();
        for operand in operands {
            if operand.pattern {
                for path in self.matches(directory, &operand.path)? {
                    found.push(self.locate(directory, &path)?);
                }
            } else {
                found.push(self.locate(directory, &operand.path)?);
            }
            if found.len() > MAX_FILES {
                return Err(too_many());
            }
        }
        Ok(found)
    }

    /// Notes that what a path names is gone afterwards.
    fn lose(&self, located: &Located, lost: &mut Lost) -> Result<(), String> {
        match located.kind {
            Kind::Missing => Ok(()),
            Kind::File => {
                self.permitted(&located.path)?;
                lost.add(located.path.clone())
            }
            Kind::Directory => {
                for file in self.files_under(&located.path)? {
                    self.permitted(&file)?;
                    lost.add(file)?;
                }
                Ok(())
            }
        }
    }

    /// Notes that a file is written over where it lies.
    fn overwrite(&self, located: &Located, lost: &mut Lost) -> Result<(), String> {
        match located.kind {
            Kind::Missing => self.permitted(&located.path),
            Kind::File => {
                // Its other name, which may lie anywhere, changes with it.
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt as _;
                    let path = self.workspace.join(&located.path);
                    if std::fs::symlink_metadata(&path).map_or(true, |meta| meta.nlink() > 1) {
                        return Err(format!("`{}` has another name", located.path));
                    }
                }
                self.lose(located, lost)
            }
            // The program refuses to write a folder.
            Kind::Directory => Ok(()),
        }
    }

    /// Notes what lies where a source is moved or copied to.
    fn arrives(
        &self,
        directory: &str,
        source: &Located,
        to: &Operand,
        copied: bool,
        lost: &mut Lost,
    ) -> Result<(), String> {
        let target = match self.locate(directory, &to.path) {
            Ok(target) => target,
            Err(Refused::Root) => Located {
                path: String::new(),
                kind: Kind::Directory,
            },
            Err(refused) => return Err(refused.into()),
        };
        let name = source.path.rsplit('/').next().unwrap_or(&source.path);
        let inside = join(&target.path, name);
        // A target that is missing now may be a folder by then.
        let mut arrivals = match target.kind {
            Kind::File => vec![target.path.clone()],
            Kind::Directory => vec![inside],
            Kind::Missing => vec![target.path.clone(), inside],
        };
        let files = match source.kind {
            Kind::Missing => return Ok(()),
            Kind::File => vec![String::new()],
            Kind::Directory => {
                // One `cp` copies `a/` as the folder and another as its content.
                if copied && !arrivals.contains(&target.path) {
                    arrivals.push(target.path);
                }
                self.files_under(&source.path)?
                    .iter()
                    .filter_map(|file| {
                        file.strip_prefix(&source.path)
                            .map(|rest| rest.trim_start_matches('/').to_owned())
                    })
                    .collect()
            }
        };
        for arrival in &arrivals {
            for file in &files {
                let path = join(arrival, file);
                let located = self.locate("", &path)?;
                if copied {
                    self.overwrite(&located, lost)?;
                } else if located.kind == Kind::Missing {
                    self.permitted(&located.path)?;
                } else if located.kind == Kind::File {
                    self.lose(&located, lost)?;
                }
            }
        }
        Ok(())
    }

    /// Whether the rules let a file tool change this file without asking.
    fn permitted(&self, path: &str) -> Result<(), String> {
        let asked = ["write_file", "edit_file"].iter().any(|tool| {
            self.rules
                .evaluate_in_workspace(tool, path, Outcome::Ask, self.workspace)
                .outcome
                != Outcome::Allow
        });
        if asked {
            return Err(format!("a rule protects `{path}`"));
        }
        Ok(())
    }

    /// Finds what a path names, refusing one that leaves the project, passes a
    /// link, or belongs to a repository or to this program.
    fn locate(&self, directory: &str, raw: &str) -> Result<Located, Refused> {
        let outside = || because(format!("`{raw}` is outside the project"));
        if cfg!(windows) && has_a_second_spelling(raw) {
            return because(format!("`{raw}` has more than one meaning on Windows"));
        }
        // `/c/work` is how Git Bash writes `C:/work`, and models take it over.
        let drive = (self.dialect == Dialect::Posix).then(|| rune_policy::reach::from_bash(raw));
        let given = Utf8Path::new(drive.as_deref().unwrap_or(raw));
        let mut parts: Vec<&str> = directory
            .split('/')
            .filter(|part| !part.is_empty())
            .collect();
        let rest = if given.is_absolute() || given.has_root() {
            parts.clear();
            let real = self.workspace.canonicalize_utf8().ok();
            let real = real.as_deref().map(without_verbatim);
            let Some(rest) = [Some(self.workspace), real.as_deref()]
                .into_iter()
                .flatten()
                .find_map(|root| given.strip_prefix(root).ok())
            else {
                return outside();
            };
            rest
        } else {
            given
        };
        for component in rest.components() {
            match component {
                Utf8Component::CurDir => {}
                Utf8Component::ParentDir => {
                    // `..` of a link is not where the name before it says.
                    self.refuse_link(&parts, raw)?;
                    if parts.pop().is_none() {
                        return outside();
                    }
                }
                Utf8Component::Normal(name) => {
                    if names_git_directory(name) {
                        return because(format!("`{raw}` belongs to a git repository"));
                    }
                    parts.push(name);
                }
                Utf8Component::Prefix(_) | Utf8Component::RootDir => return outside(),
            }
        }
        if parts.is_empty() {
            return Err(Refused::Root);
        }
        let mut at = self.workspace.to_owned();
        let mut kind = Kind::Directory;
        for (index, part) in parts.iter().enumerate() {
            at.push(part);
            kind = match std::fs::symlink_metadata(&at) {
                Ok(meta) if meta.is_symlink() => {
                    return because(format!("`{raw}` is or passes a link"));
                }
                Ok(meta) if meta.is_dir() => Kind::Directory,
                Ok(meta) if meta.is_file() => Kind::File,
                Ok(_) => return because(format!("`{raw}` is not an ordinary file")),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Kind::Missing,
                Err(err) => return because(format!("`{raw}` could not be looked at: {err}")),
            };
            // Nothing is below a file or below what is missing.
            if kind != Kind::Directory && index.saturating_add(1) < parts.len() {
                kind = Kind::Missing;
                break;
            }
        }
        // `rm tool` removes `tool.exe` in the bash that runs on Windows.
        if cfg!(windows)
            && kind == Kind::Missing
            && ["exe", "lnk"]
                .iter()
                .any(|ending| Utf8PathBuf::from(format!("{at}.{ending}")).exists())
        {
            return because(format!("`{raw}` may name a program of that name"));
        }
        let path = parts.join("/");
        let whole = self.workspace.join(&path);
        if self
            .own
            .iter()
            .any(|own| own.starts_with(&whole) || whole.starts_with(own))
        {
            return because(format!("`{raw}` holds Rune's own files"));
        }
        Ok(Located { path, kind })
    }

    fn refuse_link(&self, parts: &[&str], raw: &str) -> Result<(), Refused> {
        let mut at = self.workspace.to_owned();
        for part in parts {
            at.push(part);
            if std::fs::symlink_metadata(&at).is_ok_and(|meta| meta.is_symlink()) {
                return because(format!("`{raw}` is or passes a link"));
            }
        }
        Ok(())
    }

    /// Every file below a folder of the project.
    fn files_under(&self, folder: &str) -> Result<Vec<String>, String> {
        let mut files = Vec::new();
        let mut waiting = vec![folder.to_owned()];
        let mut seen = 0_usize;
        while let Some(folder) = waiting.pop() {
            for (name, kind) in self.entries(&folder)? {
                let path = join(&folder, &name);
                if names_git_directory(&name) {
                    return Err(format!("`{path}` is a git repository"));
                }
                seen = seen.saturating_add(1);
                if seen > MAX_FILES {
                    return Err(too_many());
                }
                match kind {
                    Kind::Directory => waiting.push(path),
                    _ => files.push(path),
                }
            }
        }
        files.sort_unstable();
        Ok(files)
    }

    /// The names in a folder, refusing links and anything not a file or folder.
    fn entries(&self, folder: &str) -> Result<Vec<(String, Kind)>, String> {
        let shown = if folder.is_empty() { "." } else { folder };
        let unread = |err: std::io::Error| format!("`{shown}` could not be listed: {err}");
        let mut entries = Vec::new();
        for entry in std::fs::read_dir(self.workspace.join(folder)).map_err(unread)? {
            let entry = entry.map_err(unread)?;
            let Ok(name) = entry.file_name().into_string() else {
                return Err(format!("`{shown}` holds a name that is not text"));
            };
            let file_type = entry.file_type().map_err(unread)?;
            let kind = if file_type.is_symlink() {
                return Err(format!("`{}` is a link", join(folder, &name)));
            } else if file_type.is_dir() {
                Kind::Directory
            } else if file_type.is_file() {
                Kind::File
            } else {
                return Err(format!("`{}` is not an ordinary file", join(folder, &name)));
            };
            entries.push((name, kind));
        }
        Ok(entries)
    }

    /// What a pattern matches, as the shell expands it: names that start with a
    /// dot are left out.
    fn matches(&self, directory: &str, pattern: &str) -> Result<Vec<String>, String> {
        if pattern.starts_with(['/', '\\']) {
            return Err(format!("`{pattern}` is not looked for from the root"));
        }
        let mut found = vec![String::new()];
        for part in pattern.split('/').filter(|part| !part.is_empty()) {
            let mut next = Vec::new();
            for base in &found {
                if !part.contains(['*', '?']) {
                    next.push(join(base, part));
                    continue;
                }
                let folder = match self.locate(directory, if base.is_empty() { "." } else { base })
                {
                    Ok(located) if located.kind == Kind::Directory => located.path,
                    Ok(_) => continue,
                    Err(Refused::Root) => String::new(),
                    Err(refused) => return Err(refused.into()),
                };
                for entry in std::fs::read_dir(self.workspace.join(&folder))
                    .map_err(|err| format!("`{pattern}` could not be expanded: {err}"))?
                {
                    let name = entry
                        .ok()
                        .and_then(|entry| entry.file_name().into_string().ok())
                        .ok_or_else(|| format!("`{pattern}` may match a name that is not text"))?;
                    if name.starts_with('.') || !glob_match(part, &name) {
                        continue;
                    }
                    if base.is_empty() && name.starts_with('-') {
                        return Err(format!("`{name}` would be read as an option"));
                    }
                    next.push(join(base, &name));
                }
                if next.len() > MAX_FILES {
                    return Err(too_many());
                }
            }
            // In the order the shell gives them, whatever order the disk has.
            next.sort_unstable();
            found = next;
        }
        Ok(found)
    }
}

fn join(folder: &str, name: &str) -> String {
    match (folder.is_empty(), name.is_empty()) {
        (true, _) => name.to_owned(),
        (_, true) => folder.to_owned(),
        _ => format!("{folder}/{name}"),
    }
}

/// Whether Windows opens another file than the path is spelled as: a stream
/// (`a.txt:x`), a short name (`GIT~1`), or a name whose last dots and spaces it
/// drops.
fn has_a_second_spelling(raw: &str) -> bool {
    let after_drive = raw
        .strip_prefix(|first: char| first.is_ascii_alphabetic())
        .and_then(|rest| rest.strip_prefix(':'))
        .filter(|rest| rest.starts_with(['/', '\\']))
        .unwrap_or(raw);
    after_drive.contains([':', '~'])
        || after_drive
            .split(['/', '\\'])
            .any(|part| part != "." && part != ".." && part.ends_with(['.', ' ']))
}

/// A resolved Windows path without its `\\?\` prefix.
pub fn without_verbatim(path: &Utf8Path) -> Utf8PathBuf {
    rune_core::paths::plain_spelling(path.as_str())
        .map_or_else(|| path.to_owned(), Utf8PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    use rune_core::config::PermissionMode;
    use rune_policy::decision::Layer;
    use rune_policy::rules::Rule;

    /// A project with ordinary, protected and awkward files.
    fn project() -> (tempfile::TempDir, Utf8PathBuf) {
        let dir = tempfile::tempdir().expect("directory");
        let root =
            Utf8PathBuf::from_path_buf(dir.path().canonicalize().expect("real")).expect("utf8");
        let work = without_verbatim(&root.join("work"));
        for (path, text) in [
            ("a.txt", "a"),
            ("b.txt", "b"),
            ("run.sh", "true"),
            ("src/one.rs", "1"),
            ("src/two.rs", "2"),
            ("src/deep/three.rs", "3"),
            ("dst/one.rs", "old"),
            (".envrc", "x"),
            (".github/workflows/ci.yml", "x"),
            (".git/config", "x"),
            ("vendor/lib/.git/config", "x"),
            ("vendor/lib/x.c", "x"),
        ] {
            let path = work.join(path);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("folders");
            std::fs::write(path, text).expect("file");
        }
        std::fs::write(root.join("outside.txt"), "x").expect("file");
        (dir, work)
    }

    fn rules() -> RuleSet {
        crate::permissions::builtin_rules(&PermissionMode::Auto)
    }

    /// The standing of the last command of a line, written short.
    fn standing(line: &str, work: &Utf8Path, rules: &RuleSet) -> String {
        let own = [work.join("state")];
        let place = Place {
            workspace: work,
            directory: None,
            rules,
            dialect: Dialect::Posix,
            own: &own,
            started: &|id| id == 4242,
        };
        let Some(judged) = judge(line, &place) else {
            return "not followed".to_owned();
        };
        match &judged.last().expect("a command").standing {
            Standing::Allowed => "allowed".to_owned(),
            Standing::Harmless(_) => "harmless".to_owned(),
            Standing::Undoable(files) if files.is_empty() => "creates".to_owned(),
            Standing::Undoable(files) => format!("needs {}", files.join(" ")),
            Standing::Ordinary => "ordinary".to_owned(),
            Standing::Open(None) => "open".to_owned(),
            Standing::Open(Some(why)) => format!("open: {why}"),
        }
    }

    #[test]
    fn a_change_to_ordinary_files_names_every_file_it_destroys() {
        let (_dir, work) = project();
        let rules = rules();
        for (line, expected) in [
            ("rm a.txt", "needs a.txt"),
            ("rm -f missing.txt", "creates"),
            ("rm a.txt b.txt", "needs a.txt b.txt"),
            (
                "rm -rf src",
                "needs src/deep/three.rs src/one.rs src/two.rs",
            ),
            ("rm src/*.rs", "needs src/one.rs src/two.rs"),
            ("rm ./src/../a.txt", "needs a.txt"),
            ("mv a.txt c.txt", "needs a.txt"),
            ("mv a.txt b.txt", "needs a.txt b.txt"),
            ("mv src/one.rs dst", "needs src/one.rs dst/one.rs"),
            ("cp a.txt c.txt", "creates"),
            ("cp src/one.rs dst/", "needs dst/one.rs"),
            ("cp -r src dst", "needs dst/one.rs"),
            ("echo hi > a.txt", "needs a.txt"),
            ("echo hi > new.txt", "creates"),
            ("echo hi >> a.txt", "needs a.txt"),
            ("cargo test > log.txt", "creates"),
            ("ls | tee a.txt", "needs a.txt"),
            ("mkdir -p out/deep", "creates"),
            ("touch a.txt new.txt", "creates"),
            ("chmod +x run.sh", "harmless"),
            ("kill 4242", "harmless"),
            ("kill -9 -- -4242", "harmless"),
            ("rmdir src", "harmless"),
            // `cd` may not have worked, so both places count.
            ("cd src && rm one.rs", "needs src/one.rs"),
            ("cd src && cd deep; rm three.rs", "needs src/deep/three.rs"),
            ("(cd src); rm a.txt", "needs a.txt"),
            ("ls", "allowed"),
            ("cd src", "allowed"),
        ] {
            assert_eq!(standing(line, &work, &rules), expected, "{line}");
        }
        let absolute = format!("rm '{}'", work.join("a.txt"));
        assert_eq!(standing(&absolute, &work, &rules), "needs a.txt");
        // As many models begin every command.
        let mut spellings = vec![work.as_str().replace('\\', "/")];
        if let Some((drive, rest)) = spellings[0].split_once(":/") {
            spellings.push(format!("/{}/{rest}", drive.to_ascii_lowercase()));
        }
        for project in &spellings {
            for (line, expected) in [
                ("rm -f a.txt && git status", "allowed"),
                ("rm -f a.txt", "needs a.txt"),
                ("cat > new.py <<'EOF'\nexcept A as e: rm /\nEOF", "creates"),
                ("cat > a.txt <<'EOF'\nx\nEOF", "needs a.txt"),
            ] {
                let line = format!("cd \"{project}\" && {line}");
                assert_eq!(standing(&line, &work, &rules), expected, "{line}");
            }
        }
    }

    #[test]
    fn a_file_of_ours_in_the_temporary_folder_can_go_again() {
        let (_dir, work) = project();
        let rules = rules();
        let folder = tempfile::tempdir().expect("folder");
        let name = |name: &str| {
            let path = folder.path().join(name);
            path.to_str().expect("UTF-8").replace('\\', "/")
        };
        let (own, others) = (name("own.py"), name("others.py"));
        std::fs::write(&others, "x").expect("file");
        let outside = |line: &str| standing(line, &work, &rules).contains("outside the project");
        assert_eq!(standing(&format!("rm '{own}'"), &work, &rules), "creates");
        let write = format!("cat > '{own}' <<'EOF'\nx\nEOF");
        assert_eq!(standing(&write, &work, &rules), "creates");
        std::fs::write(&own, "x").expect("file");
        for line in [write, format!("echo y > '{own}'"), format!("rm -f '{own}'")] {
            assert_eq!(standing(&line, &work, &rules), "creates", "{line}");
        }
        for line in [
            format!("rm '{others}'"),
            format!("echo x > '{others}'"),
            format!("rm '{own}' '{others}'"),
            format!("rm -rf '{}'", name("")),
            format!("rm '{}'", name("x/../others.py")),
            format!("rm {}", name("*.py")),
        ] {
            let found = standing(&line, &work, &rules);
            assert!(found.starts_with("open: "), "{line}: {found}");
        }
        // Older than the time we wrote it, so it is another file by now.
        let old = SystemTime::now() - Duration::from_secs(3_600);
        let file = std::fs::File::options().write(true).open(&own);
        file.expect("open").set_modified(old).expect("time");
        assert!(outside(&format!("rm '{own}'")));
        #[cfg(unix)]
        {
            let link = name("link");
            std::os::unix::fs::symlink(&work, &link).expect("link");
            assert_ne!(
                standing(&format!("rm '{link}/a.txt'"), &work, &rules),
                "creates"
            );
        }
    }

    #[test]
    fn a_change_undo_cannot_answer_for_stays_open() {
        let (dir, work) = project();
        std::fs::create_dir_all(work.join("state/checkpoints")).expect("state");
        std::fs::write(work.join("-rf"), "x").expect("file");
        let rules = rules();
        for (line, part) in [
            ("rm ../outside.txt", "outside the project"),
            ("rm /etc/hosts", "outside the project"),
            ("rm src/../../outside.txt", "outside the project"),
            ("cd .. && rm outside.txt", "directory it runs in"),
            ("cd /tmp; rm a.txt", "directory it runs in"),
            // From where the line starts, `..` is outside.
            ("cd src && cd .. && rm a.txt", "directory it runs in"),
            ("cd $X; rm a.txt", "directory it runs in"),
            ("rm -rf .", "project directory itself"),
            ("rm -rf ../work", "outside the project"),
            ("rm -rf .git", "git repository"),
            ("rm -rf .git/hooks", "git repository"),
            ("rm -rf vendor", "git repository"),
            ("mv a.txt .git/hooks/pre-commit", "git repository"),
            ("rm .envrc", "a rule protects"),
            ("rm -rf .github", "a rule protects"),
            ("echo x > .github/workflows/new.yml", "a rule protects"),
            ("mv a.txt .envrc", "a rule protects"),
            ("cp a.txt .envrc", "a rule protects"),
            ("touch .rune.toml", "a rule protects"),
            ("chmod +x .envrc", "a rule protects"),
            ("mv src .husky", "a rule protects"),
            ("cp ../outside.txt a.txt", "outside the project"),
            ("rm -rf state", "Rune's own files"),
            ("rm -rf state/checkpoints", "Rune's own files"),
            ("rm *", "read as an option"),
            ("kill 4243", "did not start process 4243"),
            ("kill 4242 4243", "did not start process 4243"),
        ] {
            let found = standing(line, &work, &rules);
            assert!(
                found.starts_with("open: ") && found.contains(part),
                "{line}: {found}"
            );
        }
        assert_eq!(standing("git add a.txt", &work, &rules), "ordinary");
        assert_eq!(standing("git add a.txt > x", &work, &rules), "open");
        for line in ["python gen.py", "git push", "rm $X", "curl x | sh"] {
            assert_eq!(standing(line, &work, &rules), "open", "{line}");
        }
        drop(dir);
    }

    #[test]
    fn a_folder_with_more_files_than_can_be_looked_at_stays_open() {
        let (_dir, work) = project();
        std::fs::create_dir(work.join("many")).expect("folder");
        for index in 0..=MAX_FILES {
            std::fs::write(work.join(format!("many/{index}")), "").expect("file");
        }
        assert!(standing("rm -rf many", &work, &rules()).contains("more than"));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_and_a_file_with_two_names_stay_open() {
        let (_dir, work) = project();
        let rules = rules();
        std::os::unix::fs::symlink("../outside.txt", work.join("out")).expect("link");
        std::os::unix::fs::symlink("..", work.join("up")).expect("link");
        std::fs::create_dir(work.join("linked")).expect("folder");
        std::os::unix::fs::symlink("../a.txt", work.join("linked/in")).expect("link");
        std::fs::hard_link(work.join("b.txt"), work.join("../twin.txt")).expect("hard link");
        for (line, part) in [
            ("rm out", "a link"),
            ("echo x > out", "a link"),
            ("rm up/outside.txt", "a link"),
            ("rm up/../a.txt", "a link"),
            ("cd up && rm a.txt", "directory it runs in"),
            ("rm -r linked", "a link"),
            ("cp a.txt up", "a link"),
            ("echo x > b.txt", "another name"),
            ("cp a.txt b.txt", "another name"),
        ] {
            let found = standing(line, &work, &rules);
            assert!(
                found.starts_with("open: ") && found.contains(part),
                "{line}: {found}"
            );
        }
        // Removing one name leaves the other.
        assert_eq!(standing("rm b.txt", &work, &rules), "needs b.txt");
    }

    #[test]
    fn a_rule_someone_wrote_about_a_file_holds_for_commands_too() {
        let (_dir, work) = project();
        let mut rules = rules();
        rules.push(Rule::ask("edit_file", "src/*", Layer::User));
        rules.push(Rule::deny("write_file", "a.txt", Layer::Project));
        assert!(standing("rm src/one.rs", &work, &rules).contains("a rule protects"));
        assert!(standing("rm -r src", &work, &rules).contains("a rule protects"));
        assert!(standing("rm a.txt", &work, &rules).contains("a rule protects"));
        assert_eq!(standing("rm b.txt", &work, &rules), "needs b.txt");
    }

    #[test]
    fn windows_spellings_of_another_file_are_told() {
        for raw in [
            "a.txt:stream",
            "GIT~1/hooks",
            "secret./x",
            "a.txt ",
            "C:a.txt",
        ] {
            assert!(has_a_second_spelling(raw), "{raw}");
        }
        for raw in ["a.txt", "../a", "./a", "C:/work/a.txt", r"C:\work\a.txt"] {
            assert!(!has_a_second_spelling(raw), "{raw}");
        }
    }
}

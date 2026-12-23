//! What a contained command is given: folders to change, folders to read, and
//! the variables that make tools work with them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use camino::{Utf8Path, Utf8PathBuf};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::paths::{home_directory, plain_spelling};

use crate::command::PreparedCommand;
use crate::sandbox::{PolicyPaths, SandboxPolicy, masked_paths, protected_paths};

/// Credential locations under the home directory that only Windows has, beside
/// the ones every system shares.
const WINDOWS_CREDENTIALS: &[&str] = &[
    ".npmrc",
    ".pypirc",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    "AppData/Roaming/GitHub CLI",
    "AppData/Roaming/gcloud",
    "AppData/Roaming/gnupg",
    "AppData/Roaming/NuGet",
];

/// Variables that name a toolchain's folder, which its programs read.
const TOOL_FOLDERS: &[&str] = &[
    "RUSTUP_HOME",
    "JAVA_HOME",
    "GOROOT",
    "DOTNET_ROOT",
    "NVM_HOME",
    "VIRTUAL_ENV",
    "CONDA_PREFIX",
];

/// Files and folders under the home directory that tools read: who the user is
/// for git, the Rust toolchains, and packages Python installed for the user.
const READ_IN_HOME: &[&str] = &[
    ".gitconfig",
    ".config/git",
    ".rustup",
    "AppData/Roaming/Python",
];

/// Where each package manager keeps its downloads: the variable that moves
/// them, the real place under the home directory, and the one in Rune's folder.
const CACHES: &[(&str, &str, &str)] = &[
    ("npm_config_cache", "AppData/Local/npm-cache", "npm"),
    ("PIP_CACHE_DIR", "AppData/Local/pip/Cache", "pip"),
    ("UV_CACHE_DIR", "AppData/Local/uv/cache", "uv"),
    ("GOCACHE", "AppData/Local/go-build", "go-build"),
    ("GOMODCACHE", "go/pkg/mod", "go-mod"),
    ("NUGET_PACKAGES", ".nuget/packages", "nuget"),
    ("CARGO_HOME", ".cargo", "cargo"),
];

/// What tools obey in the folder commands of every project share, beside the
/// downloads there: settings, and the programs `cargo` finds by itself. None is
/// a command's to write, or one project's script would decide for the next.
pub const SHARED_SETTINGS: &[&str] = &[
    "npmrc",
    "pnpm/config",
    "cargo/config",
    "cargo/config.toml",
    "cargo/credentials",
    "cargo/credentials.toml",
    "cargo/bin",
];

/// Resolves a path to the one Windows matches rules against, spelled plainly.
///
/// A rule is about the file itself, so a junction or a link is followed here.
pub fn real(path: &Utf8Path, what: &str) -> Result<Utf8PathBuf> {
    let resolved = path.canonicalize_utf8().map_err(|_| {
        RuneError::new(
            ErrorCode::NotFound,
            format!("{what} `{path}` does not exist or cannot be resolved"),
        )
    })?;
    if !resolved.as_str().starts_with(r"\\?\") {
        return Ok(resolved);
    }
    plain_spelling(resolved.as_str())
        .map(Utf8PathBuf::from)
        .ok_or_else(|| {
            RuneError::new(
                ErrorCode::UnsafePath,
                format!("{what} `{path}` is too long, or has a name the Windows container cannot be given"),
            )
        })
}

/// Everything a command may reach under `policy`. `programs` are what it
/// starts, whose own folders it must read.
pub fn paths(
    environment: &BTreeMap<String, String>,
    programs: &[String],
    policy: &SandboxPolicy,
) -> Result<PolicyPaths> {
    let home = home_directory().and_then(|home| real(&home, "the home directory").ok());
    let mut writable = Vec::new();
    for root in std::iter::once(&policy.workspace).chain(&policy.writable_roots) {
        let root = real(root, "a writable folder")?;
        // Windows gives nothing below a drive's root, and the profile holds
        // every credential and all the user's files.
        if root.parent().is_none() || home.as_ref().is_some_and(|home| home.starts_with(&root)) {
            return Err(RuneError::new(
                ErrorCode::UnsafePath,
                format!("the Windows container does not give a command all of `{root}`"),
            )
            .with_hint("start Rune in the project's own folder"));
        }
        push_new(&mut writable, root);
    }
    let shared: Vec<Utf8PathBuf> = writable
        .iter()
        .filter_map(|root| shared_git(root))
        .collect();
    let mut protected = Vec::new();
    for path in protected_paths(&writable)? {
        let path = real(&path, "a git file")?;
        // Windows holds a name that is not there yet too, so a command cannot
        // make the first hook either.
        if path.file_name() == Some("config") {
            push_new(&mut protected, path.with_file_name("hooks"));
        }
        push_new(&mut protected, path);
    }
    for root in &writable {
        // What a worktree's `.git` file says decides which folder is shared.
        let link = root.join(".git");
        if link.is_file() {
            push_new(&mut protected, real(&link, "a git file")?);
        }
    }
    for git in shared {
        for name in ["config", "hooks"] {
            push_new(&mut protected, git.join(name));
        }
        push_new(&mut writable, git);
    }
    for cache in &policy.cache_roots {
        // One that vanished since it was found is not a reason to refuse.
        if let Ok(cache) = real(cache, "a cache folder") {
            push_new(&mut writable, cache);
        }
    }
    let mut readable = readable(environment, programs, home.as_deref(), &writable);
    for root in &policy.read_roots {
        // One that is gone is not a reason to refuse the command.
        if let Ok(root) = real(root, "a readable folder")
            && !writable
                .iter()
                .chain(&readable)
                .any(|given| root.starts_with(given))
        {
            readable.push(root);
        }
    }
    let mut credentials: Vec<Utf8PathBuf> = Vec::new();
    for path in crate::sandbox::credential_paths_on_windows(
        &policy.workspace,
        home.as_deref(),
        WINDOWS_CREDENTIALS,
    ) {
        if let Ok(path) = real(&path, "a credential")
            // Everything else is out of reach already.
            && writable.iter().chain(&readable).any(|root| path.starts_with(root))
        {
            push_new(&mut credentials, path);
        }
    }
    Ok(PolicyPaths {
        credential_paths: masked_paths(&credentials, &writable),
        writable_roots: writable,
        protected_paths: protected,
        readable_roots: readable,
        service_sockets: Vec::new(),
    })
}

fn push_new(list: &mut Vec<Utf8PathBuf>, path: Utf8PathBuf) {
    if !list.contains(&path) {
        list.push(path);
    }
}

/// The `.git` folder a linked worktree shares with the repository it belongs
/// to, which git changes on every commit.
///
/// The link is a file in the project, so it is not believed on its own: the
/// folder it names must be a repository's, and must name this worktree back.
fn shared_git(root: &Utf8Path) -> Option<Utf8PathBuf> {
    let link = std::fs::read_to_string(root.join(".git")).ok()?;
    let own = real(
        &root.join(link.strip_prefix("gitdir:")?.trim()),
        "a worktree",
    )
    .ok()?;
    let back = std::fs::read_to_string(own.join("gitdir")).ok()?;
    if real(Utf8Path::new(back.trim()).parent()?, "a worktree").ok()? != root {
        return None;
    }
    let worktrees = own.parent()?;
    let shared = worktrees.parent()?;
    (worktrees.file_name() == Some("worktrees")
        && shared.join("HEAD").is_file()
        && shared.join("objects").is_dir())
    .then(|| shared.to_owned())
}

/// The folders whose programs a command can start, and what those read.
fn readable(
    environment: &BTreeMap<String, String>,
    programs: &[String],
    home: Option<&Utf8Path>,
    writable: &[Utf8PathBuf],
) -> Vec<Utf8PathBuf> {
    let known = |name: &str| {
        let path = std::env::var(name).ok()?;
        real(Utf8Path::new(&path), "a system folder").ok()
    };
    // Windows itself is readable for every container.
    let system = known("SystemRoot");
    let shared = [known("ProgramFiles"), known("ProgramFiles(x86)")];

    let mut folders: Vec<PathBuf> =
        std::env::split_paths(environment.get("PATH").map_or("", String::as_str)).collect();
    folders.extend(
        programs
            .iter()
            .filter_map(|program| Some(Path::new(program).parent()?.into())),
    );
    let mut candidates = Vec::new();
    for folder in folders {
        // A relative entry names whatever folder the command works in.
        if let Some(folder) = Utf8Path::from_path(&folder).filter(|folder| folder.is_absolute())
            && let Ok(folder) = real(folder, "a tool folder")
        {
            candidates.push(tool_root(&folder, home));
        }
    }
    let mut named: Vec<Utf8PathBuf> = Vec::new();
    for name in TOOL_FOLDERS {
        named.extend(environment.get(*name).map(Utf8PathBuf::from));
    }
    for relative in READ_IN_HOME {
        named.extend(home.map(|home| home.join(relative)));
    }
    for path in named {
        candidates.extend(real(&path, "a tool folder"));
    }

    let mut found: Vec<Utf8PathBuf> = Vec::new();
    for mut path in candidates {
        // The program folders are named as a whole: they can be read anyway but
        // for a few, and every folder named costs time.
        for folder in shared.iter().flatten() {
            if path.starts_with(folder) {
                path.clone_from(folder);
            }
        }
        let within = |roots: &[Utf8PathBuf]| roots.iter().any(|root| path.starts_with(root));
        let given = path.parent().is_none()
            || home.is_some_and(|home| home.starts_with(&path))
            || within(system.as_slice())
            || within(writable)
            || within(&found);
        if !given {
            found.retain(|inner| !inner.starts_with(&path));
            found.push(path);
        }
    }
    found
}

/// The folder a program folder belongs to: `...\Git` for `...\Git\cmd`.
///
/// Directly under the home directory it stays the folder itself, because what
/// is around it there is settings: `.cargo` can hold a registry token.
fn tool_root(folder: &Utf8Path, home: Option<&Utf8Path>) -> Utf8PathBuf {
    let is_part = folder.file_name().is_some_and(|name| {
        ["bin", "cmd", "scripts", "shims"]
            .iter()
            .any(|part| name.eq_ignore_ascii_case(part))
    });
    folder
        .parent()
        .filter(|parent| {
            is_part
                && parent.parent().is_some()
                && home.is_none_or(|home| {
                    !home.starts_with(parent)
                        && (parent.parent() != Some(home)
                            || !parent.file_name().is_some_and(|name| name.starts_with('.')))
                })
        })
        .unwrap_or(folder)
        .to_owned()
}

/// The folder Git for Windows is installed in, when `program` is its bash.
pub fn git_bash_folder(program: &str) -> Option<Utf8PathBuf> {
    let program = Utf8Path::new(program);
    if !program.file_name()?.eq_ignore_ascii_case("bash.exe") {
        return None;
    }
    let bin = program.parent()?;
    let above = bin.parent()?;
    let root = if above.file_name()?.eq_ignore_ascii_case("usr") {
        above.parent()?
    } else {
        above
    };
    root.join(r"usr\bin\bash.exe")
        .is_file()
        .then(|| root.to_owned())
}

/// The variables a contained command gets beside its own.
pub fn variables(
    prepared: &PreparedCommand,
    paths: &PolicyPaths,
    temporary: &str,
    cache: &str,
) -> Vec<(String, String)> {
    let environment = &prepared.environment;
    // Windows points these at a folder of the container that does not exist.
    let mut set: Vec<(String, String)> = [
        ("TEMP", temporary),
        ("TMP", temporary),
        ("LOCALAPPDATA", cache),
    ]
    .map(|(name, value)| (name.to_owned(), value.to_owned()))
    .to_vec();
    let mut add = |name: &str, value: String| {
        if !environment.contains_key(name) {
            set.push((name.to_owned(), value));
        }
    };
    let home = home_directory();
    let mut search = environment.get("PATH").cloned().unwrap_or_default();
    if let Some(root) = prepared.argv.first().and_then(|bash| git_bash_folder(bash)) {
        // What the `bash.exe` in `bin` sets up before it starts this one.
        search = format!(r"{root}\usr\bin;{search}");
        // Which of these an installation has depends on its age and processor.
        let mut system = "MSYS".to_owned();
        for name in ["mingw64", "ucrt64", "clangarm64"] {
            let folder = root.join(name).join("bin");
            if folder.is_dir() {
                search = format!("{folder};{search}");
                system = name.to_ascii_uppercase();
            }
        }
        add("MSYSTEM", system);
        if let Some(home) = &home {
            add("HOME", home.to_string());
        }
    }
    if let Some(linker) = linker() {
        // In front, because bash has another program named `link`.
        search = format!("{};{search}", linker.programs);
        add("LIB", linker.libraries);
        add("INCLUDE", linker.headers);
    }
    // npm stops at a user file it may not read.
    add("NPM_CONFIG_USERCONFIG", format!(r"{cache}\npmrc"));
    set.push(("PATH".to_owned(), search));
    for (name, real_place, own) in CACHES {
        let real_place = environment
            .get(*name)
            .map(Utf8PathBuf::from)
            .or_else(|| home.as_ref().map(|home| home.join(real_place)))
            .and_then(|path| real(&path, "a cache").ok());
        // The user's own cache only when they gave it to commands. For cargo
        // that is a folder inside the one the variable names.
        let given = real_place.filter(|place| {
            paths.writable_roots.iter().any(|root| {
                place.starts_with(root) || (*name == "CARGO_HOME" && root.starts_with(place))
            })
        });
        set.push((
            (*name).to_owned(),
            given.map_or_else(|| format!(r"{cache}\{own}"), Utf8PathBuf::into_string),
        ));
    }
    set
}

/// What a build needs to link a Windows program, found before the command
/// starts: the lookup build tools do themselves fails in the container.
struct Linker {
    programs: String,
    libraries: String,
    headers: String,
}

fn linker() -> Option<Linker> {
    let machine = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        _ => return None,
    };
    let (mut tools, mut lib) = (None, None);
    for name in ["ProgramFiles", "ProgramFiles(x86)"] {
        let Ok(programs) = std::env::var(name) else {
            continue;
        };
        let programs = Utf8PathBuf::from(programs);
        for year in folders(&programs.join("Microsoft Visual Studio")) {
            for edition in folders(&year) {
                for found in folders(&edition.join(r"VC\Tools\MSVC")) {
                    let holds = format!(r"bin\Host{machine}\{machine}\link.exe");
                    keep_newest(&mut tools, found, &holds);
                }
            }
        }
        for found in folders(&programs.join(r"Windows Kits\10\Lib")) {
            keep_newest(&mut lib, found, &format!(r"um\{machine}\kernel32.lib"));
        }
    }
    let (tools, lib): (Utf8PathBuf, Utf8PathBuf) = (tools?, lib?);
    let include = lib
        .parent()?
        .with_file_name("Include")
        .join(lib.file_name()?);
    Some(Linker {
        programs: tools
            .join(format!(r"bin\Host{machine}\{machine}"))
            .into_string(),
        libraries: format!(r"{tools}\lib\{machine};{lib}\ucrt\{machine};{lib}\um\{machine}"),
        headers: format!(r"{tools}\include;{include}\ucrt;{include}\um;{include}\shared"),
    })
}

/// The folders in `parent`, none when it is not there.
fn folders(parent: &Utf8Path) -> Vec<Utf8PathBuf> {
    let mut found = Vec::new();
    if let Ok(entries) = parent.read_dir_utf8() {
        found.extend(entries.flatten().map(camino::Utf8DirEntry::into_path));
    }
    found
}

/// Keeps `found` when it holds the file named and is newer than `newest`.
fn keep_newest(newest: &mut Option<Utf8PathBuf>, found: Utf8PathBuf, holds: &str) {
    if found.join(holds).is_file()
        && newest
            .as_ref()
            .is_none_or(|known| version(known) < version(&found))
    {
        *newest = Some(found);
    }
}

/// The numbers of a folder named by its version, so 14.9 sorts before 14.10.
fn version(folder: &Utf8Path) -> Vec<u32> {
    folder
        .file_name()
        .unwrap_or_default()
        .split('.')
        .map(|part| part.parse().unwrap_or(0))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder() -> (tempfile::TempDir, Utf8PathBuf) {
        let guard = tempfile::tempdir().expect("tempdir");
        let path = Utf8Path::from_path(guard.path()).expect("utf8");
        let path = real(path, "the fixture").expect("real");
        (guard, path)
    }

    fn write(path: &Utf8Path, text: &str) {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("folder");
        std::fs::write(path, text).expect("write");
    }

    #[test]
    fn only_a_repository_that_names_the_worktree_back_is_shared() {
        let (_guard, root) = folder();
        let (project, main) = (root.join("project"), root.join("main/.git"));
        let own = main.join("worktrees/side");
        write(&project.join(".git"), &format!("gitdir: {own}\n"));
        write(&main.join("HEAD"), "ref: refs/heads/main\n");
        std::fs::create_dir_all(main.join("objects")).expect("objects");
        write(&own.join("gitdir"), &format!("{}\n", project.join(".git")));
        assert_eq!(
            shared_git(&project),
            Some(real(&main, "git").expect("real"))
        );

        // A link that was written to reach a folder it does not belong to.
        let other = root.join("private/worktrees/side");
        write(&other.join("gitdir"), "C:\\elsewhere\\.git\n");
        write(&project.join(".git"), &format!("gitdir: {other}\n"));
        assert_eq!(shared_git(&project), None);
        // Nor one that names it back but is no repository.
        write(
            &other.join("gitdir"),
            &format!("{}\n", project.join(".git")),
        );
        assert_eq!(shared_git(&project), None);
        // A repository of its own shares nothing.
        assert_eq!(shared_git(main.parent().expect("main")), None);
    }

    #[test]
    fn the_whole_profile_and_a_whole_drive_are_refused() {
        let home = home_directory().expect("home");
        let drive = home.ancestors().last().expect("drive").to_owned();
        for whole in [home.parent().expect("users").to_owned(), home, drive] {
            let policy = SandboxPolicy::new(whole.clone(), Vec::new(), false);
            let error = paths(&BTreeMap::new(), &[], &policy).expect_err("refused");
            assert_eq!(error.code(), ErrorCode::UnsafePath, "{whole}: {error}");
        }
    }

    #[test]
    fn a_folder_given_for_reading_is_readable_and_not_writable() {
        let (_guard, root) = folder();
        let (project, history) = (root.join("project"), root.join("main/.git/objects"));
        std::fs::create_dir_all(&project).expect("project");
        std::fs::create_dir_all(&history).expect("objects");
        let policy = SandboxPolicy::new(project, Vec::new(), false)
            .with_read_roots(vec![history.clone(), root.join("gone")]);
        let paths = paths(&BTreeMap::new(), &[], &policy).expect("paths");
        assert!(paths.readable_roots.contains(&history), "{paths:?}");
        assert!(!paths.writable_roots.contains(&history), "{paths:?}");
        assert!(!paths.readable_roots.contains(&root.join("gone")));
    }

    #[test]
    fn a_project_is_writable_but_not_its_git_settings_even_absent_ones() {
        let (_guard, root) = folder();
        let project = root.join("project");
        write(&project.join("vendor/.git/config"), "[core]\n");
        let policy = SandboxPolicy::new(project.clone(), Vec::new(), false);
        let tools = root.join("tools/bin");
        std::fs::create_dir_all(&tools).expect("tools");
        let environment = BTreeMap::from([(
            "PATH".to_owned(),
            format!(
                "{tools};{};bin;{}",
                project.join("vendor"),
                root.join("gone")
            ),
        )]);
        let paths = paths(&environment, &[], &policy).expect("paths");
        let git = real(&project, "p").expect("real").join(r"vendor\.git");
        assert_eq!(paths.writable_roots, [real(&project, "p").expect("real")]);
        assert_eq!(
            paths.protected_paths,
            [git.join("hooks"), git.join("config")]
        );
        // What is on PATH, but not what is missing, relative or writable.
        let tools = real(&root.join("tools"), "t").expect("real");
        assert_eq!(paths.readable_roots.first(), Some(&tools));
        let home = home_directory().expect("home");
        for path in &paths.readable_roots {
            assert!(!home.starts_with(path), "{path} holds the profile");
        }
    }

    #[test]
    fn a_tool_folder_is_the_whole_installation_but_no_settings() {
        let home = Utf8Path::new(r"C:\Users\someone");
        for (folder, root) in [
            (r"C:\Tools\Git\cmd", r"C:\Tools\Git"),
            (r"C:\Python\Scripts", r"C:\Python"),
            (r"C:\Tools\node", r"C:\Tools\node"),
            (r"C:\bin", r"C:\bin"),
            (
                r"C:\Users\someone\.cargo\bin",
                r"C:\Users\someone\.cargo\bin",
            ),
            (r"C:\Users\someone\bin", r"C:\Users\someone\bin"),
            (
                r"C:\Users\someone\AppData\Local\Volta\bin",
                r"C:\Users\someone\AppData\Local\Volta",
            ),
        ] {
            assert_eq!(tool_root(Utf8Path::new(folder), Some(home)), root);
        }
    }

    #[test]
    fn the_newest_version_is_by_number() {
        let (_guard, root) = folder();
        for name in ["14.9.1", "14.51.36231", "14.10"] {
            write(&root.join(name).join("held"), "");
        }
        std::fs::create_dir(root.join("15.0")).expect("folder");
        let mut newest = None;
        for found in folders(&root) {
            keep_newest(&mut newest, found, "held");
        }
        assert_eq!(newest, Some(root.join("14.51.36231")));
    }
}

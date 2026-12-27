//! The one list of files that are nobody's business but the user's.
//!
//! The command sandbox hides them, the permission rules ask before a tool or a
//! command names one, a search passes them over, the safety reviewer is told of
//! them and a checkpoint leaves them out. Each of those reads [`PrivateFiles`],
//! so a location added here, or by the user, holds everywhere at once.

use std::sync::{Arc, Mutex, PoisonError};

use camino::{Utf8Path, Utf8PathBuf};

use crate::paths::{Paths, home_directory, plain_spelling};

/// Private directories under the home directory.
pub const HOME_DIRECTORIES: &[&str] = &[
    ".ssh",
    ".aws",
    ".gnupg",
    ".azure",
    ".kube",
    ".config/gcloud",
    ".config/gh",
    ".password-store",
];

/// Private files under the home directory.
pub const HOME_FILES: &[&str] = &[
    ".netrc",
    ".git-credentials",
    ".npmrc",
    ".pypirc",
    ".docker/config.json",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".vault-token",
];

/// Sockets of services on a Linux host that act for whoever connects: starting
/// a container is as good as leaving the sandbox. `$UID` is the user's number.
pub const SERVICE_SOCKETS: &[&str] = &[
    "/run/docker.sock",
    "/run/podman/podman.sock",
    "/run/containerd/containerd.sock",
    "/run/crio/crio.sock",
    "/run/libvirt",
    "/run/snapd.socket",
    "/run/lxd.socket",
    "/var/lib/incus/unix.socket",
    "/var/snap/lxd/common/lxd/unix.socket",
    "/run/dbus/system_bus_socket",
    "/run/user/$UID",
];

/// What the user configuration adds, set when it is loaded.
static CONFIGURED: Mutex<(Vec<String>, Vec<String>)> = Mutex::new((Vec::new(), Vec::new()));

/// Sets the user's additions to the list, `private_files`, and the service
/// sockets a sandboxed command may reach after all, `sandbox_expose`.
pub fn configure(added: &[String], exposed: &[String]) {
    *CONFIGURED.lock().unwrap_or_else(PoisonError::into_inner) = (added.to_vec(), exposed.to_vec());
}

/// Whether a rule that the user or the project wrote keeps `path`, in a project, from
/// being read.
type Kept = Arc<dyn Fn(&Utf8Path, &Utf8Path) -> bool + Send + Sync>;

/// The files that a written rule denies reading.
#[derive(Clone)]
pub struct Denied {
    /// The patterns of those rules, as they were written.
    pub patterns: Vec<String>,
    keeps: Kept,
}

impl std::fmt::Debug for Denied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Denied").field(&self.patterns).finish()
    }
}

impl Denied {
    /// Takes the patterns of the rules, and what says of a project and a path in it
    /// whether they deny reading it.
    pub fn new(
        patterns: Vec<String>,
        keeps: impl Fn(&Utf8Path, &Utf8Path) -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            patterns,
            keeps: Arc::new(keeps),
        }
    }

    /// Whether `path` in the project at `workspace` may not be read.
    #[must_use]
    pub fn holds(&self, workspace: &Utf8Path, path: &Utf8Path) -> bool {
        (self.keeps)(workspace, path)
    }
}

/// What the rules in force deny, set when they are loaded.
static DENIED: Mutex<Option<Denied>> = Mutex::new(None);

/// Sets what a search and a diff leave out because a written rule denies reading it.
pub fn deny(denied: Option<Denied>) {
    *DENIED.lock().unwrap_or_else(PoisonError::into_inner) = denied;
}

/// What a written rule denies reading, when there is one that does.
#[must_use]
pub fn denied() -> Option<Denied> {
    DENIED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// Working copies of projects, each with the folder it stands for.
static COPIES: Mutex<Vec<(Utf8PathBuf, Utf8PathBuf)>> = Mutex::new(Vec::new());

/// Notes that `copy` holds a copy of `project`. What is private in the project
/// is then private at the same place in the copy, and stays so in the project
/// for whoever works in the copy.
pub fn copy_made(copy: &Utf8Path, project: &Utf8Path) {
    let mut copies = COPIES.lock().unwrap_or_else(PoisonError::into_inner);
    copies.retain(|(known, _)| known != copy);
    copies.push((copy.to_owned(), project.to_owned()));
}

/// Notes that `copy` is gone.
pub fn copy_gone(copy: &Utf8Path) {
    COPIES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .retain(|(known, _)| known != copy);
}

/// The project `workspace` is a copy of.
fn copied_from(workspace: &Utf8Path) -> Option<Utf8PathBuf> {
    let workspace = key(workspace);
    COPIES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .find(|(copy, _)| key(copy) == workspace)
        .map(|(_, project)| project.clone())
}

/// One private location.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Location {
    /// The absolute path. What lies below it is private too.
    pub path: Utf8PathBuf,
    /// How a person would write it: `~/.ssh`, or as the user configured it.
    pub shown: String,
    /// Whether it may be a directory.
    pub directory: bool,
}

/// The private files of this user.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct PrivateFiles {
    home: Option<Utf8PathBuf>,
    own: Vec<(Utf8PathBuf, bool)>,
    added: Vec<String>,
    exposed: Vec<String>,
}

impl Location {
    /// Where the location really is, when a link leads there: `~/.ssh` may lie in a
    /// folder of settings that is kept in a repository.
    #[must_use]
    pub fn real(&self) -> Option<Utf8PathBuf> {
        let absolute = Some(&self.path).filter(|path| path.is_absolute())?;
        // One that is not there holds nothing, and most are not.
        std::fs::symlink_metadata(absolute).ok()?;
        crate::paths::real_path(absolute).filter(|real| key(real) != key(absolute))
    }
}

impl PrivateFiles {
    /// The list for this process: the built-in locations, where Rune keeps
    /// keys, and what the user configured.
    #[must_use]
    pub fn current() -> Self {
        let (added, exposed) = CONFIGURED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let paths = Paths::from_process();
        let own = [
            (paths.credentials_file(), false),
            (paths.state_root.join("mcp-oauth"), true),
            (
                paths.plan_sign_in_file(crate::config::CHATGPT_PRESET),
                false,
            ),
            (paths.plan_accounts_dir(), true),
            (
                paths.config_file(std::env::var("RUNE_CONFIG").ok().as_deref()),
                false,
            ),
        ];
        Self {
            home: home_directory(),
            own: own
                .into_iter()
                .filter(|(path, _)| path.is_absolute())
                .collect(),
            added,
            exposed,
        }
    }

    /// The built-in locations under `home`, with the user's additions.
    #[must_use]
    pub fn new(home: Option<&Utf8Path>, added: &[String]) -> Self {
        Self {
            home: home.map(Utf8Path::to_owned),
            added: added.to_vec(),
            ..Self::default()
        }
    }

    /// Every private location, for a project at `workspace`: an addition that is
    /// neither absolute nor under `~` is a path in the project. For a copy of a
    /// project these are the ones of the project, and each that lies in it once
    /// more at its place in the copy.
    #[must_use]
    pub fn locations(&self, workspace: &Utf8Path) -> Vec<Location> {
        let Some(project) = copied_from(workspace) else {
            return self.locations_in(workspace);
        };
        let mut found = self.locations_in(&project);
        let root = key(&project);
        let inside: Vec<Location> = found
            .iter()
            .filter_map(|location| {
                let path = key(&location.path);
                let relative = rest_of(&path, &root).filter(|rest| !rest.is_empty())?;
                Some(Location {
                    path: workspace.join(relative),
                    ..location.clone()
                })
            })
            .collect();
        found.extend(inside);
        found
    }

    fn locations_in(&self, workspace: &Utf8Path) -> Vec<Location> {
        let mut found = Vec::new();
        if let Some(home) = &self.home {
            for (names, directory) in [(HOME_DIRECTORIES, true), (HOME_FILES, false)] {
                found.extend(names.iter().map(|name| Location {
                    path: home.join(name),
                    shown: format!("~/{name}"),
                    directory,
                }));
            }
        }
        found.extend(self.own.iter().map(|(path, directory)| Location {
            path: path.clone(),
            shown: path.as_str().replace('\\', "/"),
            directory: *directory,
        }));
        for entry in &self.added {
            let shown = tidy(entry);
            if shown.is_empty() || shown == "~" {
                continue;
            }
            let path = match (shown.strip_prefix("~/"), &self.home) {
                (Some(rest), Some(home)) => home.join(rest),
                (Some(_), None) => continue,
                (None, _) => workspace.join(&shown),
            };
            found.push(Location {
                path,
                shown,
                directory: true,
            });
        }
        found
    }

    /// The private locations below `root`, each as it is written and as the file
    /// system resolves it. A walk of `root` passes these over; naming a private
    /// location itself is a different request, which the rules ask about.
    #[must_use]
    pub fn below(&self, workspace: &Utf8Path, root: &Utf8Path) -> Below {
        let mut below = Below::default();
        let roots = spellings(root);
        for location in self.locations(workspace) {
            for key in spellings(&location.path) {
                let Some(relative) = roots.iter().find_map(|root| rest_of(&key, root)) else {
                    continue;
                };
                if !relative.is_empty() && !below.keys.contains(&key) {
                    below.relative.push(relative.to_owned());
                    below.keys.push(key);
                }
            }
        }
        below
    }

    /// Whether `path`, from `workspace` on, leads to a private location or into one,
    /// by whatever links.
    #[must_use]
    pub fn holds(&self, workspace: &Utf8Path, path: &Utf8Path) -> bool {
        let written = workspace.join(path);
        let real = crate::paths::real_path(&written);
        let paths = [Some(key(&written)), real.as_deref().map(key)];
        self.locations(workspace).iter().any(|location| {
            let places = [
                Some(key(&location.path)),
                location.real().as_deref().map(key),
            ];
            let mut places = places.iter().flatten();
            places.any(|place| {
                paths
                    .iter()
                    .flatten()
                    .any(|path| rest_of(path, place).is_some())
            })
        })
    }

    /// Whether the user named something private inside projects.
    #[must_use]
    pub fn in_project(&self) -> bool {
        self.added.iter().any(|entry| {
            let entry = tidy(entry);
            !entry.is_empty() && !entry.starts_with('~') && !Utf8Path::new(&entry).is_absolute()
        })
    }

    /// Patterns that match a command line, or any text, that names a private
    /// location however its path is spelled.
    #[must_use]
    pub fn mentions(&self) -> Vec<String> {
        let mut patterns: Vec<String> = Vec::new();
        let mut push = |name: &str, directory: bool| {
            for name in [name.to_owned(), name.replace('/', "\\")] {
                // Of a directory: `~/.ssh/id`, and `~/.ssh` as a word.
                let endings: &[&str] = if directory {
                    &["/*", "\\*", " *"]
                } else {
                    &["*"]
                };
                for ending in endings {
                    let pattern = format!("*{name}{ending}");
                    if !patterns.contains(&pattern) {
                        patterns.push(pattern);
                    }
                }
            }
        };
        for name in HOME_DIRECTORIES {
            push(name, true);
        }
        for name in HOME_FILES {
            push(name, false);
        }
        for (path, directory) in &self.own {
            // The last two names: a path is often written with both kinds of
            // slash, or from a variable.
            let mut names = path.components().rev();
            if let (Some(name), Some(folder)) = (names.next(), names.next()) {
                push(&format!("{folder}/{name}"), *directory);
            }
        }
        for entry in &self.added {
            let entry = tidy(entry);
            let entry = entry.strip_prefix("~/").unwrap_or(&entry);
            if !entry.is_empty() && entry != "~" {
                push(entry, false);
            }
        }
        patterns
    }

    /// The service sockets a sandboxed command is kept from, for user `uid`.
    #[must_use]
    pub fn sockets(&self, uid: u32) -> Vec<Utf8PathBuf> {
        SERVICE_SOCKETS
            .iter()
            .map(|path| path.replace("$UID", &uid.to_string()))
            .filter(|path| {
                !self
                    .exposed
                    .iter()
                    .any(|open| open.trim().trim_end_matches('/') == path)
            })
            .map(Utf8PathBuf::from)
            .collect()
    }
}

/// The private locations below one directory.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Below {
    keys: Vec<String>,
    /// The same locations relative to the directory.
    relative: Vec<String>,
}

impl Below {
    /// The locations relative to the directory, with `/` between the parts. Where
    /// the file system ignores case they are in lower case.
    #[must_use]
    pub fn relative(&self) -> &[String] {
        &self.relative
    }

    /// Whether `path` is a private location or lies in one.
    #[must_use]
    pub fn holds(&self, path: &Utf8Path) -> bool {
        if self.keys.is_empty() {
            return false;
        }
        let path = key(path);
        self.keys
            .iter()
            .any(|private| rest_of(&path, private).is_some())
    }
}

/// A configured path without what does not change its meaning.
fn tidy(entry: &str) -> String {
    let entry = entry.trim().replace('\\', "/");
    let entry = entry.trim_end_matches('/').trim_start_matches("./");
    entry.to_owned()
}

/// A path in the one spelling comparisons are made in: `/` between the parts,
/// no `\\?\` prefix, and in lower case where the file system ignores case.
fn key(path: &Utf8Path) -> String {
    let plain = plain_spelling(path.as_str()).unwrap_or_else(|| path.to_string());
    if cfg!(windows) {
        plain.replace('\\', "/").to_lowercase()
    } else if cfg!(target_os = "macos") {
        plain.to_lowercase()
    } else {
        plain
    }
}

/// The key of a path as written and as the file system resolves it.
fn spellings(path: &Utf8Path) -> Vec<String> {
    let mut keys = vec![key(path)];
    if let Ok(real) = path.canonicalize_utf8() {
        let real = key(&real);
        if !keys.contains(&real) {
            keys.push(real);
        }
    }
    keys
}

/// The part of one key below `outer`, empty when they are the same.
fn rest_of<'a>(inner: &'a str, outer: &str) -> Option<&'a str> {
    let rest = inner.strip_prefix(outer.trim_end_matches('/'))?;
    if rest.is_empty() {
        Some(rest)
    } else {
        rest.strip_prefix('/')
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn additions_are_read_as_home_absolute_and_project_paths() {
        let home = Utf8Path::new(if cfg!(windows) { "C:/h" } else { "/h" });
        let work = home.join("work");
        let added = ["~/vault", "secrets/", "./keys/prod.pem", "~", " "].map(str::to_owned);
        let list = PrivateFiles::new(Some(home), &added);
        let paths: Vec<Utf8PathBuf> = list
            .locations(&work)
            .into_iter()
            .skip(HOME_DIRECTORIES.len() + HOME_FILES.len())
            .map(|location| location.path)
            .collect();
        assert_eq!(
            paths,
            [
                home.join("vault"),
                work.join("secrets"),
                work.join("keys/prod.pem")
            ]
        );
        let below = list.below(&work, &work);
        assert!(below.holds(&work.join("secrets/a/b.txt")));
        assert!(below.holds(&work.join("keys/prod.pem")));
        assert!(!below.holds(&work.join("secrets.txt")));
        assert!(!below.holds(&work.join("keys/other.pem")));
        // Asked for by name, a location is not passed over.
        assert!(
            !list
                .below(&work, &work.join("secrets"))
                .holds(&work.join("secrets/a"))
        );
    }

    #[test]
    fn a_socket_is_closed_until_it_is_exposed() {
        let list = PrivateFiles {
            exposed: vec!["/run/docker.sock".to_owned()],
            ..PrivateFiles::default()
        };
        let closed = list.sockets(1000);
        assert!(!closed.contains(&Utf8PathBuf::from("/run/docker.sock")));
        assert!(closed.contains(&Utf8PathBuf::from("/run/user/1000")));
    }

    #[test]
    fn a_private_file_of_a_project_is_private_in_a_copy_of_it() {
        let base = Utf8Path::new(if cfg!(windows) { "C:/p" } else { "/p" });
        let (project, copy) = (base.join("work/app"), base.join("data/copy/app"));
        let absolute = project.join("keys/prod.pem").to_string();
        let list = PrivateFiles::new(None, &["secrets".to_owned(), absolute, "~/x".to_owned()]);
        let paths = |workspace: &Utf8Path| -> Vec<String> {
            list.locations(workspace)
                .into_iter()
                .map(|location| key(&location.path))
                .collect()
        };
        assert_eq!(paths(&copy).len(), 2, "not known as a copy yet");
        copy_made(&copy, &project);
        let expected =
            |root: &Utf8Path| ["secrets", "keys/prod.pem"].map(|name| key(&root.join(name)));
        assert_eq!(paths(&copy), [expected(&project), expected(&copy)].concat());
        assert_eq!(paths(&project), expected(&project));
        let below = list.below(&copy, &copy);
        assert!(below.holds(&copy.join("keys/prod.pem")));
        assert!(!below.holds(&copy.join("keys/test.pem")));
        copy_gone(&copy);
        assert!(!list.below(&copy, &copy).holds(&copy.join("keys/prod.pem")));
    }
}

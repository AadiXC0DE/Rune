use std::collections::BTreeMap;
use std::process::Command;

use camino::{Utf8Path, Utf8PathBuf};
use rune_core::paths::Paths;

use crate::shadow::Shadow;

/// Enough files for a first snapshot to go the quick way.
pub(in crate::shadow) const FILES: usize = 150;

pub(in crate::shadow) struct Fixture {
    _root: tempfile::TempDir,
    base: Utf8PathBuf,
    paths: Paths,
}

/// Runs git as a user whose configuration holds only `config`, or returns false
/// when there is no git.
pub(in crate::shadow) fn git(at: &Utf8Path, config: &[&str], args: &[&str]) -> Vec<u8> {
    let mut command = Command::new("git");
    for setting in [
        "user.name=t",
        "user.email=t@t",
        "commit.gpgsign=false",
        "gc.auto=0",
    ]
    .iter()
    .chain(config)
    {
        command.args(["-c", setting]);
    }
    let output = command
        .args(args)
        .current_dir(at)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .output()
        .expect("git runs");
    assert!(output.status.success(), "git {args:?}: {output:?}");
    output.stdout
}

impl Fixture {
    /// A repository with [`FILES`] committed files whose index is newer than all
    /// of them.
    pub(in crate::shadow) fn new(config: &[&str]) -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let base = Utf8PathBuf::from_path_buf(root.path().canonicalize().expect("canonical"))
            .expect("utf8");
        let fixture = Self {
            paths: Paths {
                config_root: base.join("config"),
                state_root: base.join("state"),
                data_root: base.join("data"),
            },
            _root: root,
            base,
        };
        let work = fixture.work();
        for index in 0..FILES {
            fixture.write(
                &format!("src/{}/f{index}.txt", index % 7),
                &format!("{index}\n"),
            );
        }
        git(&work, config, &["init", "-q"]);
        fixture.commit(config);
        fixture
    }

    /// Commits everything, from files that are older than the index.
    pub(in crate::shadow) fn commit(&self, config: &[&str]) {
        let work = self.work();
        age(&work);
        git(&work, config, &["add", "-A"]);
        git(&work, config, &["commit", "-qm", "all"]);
    }

    pub(in crate::shadow) fn work(&self) -> Utf8PathBuf {
        self.base.join("work")
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.work().join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("folders");
        std::fs::write(path, text).expect("file");
    }

    pub(in crate::shadow) fn open(&self, workspace: &Utf8Path) -> Shadow {
        Shadow::open(&self.paths, workspace)
            .expect("open")
            .expect("a git workspace has a store")
    }
}

/// Dates every file a minute back. One as new as the index is read again.
fn age(root: &Utf8Path) {
    let old = std::time::SystemTime::now()
        .checked_sub(std::time::Duration::from_secs(60))
        .expect("a time");
    for file in files(root) {
        std::fs::File::options()
            .write(true)
            .open(root.join(file))
            .and_then(|file| file.set_modified(old))
            .expect("time");
    }
}

/// Every file below a folder, relative to it, without git's own.
pub(in crate::shadow) fn files(root: &Utf8Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut folders = vec![root.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).expect("folder").flatten() {
            let path = folder.join(entry.file_name().to_str().expect("utf8"));
            if path.is_dir() {
                if path.file_name() != Some(".git") {
                    folders.push(path);
                }
            } else if path.file_name() != Some(".git") {
                let relative = path.strip_prefix(root).expect("below");
                found.push(relative.as_str().replace('\\', "/"));
            }
        }
    }
    found.sort();
    found
}

/// The content of every file below a folder.
pub(in crate::shadow) fn contents(root: &Utf8Path) -> BTreeMap<String, Vec<u8>> {
    files(root)
        .into_iter()
        .map(|file| {
            let bytes = std::fs::read(root.join(&file)).expect("file");
            (file, bytes)
        })
        .collect()
}

/// The size and time of every file below a folder.
fn stamps(root: &Utf8Path) -> BTreeMap<String, (u64, std::time::SystemTime)> {
    files(root)
        .into_iter()
        .map(|file| {
            let meta = std::fs::metadata(root.join(&file)).expect("file");
            (file, (meta.len(), meta.modified().expect("time")))
        })
        .collect()
}

/// Objects the store holds in files of their own.
pub(in crate::shadow) fn loose(shadow: &Shadow) -> usize {
    files(&shadow.git_dir().join("objects"))
        .iter()
        .filter(|file| !file.starts_with("pack/") && !file.starts_with("info/"))
        .count()
}

/// Checks that a snapshot holds exactly the files of the work tree, byte for
/// byte, and has all of it in the store.
pub(in crate::shadow) fn holds_everything(shadow: &Shadow, work: &Utf8Path, tree: &str) {
    let there = files(work);
    assert_eq!(shadow.first_not_held(tree, &there).expect("compared"), None);
    let store = format!("--git-dir={}", shadow.git_dir());
    let listed = git(work, &[], &[&store, "ls-tree", "-r", "--name-only", tree]);
    let mut listed: Vec<String> = String::from_utf8_lossy(&listed)
        .lines()
        .map(str::to_owned)
        .collect();
    listed.sort();
    assert_eq!(listed, there);
    git(work, &[], &[&store, "fsck", "--connectivity-only", tree]);
}

#[test]
fn a_first_snapshot_brings_every_file_back_without_the_repository_it_was_taken_from() {
    // The repository stores other bytes than the files have, in two ways.
    let config = [
        "core.autocrlf=true",
        "filter.stub.clean=git hash-object --stdin",
    ];
    let fixture = Fixture::new(&config);
    let work = fixture.work();
    fixture.write("dos.txt", "one\r\ntwo\r\n");
    fixture.write("big.bin", "pretend this is large\n");
    fixture.write(".gitattributes", "*.bin filter=stub\n*.out binary\n");
    fixture.commit(&config);
    let stored = git(&work, &config, &["cat-file", "blob", "HEAD:dos.txt"]);
    assert_eq!(stored, b"one\ntwo\n", "the repository converts");
    // Changed since: edited, removed, added, and one git was told not to look at.
    fixture.write("src/0/f0.txt", "changed\n");
    fixture.write("src/1/f1.txt", "looked past\n");
    git(
        &work,
        &config,
        &["update-index", "--assume-unchanged", "src/1/f1.txt"],
    );
    std::fs::remove_file(work.join("src/2/f2.txt")).expect("remove");
    fixture.write("new.out", "new\r\n");
    let before = contents(&work);
    let repository = stamps(&work.join(".git"));

    let shadow = fixture.open(&work);
    let taken = shadow.snapshot("s1", "first").expect("snapshot");
    assert_eq!(
        stamps(&work.join(".git")),
        repository,
        "the repository was written to"
    );
    // The harshest garbage collection there is.
    std::fs::remove_dir_all(work.join(".git/objects")).expect("objects");
    holds_everything(&shadow, &work, &taken.tree);
    for file in [
        "dos.txt",
        "big.bin",
        "src/0/f0.txt",
        "src/1/f1.txt",
        "new.out",
    ] {
        std::fs::remove_file(work.join(file)).expect("remove");
    }
    let (without, _) = shadow.stage().expect("the files gone");
    shadow.restore(&without, &taken.tree).expect("restore");
    assert_eq!(contents(&work), before);
}

#[test]
fn a_first_snapshot_does_not_store_each_file_on_its_own() {
    let tracked = Fixture::new(&[]);
    let shadow = tracked.open(&tracked.work());
    shadow.snapshot("s1", "first").expect("snapshot");
    // Folders are objects too, and so are the snapshot and its message.
    assert!(loose(&shadow) < 20, "{} objects", loose(&shadow));

    let untracked = Fixture::new(&[]);
    let work = untracked.work();
    for index in 0..FILES {
        untracked.write(&format!("new/n{index}.txt"), &format!("new {index}\n"));
    }
    let shadow = untracked.open(&work);
    let taken = shadow.snapshot("s1", "first").expect("snapshot");
    assert!(loose(&shadow) < 20, "{} objects", loose(&shadow));
    holds_everything(&shadow, &work, &taken.tree);
}

#[test]
fn what_git_has_not_packed_is_read_by_several_gits_with_its_folders() {
    let fixture = Fixture::new(&[]);
    let work = fixture.work();
    git(&work, &[], &["repack", "-adq"]);
    for index in 0..FILES {
        fixture.write(&format!("late/l{index}.txt"), &format!("late {index}\n"));
    }
    fixture.commit(&[]);
    let shadow = fixture.open(&work);
    let taken = shadow.snapshot("s1", "first").expect("snapshot");
    let packs = files(&shadow.git_dir().join("objects/pack"))
        .iter()
        .filter(|file| Utf8Path::new(file).extension() == Some("pack"))
        .count();
    // One of what is packed and one of the folders. Few processors read the rest
    // with one git as well.
    let several = std::thread::available_parallelism().is_ok_and(|count| count.get() > 2);
    assert!(packs > if several { 3 } else { 2 }, "{packs} packs");
    // The snapshot and the top folder.
    assert_eq!(loose(&shadow), 2, "objects in files of their own");
    holds_everything(&shadow, &work, &taken.tree);

    // Folders of the last commit whose files changed since hold what the store
    // does not. Nothing may trip over them.
    fixture.write("late/l1.txt", "changed\n");
    std::fs::remove_file(work.join("src/3/f3.txt")).expect("remove");
    let other = Fixture {
        paths: Paths {
            state_root: fixture.base.join("other"),
            ..fixture.paths.clone()
        },
        _root: tempfile::tempdir().expect("tempdir"),
        base: fixture.base.clone(),
    };
    let shadow = other.open(&work);
    let taken = shadow.snapshot("s1", "first").expect("snapshot");
    let store = format!("--git-dir={}", shadow.git_dir());
    git(&work, &[], &[&store, "gc", "--prune=now", "--quiet"]);
    holds_everything(&shadow, &work, &taken.tree);
}

#[test]
fn a_folder_of_the_repository_and_a_linked_work_tree_are_taken_over_too() {
    let fixture = Fixture::new(&[]);
    let work = fixture.work();
    for index in 0..FILES {
        fixture.write(
            &format!("part/deep/d{index}.txt"),
            &format!("part {index}\n"),
        );
    }
    fixture.commit(&[]);
    let linked = fixture.base.join("linked");
    git(
        &work,
        &[],
        &["worktree", "add", "-q", "../linked", "-b", "other"],
    );
    age(&linked);
    git(&linked, &[], &["add", "-A"]);
    for (workspace, name) in [(work.join("part"), "part"), (linked, "linked")] {
        let shadow = fixture.open(&workspace);
        let taken = shadow.snapshot("s1", "first").expect("snapshot");
        assert!(loose(&shadow) < 20, "{name}: {} objects", loose(&shadow));
        assert!(files(&workspace).len() >= FILES);
        holds_everything(&shadow, &workspace, &taken.tree);
    }
}

#[test]
fn a_repository_that_lacks_an_object_is_not_relied_on() {
    let fixture = Fixture::new(&[]);
    let work = fixture.work();
    let id = git(&work, &[], &["rev-parse", "HEAD:src/3/f3.txt"]);
    let id = String::from_utf8(id).expect("an id");
    let object = work
        .join(".git/objects")
        .join(&id[..2])
        .join(id[2..].trim_end());
    std::fs::rename(&object, fixture.base.join("gone")).expect("take the object away");
    let shadow = fixture.open(&work);
    let taken = shadow.snapshot("s1", "first").expect("snapshot");
    holds_everything(&shadow, &work, &taken.tree);
}

#[test]
fn a_snapshot_ended_half_way_does_not_stop_the_next_one() {
    let fixture = Fixture::new(&[]);
    let shadow = fixture.open(&fixture.work());
    std::fs::write(shadow.git_dir().join("rune-index.lock"), "").expect("a lock left behind");
    shadow.snapshot("s1", "first").expect("snapshot");
}

#[test]
fn files_with_windows_line_ends_are_stored_as_they_are_without_being_read() {
    let config = ["core.autocrlf=true"];
    let fixture = Fixture::new(&config);
    let work = fixture.work();
    for file in files(&work) {
        let text = std::fs::read_to_string(work.join(&file)).expect("file");
        fixture.write(&file, &text.replace('\n', "\r\n"));
    }
    // Not every line of this one ends the same way, and this one has no line.
    fixture.write("mixed.txt", "one\r\ntwo\nthree\r\n");
    fixture.write("no line.txt", "plain");
    fixture.commit(&config);
    let shadow = fixture.open(&work);
    // All but the mixed one are in the store before any file is opened.
    shadow.seed();
    let store = format!("--git-dir={}", shadow.git_dir());
    let index = std::fs::read(shadow.git_dir().join("rune-index")).expect("an index");
    let seeded = rune_core::git_index::parse(&index, 20).expect("entries");
    let mut names: Vec<String> = seeded.into_iter().map(|entry| entry.path).collect();
    names.push("mixed.txt".to_owned());
    names.sort();
    assert_eq!(names, files(&work));
    let taken = shadow.snapshot("s1", "first").expect("snapshot");
    let dos = git(
        &work,
        &[],
        &[
            &store,
            "cat-file",
            "blob",
            &format!("{}:src/3/f3.txt", taken.tree),
        ],
    );
    assert_eq!(dos, b"3\r\n");
    holds_everything(&shadow, &work, &taken.tree);
}

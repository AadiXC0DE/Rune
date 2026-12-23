use camino::{Utf8Path, Utf8PathBuf};

use crate::shadow::Shadow;
use crate::shadow::first::tests::{FILES, Fixture, contents, files, git, holds_everything, loose};

/// Text as a Windows program writes it that does not use UTF-8.
fn wide(text: &str) -> Vec<u8> {
    std::iter::once(0xfeff)
        .chain(text.encode_utf16())
        .flat_map(u16::to_le_bytes)
        .collect()
}

fn write(fixture: &Fixture, path: &str, bytes: &[u8]) {
    std::fs::write(fixture.work().join(path), bytes).expect("file");
}

/// Stores the files as an earlier version did, with the project's attributes in
/// force, and returns the tree.
fn earlier(shadow: &Shadow, work: &Utf8Path, session: &str) -> String {
    let _ = std::fs::remove_file(shadow.git_dir().join("info/attributes"));
    let store = format!("--git-dir={}", shadow.git_dir());
    let work_tree = format!("--work-tree={work}");
    let run = |args: &[&str]| {
        let index = shadow.git_dir().join("rune-index");
        let output = std::process::Command::new("git")
            .args([&store, &work_tree])
            .args(args)
            .current_dir(work)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "GIT_CONFIG_GLOBAL",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            )
            .env("GIT_INDEX_FILE", index)
            .envs([
                ("GIT_AUTHOR_NAME", "t"),
                ("GIT_AUTHOR_EMAIL", "t@t"),
                ("GIT_COMMITTER_NAME", "t"),
                ("GIT_COMMITTER_EMAIL", "t@t"),
            ])
            .output()
            .expect("git runs");
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    };
    run(&["add", "-A", "--", "."]);
    let tree = run(&["write-tree"]);
    let commit = run(&["commit-tree", &tree, "-m", "earlier"]);
    run(&["update-ref", &format!("refs/rune/{session}"), &commit]);
    tree
}

/// The store of a project, opened with the plain spelling git takes.
fn opened(fixture: &Fixture) -> (Shadow, Utf8PathBuf) {
    let work = fixture.work();
    let shadow = fixture.open(&work);
    let plain = shadow.work_tree.clone();
    (shadow, plain)
}

fn paths(shadow: &Shadow, from: &str, to: &str) -> Vec<String> {
    let changes = shadow.diff(from, to).expect("compared");
    changes.into_iter().map(|change| change.path).collect()
}

#[test]
fn a_snapshot_of_an_earlier_version_goes_back_to_the_files_as_they_were() {
    let fixture = Fixture::new(&[]);
    let work = fixture.work();
    let attributes = "* text=auto\n*.rc text eol=crlf working-tree-encoding=UTF-16LE-BOM\n\
                      gone.txt text eol=crlf\n*.id ident\n";
    write(&fixture, ".gitattributes", attributes.as_bytes());
    for file in files(&work) {
        if file.starts_with("src/") {
            write(&fixture, &file, format!("{file}\r\nend\r\n").as_bytes());
        }
    }
    write(&fixture, "dos.txt", b"one\r\ntwo\r\n");
    write(&fixture, "unix.txt", b"one\ntwo\n");
    write(&fixture, "mixed.txt", b"one\r\ntwo\n");
    write(&fixture, "app.rc", &wide("one\r\n"));
    write(&fixture, "same.rc", &wide("same\r\n"));
    write(&fixture, "gone.txt", b"gone\r\n");
    write(&fixture, "gone.rc", &wide("gone\r\n"));
    write(&fixture, "word.id", b"$Id: someone else's $\n");
    fixture.commit(&[]);
    let before = contents(&work);
    let (shadow, plain) = opened(&fixture);
    let first = earlier(&shadow, &plain, "s1");
    write(&fixture, "dos.txt", b"one\r\n2\r\n");
    write(&fixture, "unix.txt", b"one\n2\n");
    write(&fixture, "app.rc", &wide("two\r\n"));
    write(&fixture, "new.txt", b"new\r\n");
    for file in ["gone.txt", "gone.rc"] {
        std::fs::remove_file(work.join(file)).expect("remove");
    }
    let second = earlier(&shadow, &plain, "s2");
    let after = contents(&work);

    let few = loose(&shadow);
    let (now, skipped) = shadow.stage().expect("stage");
    assert_eq!(skipped, Vec::<String>::new());
    holds_everything(&shadow, &work, &now);
    // Folders are objects too.
    let made = loose(&shadow) - few;
    assert!(made < 30, "{made} objects of their own");
    assert_eq!(paths(&shadow, &second, &now), Vec::<String>::new());
    assert_eq!(paths(&shadow, &now, &second), Vec::<String>::new());

    let changed = [
        "app.rc", "dos.txt", "gone.rc", "gone.txt", "new.txt", "unix.txt",
    ];
    assert_eq!(paths(&shadow, &now, &first), changed);
    shadow.restore(&now, &first).expect("restore");
    assert_eq!(contents(&work), before);
    // And forward again, to a snapshot of today and to one from before.
    let (back, _) = shadow.stage().expect("stage");
    shadow.restore(&back, &now).expect("restore");
    assert_eq!(contents(&work), after);
    // Nothing is left of the folder the older ones are read in.
    let left = std::fs::read_dir(shadow.git_dir())
        .expect("store")
        .flatten();
    let left: Vec<_> = left
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("rune-older"))
        .collect();
    assert_eq!(left, Vec::<String>::new());
}

#[test]
fn a_store_of_an_earlier_version_reads_only_what_it_does_not_hold() {
    let fixture = Fixture::new(&[]);
    let work = fixture.work();
    write(&fixture, ".gitattributes", b"* text=auto\n");
    for file in files(&work) {
        if file.starts_with("src/1/") || file.starts_with("src/2/") {
            continue;
        }
        if file.starts_with("src/") {
            write(&fixture, &file, format!("{file}\r\n").as_bytes());
        }
    }
    write(&fixture, "mixed.txt", b"one\r\ntwo\n");
    fixture.commit(&[]);
    let (shadow, plain) = opened(&fixture);
    earlier(&shadow, &plain, "s1");
    let converted = files(&work)
        .iter()
        .filter(|file| file.starts_with("src/"))
        .count();
    assert_eq!(converted, FILES);
    assert_eq!(shadow.upgrade().expect("upgrade"), ["mixed.txt"]);
    assert_eq!(shadow.upgrade().expect("again"), Vec::<String>::new());
    let (now, _) = shadow.stage().expect("stage");
    holds_everything(&shadow, &work, &now);
}

#[test]
fn a_change_of_line_endings_alone_is_seen_right_after_the_upgrade() {
    let fixture = Fixture::new(&[]);
    let work = fixture.work();
    write(&fixture, ".gitattributes", b"* text=auto\n");
    write(&fixture, "script.sh", b"one\ntwo\n");
    fixture.commit(&[]);
    let (shadow, plain) = opened(&fixture);
    let older = earlier(&shadow, &plain, "s1");
    let (start, _) = shadow.stage().expect("stage");
    assert_eq!(start, older, "nothing here was converted");
    write(&fixture, "script.sh", b"one\r\ntwo\r\n");
    let (end, _) = shadow.stage().expect("stage");
    assert_eq!(paths(&shadow, &start, &end), ["script.sh"]);
    shadow.restore(&end, &start).expect("restore");
    let script = std::fs::read(work.join("script.sh")).expect("file");
    assert_eq!(script, b"one\ntwo\n");
}

#[test]
fn a_store_that_never_took_a_snapshot_is_brought_up_to_date() {
    let fixture = Fixture::new(&[]);
    let work = fixture.work();
    write(&fixture, ".gitattributes", b"* text eol=crlf\n");
    write(&fixture, "dos.txt", b"one\r\n");
    let shadow = fixture.open(&work);
    std::fs::remove_file(shadow.git_dir().join("info/attributes")).expect("as before");
    let (now, _) = shadow.stage().expect("stage");
    holds_everything(&shadow, &work, &now);
}

#[test]
fn a_pointer_as_large_as_its_file_is_not_taken_for_it() {
    // The id of an object and a line break are 41 bytes.
    let config = ["filter.large.clean=git hash-object --stdin"];
    let fixture = Fixture::new(&config);
    let work = fixture.work();
    write(&fixture, ".gitattributes", b"*.psd filter=large\n");
    write(&fixture, "art.psd", &[7; 41]);
    fixture.commit(&config);
    let stored = git(&work, &config, &["cat-file", "blob", "HEAD:art.psd"]);
    assert_eq!(stored.len(), 41, "the repository has a pointer");
    let shadow = fixture.open(&work);
    let taken = shadow.snapshot("s1", "first").expect("snapshot");
    holds_everything(&shadow, &work, &taken.tree);
}

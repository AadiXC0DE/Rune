use rune_tools::contract::ExecutionContext;

use super::*;
use crate::session::test_support::{checkpointed_host, checkpointed_turn, plain_rows, test_host};

fn paint() -> Paint {
    Paint {
        accent: String::new(),
        dim: String::new(),
        reset: "",
        diff: DiffStyle::plain(),
        ascii: true,
    }
}

fn change(path: &str, old: Option<&str>, new: Option<&str>) -> Change {
    let held = |text: Option<&str>| text.map_or(Held::Absent, |text| Held::Text(text.to_owned()));
    Change::between(
        Utf8PathBuf::from("/w").join(path),
        path.to_owned(),
        &held(old),
        &held(new),
    )
    .expect("a change")
}

fn shown(review: &mut Review, width: usize) -> Vec<String> {
    let (rows, _) = review.rows(width, &paint());
    let rows: Vec<String> = rows.into_iter().map(|row| row.text).collect();
    plain_rows(&rows)
        .iter()
        .map(|row| row.trim_end().to_owned())
        .collect()
}

fn numbered(changed: &[usize]) -> String {
    let mut text = String::new();
    for line in 1..=20 {
        let mark = if changed.contains(&line) { "!" } else { "" };
        let _ = writeln!(text, "line {line}{mark}");
    }
    text
}

fn two_files() -> Review {
    Review::new(
        vec![
            change("src/a.rs", Some(&numbered(&[])), Some(&numbered(&[2, 15]))),
            change("Cargo.lock", Some("one\n"), Some("two\n")),
        ],
        &Closed::new(),
    )
}

#[test]
fn created_and_edited_files_are_listed_with_why_they_come_there() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = Utf8PathBuf::from_path_buf(dir.path().to_owned()).expect("utf8");
    let mut host = test_host();
    host.context = ExecutionContext::new(root.clone());
    std::fs::write(root.join("edited.rs"), "one\nTWO\n").expect("edited");
    std::fs::write(root.join("setup.sh"), "new\n").expect("created");
    std::fs::write(root.join("same.txt"), "same").expect("same");
    std::fs::write(root.join("ends.txt"), "a\r\n").expect("ends");
    std::fs::write(root.join("raw"), b"\0").expect("binary");
    {
        let mut undo = lock_value(&host.undo.before);
        undo.insert("edited.rs".into(), Some(b"one\ntwo\n".to_vec()));
        undo.insert(root.join("setup.sh"), None);
        // Made and removed in the session: no net change.
        undo.insert(root.join("gone.txt"), None);
        undo.insert(root.join("same.txt"), Some(b"same".to_vec()));
        undo.insert(root.join("ends.txt"), Some(b"a\n".to_vec()));
        undo.insert(root.join("raw"), Some(b"text".to_vec()));
    }
    let entries = diff_entries(&host, None, false).expect("changes");
    let texts: Vec<&str> = entries.iter().map(|entry| entry.text.as_str()).collect();
    assert_eq!(texts.len(), 5, "{texts:?}");
    assert!(
        texts[0].starts_with("--- /dev/null\n+++ b/setup.sh  (runs or sets up tools)\n"),
        "{}",
        texts[0]
    );
    let edited = texts[1];
    assert!(
        edited.starts_with("--- a/edited.rs\n+++ b/edited.rs\n"),
        "{edited}"
    );
    assert!(
        edited.contains("- two") && edited.contains("+ TWO"),
        "{edited}"
    );
    assert!(texts[2].contains("b/raw\n    binary"), "{}", texts[2]);
    assert!(
        texts[3].contains("only line endings changed"),
        "{}",
        texts[3]
    );
    // Nobody is told that this is everything when it is not known.
    assert!(texts[4].starts_with("without checkpoints"), "{}", texts[4]);
    let only = diff_entries(&host, Some("edited.rs"), false).expect("one");
    assert_eq!(only.len(), 2);
    assert_eq!(
        diff_entries(&host, Some("docs"), false).expect_err("none"),
        "no changes under docs"
    );
}

/// What a command changed was not in `/diff`, and after coming back to a session
/// nothing was, since only the file tools of this run were known.
#[test]
fn what_commands_changed_is_in_the_review() {
    let Some((_root, workspace, host)) = checkpointed_host() else {
        return;
    };
    let write = |name: &str, text: &str| {
        std::fs::create_dir_all(workspace.join(name).parent().expect("folder")).expect("folder");
        std::fs::write(workspace.join(name), text).expect("write");
    };
    checkpointed_turn(&host, 1, || {
        write("a.txt", "by a command\n");
        write("deep/made.rs", "fn made() {}\n");
    });
    write("own.txt", "by the user\n");
    // The file tools name files from the workspace on: no second entry.
    let named = Some(b"first\n".to_vec());
    lock_value(&host.undo.before).insert("./a.txt".into(), named);
    lock_value(&host.undo.before).insert("deep/../deep/made.rs".into(), None);
    let names = |under: Option<&str>| -> Vec<String> {
        let changes = changes(&host, under, false).unwrap_or_default();
        let files = changes.files.into_iter();
        files.map(|change| change.shown).collect()
    };
    assert_eq!(names(None), ["deep/made.rs", "a.txt"]);
    assert_eq!(names(Some("deep")), ["deep/made.rs"]);
    assert!(names(Some("own.txt")).is_empty());
    let entries = diff_entries(&host, None, false).expect("changes");
    assert!(entries[1].text.contains("- first"), "{}", entries[1].text);
    assert!(
        entries
            .iter()
            .all(|entry| !entry.text.starts_with("without checkpoints"))
    );
    // Undone, it is no change any more.
    host.checkpoint_restore(crate::checkpoint::RestoreAsk::UndoConfirm, false)
        .expect("undone");
    assert!(names(None).is_empty());
}

#[test]
fn generated_files_are_closed_and_the_rest_is_open() {
    let mut review = two_files();
    let rows = shown(&mut review, 60);
    assert_eq!(rows[0], "> - src/a.rs  +2 -2");
    assert_eq!(rows[1], "     1  1   line 1");
    assert_eq!(rows[2], "     2    - line 2");
    assert_eq!(rows[3], "        2 + line 2!");
    assert!(rows.contains(&"    ...".to_owned()), "{rows:?}");
    assert_eq!(
        rows.last().map(String::as_str),
        Some("  + Cargo.lock  +1 -1  generated")
    );
}

#[test]
fn every_row_with_a_place_is_the_line_it_stands_for() {
    let mut review = two_files();
    review.toggle_all();
    review.toggle_all();
    for spot in review.spots() {
        review.at = spot;
        let (rows, here) = review.rows(80, &paint());
        assert_eq!(rows[here].spot, Some(spot));
        let text = review.text_at(spot);
        assert!(
            rows[here].text.contains(text),
            "{text}: {}",
            rows[here].text
        );
        assert!(rows[here].text.starts_with("> "));
    }
}

#[test]
fn keys_go_by_lines_changes_and_files_and_stop_at_the_ends() {
    let mut review = two_files();
    let place = |file, line| Spot { file, line };
    review.step(-1);
    assert_eq!(review.at, place(0, None));
    review.step(2);
    assert_eq!(review.at, place(0, Some(1)));
    // The second hunk, then around to the first.
    assert!(review.next(false));
    let second = review.at;
    assert!(review.starts_hunk(second) && second.line > Some(1));
    assert!(review.next(false));
    assert_eq!(review.at, place(0, Some(0)));
    review.step(isize::MAX);
    assert_eq!(review.at, place(1, None));
    review.step(isize::MIN);
    assert_eq!(review.at, place(0, None));

    review.query = "LINE 15!".to_owned();
    assert!(review.next(false));
    assert_eq!(review.text_at(review.at), "line 15!");
    review.query = "nowhere".to_owned();
    assert!(!review.next(false));

    // A file that has been read is closed, and the next one is there.
    review.toggle();
    assert_eq!((review.at, review.open[0]), (place(1, None), false));
}

#[test]
fn comments_name_the_file_the_line_and_what_it_says() {
    let mut review = two_files();
    assert_eq!(review.message(), None);
    let at = |review: &Review, text: &str| {
        let mut spots = review.spots().into_iter();
        spots
            .find(|spot| review.text_at(*spot) == text)
            .expect("spot")
    };
    let (added, file) = (
        at(&review, "line 15!"),
        Spot {
            file: 1,
            line: None,
        },
    );
    let removed = at(&review, "line 2");
    for (spot, comment) in [
        (file, "why did this change?"),
        (added, "say what the mark means"),
        (removed, "keep this"),
    ] {
        review.comments.insert(spot, comment.to_owned());
    }
    assert_eq!(
        review.message().as_deref(),
        Some(
            "Comments on the changes:\n\
             \n\
             src/a.rs, line 2 before the change\n\
             > line 2\n\
             keep this\n\
             \n\
             src/a.rs:15\n\
             > line 15!\n\
             say what the mark means\n\
             \n\
             Cargo.lock\n\
             why did this change?"
        )
    );
    // They are where they were made, whatever the width.
    for width in [80, 24] {
        review.bodies.clear();
        let rows = shown(&mut review, width);
        let line = rows.iter().position(|row| row.contains("+ line 15!"));
        let comment = rows.iter().position(|row| row.contains("| say what"));
        assert_eq!(line.map(|line| line + 1), comment, "{rows:?}");
        assert!(rows.iter().all(|row| str_width(row) <= width), "{rows:?}");
    }
}

#[test]
fn a_closed_file_stays_closed_until_it_changes_again() {
    let mut closed = Closed::new();
    let mut review = two_files();
    review.toggle();
    review.close(&mut closed);
    assert_eq!(closed.len(), 1, "a generated file is closed by itself");

    let same = change("src/a.rs", Some(&numbered(&[])), Some(&numbered(&[2, 15])));
    let mut review = Review::new(vec![same], &closed);
    assert_eq!(shown(&mut review, 60), ["> + src/a.rs  +2 -2"]);

    let other = change("src/a.rs", Some(&numbered(&[])), Some(&numbered(&[2])));
    let mut review = Review::new(vec![other], &closed);
    let rows = shown(&mut review, 80);
    assert_eq!(rows[0], "> - src/a.rs  +1 -1  changed since you closed it");
    review.close(&mut closed);
    assert!(closed.is_empty());
}

#[test]
fn a_file_name_cannot_draw_on_the_screen() {
    let mut review = Review::new(
        vec![change("a\u{1b}[2J.rs", None, Some("x\u{1b}[2J\n"))],
        &Closed::new(),
    );
    let (rows, _) = review.rows(80, &paint());
    assert!(rows.iter().all(|row| !row.text.contains('\u{1b}')));
    review.comments.insert(
        Spot {
            file: 0,
            line: Some(0),
        },
        "x".to_owned(),
    );
    assert!(!review.message().expect("message").contains('\u{1b}'));
    assert!(!review.plain_text().contains('\u{1b}'));
}

#[test]
fn a_long_name_keeps_its_end_on_a_narrow_screen() {
    let name = "src/cart/total_price_with_discount.py";
    let mut review = Review::new(vec![change(name, None, Some("x"))], &Closed::new());
    let rows = shown(&mut review, 44);
    assert!(rows[0].contains(".py  new, 1 line"), "{rows:?}");
}

fn text(text: &str) -> Held {
    Held::Text(text.to_owned())
}

fn facts(old: &Held, new: &Held) -> Option<String> {
    let change = Change::between("/w/f".into(), "f".to_owned(), old, new)?;
    let note = change.note.clone().unwrap_or_default();
    Some(format!("{}|{note}", change.facts()))
}

/// Each of these was shown as something it was not.
#[test]
fn what_is_no_text_is_told_as_it_is() {
    let binary = |bytes: &[u8]| Held::from_bytes(bytes.to_vec());
    let link = || Held::was(Was::Link(Ok(b"a".to_vec())), None);
    for (old, new, expected) in [
        // A log no snapshot held was cut short: it is not new.
        (
            Held::was(Was::Large, None),
            text("x\n"),
            Some("|text now, was too large for a snapshot"),
        ),
        (link(), text("a\n"), Some("|text now, was a link to a")),
        (link(), Held::link("a"), None),
        (
            link(),
            Held::link("b"),
            Some("|a link to b, was a link to a"),
        ),
        (binary(b"\0a"), binary(b"\0a"), None),
        (binary(b"\0a"), binary(b"\0b"), Some("|binary")),
        (binary(b"\0a"), Held::Absent, Some("deleted|binary")),
        (Held::Absent, text(""), Some("new, 0 lines|empty file")),
        (
            text("a\r\nb\r\n"),
            text("a\nB\n"),
            Some("+1 -1  line endings changed too|"),
        ),
        (
            text("a\r\n"),
            text("a\n"),
            Some("|only line endings changed"),
        ),
    ] {
        assert_eq!(facts(&old, &new).as_deref(), expected);
    }
    // A closed binary file that changes again is open again.
    let change = |bytes: &[u8]| {
        Change::between("/w/f".into(), "f".to_owned(), &Held::Absent, &binary(bytes))
            .expect("a change")
    };
    let mut review = Review::new(vec![change(b"\0a")], &Closed::new());
    review.toggle();
    let mut closed = Closed::new();
    review.close(&mut closed);
    assert_eq!(Review::new(vec![change(b"\0a")], &closed).open, [false]);
    assert_eq!(Review::new(vec![change(b"\0b")], &closed).open, [true]);
}

#[cfg(unix)]
#[test]
fn a_file_that_can_be_run_now_is_in_the_review() {
    use std::os::unix::fs::PermissionsExt as _;

    let Some((_root, workspace, host)) = checkpointed_host() else {
        return;
    };
    let runs = |name: &str| {
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(workspace.join(name), mode).expect("mode");
    };
    std::fs::write(workspace.join("b.txt"), "b\n").expect("file");
    checkpointed_turn(&host, 1, || {
        runs("a.txt");
        std::fs::write(workspace.join("b.txt"), "B\n").expect("file");
        runs("b.txt");
    });
    let changes = changes(&host, None, false).expect("changes").files;
    let told: Vec<String> = changes.iter().map(Change::facts).collect();
    assert_eq!(
        told,
        ["can be run now  text", "+1 -1  can be run now  text"]
    );
    assert_eq!(changes[0].note.as_deref(), Some("the content is the same"));
}

#[test]
fn what_is_missing_from_the_list_is_said_above_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = Utf8PathBuf::from_path_buf(dir.path().to_owned()).expect("utf8");
    let mut host = test_host();
    host.context = ExecutionContext::new(root.clone());
    for file in 0..=MOST_FILES {
        lock_value(&host.undo.before).insert(root.join(format!("gone{file}")), Some(vec![b'x']));
    }
    let changes = changes(&host, None, false).expect("changes");
    assert_eq!(changes.files.len(), MOST_FILES);
    assert!(
        changes.notes[1].starts_with("1 more changed"),
        "{:?}",
        changes.notes
    );
    let mut review = two_files();
    review.notes = changes.notes;
    let rows = shown(&mut review, 80);
    assert!(rows[1].starts_with("  1 more changed"), "{rows:?}");
    assert!(rows[2].starts_with("> - src/a.rs"), "{rows:?}");
}

#[test]
fn the_way_out_is_the_first_hint_at_every_width() {
    for (width, expected) in [
        (44, "q leave   c comment   enter open/close"),
        (
            80,
            "q leave   c comment   enter open/close   tab next file   n/N change   / search",
        ),
        (
            120,
            "q leave   c comment   enter open/close   tab next file   n/N change   / search",
        ),
    ] {
        assert_eq!(hint_row(0, width), expected);
        for comments in [1, 12, 120] {
            let row = hint_row(comments, width);
            assert!(row.starts_with("q leave   "), "{row}");
            assert!(row.contains(&comments.to_string()), "{row}");
            assert!(str_width(&row) <= width, "{width}: {row}");
        }
    }
}

/// Two files of one size were taken for the same, so `/diff` said that nothing changed.
#[test]
fn a_change_in_a_large_file_is_in_the_review() {
    let Some((_root, workspace, host)) = checkpointed_host() else {
        return;
    };
    let body = |lines: usize, word: &str| -> String {
        (0..lines).fold(String::new(), |mut text, line| {
            let _ = writeln!(text, "line {line} value_{line} = {word}({})", line % 97);
            text
        })
    };
    let git = |arguments: &[&str]| {
        let done = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t.invalid"])
            .args(arguments)
            .current_dir(&workspace)
            .output()
            .expect("git");
        assert!(done.status.success(), "{done:?}");
    };
    let write = |name: &str, text: &str| {
        std::fs::write(workspace.join(name), text).expect("write");
    };
    let (big, huge) = (body(50_000, "compute"), body(150_000, "compute"));
    assert!(big.len() > 1024 * 1024 && huge.len() > LARGEST);
    write("big.py", &big);
    write("huge.py", &huge);
    git(&["add", "-A"]);
    git(&["commit", "-qm", "init"]);
    let listed = || -> Vec<String> {
        let files = changes(&host, None, false).unwrap_or_default().files;
        let told = files.iter().map(|change| {
            let note = change.note.as_deref().unwrap_or_default();
            format!(
                "{}|+{} -{}|{note}",
                change.shown, change.added, change.removed
            )
        });
        told.collect()
    };
    checkpointed_turn(&host, 1, || {
        write("big.py", &big.replacen("value_100 ", "VALUE_100 ", 1));
        write("huge.py", &huge.replacen("value_100 ", "VALUE_100 ", 1));
    });
    let large = format!(
        "huge.py|+0 -0|too large to show, {} bytes, was not kept: it is over 2 MiB",
        huge.len()
    );
    assert_eq!(listed(), ["big.py|+1 -1|", large.as_str()]);
    checkpointed_turn(&host, 2, || {
        write("big.py", &body(50_000, "COMPUTE"));
    });
    let many = "big.py|+50000 -50000|too many lines to show, +50000 -50000";
    assert_eq!(listed(), [many, large.as_str()]);
    // Of what a file tool changes the original is kept, so it is told by its content.
    write("other.py", &huge);
    let named = |turn: u64, text: &str| {
        let checkpoints = host.undo.checkpoints.as_ref().expect("checkpoints");
        checkpoints.turn_started(turn);
        assert!(checkpoints.wait_for_start(Duration::from_secs(60)));
        let change = crate::checkpoint::Change::of(vec!["other.py".to_owned()]);
        checkpoints.before_change(false, &workspace, change, &|_| {});
        write("other.py", text);
        checkpoints.turn_finished(turn, None);
        assert!(checkpoints.wait_idle(Duration::from_secs(60)));
    };
    named(3, &huge.replacen("value_100 ", "VALUE_100 ", 1));
    let other = format!("other.py|+0 -0|too large to show, {} bytes", huge.len());
    assert_eq!(listed(), [many, large.as_str(), other.as_str()]);
    named(4, &huge);
    assert_eq!(listed(), [many, large.as_str()]);
}

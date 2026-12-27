use rune_agent::Host;
use rune_core::id::SessionId;
use rune_tools::contract::ExecutionContext;

use super::*;
use crate::session::commands::{Handled, handle_command};
use crate::session::test_support::{SharedBuffer, empty_commands, test_host, test_info};
#[cfg(unix)]
use crate::session::test_support::{checkpointed_host, checkpointed_turn};

#[test]
fn the_undo_command_is_recognized_rather_than_unknown() {
    let mut output = Vec::new();
    let action = handle_command(
        "undo",
        "",
        &empty_commands(),
        None,
        Utf8Path::new("/w"),
        &test_info(),
        &mut output,
    )
    .expect("handled");
    assert_eq!(action, Handled::Undo);
}

#[test]
fn undo_preview_arguments_dispatch_without_applying_undo() {
    for arguments in ["preview", "  preview  "] {
        let mut output = Vec::new();
        assert_eq!(
            handle_command(
                "undo",
                arguments,
                &empty_commands(),
                None,
                Utf8Path::new("/w"),
                &test_info(),
                &mut output,
            )
            .expect("handled"),
            Handled::UndoPreview,
        );
        assert!(output.is_empty());
    }
}

/// `/undo previw` went back at once.
#[test]
fn a_word_that_undo_does_not_know_goes_back_nowhere() {
    for (name, arguments, expected) in [
        ("undo", "previw", "usage: /undo [preview|confirm]"),
        ("undo", "3 turns please", "usage: /undo [preview|confirm]"),
        ("redo", "conf", "usage: /redo [confirm]"),
    ] {
        let mut output = Vec::new();
        let handled = handle_command(
            name,
            arguments,
            &empty_commands(),
            None,
            Utf8Path::new("/w"),
            &test_info(),
            &mut output,
        );
        assert_eq!(handled.expect("handled"), Handled::Continue);
        assert_eq!(String::from_utf8_lossy(&output).trim(), expected);
    }
}

#[test]
fn undo_preview_shows_file_diffs_and_preserves_bytes_and_journals() {
    for accessible in [false, true] {
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let paths = Paths {
            config_root: root.join("config"),
            state_root: root.join("state"),
            data_root: root.join("data"),
        };
        let id = SessionId::generate();
        let mut host = test_host();
        host.accessible = accessible;
        lock_value(&host.endpoint).offline = true;
        host.context = ExecutionContext::new(root.to_owned());
        host.fresh_turn_context();
        host.recorder = Some(Arc::new(Mutex::new(
            Recorder::create(&paths, &id).expect("recorder"),
        )));
        host.registry
            .insert(Box::new(rune_tools::WriteFile::new()))
            .expect("registered");
        let changed = root.join("changed.txt");
        let created = root.join("created.txt");
        std::fs::write(&changed, "original café\n").expect("fixture");
        for (path, content) in [
            (&changed, "intermediate\n"),
            (&changed, "latest 界"),
            (&created, "created\n"),
        ] {
            let output = host
                .execute(
                    "write_file",
                    &serde_json::json!({"path": path, "content": content}),
                )
                .expect("write");
            assert!(!output.is_error, "{}", output.text);
        }
        let journal = host.undo.before.lock().expect("lock").clone();
        let events = host.events.lock().expect("lock").len();
        let log_path = paths
            .sessions_dir()
            .join(id.as_str())
            .join(rune_session::store::EVENTS_FILE);
        let log = std::fs::read(&log_path).expect("journal");
        let expected = host.preview_undo();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let mut sink = LockedSink {
            stream: Arc::new(Mutex::new(SharedBuffer(Arc::clone(&captured)))),
        };
        for _ in 0..2 {
            let preview = host.preview_undo();
            assert_eq!(
                preview, expected,
                "preview consumed or changed undo records"
            );
            flush_lines(&host, &mut sink, &preview).expect("display preview");
        }
        let text = String::from_utf8(captured.lock().expect("lock").clone()).expect("utf8");
        for fragment in [
            "undo preview (files and mutation journal unchanged)",
            "would restore changed.txt",
            "would remove created.txt",
            "-latest 界",
            "+original café",
            "-created",
            "+++ /dev/null",
            "\\ No newline at end of file",
        ] {
            assert!(text.contains(fragment), "missing {fragment:?}: {text}");
        }
        assert!(!text.contains("intermediate"));
        assert_eq!(
            std::fs::read(&changed).expect("read"),
            "latest 界".as_bytes()
        );
        assert_eq!(std::fs::read(&created).expect("read"), b"created\n");
        assert_eq!(*host.undo.before.lock().expect("lock"), journal);
        assert_eq!(host.events.lock().expect("lock").len(), events);
        assert_eq!(std::fs::read(&log_path).expect("journal"), log);
        host.undo().expect("undo remains available");
        assert_eq!(
            std::fs::read(&changed).expect("read"),
            "original café\n".as_bytes()
        );
        assert!(!created.exists());
        assert!(!host.can_undo());
    }
}

#[test]
fn undo_preview_of_a_rename_shows_restoration_and_removal_without_applying_them() {
    let dir = tempfile::tempdir().expect("temp");
    let root = Utf8Path::from_path(dir.path()).expect("utf8");
    let mut host = test_host();
    host.context = ExecutionContext::new(root.to_owned());
    host.fresh_turn_context();
    host.registry
        .insert(Box::new(rune_tools::RenameFile))
        .expect("registered");
    let source = root.join("source");
    let destination = root.join("destination");
    std::fs::write(&source, "body\n").expect("fixture");
    assert!(
        !host
            .execute(
                "rename_file",
                &serde_json::json!({"path": "source", "new_path": "destination"}),
            )
            .expect("rename")
            .is_error
    );
    let journal = host.undo.before.lock().expect("lock").clone();
    let preview = host.preview_undo().join("\n");
    for fragment in [
        "would restore source\n--- /dev/null\n+++ source\n@@ -0,0 +1,1 @@\n+body",
        "would remove destination\n--- destination\n+++ /dev/null\n@@ -1,1 +0,0 @@\n-body",
    ] {
        assert!(preview.contains(fragment), "{preview}");
    }
    assert!(!source.exists());
    assert_eq!(std::fs::read(&destination).expect("read"), b"body\n");
    assert_eq!(*host.undo.before.lock().expect("lock"), journal);
    host.undo().expect("undo");
    assert_eq!(std::fs::read(&source).expect("read"), b"body\n");
    assert!(!destination.exists());
}

#[test]
fn undo_preview_reports_read_errors_and_keeps_all_records() {
    let dir = tempfile::tempdir().expect("temp");
    let root = Utf8Path::from_path(dir.path()).expect("utf8");
    let host = test_host();
    assert!(host.preview_undo()[0].contains("nothing to undo"));
    let unreadable = root.join("directory");
    let readable = root.join("readable");
    std::fs::write(&unreadable, "original").expect("fixture");
    host.remember(&unreadable);
    std::fs::remove_file(&unreadable).expect("remove");
    std::fs::create_dir(&unreadable).expect("directory");
    host.remember(&readable);
    std::fs::write(&readable, "body\n").expect("fixture");
    let journal = host.undo.before.lock().expect("lock").clone();
    let preview = host.preview_undo().join("\n");
    assert!(
        preview.contains(&format!(
            "`{}` could not be previewed:",
            host.keyed(&unreadable)
        )),
        "{preview}"
    );
    assert!(
        preview.contains(&format!("would remove {}", host.keyed(&readable))),
        "{preview}"
    );
    assert!(preview.contains("-body"), "{preview}");
    assert_eq!(*host.undo.before.lock().expect("lock"), journal);
    assert!(unreadable.is_dir());
    assert_eq!(std::fs::read(&readable).expect("read"), b"body\n");
}

#[test]
fn undo_preview_refuses_large_files_without_consuming_records() {
    let dir = tempfile::tempdir().expect("temp");
    let path = Utf8Path::from_path(dir.path()).expect("utf8").join("large");
    let host = test_host();
    host.remember(&path);
    std::fs::File::create(&path)
        .expect("file")
        .set_len(rune_tools::mutation::MAX_WRITE_BYTES as u64 + 1)
        .expect("length");
    assert!(
        host.preview_undo()
            .join("\n")
            .contains("could not be previewed")
    );
    assert!(host.can_undo());
}

#[cfg(unix)]
#[test]
fn undo_preview_refuses_fifo() {
    let dir = tempfile::tempdir().expect("temp");
    let path = Utf8Path::from_path(dir.path()).expect("utf8").join("fifo");
    let host = test_host();
    host.remember(&path);
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .expect("mkfifo")
            .success()
    );
    assert!(host.preview_undo().join("\n").contains("regular file"));
    assert!(host.can_undo());
}

#[test]
fn undo_diffs_cover_context_newlines_binary_empty_and_unchanged_files() {
    let path = Utf8Path::new("file");
    assert_eq!(
        undo_diff(path, Some(b"same\n"), Some(b"same\n")),
        ["no byte changes"]
    );
    assert_eq!(undo_diff(path, None, None), ["no byte changes"]);
    assert_eq!(
        undo_diff(path, Some(b""), None),
        ["--- file", "+++ /dev/null", "@@ -0,0 +0,0 @@"]
    );
    assert_eq!(
        undo_diff(path, None, Some(b"")),
        ["--- /dev/null", "+++ file", "@@ -0,0 +0,0 @@"]
    );
    assert_eq!(
        undo_diff(path, Some(b"line"), Some(b"line\n")),
        [
            "--- file",
            "+++ file",
            "@@ -1,1 +1,1 @@",
            "-line",
            "\\ No newline at end of file",
            "+line",
        ]
    );
    for bytes in [&b"\xff"[..], &b"\0"[..]] {
        assert_eq!(
            undo_diff(path, Some(bytes), Some(b"a")),
            [
                "--- file",
                "+++ file",
                "binary contents differ (1 -> 1 bytes)",
            ]
        );
    }
    let old = b"1\n2\n3\n4\n5\ncurrent\n7\n8\n9\n10\n";
    let new = b"1\n2\n3\n4\n5\noriginal\n7\n8\n9\n10\n";
    assert_eq!(
        undo_diff(path, Some(old), Some(new)),
        [
            "--- file",
            "+++ file",
            "@@ -3,7 +3,7 @@",
            " 3",
            " 4",
            " 5",
            "-current",
            "+original",
            " 7",
            " 8",
            " 9",
        ]
    );
}

#[test]
fn only_the_two_file_rewriting_tools_are_treated_as_mutations() {
    // A shell command changes something, but what it changed cannot be read
    // off its arguments, so offering an undo for it would be a lie.
    let write = serde_json::json!({ "path": "a.txt", "content": "x" });
    assert_eq!(
        mutating_path("write_file", &write).map(Utf8Path::to_owned),
        Some(Utf8PathBuf::from("a.txt"))
    );
    assert_eq!(
        mutating_path("edit_file", &write).map(Utf8Path::to_owned),
        Some(Utf8PathBuf::from("a.txt"))
    );
    assert_eq!(mutating_path("shell", &write), None);
    assert_eq!(mutating_path("read_file", &write), None);
    // A call missing its path is not a mutation this can track.
    assert_eq!(mutating_path("write_file", &serde_json::json!({})), None);
}

#[test]
fn undoing_a_creation_removes_the_file() {
    let dir = tempfile::tempdir().expect("temp");
    let root = Utf8Path::from_path(dir.path()).expect("utf8");
    let host = test_host();
    let created = root.join("made.txt");

    // Captured before the file exists, which is what the tool boundary does
    // on the call that creates it.
    host.remember(&created);
    std::fs::write(&created, "created by the session").expect("write");
    host.undo().expect("undo");
    assert!(!created.exists(), "the created file was left behind");
}

#[test]
fn oversized_rename_snapshot_refuses_mutation_and_undo_records() {
    let dir = tempfile::tempdir().expect("workspace");
    let root = Utf8Path::from_path(dir.path()).expect("utf8");
    let mut host = test_host();
    host.context = ExecutionContext::new(root.to_owned());
    host.fresh_turn_context();
    host.registry
        .insert(Box::new(rune_tools::RenameFile))
        .expect("tool");
    let source = root.join("source");
    let file = std::fs::File::create(&source).expect("source");
    file.set_len(rune_tools::mutation::MAX_WRITE_BYTES as u64 + 1)
        .expect("size");
    let output = host
        .execute(
            "rename_file",
            &serde_json::json!({"path":"source","new_path":"destination"}),
        )
        .expect("result");
    assert!(output.is_error);
    assert!(source.exists());
    assert!(!root.join("destination").exists());
    assert!(!host.can_undo());
}

#[cfg(unix)]
#[test]
fn fifo_rename_snapshot_is_refused_without_opening_it() {
    let dir = tempfile::tempdir().expect("workspace");
    let path = dir.path().join("fifo");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .expect("mkfifo")
            .success()
    );
    assert_eq!(
        rename_snapshot(Utf8Path::from_path(&path).expect("utf8"))
            .expect_err("regular files only")
            .code(),
        ErrorCode::UnsafePath
    );
}

#[cfg(unix)]
#[test]
fn unreadable_rename_source_is_not_recorded_as_absent() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().expect("workspace");
    let root = Utf8Path::from_path(dir.path()).expect("utf8");
    let source = root.join("source");
    std::fs::write(&source, "only copy").expect("source");
    std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o000)).expect("permissions");
    // Privileged test runners can still read mode-000 files.
    if std::fs::File::open(&source).is_ok() {
        return;
    }
    let mut host = test_host();
    host.context = ExecutionContext::new(root.to_owned());
    host.fresh_turn_context();
    host.registry
        .insert(Box::new(rune_tools::RenameFile))
        .expect("tool");
    let output = host
        .execute(
            "rename_file",
            &serde_json::json!({"path":"source","new_path":"destination"}),
        )
        .expect("result");
    assert!(output.is_error);
    assert!(source.exists());
    assert!(!root.join("destination").exists());
    assert!(!host.can_undo());
    std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o600)).expect("permissions");
    assert_eq!(std::fs::read(&source).expect("retained"), b"only copy");
}

#[test]
fn undoing_a_file_rename_restores_the_source_and_removes_the_destination() {
    let dir = tempfile::tempdir().expect("temp");
    let root = Utf8Path::from_path(dir.path()).expect("utf8");
    let mut host = test_host();
    host.context = ExecutionContext::new(root.to_owned());
    host.fresh_turn_context();
    host.registry
        .insert(Box::new(rune_tools::RenameFile))
        .expect("registered");
    std::fs::write(root.join("source"), [0, 255, 10]).expect("fixture");
    let output = host
        .execute(
            "rename_file",
            &serde_json::json!({"path": "source", "new_path": "destination"}),
        )
        .expect("rename");
    assert!(!output.is_error);
    assert!(!root.join("source").exists());
    assert!(root.join("destination").exists());
    host.undo().expect("undo");
    assert_eq!(
        std::fs::read(root.join("source")).expect("read"),
        [0, 255, 10]
    );
    assert!(!root.join("destination").exists());
}

#[test]
fn a_refused_file_rename_does_not_create_an_undo_record() {
    let dir = tempfile::tempdir().expect("temp");
    let root = Utf8Path::from_path(dir.path()).expect("utf8");
    let mut host = test_host();
    host.context = ExecutionContext::new(root.to_owned());
    host.fresh_turn_context();
    host.registry
        .insert(Box::new(rune_tools::RenameFile))
        .expect("registered");
    std::fs::create_dir(root.join("directory")).expect("fixture");
    let output = host
        .execute(
            "rename_file",
            &serde_json::json!({"path": "directory", "new_path": "destination"}),
        )
        .expect("tool error");
    assert!(output.is_error);
    assert!(!host.can_undo());
    assert!(root.join("directory").is_dir());
}

#[cfg(unix)]
#[test]
fn undo_reports_outside_changes_and_writes_nothing() {
    let Some((_root, workspace, host)) = checkpointed_host() else {
        return;
    };
    let file = workspace.join("a.txt");
    checkpointed_turn(&host, 1, || {
        std::fs::write(&file, "from the turn\n").expect("edit");
    });
    std::fs::write(&file, "from another editor\n").expect("edit");

    let lines = host
        .checkpoint_restore(RestoreAsk::Undo, false)
        .expect("lines");
    assert_eq!(
        lines,
        vec![
            crate::checkpoint::OUTSIDE_CHANGES.to_owned(),
            "M a.txt +1 -1".to_owned(),
            "run /undo confirm to restore anyway (a snapshot of the current state is kept, so /redo brings it back)".to_owned(),
        ]
    );
    assert_eq!(
        std::fs::read_to_string(&file).expect("read"),
        "from another editor\n"
    );
    assert!(host.take_updates().is_empty());

    let lines = host
        .checkpoint_restore(RestoreAsk::UndoConfirm, false)
        .expect("lines");
    assert_eq!(lines[0], "restored the workspace to before turn 1");
    assert_eq!(std::fs::read_to_string(&file).expect("read"), "first\n");
    let lines = host
        .checkpoint_restore(RestoreAsk::Redo, false)
        .expect("lines");
    assert_eq!(lines[0], "restored the workspace to after turn 1");
    assert_eq!(
        std::fs::read_to_string(&file).expect("read"),
        "from another editor\n"
    );
}

#[cfg(unix)]
#[test]
fn undo_then_redo_round_trips() {
    let Some((_root, workspace, host)) = checkpointed_host() else {
        return;
    };
    let made = workspace.join("made-by-command");
    let bytes = b"\x00binary\xffcontent".to_vec();
    checkpointed_turn(&host, 1, || {
        std::fs::write(&made, &bytes).expect("create");
    });
    checkpointed_turn(&host, 2, || {});

    let preview = host
        .checkpoint_restore(RestoreAsk::Undo, true)
        .expect("lines");
    assert_eq!(
        preview,
        vec![
            "undo preview: going back to before turn 1 would".to_owned(),
            "delete made-by-command".to_owned(),
        ]
    );
    assert!(made.exists(), "a preview changes nothing");
    let undone = host
        .checkpoint_restore(RestoreAsk::Undo, false)
        .expect("lines");
    assert_eq!(
        undone,
        vec![
            "restored the workspace to before turn 1".to_owned(),
            "deleted made-by-command".to_owned()
        ]
    );
    assert!(!made.exists());
    let again = host
        .checkpoint_restore(RestoreAsk::Undo, false)
        .expect("lines");
    assert_eq!(
        again,
        vec!["nothing to undo: each turn that changed files is taken back".to_owned()]
    );
    let redone = host
        .checkpoint_restore(RestoreAsk::Redo, false)
        .expect("lines");
    assert_eq!(
        redone,
        vec![
            "restored the workspace to after turn 1".to_owned(),
            "A made-by-command".to_owned()
        ]
    );
    assert_eq!(std::fs::read(&made).expect("read"), bytes);
    let none = host
        .checkpoint_restore(RestoreAsk::Redo, false)
        .expect("lines");
    assert_eq!(none, vec!["nothing to redo".to_owned()]);
}

#[cfg(unix)]
#[test]
fn restore_pushes_a_context_update() {
    let Some((_root, workspace, host)) = checkpointed_host() else {
        return;
    };
    let file = workspace.join("a.txt");
    checkpointed_turn(&host, 1, || {
        std::fs::write(&file, "one\n").expect("edit");
    });
    checkpointed_turn(&host, 2, || {
        std::fs::write(&file, "two\n").expect("edit");
    });
    let message = |turn| crate::session_log::UserMessage {
        index: 0,
        text: "edit".to_owned(),
        turn,
    };
    assert_eq!(
        crate::session::rewind::rewind_files(&host, &message(Some(1))),
        Ok(1)
    );
    assert!(crate::session::rewind::rewind_files(&host, &message(None)).is_err());

    host.checkpoint_restore(RestoreAsk::Undo, true)
        .expect("lines");
    assert!(
        host.take_updates().is_empty(),
        "a preview tells the model nothing"
    );
    host.checkpoint_restore(RestoreAsk::Undo, false)
        .expect("lines");
    assert_eq!(
        host.take_updates(),
        vec!["Files were restored to their state before turn 2.".to_owned()]
    );
    host.checkpoint_restore(RestoreAsk::Redo, false)
        .expect("lines");
    assert_eq!(
        host.take_updates(),
        vec!["Files were restored to their state after turn 2.".to_owned()]
    );
    let preview = host.restore_before_turn(1, true, false).expect("preview");
    assert!(
        matches!(&preview, crate::checkpoint::RestoreReport::Done(would) if would.changes.len() == 1)
    );
    assert_eq!(std::fs::read_to_string(&file).expect("read"), "two\n");
    host.restore_before_turn(1, false, false).expect("restore");
    assert_eq!(std::fs::read_to_string(&file).expect("read"), "first\n");
    assert_eq!(
        host.take_updates(),
        vec!["Files were restored to their state before turn 1.".to_owned()]
    );
}

#[cfg(unix)]
#[test]
fn checkpoints_off_create_no_store() {
    let present = std::process::Command::new("git")
        .args(["--version"])
        .output()
        .is_ok_and(|output| output.status.success());
    if !present {
        eprintln!("skipped: git is not installed");
        return;
    }
    let root = tempfile::tempdir().expect("tempdir");
    let base =
        Utf8PathBuf::from_path_buf(root.path().canonicalize().expect("canonical")).expect("utf8");
    let workspace = base.join("work");
    std::fs::create_dir(&workspace).expect("workspace");
    let init = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&workspace)
        .status()
        .expect("git init");
    assert!(init.success());
    let paths = Paths {
        config_root: base.join("config"),
        state_root: base.join("state"),
        data_root: base.join("data"),
    };
    let id = SessionId::generate();
    let recorder = Arc::new(Mutex::new(Recorder::create(&paths, &id).expect("create")));
    let notices = Arc::new(Mutex::new(Vec::new()));
    let store = paths.state_root.join("checkpoints");
    let off = start_checkpoints(&paths, &workspace, false, id.as_str(), &recorder, &notices);
    assert!(off.0.is_none() && !off.1);
    assert!(!store.exists());
    let on = start_checkpoints(&paths, &workspace, true, id.as_str(), &recorder, &notices);
    assert!(on.0.is_some() && !on.1);
    assert!(store.exists());
    assert!(notices.lock().expect("notices").is_empty());
}

#[test]
fn undoing_a_change_restores_the_original_bytes() {
    let dir = tempfile::tempdir().expect("temp");
    let root = Utf8Path::from_path(dir.path()).expect("utf8");
    let host = test_host();
    let changed = root.join("kept.txt");
    std::fs::write(&changed, "original\n").expect("write");

    host.remember(&changed);
    std::fs::write(&changed, "replaced\n").expect("write");
    host.undo().expect("undo");
    assert_eq!(
        std::fs::read_to_string(&changed).expect("read"),
        "original\n"
    );
}

#[test]
fn preimages_survive_a_restart() {
    let dir = tempfile::tempdir().expect("temp");
    let root = Utf8Path::from_path(dir.path()).expect("utf8");
    let store = root.join("session").join("preimages");
    let kept = root.join("kept.txt");
    let created = root.join("created.txt");
    let lost = root.join("lost.txt");
    std::fs::write(&kept, "original\n").expect("write");
    std::fs::write(&lost, "gone\n").expect("write");

    let mut first = test_host();
    first.undo.preimage_dir = Mutex::new(Some(store.clone()));
    first.remember(&kept);
    first.remember(&created);
    first.remember(&lost);
    std::fs::write(&kept, "replaced\n").expect("write");
    std::fs::write(&created, "new\n").expect("write");
    std::fs::remove_file(store.join("3.bin")).expect("remove");
    let named = first.keyed(&lost);
    drop(first);

    // A later session reads the records back; the first one per path wins
    // and a record whose bytes are gone is reported rather than guessed.
    let loaded = load_preimages(&store);
    assert_eq!(loaded.count, 3);
    assert_eq!(
        loaded.notices,
        vec![format!("undo record for {named} is missing")]
    );
    let mut second = test_host();
    second.undo.preimage_dir = Mutex::new(Some(store.clone()));
    second.undo.preimage_count = std::sync::atomic::AtomicUsize::new(loaded.count);
    second.undo.before = Mutex::new(loaded.undo);
    second.remember(&kept);
    second.undo().expect("undo");
    assert_eq!(std::fs::read_to_string(&kept).expect("read"), "original\n");
    assert!(!created.exists());
    assert!(!store.exists(), "a finished undo removes the saved records");
}

#[test]
fn the_no_repository_notice_is_shown_once() {
    let dir = tempfile::tempdir().expect("temp");
    let root = Utf8Path::from_path(dir.path()).expect("utf8");
    let with_repository = test_host();
    assert!(!with_repository.note_command_without_repository());

    let mut host = test_host();
    host.undo.preimage_dir = Mutex::new(Some(root.join("preimages")));
    assert!(host.note_command_without_repository());
    assert!(!host.note_command_without_repository());
}

#[test]
fn the_first_state_of_a_file_is_what_undo_returns_to() {
    // A chain of edits must come back to where the session found the file,
    // not to the middle of the chain.
    let dir = tempfile::tempdir().expect("temp");
    let root = Utf8Path::from_path(dir.path()).expect("utf8");
    let host = test_host();
    let path = root.join("chain.txt");
    std::fs::write(&path, "one\n").expect("write");

    host.remember(&path);
    std::fs::write(&path, "two\n").expect("write");
    host.remember(&path);
    std::fs::write(&path, "three\n").expect("write");
    host.undo().expect("undo");
    assert_eq!(std::fs::read_to_string(&path).expect("read"), "one\n");
}

#[test]
fn undoing_twice_reports_nothing_left_rather_than_doing_it_again() {
    let dir = tempfile::tempdir().expect("temp");
    let root = Utf8Path::from_path(dir.path()).expect("utf8");
    let host = test_host();
    let path = root.join("once.txt");
    assert!(!host.can_undo());
    std::fs::write(&path, "body\n").expect("write");
    host.remember(&path);
    assert!(host.can_undo());
    host.undo().expect("undo");
    assert!(!host.can_undo());
}

/// A session in a folder without a repository, with the file tools.
fn plain_host() -> (tempfile::TempDir, Utf8PathBuf, SessionHost) {
    let dir = tempfile::tempdir().expect("temp");
    let root = Utf8Path::from_path(dir.path()).expect("utf8").join("work");
    std::fs::create_dir(&root).expect("folder");
    let mut host = test_host();
    host.context = ExecutionContext::new(root.clone());
    host.undo.preimage_dir = Mutex::new(Some(root.with_file_name("preimages")));
    host.fresh_turn_context();
    host.registry
        .insert(Box::new(rune_tools::WriteFile::new()))
        .expect("registered");
    (dir, root, host)
}

/// Runs a call as a turn does, and returns whether it went well.
fn called(host: &SessionHost, name: &str, arguments: &serde_json::Value) -> bool {
    let output = host.execute(name, arguments);
    let output = output.unwrap_or_else(|error| rune_tools::ToolOutput::from_error(&error));
    let went_well = !output.is_error;
    let _ = host.post_tool_effect(&rune_agent::turn::CallResult {
        call: rune_agent::turn::PreparedCall {
            id: "1".to_owned(),
            name: name.to_owned(),
            arguments: arguments.to_string(),
        },
        output,
        executed: true,
    });
    went_well
}

/// It was taken for one that was not there, and going back removed it.
#[test]
fn a_file_nobody_could_read_is_never_removed() {
    let (_dir, root, host) = plain_host();
    let (theirs, own) = (root.join("u.txt"), root.join("app.py"));
    std::fs::write(&theirs, "theirs\n").expect("file");
    std::fs::write(&own, "one\n").expect("file");
    let Some(closed) = crate::session::test_support::Unreadable::new(&theirs) else {
        return;
    };
    let write = |path: &str, text: &str| {
        called(
            &host,
            "write_file",
            &serde_json::json!({ "path": path, "content": text }),
        )
    };
    assert!(!write("u.txt", "the model's\n"));
    assert!(write("app.py", "two\n"));
    drop(closed);
    // The call changed nothing, so there is nothing to ask about either.
    assert!(host.changed_since().is_empty());
    assert_eq!(host.undo().expect("undo"), ["restored app.py"]);
    assert_eq!(std::fs::read_to_string(&theirs).expect("there"), "theirs\n");
    assert_eq!(std::fs::read_to_string(&own).expect("there"), "one\n");
    assert!(!host.can_undo());

    // One that was changed all the same is named, each time, and left alone.
    let closed = crate::session::test_support::Unreadable::new(&theirs);
    host.remember(&theirs);
    drop(closed);
    std::fs::write(&theirs, "changed\n").expect("file");
    host.note_left_of(&["u.txt".to_owned()]);
    for lines in [
        host.preview_undo(),
        host.undo().expect("undo"),
        host.undo().expect("undo"),
    ] {
        let last = lines.last().expect("a line");
        assert!(last.contains("u.txt (it could not be read"), "{lines:?}");
    }
    assert_eq!(
        std::fs::read_to_string(&theirs).expect("there"),
        "changed\n"
    );
}

/// Reading a file after its owner had saved it made that version the session's own.
#[test]
fn a_file_read_after_it_was_saved_elsewhere_is_still_asked_about() {
    let (_dir, root, host) = plain_host();
    let path = root.join("app.py");
    std::fs::write(&path, "one\n").expect("file");
    let write = serde_json::json!({ "path": "app.py", "content": "two\n" });
    assert!(called(&host, "write_file", &write));
    assert!(host.changed_since().is_empty());
    std::fs::write(&path, "mine\n").expect("file");
    let read = serde_json::json!({ "path": "app.py" });
    assert!(called(&host, "read_file", &read));
    assert_eq!(host.changed_since(), ["M app.py"]);
}

/// It went on from what it had written.
#[test]
fn the_model_is_told_of_an_undo_without_checkpoints() {
    let (_dir, root, host) = plain_host();
    std::fs::write(
        root.join("app.py"),
        "one
",
    )
    .expect("file");
    for path in ["app.py", "new.py"] {
        let write = serde_json::json!({ "path": path, "content": "two
" });
        assert!(called(&host, "write_file", &write));
    }
    let mut sink = LockedSink {
        stream: Arc::new(Mutex::new(SharedBuffer(Arc::default()))),
    };
    report_undo(&host, &mut sink, RestoreAsk::Undo).expect("undone");
    let told = format!("{:?}", host.take_updates());
    assert!(
        told.contains("restored app.py; removed new.py. Read them"),
        "{told}"
    );
}

/// A command of the turn took the folder away too.
#[test]
fn a_file_comes_back_with_the_folder_it_was_in() {
    let (_dir, root, host) = plain_host();
    let path = root.join("d/e/t.txt");
    std::fs::create_dir_all(path.parent().expect("folder")).expect("folder");
    std::fs::write(&path, "t\n").expect("file");
    let write = serde_json::json!({ "path": "d/e/t.txt", "content": "T\n" });
    assert!(called(&host, "write_file", &write));
    std::fs::remove_dir_all(root.join("d")).expect("removed");
    assert_eq!(host.undo().expect("undo"), ["restored d/e/t.txt"]);
    assert_eq!(std::fs::read_to_string(&path).expect("there"), "t\n");
}

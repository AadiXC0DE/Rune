use std::sync::{Arc, Mutex};

use rune_agent::Host;
use rune_agent::turn::StopReason;
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_term::probe::TerminalEnv;
use rune_tools::contract::ExecutionContext;

use super::*;
use crate::session::test_support::{SharedSink, capture_output, test_host};
use crate::session::turn_report::report_turn;

/// The row of a call that said nothing else of itself than its target.
fn tool_row(
    name: &str,
    target: &str,
    output: &ToolOutput,
    elapsed: std::time::Duration,
    glyphs: RowGlyphs,
) -> ToolRow {
    let nothing = serde_json::Value::Null;
    let said = did::words(name, None, &nothing, target, &output.text, Tense::Past);
    finished(name, target, said, output, elapsed, glyphs)
}

#[test]
fn a_subagent_is_known_by_what_it_was_asked_to_do() {
    let host = test_host();
    let call = turn::PreparedCall {
        id: "c".to_owned(),
        name: "subagent".to_owned(),
        arguments: r#"{"task":"Find the total","background":true}"#.to_owned(),
    };
    let output = ToolOutput::success(
        "child child-1: started in the background. Go on with other work; its result comes to \
         you by itself, so do not wait for it or ask.",
    );
    let lines = host.finished_lines(&call, &output, std::time::Duration::ZERO);
    let plain = transcript::sanitize(&lines.join(" "));
    assert!(plain.contains("Find the total"), "{plain}");
    assert!(
        plain.contains("subagent 1 Find the total") && plain.contains("in the background"),
        "{plain}"
    );
    assert!(!plain.contains("other work"), "{plain}");
}

#[test]
fn a_command_that_goes_on_is_said_to_and_nothing_for_the_model() {
    let output = ToolOutput::success(
        "$ serve\n[still running after 1.5 s as session shell-66771234 (process tree 7). Do not \
         run the command again.]",
    );
    let line = call_line(
        "shell",
        &serde_json::Value::Null,
        "serve",
        &output,
        std::time::Duration::from_secs(2),
    );
    assert_eq!(
        line,
        "Tool: started serve - in the background, /tasks, 2.0s"
    );
}

#[test]
fn the_spinner_has_ten_frames_at_eight_per_second() {
    use std::time::Duration;
    assert_eq!(TICK_INTERVAL, Duration::from_millis(125));
    let frames: Vec<&str> = (0..10)
        .map(|step| spinner_frame(Duration::from_millis(step * 125), false, false))
        .collect();
    assert_eq!(frames, SPINNER.to_vec());
    assert_eq!(
        spinner_frame(Duration::from_millis(1250), false, false),
        SPINNER[0]
    );
    assert_eq!(spinner_frame(Duration::from_millis(250), true, false), "|");
}

#[test]
fn reduced_motion_draws_a_static_glyph_and_ticks_once_a_second() {
    use std::time::Duration;
    for ms in [0, 125, 900, 5_000] {
        assert_eq!(
            spinner_frame(Duration::from_millis(ms), false, true),
            "\u{2026}"
        );
        assert_eq!(spinner_frame(Duration::from_millis(ms), true, true), "...");
    }
    assert_eq!(tick_interval(true), Duration::from_secs(1));
    assert_eq!(tick_interval(false), Duration::from_millis(125));
}

#[test]
fn a_finished_write_shows_the_preview_the_tool_sent() {
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let host = test_host();
    *host.screen.live_out.lock().expect("lock") =
        Some(Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes)))));
    let mut output = ToolOutput::success("wrote notes.txt (+2 -1, lines 1-2)");
    output.diff = Some("- before\n+ after\n+ more\n...".to_owned());
    host.emit(Event::ToolFinished {
        call: turn::PreparedCall {
            id: "c1".to_owned(),
            name: "write_file".to_owned(),
            arguments: r#"{"path":"notes.txt","content":"after\nmore"}"#.to_owned(),
        },
        output,
        elapsed: std::time::Duration::from_millis(2),
    });
    let shown = String::from_utf8_lossy(&bytes.lock().expect("lock")).into_owned();
    let plain = shown.replace("\u{1b}[0m", "");
    assert!(plain.contains("    - before"), "{plain}");
    assert!(plain.contains("    + more"), "{plain}");
    assert!(plain.contains('\u{2026}'), "{plain}");
}

#[test]
fn a_finished_edit_shows_the_lines_it_changed_under_its_row() {
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let host = test_host();
    *host.screen.live_out.lock().expect("lock") =
        Some(Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes)))));
    host.emit(Event::ToolFinished {
        call: turn::PreparedCall {
            id: "c1".to_owned(),
            name: "edit_file".to_owned(),
            arguments: serde_json::json!({
                "path": "src/lib.rs",
                "old_string": "keep\nold line\nkeep too",
                "new_string": "keep\nnew line\nkeep too",
            })
            .to_string(),
        },
        output: ToolOutput::success("edited src/lib.rs (1 replacement, +1 -1, line 2)"),
        elapsed: std::time::Duration::from_millis(3),
    });
    let shown = String::from_utf8_lossy(&bytes.lock().expect("lock")).into_owned();
    let plain = shown.replace("\u{1b}[0m", "");
    // Numbered from the line the result names, shared lines as context.
    for row in [
        "    2 2   keep",
        "    3   - old line",
        "      3 + new line",
        "    4 4   keep too",
    ] {
        assert!(plain.contains(row), "{row:?} in {plain}");
    }
}

#[test]
fn an_edit_preview_leaves_out_shared_lines_between_two_changes() {
    use rune_term::diff::Op::{Added, Removed};
    let old = "first\nb\nc\nd\ne\nf\ng\nh\nlast";
    let new = "FIRST\nb\nc\nd\ne\nf\ng\nh\nLAST";
    let pairs = [(old.to_owned(), new.to_owned())];
    let changed: Vec<(rune_term::diff::Op, &str)> = edit_hunks(&pairs, None)
        .into_iter()
        .flat_map(|hunk| hunk.lines)
        .filter(|line| line.op != rune_term::diff::Op::Context)
        .map(|line| (line.op, line.text))
        .collect();
    assert_eq!(
        changed,
        [
            (Removed, "first"),
            (Added, "FIRST"),
            (Removed, "last"),
            (Added, "LAST")
        ]
    );
}

#[test]
fn reporting_a_denied_call_names_the_tool() {
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let host = test_host();
    *host.screen.live_out.lock().expect("lock") =
        Some(Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes)))));
    host.emit(Event::ToolDenied {
        call: turn::PreparedCall {
            id: "c1".to_owned(),
            name: "shell".to_owned(),
            arguments: "{}".to_owned(),
        },
        reason: "denied by a rule".to_owned(),
    });
    let outcome = turn::TurnOutcome {
        error: None,
        judge: None,
        stop_reason: StopReason::Completed,
        text: String::new(),
        answer: String::new(),
        narration: Vec::new(),
        reasoning: String::new(),
        usage: rune_net::stream::Usage::default(),
        last_request: rune_net::stream::Usage::default(),
        steps: 1,
        verification: turn::Verification::NotApplicable,
        checks: rune_agent::verify::CheckSummary::default(),
        calls: Vec::new(),
        repairs: Vec::new(),
        repaired_calls: 0,
    };
    // The refusal reaches scrollback when it happens, and the end of the
    // turn does not print it a second time.
    let shown = String::from_utf8_lossy(&bytes.lock().expect("lock")).into_owned();
    assert!(
        shown.contains("- not run: {}. Denied by a rule") || shown.contains("- not run"),
        "{shown}"
    );
    assert!(shown.contains("Denied by a rule"), "{shown}");
    let lines = report_turn(&outcome, &host, "").expect("reported");
    assert!(!lines.join("\n").contains("not run"), "{lines:?}");
}

#[test]
fn narration_and_finished_calls_reach_scrollback_in_order() {
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let host = test_host();
    *host.screen.live_out.lock().expect("lock") =
        Some(Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes)))));
    let call = turn::PreparedCall {
        id: "c1".to_owned(),
        name: "read_file".to_owned(),
        arguments: r#"{"path":"src/session.js"}"#.to_owned(),
    };
    host.emit(Event::TextDelta {
        delta: "Inspecting the module.".to_owned(),
    });
    host.emit(Event::ToolStarted {
        call: call.clone(),
        activity: rune_tools::Activity::Read,
    });
    assert_eq!(host.calls.running.lock().expect("running").len(), 1);
    host.emit(Event::ToolFinished {
        call,
        output: ToolOutput::success("     1\ta\n     2\tb\n"),
        elapsed: std::time::Duration::from_millis(5),
    });
    assert!(host.calls.running.lock().expect("running").is_empty());
    assert!(host.partial_answer().is_empty(), "narration was moved out");

    let shown = String::from_utf8_lossy(&bytes.lock().expect("lock")).into_owned();
    let narration = shown.find("Inspecting the module.").expect("narration");
    let row = shown.find("read     src/session.js").expect("tool row");
    assert!(narration < row, "{shown}");
    assert!(shown.contains("2 lines"), "{shown}");
}

#[test]
fn a_test_run_row_shows_its_exit_status_and_counts() {
    let output = ToolOutput::success(
        "$ npm test\n[tests: 3 passed, 1 failed]\n...\n[exited with status 1]\n",
    );
    assert_eq!(
        result_summary("shell", &output, false),
        "exit 1 \u{b7} 3 passed, 1 failed"
    );
    // The tick says that it worked.
    let output = ToolOutput::success("$ npm test\n[tests: 4 passed]\nok\n[exited with status 0]\n");
    assert_eq!(result_summary("shell", &output, false), "4 passed");
}

#[test]
fn an_edit_row_shows_the_line_counts() {
    let edited = ToolOutput::success("Edited `/w/a.rs` (1 replacement, +3 -1, lines 4-6)");
    assert_eq!(result_summary("edit_file", &edited, false), "+3 -1");
    let created = ToolOutput::success("Wrote `/w/b.rs` (new file, 12 lines, lines 1-12)");
    assert_eq!(result_summary("write_file", &created, false), "12 lines");
    // The row has both names already.
    let renamed = ToolOutput::success("Renamed `d/t.txt` to `d/t2.txt`");
    assert_eq!(result_summary("rename_file", &renamed, false), "");
}

#[test]
fn a_patch_row_shows_its_first_line() {
    let patched = ToolOutput::success("Updated 2 files:\nM a.rs (+1 -1)\nA b.rs (+3)");
    assert_eq!(result_summary("apply_patch", &patched, false), "2 files");
}

#[test]
fn a_custom_read_tool_keeps_its_activity_in_transcript_summaries() {
    use rune_tools::{Activity, Tool};

    struct CustomRead;

    impl Tool for CustomRead {
        fn name(&self) -> &'static str {
            "custom_read"
        }

        fn description(&self) -> &'static str {
            "Read fixture content."
        }

        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn activity(&self) -> Activity {
            Activity::Read
        }

        fn call(
            &self,
            _arguments: &serde_json::Value,
            _context: &ExecutionContext,
        ) -> Result<ToolOutput> {
            Ok(ToolOutput::success("fixture content"))
        }
    }

    let mut host = test_host();
    host.registry
        .insert(Box::new(CustomRead))
        .expect("register");
    let activity = host.tool_activity("custom_read").expect("activity");
    assert_eq!(activity, Activity::Read);
    host.emit(Event::ToolStarted {
        call: turn::PreparedCall {
            id: "call_fixture".to_owned(),
            name: "custom_read".to_owned(),
            arguments: "{}".to_owned(),
        },
        activity,
    });

    // A running call is drawn with its own activity, not the generic one.
    let running = host.calls.running.lock().expect("running").clone();
    assert_eq!(running.len(), 1);
    assert_eq!(running[0].said.verb, "reading");
    let rows = host.live_rows();
    assert!(rows[0].contains("reading  custom_read"), "{rows:?}");
    assert!(
        rows[0].contains("ms"),
        "the row shows the time so far: {rows:?}"
    );
}

/// Returns the screen rows the bytes draw on an 80 by 40 grid.
fn screen_rows(bytes: &Arc<Mutex<Vec<u8>>>) -> Vec<String> {
    let mut grid = rune_term::Grid::new(80, 40).expect("grid");
    grid.feed(&bytes.lock().expect("bytes")).expect("replay");
    (0..40).map(|row| grid.row_text(row)).collect()
}

/// Runs one read of `path` through the host, failing when `error` is set.
fn emit_read(host: &SessionHost, path: &str, error: Option<&str>) {
    let call = turn::PreparedCall {
        id: format!("read-{path}"),
        name: "read_file".to_owned(),
        arguments: serde_json::json!({ "path": path }).to_string(),
    };
    host.emit(Event::ToolStarted {
        call: call.clone(),
        activity: rune_tools::Activity::Read,
    });
    host.emit(Event::ToolFinished {
        call,
        output: error.map_or_else(|| ToolOutput::success("     1\ta\n"), ToolOutput::failure),
        elapsed: std::time::Duration::from_millis(40),
    });
}

/// Returns the rows that hold `needle`.
fn rows_with<'a>(rows: &'a [String], needle: &str) -> Vec<&'a String> {
    rows.iter().filter(|row| row.contains(needle)).collect()
}

/// A row with a result and a time, for the layout tests.
fn sample_row(target: &str) -> ToolRow {
    ToolRow {
        glyph: "\u{2713}",
        label: "read".to_owned(),
        target: target.to_owned(),
        ended: String::new(),
        result: "3 lines".to_owned(),
        elapsed: "1.2s".to_owned(),
        under: went_wrong::Told::default(),
        state: RowState::Done,
        link: None,
    }
}

/// Draws a row and strips its escapes.
fn drawn(row: &ToolRow, width: usize, style: &RowStyle) -> Vec<String> {
    render_tool_row(row, width, style)
        .iter()
        .map(|line| transcript::sanitize(line))
        .collect()
}

fn plain_style() -> RowStyle {
    RowStyle {
        status: String::new(),
        error: String::new(),
        dim: String::new(),
        ascii: false,
        links: false,
    }
}

#[test]
fn results_align_at_the_right_when_they_fit() {
    let row = sample_row("src/lib.rs");
    let at_80 = drawn(&row, 80, &plain_style());
    assert_eq!(at_80.len(), 1);
    let line = &at_80[0];
    assert!(
        line.starts_with("  \u{2713} read     src/lib.rs   "),
        "{line}"
    );
    assert!(line.ends_with("3 lines \u{b7} 1.2s"), "{line}");
    assert_eq!(
        rune_term::width::str_width(line),
        79,
        "ends one column short"
    );
    // A wide terminal still lays the row out within a hundred columns.
    let at_140 = drawn(&row, 140, &plain_style());
    assert_eq!(rune_term::width::str_width(&at_140[0]), 99);
    // What the call acted on gives way to its result, down to a few columns.
    let long = sample_row(&"x".repeat(60));
    let at_50 = drawn(&long, 50, &plain_style());
    assert_eq!(
        at_50,
        [format!(
            "  \u{2713} read     {}\u{2026}{}   3 lines \u{b7} 1.2s",
            "x".repeat(9),
            "x".repeat(9)
        )]
    );
    // With less than that the result has its own row, and nothing is lost.
    let ascii = RowStyle {
        ascii: true,
        ..plain_style()
    };
    let at_40 = drawn(&long, 40, &ascii);
    assert_eq!(
        at_40,
        [
            format!(
                "  \u{2713} read     {}...{}",
                "x".repeat(11),
                "x".repeat(12)
            ),
            "    3 lines - 1.2s".to_owned()
        ]
    );
    // No result and no time: nothing is padded.
    let bare = ToolRow {
        result: String::new(),
        elapsed: String::new(),
        ..row
    };
    assert_eq!(
        drawn(&bare, 80, &plain_style()),
        ["  \u{2713} read     src/lib.rs"]
    );
}

#[test]
fn targets_are_cut_in_the_middle() {
    let path = "src/very/long/path/to/the/file.rs";
    assert_eq!(shorten_middle(path, 16, false), "src/ver\u{2026}/file.rs");
    assert_eq!(shorten_middle(path, 16, true), "src/ve...file.rs");
    assert_eq!(shorten_middle("short.rs", 16, false), "short.rs");
    // Wide characters are kept whole, and the end gets the larger half.
    assert_eq!(
        shorten_middle("\u{754c}\u{754c}\u{754c}\u{754c}\u{754c}", 8, false),
        "\u{754c}\u{2026}\u{754c}\u{754c}"
    );
    let host = test_host();
    let call = turn::PreparedCall {
        id: "c".to_owned(),
        name: "read_file".to_owned(),
        arguments: serde_json::json!({ "path": format!("{}/end.rs", "d".repeat(40)) }).to_string(),
    };
    let target = host.call_target(&call);
    let row = drawn(&sample_row(&target), 60, &plain_style());
    assert!(row[0].contains(" ddd"), "{row:?}");
    assert!(row[0].contains("/end.rs   "), "{row:?}");
    assert_eq!(rune_term::width::str_width(&row[0]), 59);
}

#[test]
fn three_reads_fold_into_one_row_and_two_do_not() {
    let host = test_host();
    let bytes = capture_output(&host);
    for path in ["a.rs", "b.rs", "c.rs"] {
        emit_read(&host, path, None);
    }
    // Held, they are drawn in the live region until something else happens.
    let rows = screen_rows(&bytes);
    assert_eq!(rows_with(&rows, " read     ").len(), 3, "{rows:#?}");
    host.emit(Event::TextDelta {
        delta: "DONE".to_owned(),
    });
    let rows = screen_rows(&bytes);
    assert!(rows_with(&rows, " read     ").is_empty(), "{rows:#?}");
    let group = rows_with(&rows, "read 3 files");
    assert_eq!(group.len(), 1, "{rows:#?}");
    assert!(group[0].starts_with("  \u{2713} read 3 files"), "{rows:#?}");
    assert!(group[0].ends_with("120ms"), "summed time: {rows:#?}");

    // Two reads then an edit: two rows of their own, then the edit.
    let host = test_host();
    let bytes = capture_output(&host);
    emit_read(&host, "a.rs", None);
    emit_read(&host, "b.rs", None);
    host.emit(Event::ToolFinished {
        call: turn::PreparedCall {
            id: "e".to_owned(),
            name: "edit_file".to_owned(),
            arguments: r#"{"path":"a.rs"}"#.to_owned(),
        },
        output: ToolOutput::success("edited"),
        elapsed: std::time::Duration::from_millis(1),
    });
    let rows = screen_rows(&bytes);
    let reads: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| row.contains(" read     "))
        .map(|(at, _)| at)
        .collect();
    let edit = rows
        .iter()
        .position(|row| row.contains("edited "))
        .expect("edit row");
    assert_eq!(reads.len(), 2, "{rows:#?}");
    assert!(reads.iter().all(|at| *at < edit), "{rows:#?}");
    assert!(rows_with(&rows, "read 2 files").is_empty(), "{rows:#?}");
}

#[test]
fn grouping_is_off_when_collapse_tool_calls_is_false() {
    let mut host = test_host();
    host.calls.collapse = false;
    let bytes = capture_output(&host);
    for path in ["a.rs", "b.rs", "c.rs"] {
        emit_read(&host, path, None);
    }
    assert!(lock_value(&host.calls.held).is_empty(), "nothing is held");
    let rows = screen_rows(&bytes);
    assert_eq!(rows_with(&rows, " read     ").len(), 3, "{rows:#?}");
    assert!(rows_with(&rows, "read 3 files").is_empty(), "{rows:#?}");
}

#[test]
fn a_failure_ends_a_group() {
    let host = test_host();
    let bytes = capture_output(&host);
    emit_read(&host, "one.rs", None);
    emit_read(&host, "two.rs", None);
    emit_read(&host, "three.rs", Some("it is gone"));
    emit_read(&host, "four.rs", None);
    emit_read(&host, "five.rs", None);
    host.emit(Event::TextDelta {
        delta: "DONE".to_owned(),
    });
    let rows = screen_rows(&bytes);
    let at = |needle: &str| {
        rows.iter()
            .position(|row| row.contains(needle))
            .unwrap_or_else(|| panic!("{needle}: {rows:#?}"))
    };
    let order = [
        at("read     one.rs"),
        at("read     two.rs"),
        at("\u{2717} read     three.rs"),
        at("    it is gone"),
        at("read     four.rs"),
        at("read     five.rs"),
    ];
    assert!(order.windows(2).all(|pair| pair[0] < pair[1]), "{rows:#?}");
    // The idle hint row names `@ files`; no row groups the reads.
    assert!(
        rows_with(&rows, "files")
            .iter()
            .all(|row| row.starts_with("/ commands")),
        "no group: {rows:#?}"
    );
}

#[test]
fn a_failed_call_shows_its_error_on_the_next_row() {
    let error = RuneError::new(ErrorCode::NotFound, "`missing.txt` does not exist");
    let output = ToolOutput::from_error(&error);
    let row = tool_row(
        "read_file",
        "missing.txt",
        &output,
        std::time::Duration::from_millis(1500),
        RowGlyphs::Unicode,
    );
    let rows = drawn(&row, 80, &plain_style());
    assert_eq!(rows.len(), 2, "{rows:#?}");
    assert!(
        rows[0].starts_with("  \u{2717} read     missing.txt "),
        "{rows:#?}"
    );
    assert!(rows[0].ends_with(" 1.5s"), "only the time: {rows:#?}");
    assert!(!rows[0].contains("exist"), "{rows:#?}");
    assert_eq!(rows[1], "    it does not exist");
    // A plain error keeps its first non-empty line, whole.
    let output = ToolOutput::failure(format!("\n{}\nsecond line", "e".repeat(60)));
    let row = tool_row(
        "shell",
        "make",
        &output,
        std::time::Duration::ZERO,
        RowGlyphs::Unicode,
    );
    let rows = drawn(&row, 40, &plain_style());
    assert_eq!(rows[0], "  \u{2717} ran      make");
    assert_eq!(rows[1], format!("    {}", "e".repeat(36)));
    assert_eq!(rows[2], format!("    {}", "e".repeat(24)));
    // Accessible output keeps the error on the row.
    let words = tool_row(
        "shell",
        "make",
        &output,
        std::time::Duration::ZERO,
        RowGlyphs::Words,
    );
    assert!(words.plain(true).starts_with("failed: ran make - eee"));
    let done = tool_row(
        "read_file",
        "a.rs",
        &ToolOutput::success("     1\ta\n"),
        std::time::Duration::from_millis(1200),
        RowGlyphs::Words,
    );
    assert_eq!(done.plain(true), "read a.rs - 1 line, 1.2s");
}

/// The first line of a command's result is the command, which says nothing of
/// what went wrong.
#[test]
fn a_failed_command_says_how_it_ended_and_what_it_printed() {
    let row = |command: &str, printed: &str, code: i32| {
        let mut output = ToolOutput::failure(format!(
            "$ {command}\n{printed}[exited with status {code}]\n"
        ));
        output.check = Some(rune_tools::contract::CheckRun {
            exit_code: Some(code),
            ..rune_tools::contract::CheckRun::default()
        });
        tool_row(
            "shell",
            command,
            &output,
            std::time::Duration::from_secs(2),
            RowGlyphs::Words,
        )
    };
    let failed = row("make", "cc a.c\na.c:1: error: no such thing\n\n", 2);
    assert_eq!(
        failed.plain(true),
        "failed: ran make - exit 2, a.c:1: error: no such thing, 2.0s"
    );
    let style = RowStyle {
        error: "<red>".to_owned(),
        dim: "<dim>".to_owned(),
        ..plain_style()
    };
    let drawn = render_tool_row(&failed, 60, &style);
    assert!(
        drawn[0].ends_with("<red>exit 2\u{1b}[0m<dim> \u{b7} 2.0s\u{1b}[0m"),
        "{drawn:?}"
    );
    assert_eq!(
        drawn[1..],
        [
            "<dim>    cc a.c\u{1b}[0m",
            "<dim>    a.c:1: error: no such thing\u{1b}[0m"
        ]
    );
    let tests = row("make", "[tests: 3 passed, 1 failed]\nFAILED test_add\n", 1);
    assert_eq!(
        tests.plain(true),
        "failed: ran make - exit 1, FAILED test_add, 1 failed, 2.0s"
    );
    let row = |command: &str, printed: &str, code: i32| row(command, printed, code).plain(true);
    // A search says with 1 that it found nothing.
    for search in ["grep -rn todo src", "cat a | rg todo", "git grep todo"] {
        let row = row(search, "", 1);
        assert_eq!(row, format!("ran {search} - no match, 2.0s"));
    }
    assert!(row("grep x missing", "grep: missing: No such file\n", 2).starts_with("failed:"));
    assert!(row("make", "", 1).starts_with("failed:"));
}

#[test]
fn hyperlinks_auto_is_off_inside_tmux_and_on_elsewhere() {
    let caps = |term: &str, vte: Option<&str>, tmux: bool| {
        let env = TerminalEnv {
            term: Some(term.to_owned()),
            vte_version: vte.map(str::to_owned),
            tmux: tmux.then(|| "/tmp/tmux".to_owned()),
            ..TerminalEnv::default()
        };
        let mut caps = rune_term::probe::TerminalCaps::from_env(env);
        caps.tmux = tmux;
        caps
    };
    let none = |_: &str| None;
    let xterm = caps("xterm-256color", None, false);
    let tmux = caps("tmux-256color", None, true);
    let auto = |caps: &rune_term::probe::TerminalCaps| {
        hyperlinks_enabled("auto", caps, ColorDepth::Ansi256, false, none)
    };
    assert!(auto(&xterm));
    assert!(!auto(&tmux));
    assert!(hyperlinks_enabled(
        "on",
        &tmux,
        ColorDepth::Ansi256,
        false,
        none
    ));
    assert!(!hyperlinks_enabled(
        "off",
        &xterm,
        ColorDepth::Ansi256,
        false,
        none
    ));
    assert!(!auto(&caps("screen-256color", None, false)));
    assert!(!auto(&caps("eterm-color", None, false)));
    assert!(!auto(&caps("xterm", Some("4800"), false)));
    assert!(auto(&caps("xterm", Some("7600"), false)));
    assert!(!hyperlinks_enabled(
        "auto",
        &caps("dumb", None, false),
        ColorDepth::None,
        false,
        none
    ));
    assert!(!hyperlinks_enabled(
        "auto",
        &xterm,
        ColorDepth::Ansi256,
        true,
        none
    ));
    assert!(!hyperlinks_enabled(
        "auto",
        &xterm,
        ColorDepth::Ansi256,
        false,
        |key: &str| (key == "INSIDE_EMACS").then(|| "29.1,comint".to_owned())
    ));
}

#[test]
fn a_file_target_links_to_its_absolute_path_with_an_id() {
    let mut host = test_host();
    host.hyperlinks = true;
    let bytes = capture_output(&host);
    let call = turn::PreparedCall {
        id: "c".to_owned(),
        name: "read_file".to_owned(),
        arguments: r#"{"path":"src/a b.rs"}"#.to_owned(),
    };
    let row = host.finished_row(
        &call,
        &ToolOutput::success("     1\ta\n"),
        std::time::Duration::ZERO,
    );
    let uri = row.link.clone().expect("a file target links");
    assert!(uri.starts_with("file://"), "{uri}");
    assert!(uri.ends_with("/tmp/src/a b.rs"), "{uri}");
    let drawn = host.styled_tool_rows(&row).join("");
    let id = format!("\u{1b}]8;id=rune-{}-", std::process::id());
    assert!(drawn.contains(&id), "{drawn:?}");
    assert!(
        drawn.contains("/tmp/src/a%20b.rs\u{1b}\\src/a b.rs\u{1b}]8;;\u{1b}\\"),
        "{drawn:?}"
    );
    host.commit_as(RowKind::Tool, &host.styled_tool_rows(&row));
    let mut grid = rune_term::Grid::new(80, 40).expect("grid");
    grid.feed(&bytes.lock().expect("bytes")).expect("replay");
    let (line, col) = (0..40)
        .find_map(|line| {
            let text = grid.row_text(line);
            let at = text.find("src/a b.rs")?;
            let col = rune_term::width::str_width(&text[..at]);
            Some((line, u16::try_from(col).expect("column")))
        })
        .expect("target drawn");
    let linked = grid.cell_hyperlink(line, col).expect("linked cell");
    assert!(linked.ends_with("/tmp/src/a%20b.rs"), "{linked}");
    // A call that names no file, and a session with links off, write none.
    let shell = turn::PreparedCall {
        id: "s".to_owned(),
        name: "shell".to_owned(),
        arguments: r#"{"command":"ls"}"#.to_owned(),
    };
    assert!(host.target_link(&shell).is_none());
    host.hyperlinks = false;
    assert!(!host.styled_tool_rows(&row).join("").contains("\u{1b}]8;"));
}

#[test]
fn a_running_server_call_shows_what_the_server_says_under_its_row() {
    let host = test_host();
    let call = turn::PreparedCall {
        id: "m".to_owned(),
        name: "mcp_local_read".to_owned(),
        arguments: "{}".to_owned(),
    };
    host.emit(Event::ToolStarted {
        call: call.clone(),
        activity: rune_tools::Activity::Execute,
    });
    let context =
        ExecutionContext::new("/tmp".into()).with_live_tail(Arc::clone(&host.calls.live_tail));
    for step in 1..=2 {
        context.progress(&format!("{step} of 9: Reading"));
    }
    let rows: Vec<String> = host
        .live_rows()
        .iter()
        .map(|row| transcript::sanitize(row))
        .collect();
    assert_eq!(rows.len(), 2, "{rows:#?}");
    assert_eq!(rows[1], "    2 of 9: Reading");
    host.emit(Event::ToolFinished {
        call,
        output: ToolOutput::success("read"),
        elapsed: std::time::Duration::from_millis(5),
    });
    assert!(host.live_rows().iter().all(|row| !row.contains("Reading")));
}

#[test]
fn a_running_command_shows_its_newest_output_under_its_row() {
    let host = test_host();
    let call = turn::PreparedCall {
        id: "s".to_owned(),
        name: "shell".to_owned(),
        arguments: r#"{"command":"make"}"#.to_owned(),
    };
    *lock_value(&host.calls.live_tail) = vec!["stale".to_owned()];
    host.emit(Event::ToolStarted {
        call: call.clone(),
        activity: rune_tools::Activity::Execute,
    });
    assert!(
        lock_value(&host.calls.live_tail).is_empty(),
        "a start clears the tail"
    );
    *lock_value(&host.calls.live_tail) = vec![
        "TAIL-1".to_owned(),
        "\tTAIL-2".to_owned(),
        "10%\r50%\rTAIL-3 done\r".to_owned(),
        format!("TAIL-4 {}", "z".repeat(100)),
    ];
    let rows = host.live_rows();
    assert!(rows[0].contains("make"), "{rows:#?}");
    let tail: Vec<String> = rows[1..]
        .iter()
        .map(|row| transcript::sanitize(row))
        .collect();
    assert_eq!(tail.len(), 3, "at most three: {rows:#?}");
    assert_eq!(tail[0], "    TAIL-1");
    assert_eq!(tail[1], "            TAIL-2");
    assert_eq!(tail[2], "    TAIL-3 done");
    host.emit(Event::ToolFinished {
        call,
        output: ToolOutput::success("$ make\n[exited with status 0]\n"),
        elapsed: std::time::Duration::from_millis(5),
    });
    assert!(
        host.live_rows().iter().all(|row| !row.contains("TAIL-")),
        "the rows go when the call ends"
    );
}

/// The note that the walk ended early was counted as a path.
#[test]
fn a_listing_that_found_nothing_does_not_say_one_path() {
    let nothing = "no files match `*.nope` under `.`\n[the walk stopped after 64000 files]\n";
    let summary = |text: &str| result_summary("glob_files", &ToolOutput::success(text), false);
    assert_eq!(summary(nothing), "no files match `*.nope` under `.`");
    assert_eq!(
        summary("a.rs\n[the walk stopped after 9 files]\n"),
        "1 path"
    );
}

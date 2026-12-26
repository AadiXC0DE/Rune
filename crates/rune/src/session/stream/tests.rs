use std::sync::{Arc, Mutex};

use camino::Utf8PathBuf;
use rune_agent::Host;
use rune_agent::turn::{self, Event, StopReason};
use rune_core::id::SessionId;
use rune_core::paths::Paths;
use rune_term::theme::{ColorDepth, Theme};

use super::*;
use crate::session::saved::render_entries;
use crate::session::screen::LockedSink;
use crate::session::test_support::{SharedSink, test_host, written};
use crate::session::turn_report::report_turn;
use crate::session::turns::close_turn;
use crate::session_log::Recorder;

#[test]
fn a_metadata_write_failure_keeps_showing_durable_text_and_reports_repair() {
    let root = tempfile::tempdir().expect("temp");
    let base = Utf8PathBuf::from_path_buf(root.path().to_owned()).expect("utf8");
    let paths = Paths {
        config_root: base.join("config"),
        state_root: base.join("state"),
        data_root: base.join("data"),
    };
    let id = SessionId::generate();
    let mut recorder = Recorder::create(&paths, &id).expect("created");
    recorder.user_message("slow").expect("prompt");
    recorder.begin_turn().expect("started");
    let metadata = paths.session_dir(&id).join("session.json");
    std::fs::remove_file(&metadata).expect("removed metadata");
    std::fs::create_dir(&metadata).expect("prevent metadata writes");
    let recorder = Arc::new(Mutex::new(recorder));
    let mut host = test_host();
    host.recorder = Some(Arc::clone(&recorder));
    host.emit(Event::TextDelta {
        delta: "durable".to_owned(),
    });
    assert!(!host.cancellation.is_cancelled());
    assert_eq!(host.partial_answer(), "durable");
    host.emit(Event::TextDelta {
        delta: " text".to_owned(),
    });
    assert_eq!(host.partial_answer(), "durable text");
    assert!(!host.cancellation.is_cancelled());
    let state = rune_session::load_read_only(&paths.session_dir(&id)).expect("log");
    assert_eq!(state.len(), 4);
    assert!(matches!(
        &state.events[2].event,
        rune_session::SessionEvent::AssistantDelta { text, .. } if text == "durable"
    ));
    assert!(matches!(
        &state.events[3].event,
        rune_session::SessionEvent::AssistantDelta { text, .. } if text == " text"
    ));
    assert!(recorder.lock().expect("lock").check_journal().is_ok());
    // Streamed text leaves the metadata alone; what follows it refreshes it.
    let usage = rune_net::stream::Usage {
        input_tokens: Some(3),
        ..Default::default()
    };
    recorder
        .lock()
        .expect("lock")
        .child_usage(&usage)
        .expect("the event itself is written");

    let sink = Arc::new(Mutex::new(Vec::new()));
    let mut locked = LockedSink {
        stream: Arc::new(Mutex::new(SharedSink(Arc::clone(&sink)))),
    };
    let mut reader = rune_term::input::KeyReader::line_mode();
    close_turn(&host, &mut locked, &mut reader, &[], None, &[], false).expect("close turn");
    let output = String::from_utf8(sink.lock().expect("lock").clone()).expect("utf8");
    let output = transcript::sanitize(&output)
        .replace(['\r', '\n'], " ")
        .replace("][", " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(output.contains("is saved up to event"), "{output:?}");
    assert!(output.starts_with("warning: "), "{output:?}");
    assert!(
        recorder
            .lock()
            .expect("lock")
            .take_metadata_warning()
            .is_none()
    );
}

#[test]
fn a_streamed_delta_is_drawn_before_the_turn_ends() {
    // The point of streaming: text appears while it is being produced. A
    // delta that only reached the screen once the turn finished would look
    // identical on the final screen, so the assertion is that a write
    // happened while the turn was still running.
    let sink: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let host = test_host();
    if let Ok(mut slot) = host.screen.live_out.lock() {
        *slot = Some(Arc::new(Mutex::new(SharedSink(Arc::clone(&sink)))));
    }

    host.emit(Event::TextDelta {
        delta: "streamed".to_owned(),
    });

    let written = String::from_utf8_lossy(&sink.lock().expect("lock")).into_owned();
    assert!(
        written.contains("streamed"),
        "the delta was not drawn when it arrived: {written:?}"
    );
}

#[test]
fn a_restarted_step_drops_the_text_of_the_failed_attempt() {
    // The retry streams the answer again from the start, so keeping the
    // failed attempt's text would show the answer's opening twice.
    let host = test_host();
    host.emit(Event::TextDelta {
        delta: "partial".to_owned(),
    });
    host.emit(Event::StepRestarted { step: 1 });
    host.emit(Event::TextDelta {
        delta: "complete".to_owned(),
    });
    let answer = host.stream.text.lock().expect("lock").answer.clone();
    assert_eq!(answer, "complete");
}

/// A host that writes to a sink, for answers streamed into it.
fn streaming_host() -> (SessionHost, Arc<Mutex<Vec<u8>>>) {
    let sink: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let host = test_host();
    *host.screen.live_out.lock().expect("lock") =
        Some(Arc::new(Mutex::new(SharedSink(Arc::clone(&sink)))));
    (host, sink)
}

fn stream(host: &SessionHost, text: &str) {
    host.emit(Event::TextDelta {
        delta: text.to_owned(),
    });
}

/// Keeps paced frames from drawing, so only commits write.
fn hold_frames(host: &SessionHost) {
    *host.screen.last_frame.lock().expect("last frame") =
        std::time::Instant::now().checked_add(std::time::Duration::from_secs(60));
}

fn completed(text: &str) -> turn::TurnOutcome {
    turn::TurnOutcome {
        error: None,
        judge: None,
        stop_reason: StopReason::Completed,
        text: text.to_owned(),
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
    }
}

fn screen(sink: &Arc<Mutex<Vec<u8>>>) -> Vec<String> {
    let mut grid = rune_term::Grid::new(80, 24).expect("grid");
    grid.feed(&sink.lock().expect("lock")).expect("feed");
    (0..24).map(|row| grid.row_text(row)).collect()
}

#[test]
fn sealed_paragraphs_reach_scrollback_before_the_step_ends() {
    let (host, sink) = streaming_host();
    stream(&host, "PARA-ONE\n\nPARA-TWO");
    let live = host.streaming_rows().join("\n");
    assert!(live.contains("PARA-TWO"), "{live:?}");
    assert!(!live.contains("PARA-ONE"), "{live:?}");
    assert!(written(&sink).contains("PARA-ONE"));
    assert_eq!(host.partial_answer(), "PARA-ONE\n\nPARA-TWO");
}

#[test]
fn the_finished_turn_prints_only_what_was_not_committed() {
    let (host, sink) = streaming_host();
    stream(&host, "PARA-ONE\n\n");
    stream(&host, "PARA-TWO\n\n");
    hold_frames(&host);
    stream(&host, "PARA-THREE");
    let text = "PARA-ONE\n\nPARA-TWO\n\nPARA-THREE";
    let reasoning: String = host
        .take_narration()
        .into_iter()
        .filter(|entry| entry.speaker == transcript::Speaker::Reasoning)
        .map(|entry| entry.text)
        .collect();
    let lines = report_turn(&completed(text), &host, &reasoning).expect("reported");
    let joined = lines.join("\n");
    assert!(joined.contains("PARA-THREE"), "{lines:?}");
    assert!(!joined.contains("PARA-ONE") && !joined.contains("PARA-TWO"));
    host.commit_lines(&lines);
    let out = written(&sink);
    for para in ["PARA-ONE", "PARA-TWO", "PARA-THREE"] {
        assert_eq!(out.matches(para).count(), 1, "{para} in {out:?}");
    }
    // The rows read as the finished answer's rows would.
    let rows = screen(&sink);
    let at = rows
        .iter()
        .position(|row| row == "PARA-ONE")
        .expect("first paragraph");
    assert_eq!(
        rows[at..at + 5],
        ["PARA-ONE", "", "PARA-TWO", "", "PARA-THREE"]
    );
    assert_eq!(render_entries(&[Entry::assistant(text)], &host).len(), 5);
}

#[test]
fn a_sealed_table_is_committed_aligned() {
    let (host, sink) = streaming_host();
    let table = "| a | b |\n| - | - |\n| long cell | 2 |";
    stream(&host, &format!("{table}\nafter\nmore"));
    let expected = render_entries(&[Entry::assistant(table)], &host);
    assert_eq!(expected.len(), 3, "{expected:?}");
    let out = written(&sink);
    for row in &expected {
        assert!(out.contains(row.as_str()), "{row:?} in {out:?}");
    }
    let live = host.streaming_rows().join("\n");
    assert!(!live.contains("long cell"), "{live:?}");
    assert!(live.contains("after"), "{live:?}");
}

/// The model may go on where it stopped or begin anew: either way a line stands
/// between the two, and neither is printed twice.
#[test]
fn a_lost_connection_stands_between_the_two_parts_of_an_answer() {
    for sealed in ["", "BEFORE-IT\n\n"] {
        let (host, sink) = streaming_host();
        stream(&host, &format!("{sealed}CUT-IN-THE-MIDDLE"));
        host.emit(Event::Notice {
            text: turn::CUT_NOTICE.to_owned(),
        });
        // A request that failed on the way changes nothing about that.
        host.emit(Event::StepRestarted { step: 2 });
        stream(&host, "AND-GOES-ON");
        let reasoning = host.take_narration();
        assert!(reasoning.iter().all(|entry| entry.text.is_empty()));
        // The turn's own text is the two joined.
        let whole = format!("{sealed}CUT-IN-THE-MIDDLEAND-GOES-ON");
        let lines = report_turn(&completed(&whole), &host, "").expect("reported");
        host.commit_lines(&lines);
        let rows = screen(&sink);
        let at = rows.iter().position(|row| row == "CUT-IN-THE-MIDDLE");
        let at = at.unwrap_or_else(|| panic!("{rows:#?}"));
        assert_eq!(
            rows[at..at + 5],
            [
                "CUT-IN-THE-MIDDLE",
                "",
                "  connection lost, going on",
                "",
                "AND-GOES-ON"
            ]
        );
        let text = rows.join("\n");
        assert_eq!(text.matches("CUT-IN").count(), 1, "{text}");
        assert_eq!(text.matches("AND-GOES-ON").count(), 1, "{text}");
        assert!(!text.contains("failed attempt"), "{text}");
    }
}

#[test]
fn a_restarted_step_after_a_commit_says_so() {
    let (host, sink) = streaming_host();
    stream(&host, "FAILED-ATTEMPT\n\n");
    host.emit(Event::StepRestarted { step: 1 });
    let out = written(&sink);
    let notice = "[the response restarted; the text above is from the failed attempt]";
    assert!(out.contains(notice), "{out:?}");
    assert!(out.find("FAILED-ATTEMPT") < out.find(notice));
    stream(&host, "NEW-ATTEMPT");
    assert_eq!(host.partial_answer(), "NEW-ATTEMPT");
    assert!(host.take_answer_rows().is_none());
    // A restart before anything was committed says nothing.
    let (host, sink) = streaming_host();
    stream(&host, "unsealed");
    host.emit(Event::StepRestarted { step: 1 });
    assert!(!written(&sink).contains("restarted"));
}

/// Everything written, replayed into a screen tall enough never to scroll.
fn tall_screen(sink: &Arc<Mutex<Vec<u8>>>) -> Vec<String> {
    let mut grid = rune_term::Grid::new(80, 400).expect("grid");
    grid.feed(&sink.lock().expect("lock")).expect("feed");
    (0..400).map(|row| grid.row_text(row)).collect()
}

#[test]
fn an_over_tall_code_block_commits_completed_lines() {
    let (host, sink) = streaming_host();
    hold_frames(&host);
    stream(&host, "```\n");
    for index in 1..=30 {
        stream(&host, &format!("CODE-{index:02}\n"));
        assert!(host.streaming_rows().len() <= 13, "line {index}");
    }
    stream(&host, "CODE-31");
    let live = host.streaming_rows().join("\n");
    assert!(!live.contains("CODE-01"), "{live:?}");
    assert!(live.contains("CODE-31"), "{live:?}");
    let screen = tall_screen(&sink);
    for index in 1..=18 {
        let code = format!("CODE-{index:02}");
        assert_eq!(
            screen.iter().filter(|row| **row == code).count(),
            1,
            "{code}"
        );
    }
}

#[test]
fn an_over_tall_paragraph_commits_all_but_its_last_row() {
    let (host, sink) = streaming_host();
    hold_frames(&host);
    let words: Vec<String> = (1..=400).map(|index| format!("w{index:04}")).collect();
    let mut splits = 0;
    for word in &words {
        let before = host.stream.text.lock().expect("streaming").committed;
        stream(&host, &format!("{word} "));
        let rows = host.streaming_rows();
        assert!(rows.len() <= 13, "{word}: {rows:?}");
        if host.stream.text.lock().expect("streaming").committed != before {
            assert_eq!(rows.len(), 1, "{word}: {rows:?}");
            splits += 1;
        }
    }
    assert!(splits >= 2, "{splits}");
    // What was committed and what is still live hold the source once.
    host.draw_stream();
    let screen = tall_screen(&sink);
    let shown: Vec<&str> = screen
        .iter()
        .flat_map(|row| row.split_whitespace())
        .filter(|word| word.len() == 5 && word.starts_with('w'))
        .collect();
    assert_eq!(shown, words);
    assert!(screen[0].starts_with("w0001 w0002"), "{screen:?}");
}

#[test]
fn a_split_avoids_inline_code() {
    let (host, _sink) = streaming_host();
    hold_frames(&host);
    let lead: Vec<String> = (1..=60).map(|index| format!("w{index:04}")).collect();
    stream(&host, &format!("{} `", lead.join(" ")));
    for index in 1..=400 {
        stream(&host, &format!("c{index:04} "));
    }
    let streaming = host.stream.text.lock().expect("streaming");
    assert!(streaming.committed > 0, "nothing was split off");
    let committed = &streaming.answer[..streaming.committed];
    assert_eq!(committed.matches('`').count(), 0, "{committed:?}");
    assert!(streaming.answer[streaming.committed..].starts_with('`'));
}

#[test]
fn a_long_table_falls_back_to_raw_rows_after_forty() {
    let (host, sink) = streaming_host();
    hold_frames(&host);
    stream(&host, "| key | value |\n| --- | --- |\n");
    for index in 1..=38 {
        stream(&host, &format!("| r{index:02} | x |\n"));
    }
    // Forty rows with the header are still held for alignment.
    assert_eq!(host.stream.text.lock().expect("streaming").committed, 0);
    stream(&host, "| r39 | x |\n");
    let at_41 = host.stream.text.lock().expect("streaming").committed;
    assert_eq!(at_41, host.partial_answer().len());
    for index in 40..=43 {
        stream(&host, &format!("| r{index:02} | x |\n"));
        let streaming = host.stream.text.lock().expect("streaming");
        assert_eq!(streaming.committed, streaming.answer.len(), "row {index}");
    }
    stream(&host, "\nafter");
    let rows = host.take_answer_rows().expect("rows");
    assert_eq!(rows, ["", "after"]);
    let screen = tall_screen(&sink);
    assert!(
        screen.iter().any(|row| row == "| key | value |"),
        "{screen:?}"
    );
    assert!(screen.iter().any(|row| row == "| r43 | x |"), "{screen:?}");
    assert!(
        !screen.iter().any(|row| row.contains('\u{2502}')),
        "{screen:?}"
    );
}

/// A host showing reasoning in `mode`, a turn under way, and what it writes.
fn reasoning_host(mode: ReasoningMode) -> (SessionHost, Arc<Mutex<Vec<u8>>>) {
    let sink: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let host = test_host();
    *host.stream.reasoning_mode.lock().expect("mode") = mode;
    *host.turn_started.lock().expect("started") = Some(std::time::Instant::now());
    *host.screen.live_out.lock().expect("lock") =
        Some(Arc::new(Mutex::new(SharedSink(Arc::clone(&sink)))));
    (host, sink)
}

fn reason(host: &SessionHost, text: &str) {
    host.emit(Event::ReasoningDelta {
        delta: text.to_owned(),
    });
}

#[test]
fn collapsed_reasoning_shows_a_thinking_row_and_commits_one_line() {
    let (host, sink) = reasoning_host(ReasoningMode::Collapsed);
    reason(&host, "THINK-1\n");
    reason(&host, "THINK-2\n");
    let live = host.live_rows().join("\n");
    assert!(live.contains("thinking"), "{live}");
    assert!(!live.contains("THINK"), "{live}");
    assert!(
        host.streaming_rows()
            .iter()
            .all(|row| !row.contains("THINK"))
    );

    host.emit(Event::TextDelta {
        delta: "the answer".to_owned(),
    });
    let out = written(&sink);
    assert!(out.contains("  thought for 1s"), "{out:?}");
    assert!(!out.contains("THINK"), "{out:?}");
    let entries = host.take_narration();
    assert!(entries.iter().all(|entry| !entry.text.contains("THINK")));
    assert!(
        entries
            .iter()
            .all(|entry| !entry.text.contains("thought for")),
        "committed once"
    );
    assert!(entries.iter().any(|entry| entry.text == "the answer"));
}

#[test]
fn tail_reasoning_shows_the_newest_line() {
    let (host, sink) = reasoning_host(ReasoningMode::Tail);
    reason(&host, "first idea\nsecond idea\n\n");
    let live = host.live_rows();
    assert_eq!(live.len(), 2, "{live:?}");
    assert!(live[0].contains("thinking"), "{live:?}");
    assert!(
        live[1].contains("second idea") && !live[1].contains("first idea"),
        "{live:?}"
    );
    reason(&host, &"x".repeat(400));
    let live = host.live_rows();
    let width = usize::from(host.width()).saturating_sub(4);
    assert!(live[1].contains('\u{2026}'), "{live:?}");
    assert!(live[1].matches('x').count() < width, "{live:?}");
    host.emit(Event::TextDelta {
        delta: "done".to_owned(),
    });
    assert!(written(&sink).contains("thought for"));
}

#[test]
fn full_reasoning_is_unchanged() {
    let (host, sink) = reasoning_host(ReasoningMode::Full);
    reason(&host, "THINK-1\n");
    assert!(
        host.streaming_rows()
            .iter()
            .any(|row| row.contains("THINK-1"))
    );
    assert!(
        host.live_rows().is_empty(),
        "the reasoning itself shows the model is working"
    );
    host.emit(Event::TextDelta {
        delta: "the answer".to_owned(),
    });
    assert!(!written(&sink).contains("thought for"));
    let entries = host.take_narration();
    assert!(
        entries
            .iter()
            .any(|entry| entry.speaker == transcript::Speaker::Reasoning
                && entry.text.contains("THINK-1"))
    );
}

#[test]
fn reasoning_before_a_tool_call_is_summarised_first() {
    let (host, sink) = reasoning_host(ReasoningMode::Collapsed);
    reason(&host, "THINK-1\n");
    host.emit(Event::ToolStarted {
        call: turn::PreparedCall {
            id: "c1".to_owned(),
            name: "read_file".to_owned(),
            arguments: r#"{"path":"a.txt"}"#.to_owned(),
        },
        activity: rune_tools::Activity::Read,
    });
    let out = written(&sink);
    assert!(out.contains("thought for 1s"), "{out:?}");
    assert!(!out.contains("THINK"), "{out:?}");
    // Switching to full mid-stream shows what follows, not what was hidden.
    reason(&host, "HIDDEN\n");
    host.cycle_reasoning();
    host.cycle_reasoning();
    assert_eq!(
        *host.stream.reasoning_mode.lock().expect("mode"),
        ReasoningMode::Full
    );
    reason(&host, "SHOWN\n");
    let rows = host.streaming_rows().join("\n");
    assert!(rows.contains("SHOWN") && !rows.contains("HIDDEN"), "{rows}");
    assert!(written(&sink).contains("reasoning display: full"));
}

#[test]
fn a_streamed_delta_cannot_drive_the_terminal() {
    // Streamed rows reach the terminal as they are, so a clipboard write, a
    // screen clear, or a switch to the alternate screen in model output
    // would act on the reader's terminal mid-answer. Both lanes are checked,
    // including a sequence whose introducer arrives in an earlier delta.
    let sink: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let host = test_host();
    if let Ok(mut slot) = host.screen.live_out.lock() {
        *slot = Some(Arc::new(Mutex::new(SharedSink(Arc::clone(&sink)))));
    }

    let deltas = [
        "before \u{1b}]52;c;SGVsbG8=\u{7} after",
        "wiped\u{1b}[2J",
        "\u{1b}[?1049h alternate",
        "split \u{1b}",
        "]52;c;c3BsaXQ=\u{7} tail",
        "\u{9d}52;c;YzE=\u{9c} c1",
    ];
    for delta in deltas {
        host.emit(Event::ReasoningDelta {
            delta: delta.to_owned(),
        });
        host.emit(Event::TextDelta {
            delta: delta.to_owned(),
        });
    }

    let written = String::from_utf8_lossy(&sink.lock().expect("lock")).into_owned();
    for forbidden in ["\u{1b}]", "\u{1b}[2J", "\u{1b}[?1049", "\u{9d}", "\u{9c}"] {
        assert!(
            !written.contains(forbidden),
            "{forbidden:?} reached the terminal: {written:?}"
        );
    }
    let streaming = host.stream.text.lock().expect("lock");
    for lane in [&streaming.answer, &streaming.reasoning] {
        assert!(!lane.contains('\u{1b}'), "an escape was kept: {lane:?}");
        assert!(
            lane.contains("after"),
            "the text around it was lost: {lane:?}"
        );
        assert!(
            lane.contains("tail"),
            "the text around it was lost: {lane:?}"
        );
    }
}

#[test]
fn streamed_text_is_drawn_above_the_status_and_input() {
    // The answer sits directly above the status block, under the question it
    // answers, and the input stays at the bottom. Putting it below the input
    // made the input rise as the answer grew, because the region is anchored
    // at the bottom of the screen.
    let host = test_host();
    // Accumulated without drawing, so this test sees one frame rather than
    // the deltas that produced it overlap on the same screen.
    if let Ok(mut streaming) = host.stream.text.lock() {
        streaming.answer.push_str("answer");
    }
    let prompt_row = transcript::render_prompt(rune_term::shell::prompt(), "", 80);
    let rows = host.streaming_rows();
    let bytes = host
        .paint(&[], None, std::slice::from_ref(&prompt_row), &rows, (0, 2))
        .expect("painted");
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let input = text.find("> ").expect("the input row");
    let answer = text.find("answer").expect("the streamed answer");
    assert!(
        answer < input,
        "the answer was not drawn above the input: {text:?}"
    );
}

#[test]
fn wrapping_incrementally_matches_wrapping_the_whole_text() {
    // The cache exists to make a delta cheap, not to change what is drawn.
    // A word straddling a delta boundary must still break where wrapping the
    // finished text would break it.
    let text = "the quick brown fox jumps over the lazy dog again and again";
    let mut lazy = LazyRows::default();
    let mut prefix = String::new();
    for word in text.split_inclusive(' ') {
        prefix.push_str(word);
        let incremental = rows_for(&mut lazy, &prefix, 20);
        let whole = rune_term::width::wrap(&prefix, 20);
        assert_eq!(
            incremental, whole,
            "incremental wrapping diverged at {prefix:?}"
        );
    }
}

#[test]
fn streamed_fenced_code_matches_the_finished_transcript_across_resize() {
    let host = test_host();
    host.screen
        .width
        .store(20, std::sync::atomic::Ordering::Relaxed);
    // A live row wider than the answer is cut to end in an ellipsis; the
    // finished row is written whole.
    let live = |rows: Vec<String>, width: usize| -> Vec<String> {
        rows.into_iter()
            .map(|row| fit_live_row(row, width.saturating_sub(2), false))
            .collect()
    };
    let mut text = String::new();
    for ch in "```rust\n    call(\"alpha  beta\",  gamma);\n```\nafter".chars() {
        text.push(ch);
        // Accumulate without painting, which refreshes the size from the
        // runner's own terminal rather than this test's chosen width.
        host.stream.text.lock().expect("streaming").answer.push(ch);
        assert_eq!(
            host.streaming_rows().join("\n").trim_end(),
            live(render_entries(&[Entry::assistant(&text)], &host), 20).join("\n"),
            "streamed and finished code disagree at {text:?}"
        );
    }
    assert!(
        host.streaming_rows()
            .iter()
            .any(|row| row.ends_with('\u{2026}'))
    );
    assert!(
        render_entries(&[Entry::assistant(&text)], &host)
            .iter()
            .any(|row| row.contains("    call(\"alpha  beta\",  gamma);"))
    );
    for width in [12, 40, 20] {
        host.screen
            .width
            .store(width, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            host.streaming_rows(),
            live(
                render_entries(&[Entry::assistant(&text)], &host),
                usize::from(width)
            )
        );
    }
    host.clear_streaming();
    host.stream
        .text
        .lock()
        .expect("streaming")
        .answer
        .push_str("words after the code");
    assert_eq!(
        host.streaming_rows(),
        render_entries(&[Entry::assistant("words after the code")], &host)
    );
}

#[test]
fn wrapping_across_several_lines_keeps_every_line() {
    let mut lazy = LazyRows::default();
    let mut prefix = String::new();
    for part in ["first line\n", "second line\n", "third line"] {
        prefix.push_str(part);
        let incremental = rows_for(&mut lazy, &prefix, 20);
        assert_eq!(incremental, rune_term::width::wrap(&prefix, 20));
    }
    let rows = rows_for(&mut lazy, &prefix, 20);
    assert_eq!(rows.len(), 3, "{rows:?}");
}

#[test]
fn clearing_a_lane_forgets_its_rows() {
    // A cleared lane must not redraw the response that was dropped.
    let mut lazy = LazyRows::default();
    let rows = rows_for(&mut lazy, "an old answer", 20);
    assert!(!rows.is_empty());
    let rows = rows_for(&mut lazy, "", 20);
    assert!(rows.is_empty(), "stale rows survived: {rows:?}");
}

#[test]
fn a_quiet_turn_shows_that_the_model_is_working() {
    let host = test_host();
    assert!(host.live_rows().is_empty(), "no turn is running");
    host.emit(Event::TurnStarted { step: 1 });
    let rows = host.live_rows();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].contains("thinking"), "{rows:?}");
    host.emit(Event::TextDelta {
        delta: "Answering.".to_owned(),
    });
    assert!(host.live_rows().is_empty(), "streamed text replaces it");
}

#[test]
fn answer_headings_are_bold_in_the_heading_slot() {
    let mut host = test_host();
    let mut theme = Theme::dark();
    theme.set(Slot::Heading, rune_term::engine::Color::Rgb(1, 2, 3));
    host.theme = Mutex::new(theme);
    host.depth = ColorDepth::TrueColor;
    let style = host.markdown_style();
    assert_eq!(style.heading, "\u{1b}[1m\u{1b}[38;2;1;2;3m");
    assert_eq!(style.strike, "\u{1b}[9m");
}

#[test]
fn answer_links_follow_the_hyperlinks_setting() {
    let mut host = test_host();
    host.hyperlinks = true;
    let style = host.markdown_style();
    assert!(style.links.hyperlinks);
    assert_eq!(
        style.links.workspace.as_deref(),
        Some(host.context.workspace())
    );
    let row = rune_term::markdown::style_line("see https://a.test/x", &style, false, 80);
    assert!(row.body.contains("\u{1b}]8;id=rune-"), "{row:?}");
    host.hyperlinks = false;
    let style = host.markdown_style();
    assert!(!style.links.hyperlinks);
    let row = rune_term::markdown::style_line("see [x](https://a.test/x)", &style, false, 80);
    assert!(row.body.ends_with(" (https://a.test/x)"), "{row:?}");
}

/// What came after a gap in the log would be read as all that happened, and the turn
/// would go on changing files nobody could take back.
#[test]
fn a_log_that_takes_no_more_ends_the_turn_and_gets_no_gap() {
    let root = tempfile::tempdir().expect("root");
    let base = camino::Utf8Path::from_path(root.path()).expect("utf8");
    let paths = Paths::resolve(Some(base.as_str()), None, None, None, None);
    let id = SessionId::generate();
    let mut recorder = Recorder::create(&paths, &id).expect("created");
    recorder.begin_turn().expect("started");
    recorder.journal_failed(rune_core::error::RuneError::new(
        rune_core::error::ErrorCode::IoFailure,
        "no space left",
    ));
    let recorder = Arc::new(Mutex::new(recorder));
    let mut host = test_host();
    host.recorder = Some(Arc::clone(&recorder));
    let before = rune_session::load_read_only(&paths.session_dir(&id)).expect("log");
    host.observe_response(&rune_net::transport::StreamOutcome {
        events: vec![rune_net::stream::ProviderEvent::TextDelta {
            delta: "I edit it.".to_owned(),
        }],
        ..Default::default()
    });
    assert!(host.cancellation.is_cancelled());
    let after = rune_session::load_read_only(&paths.session_dir(&id)).expect("log");
    assert_eq!(after.len(), before.len());
    let told = recorder.lock().expect("lock").check_journal();
    assert_eq!(told.expect_err("told").message(), "no space left");
}

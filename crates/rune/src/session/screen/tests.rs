use rune_agent::Host;
use rune_agent::turn::Event;

use super::*;
use crate::session::approval::collect_approval;
use crate::session::card::{Card, Shown};
use crate::session::composer::{draw_prompt, draw_prompt_as};
use crate::session::doing::Doing;
use crate::session::questions::collect_questions;
use crate::session::test_support::{
    SharedSink, capture_output, end_frame_interval, fixture_question, request, test_host,
};
use crate::session::turns::close_turn;

#[test]
fn progress_is_sent_only_to_supporting_terminals() {
    let with = |pairs: &'static [(&'static str, &'static str)]| {
        move |key: &str| {
            pairs
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| (*value).to_owned())
        }
    };
    assert!(supports_progress(with(&[("WT_SESSION", "1")])));
    assert!(supports_progress(with(&[("TERM_PROGRAM", "ghostty")])));
    assert!(supports_progress(with(&[("TERM_PROGRAM", "vscode")])));
    assert!(supports_progress(with(&[("ConEmuANSI", "ON")])));
    assert!(supports_progress(with(&[
        ("TERM_PROGRAM", "iTerm.app"),
        ("TERM_FEATURES", "T3LrMSc7UUw9Ts3BFGsSyHNoSxF:P"),
    ])));
    assert!(!supports_progress(with(&[("TERM_PROGRAM", "iTerm.app")])));
    assert!(!supports_progress(with(&[
        ("WT_SESSION", "1"),
        ("TMUX", "/tmp/t")
    ])));
    assert!(!supports_progress(with(&[])));
}

#[test]
fn a_failed_turn_sets_the_error_state() {
    let mut host = test_host();
    host.screen.progress_supported = true;
    host.set_progress(3);
    host.set_progress(2);
    let sent = String::from_utf8(std::mem::take(&mut *lock_value(
        &host.screen.pending_escapes,
    )))
    .expect("utf8");
    assert_eq!(sent, "\u{1b}]9;4;3;0\u{7}\u{1b}]9;4;2;0\u{7}");
    host.screen.progress_supported = false;
    host.set_progress(3);
    assert!(lock_value(&host.screen.pending_escapes).is_empty());
}

#[test]
fn a_wait_for_the_user_pauses_the_progress_indicator() {
    let mut host = test_host();
    host.screen.progress_supported = true;
    host.cancellation.cancel();
    let request = request("shell", "touch file", "no rule allows it");
    let mut reader = rune_term::input::KeyReader::line_mode();
    let _ = collect_approval(&request, &host, &mut reader);
    let _ = collect_questions(&[fixture_question()], &host, &mut reader);
    let sent = String::from_utf8(std::mem::take(&mut *lock_value(
        &host.screen.pending_escapes,
    )))
    .expect("utf8");
    let paused = "\u{1b}]9;4;4;0\u{7}";
    let working = "\u{1b}]9;4;3;0\u{7}";
    assert_eq!(sent, [paused, working, paused, working].concat());
}

#[test]
fn a_terminal_that_knows_the_protocol_is_told_each_new_state_once() {
    let mut host = test_host();
    let sent = |host: &SessionHost| {
        String::from_utf8(std::mem::take(&mut *lock_value(
            &host.screen.pending_escapes,
        )))
        .expect("utf8")
    };
    host.set_doing(Doing::Working);
    assert_eq!(sent(&host), "");
    host.screen.program_status = true;
    let all = [
        (Doing::Idle, "state=idle"),
        (Doing::Working, "state=working"),
        (Doing::Approval, "state=blocked:kind=permission"),
        (Doing::Question, "state=blocked:kind=question"),
        (Doing::Done, "state=done"),
        (Doing::Failed, "state=error"),
    ];
    for (doing, keys) in all {
        host.set_doing(doing);
        host.set_doing(doing);
        assert_eq!(sent(&host), format!("\u{1b}]7501;{keys}:app=rune\u{1b}\\"));
    }
    assert!(rune_term::modes::current().program_status_sent);
}

#[test]
fn the_title_names_the_session_and_its_state() {
    let mut host = test_host();
    host.screen.title_enabled = true;
    host.workspace = "/w/project".to_owned();
    host.set_title_state("working");
    let sent = String::from_utf8(std::mem::take(&mut *lock_value(
        &host.screen.pending_escapes,
    )))
    .expect("utf8");
    assert_eq!(sent, "\u{1b}]2;rune \u{b7} project \u{b7} working\u{1b}\\");
    let long = format!("a\u{7}b{}", "x".repeat(200));
    let title = window_title(&long, "idle", false);
    assert_eq!(window_title("s", "idle", true), "rune - s - idle");
    assert_eq!(title.chars().count(), 80);
    assert!(!title.contains('\u{7}'), "{title:?}");
    assert!(title.starts_with("rune \u{b7} ab"), "{title}");
}

#[test]
fn the_title_is_written_only_when_it_changes() {
    let mut host = test_host();
    host.screen.title_enabled = true;
    host.set_title_state("idle");
    host.set_title_state("idle");
    host.set_title_state("working");
    host.set_title_state("working");
    let sent = String::from_utf8(std::mem::take(&mut *lock_value(
        &host.screen.pending_escapes,
    )))
    .expect("utf8");
    assert_eq!(sent.matches("\u{1b}]2;").count(), 2, "{sent:?}");
    host.screen.title_enabled = false;
    host.set_title_state("idle");
    assert!(lock_value(&host.screen.pending_escapes).is_empty());
}

/// Returns the one-based column of the last caret move in a frame.
fn last_caret_column(bytes: &[u8]) -> Option<usize> {
    let text = String::from_utf8_lossy(bytes);
    let end = text.rfind('G')?;
    let start = text.get(..end)?.rfind("\u{1b}[")?.saturating_add(2);
    text.get(start..end)?.parse().ok()
}

/// Moves a waiting size's last change back by the settle time, as if that
/// much time had passed.
fn let_size_settle(host: &SessionHost) {
    if let Some((_, since)) = host
        .screen
        .pending_size
        .lock()
        .expect("pending size")
        .as_mut()
    {
        *since = since
            .checked_sub(RESIZE_SETTLE)
            .expect("an earlier instant");
    }
}

#[test]
fn resize_events_inside_the_settle_time_repaint_once() {
    let mut host = test_host();
    let prompt = vec![String::from("> ")];
    let first = host
        .paint(&[], None, &prompt, &[], (2, 0))
        .expect("first frame");
    assert!(!first.is_empty());
    for size in [(60, 24), (50, 20), (40, 24)] {
        host.screen.pinned_size = Some(size);
        let bytes = host
            .paint(&[], None, &prompt, &[], (2, 0))
            .expect("waiting frame");
        assert!(bytes.is_empty(), "drawn before the size settled: {size:?}");
        assert!(
            host.screen
                .frame_dirty
                .load(std::sync::atomic::Ordering::Relaxed)
        );
    }
    assert!(host.resize_wait().is_some());
    assert_eq!(host.width(), 80);
    let_size_settle(&host);
    let settled = String::from_utf8(
        host.paint(&[], None, &prompt, &[], (2, 0))
            .expect("settled frame"),
    )
    .expect("utf-8");
    assert_eq!(
        settled.matches(rune_term::inline::SHOW_CURSOR).count(),
        1,
        "{settled:?}"
    );
    assert!(settled.contains("\u{1b}[J"), "{settled:?}");
    assert_eq!(host.width(), 40);
    assert_eq!(host.resize_wait(), None);
    let again = String::from_utf8(
        host.paint(&[], None, &prompt, &[], (2, 0))
            .expect("next frame"),
    )
    .expect("utf-8");
    assert!(!again.contains("\u{1b}[J"), "{again:?}");
}

#[test]
fn a_frame_with_settled_lines_takes_a_waiting_size_at_once() {
    let mut host = test_host();
    let prompt = vec![String::from("> ")];
    let _ = host
        .paint(&[], None, &prompt, &[], (2, 0))
        .expect("first frame");
    host.screen.pinned_size = Some((40, 24));
    assert!(
        host.paint(&[], None, &prompt, &[], (2, 0))
            .expect("waiting frame")
            .is_empty()
    );
    let bytes = host
        .paint(&[String::from("DONE")], None, &prompt, &[], (2, 0))
        .expect("settled lines");
    assert!(String::from_utf8_lossy(&bytes).contains("DONE"));
    assert_eq!(host.width(), 40);
    assert_eq!(host.resize_wait(), None);
}

#[test]
fn threads_racing_for_one_frame_interval_draw_it_once() {
    const RACERS: usize = 4;
    const ROUNDS: usize = 5_000;
    let host = test_host();
    let ready = std::sync::Barrier::new(RACERS);
    let claims = std::sync::atomic::AtomicUsize::new(0);
    let began = std::time::Instant::now();
    std::thread::scope(|scope| {
        for _ in 0..RACERS {
            scope.spawn(|| {
                for _ in 0..ROUNDS {
                    // One racer opens the interval while the rest wait.
                    if ready.wait().is_leader() {
                        end_frame_interval(&host);
                    }
                    ready.wait();
                    if host.claim_frame() {
                        claims.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            });
        }
    });
    // An interval that passes while a racer is held back may be claimed too.
    let passed = began.elapsed().as_millis() / FRAME_INTERVAL.as_millis();
    let allowed = ROUNDS.saturating_add(usize::try_from(passed).expect("few intervals"));
    let claims = claims.into_inner();
    assert!(
        (ROUNDS..=allowed).contains(&claims),
        "{claims} of {allowed}"
    );
}

#[test]
fn deltas_inside_the_frame_interval_mark_the_frame_dirty() {
    let host = test_host();
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let out: LiveSink = Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes))));
    *host.screen.live_out.lock().expect("output lock") = Some(out);
    let written = || {
        String::from_utf8_lossy(&std::mem::take(&mut *bytes.lock().expect("bytes"))).into_owned()
    };
    let set_last = |at: Option<std::time::Instant>| {
        *host.screen.last_frame.lock().expect("last frame") = at;
    };
    host.emit(Event::TextDelta {
        delta: "first".to_owned(),
    });
    let first = written();
    assert!(first.contains("first"), "{first:?}");
    assert!(
        first.starts_with(rune_term::inline::BEGIN_SYNC),
        "{first:?}"
    );
    // Holds the interval open however slowly this test runs.
    set_last(std::time::Instant::now().checked_add(std::time::Duration::from_secs(60)));
    host.emit(Event::TextDelta {
        delta: " second".to_owned(),
    });
    assert_eq!(written(), "");
    assert!(
        host.screen
            .frame_dirty
            .load(std::sync::atomic::Ordering::Relaxed)
    );
    host.flush_frame();
    assert_eq!(written(), "");
    set_last(std::time::Instant::now().checked_sub(FRAME_INTERVAL));
    host.flush_frame();
    let flushed = written();
    assert!(flushed.contains("first second"), "{flushed:?}");
    assert_eq!(flushed.matches(rune_term::inline::BEGIN_SYNC).count(), 1);
    assert!(
        !host
            .screen
            .frame_dirty
            .load(std::sync::atomic::Ordering::Relaxed)
    );
    set_last(std::time::Instant::now().checked_sub(FRAME_INTERVAL));
    host.flush_frame();
    assert_eq!(written(), "");
    // A key draws at once, inside the interval, and clears a pending frame.
    set_last(std::time::Instant::now().checked_add(std::time::Duration::from_secs(60)));
    host.emit(Event::TextDelta {
        delta: " third".to_owned(),
    });
    host.draw_stream_with("Z", 1);
    let keyed = written();
    assert!(keyed.contains("first second third"), "{keyed:?}");
    assert!(keyed.contains("> Z"), "{keyed:?}");
    assert!(
        !host
            .screen
            .frame_dirty
            .load(std::sync::atomic::Ordering::Relaxed)
    );
}

/// A host that draws on `width` by `height`, and what it wrote.
fn card_host(width: u16, height: u16) -> (SessionHost, Arc<Mutex<Vec<u8>>>) {
    let mut host = test_host();
    host.screen = Screen::pinned(width, height);
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let out: LiveSink = Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes))));
    *host.screen.live_out.lock().expect("output lock") = Some(out);
    (host, bytes)
}

fn a_card(about: usize) -> Card {
    let answer = |key: &str, text: &str| (key.to_owned(), text.to_owned());
    Card {
        title: "Run this?".to_owned(),
        about: (1..=about).map(|line| format!("line {line}")).collect(),
        answers: vec![answer("y", "yes"), answer("n", "no")],
        ..Card::default()
    }
}

#[test]
fn a_prompt_nobody_types_at_writes_only_what_changed() {
    let host = test_host();
    let bytes = capture_output(&host);
    let out = lock_value(&host.screen.live_out).clone().expect("output");
    let mut reader = rune_term::input::KeyReader::new();
    let written = || std::mem::take(&mut *bytes.lock().expect("bytes"));
    let mut draw = |notice| {
        draw_prompt_as(&mut reader, &host, &out, &[], "> ", notice, true).expect("drawn");
        written()
    };
    assert!(!draw(None).is_empty());
    assert!(draw(None).is_empty());
    assert!(!draw(Some("a notice")).is_empty());
}

#[test]
fn an_idle_card_redraw_that_changes_nothing_writes_nothing() {
    let (host, bytes) = card_host(80, 24);
    let written = || std::mem::take(&mut *bytes.lock().expect("bytes"));
    let mut card = a_card(1);
    let mut shown = Shown::new(&host);
    shown.draw(&card, ("", 0), false).expect("drawn");
    assert!(String::from_utf8_lossy(&written()).contains("Run this?"));
    for _ in 0..3 {
        shown.draw(&card, ("", 0), true).expect("drawn");
        assert!(written().is_empty());
    }
    card.marked = Some(1);
    shown.draw(&card, ("", 0), true).expect("drawn");
    assert!(!written().is_empty());
}

#[test]
fn a_card_stands_above_the_status_row_and_is_gone_when_answered() {
    let (host, bytes) = card_host(80, 24);
    host.commit_lines(&["said before".to_owned()]);
    {
        let mut shown = Shown::new(&host);
        shown
            .draw(&a_card(2), ("a draft", 7), false)
            .expect("drawn");
        // What another thread draws meanwhile leaves the card where it is.
        host.commit_lines(&["said meanwhile".to_owned()]);
        let mut grid = rune_term::Grid::new(80, 24).expect("grid");
        grid.feed(&bytes.lock().expect("bytes")).expect("feed");
        let screen = grid.text();
        let row = |part: &str| {
            let at = screen.lines().position(|row| row.contains(part));
            at.unwrap_or_else(|| panic!("no {part}: {screen}"))
        };
        assert!(row("said before") < row("said meanwhile"));
        assert!(row("said meanwhile") < row("Run this?"));
        assert!(row("line 2") < row("y   yes"));
        assert!(row("n   no") < row("auto · "), "{screen}");
        assert!(row("auto · ") < row("> a draft"), "{screen}");
        assert_eq!(screen.matches("/ commands").count(), 0, "{screen}");
    }
    host.draw_stream();
    let mut grid = rune_term::Grid::new(80, 24).expect("grid");
    grid.feed(&bytes.lock().expect("bytes")).expect("feed");
    let screen = grid.text();
    assert!(!screen.contains("Run this?") && !screen.contains("line 1"));
    assert!(screen.contains("said meanwhile") && screen.contains("> a draft"));
}

/// A command longer than the screen is read by scrolling up, and never cut.
#[test]
fn a_card_taller_than_the_screen_keeps_its_answers_in_view() {
    let (host, bytes) = card_host(60, 16);
    let mut shown = Shown::new(&host);
    let card = a_card(30);
    for paced in [false, true, true] {
        shown.draw(&card, ("", 0), paced).expect("drawn");
    }
    let text = String::from_utf8_lossy(&bytes.lock().expect("bytes")).into_owned();
    let mut grid = rune_term::Grid::new(60, 60).expect("grid");
    grid.feed(text.as_bytes()).expect("feed");
    let screen = grid.text();
    for line in 1..=30 {
        let row = screen
            .lines()
            .filter(|row| row.ends_with(&format!(" line {line}")));
        assert_eq!(row.count(), 1, "line {line}: {screen}");
    }
    assert!(screen.contains("y   yes") && screen.contains("n   no"));
}

#[test]
fn accessible_frames_append_settled_lines_and_ignore_live_regions() {
    let mut host = test_host();
    host.accessible = true;
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let out: LiveSink = Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes))));
    *host.screen.live_out.lock().expect("output lock") = Some(out);
    let rows = vec!["live answer".to_owned()];
    for _ in 0..10 {
        host.emit(Event::TextDelta {
            delta: "streamed ".to_owned(),
        });
        assert!(
            host.paint_with_menu(&[], None, &rows, &rows, &rows, (2, 5), false)
                .expect("paint")
                .is_empty()
        );
    }
    assert!(bytes.lock().expect("bytes").is_empty());
    let lines = render_entries(&[Entry::assistant("finished\nnext line")], &host);
    assert_eq!(
        host.paint(&lines, None, &[], &[], (0, 0)).expect("paint"),
        b"Assistant: finished\nAssistant: next line\n"
    );
    assert!(host.clear_region().expect("clear").is_empty());
    assert!(!rune_term::input::KeyReader::line_mode().is_active());
}

#[test]
fn a_long_draft_stays_visible_as_a_turn_streams_and_closes() {
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let out: LiveSink = Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes))));
    let host = test_host();
    *host.screen.live_out.lock().expect("lock") = Some(Arc::clone(&out));
    let mut reader = rune_term::input::KeyReader::new();
    reader.replace(&("a".repeat(160) + "TAIL-END"));
    let mut grid = rune_term::Grid::new(80, 24).expect("grid");
    let check = |grid: &mut rune_term::Grid| {
        let drawn = std::mem::take(&mut *bytes.lock().expect("lock"));
        assert!(last_caret_column(&drawn).expect("caret") <= 80);
        grid.feed(&drawn).expect("feed");
        assert!(grid.text().contains("  aaaaTAIL-END"), "{}", grid.text());
        // 168 characters wrap to 78 + 78 + 12 columns after the prompt.
        assert_eq!(grid.cursor().col, 14);
    };
    host.draw_stream_with(reader.line(), reader.column());
    check(&mut grid);
    end_frame_interval(&host);
    host.emit(Event::TextDelta {
        delta: "answer".to_owned(),
    });
    check(&mut grid);
    host.draw_notice("still working");
    check(&mut grid);
    let mut sink = LockedSink { stream: out };
    close_turn(
        &host,
        &mut sink,
        &mut reader,
        &["answer".to_owned()],
        None,
        &[],
        false,
    )
    .expect("closed");
    check(&mut grid);
    assert_eq!(reader.line(), "a".repeat(160) + "TAIL-END");
}

#[test]
fn multiline_caret_survives_streaming_notices_and_turn_close() {
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let out: LiveSink = Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes))));
    let host = test_host();
    *host.screen.live_out.lock().expect("lock") = Some(Arc::clone(&out));
    let mut reader = rune_term::input::KeyReader::new();
    reader.paste("first 界\nsecond e\u{301}\nthird 👩‍💻");
    let mut grid = rune_term::Grid::new(80, 24).expect("grid");
    let check = |grid: &mut rune_term::Grid, edited_row: u16| {
        let drawn = std::mem::take(&mut *bytes.lock().expect("lock"));
        grid.feed(&drawn).expect("feed");
        let caret = grid.cursor();
        let first = caret.row.saturating_sub(edited_row);
        assert_eq!(grid.row_text(first), "> first 界");
        assert_eq!(grid.row_text(first + 1), "  second e\u{301}");
        assert_eq!(grid.row_text(first + 2), "  third 👩‍💻");
        assert_eq!(caret.col, 10);
    };
    let column =
        rune_term::width::str_width(&rune_term::editor::displayed("first 界\nsecond e\u{301}"));
    host.draw_stream_with(reader.line(), column);
    check(&mut grid, 1);
    host.emit(Event::TextDelta {
        delta: "answer".to_owned(),
    });
    check(&mut grid, 1);
    host.draw_notice("still working");
    check(&mut grid, 1);
    let mut sink = LockedSink { stream: out };
    close_turn(
        &host,
        &mut sink,
        &mut reader,
        &["answer".to_owned()],
        None,
        &[],
        false,
    )
    .expect("closed");
    check(&mut grid, 2);
    draw_prompt(&mut reader, &host, &sink.stream, &[], "> ", None).expect("idle prompt");
    check(&mut grid, 2);
    reader.clear();
    draw_prompt(&mut reader, &host, &sink.stream, &[], "> ", None).expect("cleared");
    grid.feed(&std::mem::take(&mut *bytes.lock().expect("lock")))
        .expect("feed");
    assert!(!grid.text().contains("second"), "{}", grid.text());
    assert!(!grid.text().contains("third"), "{}", grid.text());
}

#[test]
fn a_delta_keeps_the_caret_where_the_reader_left_it() {
    // The caret is placed at the reader's display column. The character
    // count of the line is wrong for a caret moved back into the line or
    // after a wide character, and the caret would jump on every token.
    let sink: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let host = test_host();
    if let Ok(mut slot) = host.screen.live_out.lock() {
        *slot = Some(Arc::new(Mutex::new(SharedSink(Arc::clone(&sink)))));
    }
    let marker = rune_term::width::str_width(rune_term::shell::prompt());

    for (line, column) in [("abcd", 1), ("書書", 4)] {
        host.draw_stream_with(line, column);
        sink.lock().expect("lock").clear();
        end_frame_interval(&host);
        host.emit(Event::TextDelta {
            delta: "token ".to_owned(),
        });
        let drawn = sink.lock().expect("lock").clone();
        assert_eq!(
            last_caret_column(&drawn),
            Some(marker + column + 1),
            "the caret moved for {line:?}: {:?}",
            String::from_utf8_lossy(&drawn)
        );
    }
}

#[test]
fn clearing_the_line_before_anything_streams_takes_it_off_the_screen() {
    // With nothing streamed yet and no notice, the frame for an emptied
    // line still has to be painted, or the cleared text stays on screen.
    let sink: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let host = test_host();
    if let Ok(mut slot) = host.screen.live_out.lock() {
        *slot = Some(Arc::new(Mutex::new(SharedSink(Arc::clone(&sink)))));
    }
    host.draw_stream_with("half a correction", 17);
    host.draw_stream_with("", 0);

    let mut grid = rune_term::Grid::new(80, 24).expect("grid");
    grid.feed(&sink.lock().expect("lock")).expect("feed");
    let screen = grid.text();
    assert!(
        !screen.contains("half a correction"),
        "the cleared line is still on screen:\n{screen}"
    );
}

#[test]
fn the_prompt_and_its_cursor_are_drawn_where_the_caret_is() {
    // This is the whole point of the composer: the caret sits inside what
    // was typed, rather than wherever the terminal would have left it.
    let host = test_host();
    let row = vec!["> hel".to_owned()];
    let bytes = host.paint(&[], None, &row, &[], (0, 5)).expect("painted");
    let text = String::from_utf8_lossy(&bytes).into_owned();
    assert!(text.contains("> hel"), "{text:?}");
    // A one-based column, so a caret after five columns is column six.
    assert!(
        text.contains("\u{1b}[6G"),
        "the caret was not placed at the end of the line: {text:?}"
    );
}

#[test]
fn every_frame_hides_the_cursor_while_it_writes() {
    // A cursor visible mid-frame is seen jumping between rows.
    let host = test_host();
    let bytes = host.paint(&[], None, &[], &[], (0, 0)).expect("painted");
    let text = String::from_utf8_lossy(&bytes).into_owned();
    assert!(text.contains(rune_term::inline::HIDE_CURSOR), "{text:?}");
    assert!(text.contains(rune_term::inline::SHOW_CURSOR), "{text:?}");
}

#[test]
fn leaving_removes_the_live_region() {
    let host = test_host();
    host.paint(&[], None, &[], &[], (0, 0)).expect("painted");
    let cleared = host.clear_region().expect("cleared");
    assert!(!cleared.is_empty(), "the region was left on the screen");
}

#[test]
fn the_width_comes_from_the_terminal_rather_than_a_constant() {
    // A width that disagrees with the real one makes every row wrap or
    // leave a gap, and both put later content in the wrong place.
    let host = test_host();
    let before = host.width();
    host.screen
        .width
        .store(132, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(host.width(), 132);
    assert_ne!(before, 132, "the test did not change the width");
    // The status line is measured against the width it now reports.
    let line = host.status_line(usize::from(host.width()));
    assert!(!line.is_empty());
}

#[test]
fn turns_are_separated_by_one_blank_row() {
    let host = test_host();
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let out: LiveSink = Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes))));
    *host.screen.live_out.lock().expect("output lock") = Some(out);
    host.commit(&[Entry::user("first question")]);
    host.commit(&[Entry::assistant("looking")]);
    host.commit_as(RowKind::Tool, &["  tool one".to_owned()]);
    host.commit_as(RowKind::Tool, &["  tool two".to_owned()]);
    host.commit(&[Entry::assistant("the answer")]);
    host.commit_as(RowKind::Summary, &["  summary".to_owned()]);
    host.commit(&[Entry::user("second question")]);
    let mut grid = rune_term::Grid::new(80, 40).expect("grid");
    grid.feed(&bytes.lock().expect("bytes")).expect("replay");
    let rows: Vec<String> = (0..13).map(|row| grid.row_text(row)).collect();
    assert_eq!(
        rows,
        [
            "",
            "\u{258c} first question",
            "",
            "looking",
            "",
            "  tool one",
            "  tool two",
            "",
            "the answer",
            "",
            "  summary",
            "",
            "\u{258c} second question",
        ],
        "{rows:#?}"
    );
}

#[test]
fn a_pasted_log_is_echoed_by_its_ends_with_what_was_asked_about_it() {
    let host = test_host();
    let log: Vec<String> = (0..300).map(|line| format!("line {line}")).collect();
    let rows = host.echo_rows(&format!("{}\nwhat is this?", log.join("\n")));
    assert_eq!(rows.len(), 12, "{rows:#?}");
    assert!(rows[1].ends_with("line 0"), "{rows:#?}");
    assert!(
        rows[6].contains("291 more lines; ctrl-o shows them]"),
        "{rows:#?}"
    );
    assert!(rows[11].ends_with("what is this?"), "{rows:#?}");
}

#[test]
fn a_long_prompt_is_echoed_in_full() {
    let host = test_host();
    let first = "word ".repeat(50);
    let second = "tail ".repeat(10);
    let text = format!("{}\n{}END", first.trim_end(), second);
    assert!(text.len() >= 300);
    let rows = host.echo_rows(&text);
    assert_eq!(rows.first().map(String::as_str), Some(""), "{rows:#?}");
    let body = &rows[1..];
    assert!((4..=5).contains(&body.len()), "{rows:#?}");
    assert!(body[0].starts_with("\u{258c} word"), "{rows:#?}");
    assert!(
        body[1..].iter().all(|row| row.starts_with("  ")),
        "{rows:#?}"
    );
    assert!(
        body.last().is_some_and(|row| row.ends_with("END")),
        "{rows:#?}"
    );
    let words: Vec<&str> = body
        .iter()
        .flat_map(|row| row.split_whitespace())
        .skip(1)
        .collect();
    assert_eq!(words, text.split_whitespace().collect::<Vec<_>>());
    assert!(
        body.iter()
            .all(|row| rune_term::width::str_width(row) <= 80)
    );
    // Each message is set apart from the one above by one blank row.
    let again = host.echo_rows("next");
    assert_eq!(again, ["", "\u{258c} next"]);
}

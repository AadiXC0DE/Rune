use rune_tools::contract::ToolOutput;

use super::*;
use crate::session::plan_block::plan_progress;
use crate::session::test_support::test_host;

#[test]
fn a_turn_summary_counts_the_judge_rounds() {
    let outcome = turn::TurnOutcome {
        stop_reason: StopReason::Completed,
        text: String::new(),
        answer: String::new(),
        narration: Vec::new(),
        reasoning: String::new(),
        usage: rune_net::stream::Usage::default(),
        last_request: rune_net::stream::Usage::default(),
        steps: 2,
        calls: Vec::new(),
        repairs: Vec::new(),
        repaired_calls: 0,
        verification: turn::Verification::NotApplicable,
        checks: rune_agent::verify::CheckSummary::default(),
        error: None,
        judge: Some(turn::JudgeReport {
            rounds: 2,
            ..turn::JudgeReport::default()
        }),
    };
    let summary = turn_summary(&outcome, None, None, None, 120, true).expect("summary");
    assert!(summary.contains("judge 2"), "{summary}");
}

#[test]
fn cancelled_answers_keep_only_text_not_already_in_the_conversation() {
    let mut history = History::new();
    history.push_user("an earlier question");
    history.push_assistant(vec![rune_net::message::ContentPart::Text {
        text: "an earlier answer".to_owned(),
    }]);
    history.push_user("slow");
    let start = history.len();
    history.push_assistant(vec![rune_net::message::ContentPart::Text {
        text: "STREAM-01\n".to_owned(),
    }]);
    retain_partial_answer(&mut history, start, "STREAM-01\nSTREAM-02\nSTREAM-03\n");
    assert_eq!(history.turns()[3].text(), "STREAM-01\n");
    assert_eq!(history.turns()[4].text(), "STREAM-02\nSTREAM-03\n");

    // Cancelling after text is in history, or before any arrives, adds none.
    retain_partial_answer(&mut history, start, "STREAM-01\nSTREAM-02\nSTREAM-03\n");
    retain_partial_answer(&mut history, start, "");
    assert_eq!(history.len(), 5);
    history
        .validate()
        .expect("the next request can use the partial answer");
}

#[test]
fn a_failed_turn_names_the_failure_and_what_to_do() {
    let host = test_host();
    let err = RuneError::new(
        ErrorCode::TransportFailure,
        "the endpoint closed the stream",
    )
    .with_hint("check the provider status");
    let lines = report_failed_turn(&err, &host, None, "test").join("\n");
    assert!(lines.contains("the endpoint closed the stream"), "{lines}");
    assert!(lines.contains("check the provider status"), "{lines}");
}

#[test]
fn a_finished_turn_is_printed_once_above_the_live_region() {
    // Finished lines join the terminal's own scrollback, so they are
    // written in the flow rather than positioned. Everything after them is
    // the region that gets redrawn in place.
    let host = test_host();
    let lines = vec!["a line".to_owned()];
    let bytes = host
        .paint(&lines, None, &[], &[], (0, 0))
        .expect("painted the first screen");
    let text = String::from_utf8_lossy(&bytes).into_owned();
    assert!(
        text.contains("a line\r\n"),
        "the finished line was not printed in the flow: {text:?}"
    );
}

#[test]
fn recovery_follows_the_error_code() {
    let error = |code, message: &str| RuneError::new(code, message.to_owned());
    assert_eq!(
        recovery(&error(ErrorCode::AuthenticationRequired, "401"), "openai"),
        Recovery::Connect("openai".to_owned())
    );
    // A 403 is about the account, so a new key is not the first thing to try.
    assert_eq!(
        recovery(
            &error(ErrorCode::AuthenticationRequired, "403").with_observed("http 403"),
            "openai"
        ),
        Recovery::Account("openai".to_owned())
    );
    assert_eq!(
        recovery(
            &error(
                ErrorCode::NotFound,
                "the endpoint returned HTTP 404: no model"
            ),
            "p"
        ),
        Recovery::Model
    );
    assert_eq!(
        recovery(&error(ErrorCode::NotFound, "no such session"), "p"),
        Recovery::None
    );
    assert_eq!(
        recovery(&error(ErrorCode::TooLarge, "too long"), "p"),
        Recovery::Compact
    );
    for code in [
        ErrorCode::RateLimited,
        ErrorCode::LimitExceeded,
        ErrorCode::TransportFailure,
        ErrorCode::Timeout,
        ErrorCode::IncompleteStream,
        ErrorCode::RequestRejected,
    ] {
        assert_eq!(
            recovery(&error(code, "x"), "p"),
            Recovery::Retry,
            "{code:?}"
        );
    }
    assert_eq!(
        recovery(&error(ErrorCode::Internal, "x"), "p"),
        Recovery::None
    );
    assert_eq!(
        recovery_row(&Recovery::Retry, "m").as_deref(),
        Some("enter retries")
    );
    assert_eq!(
        recovery_row(&Recovery::Connect("openai".to_owned()), "m").as_deref(),
        Some("enter gives another one and sends the message")
    );
    assert_eq!(
        recovery_row(&Recovery::Model, "gpt-x").as_deref(),
        Some("the endpoint does not serve gpt-x; /model picks another")
    );
    assert!(
        recovery_row(&Recovery::Compact, "m")
            .is_some_and(|row| row.contains("/compact summarises it, /new starts fresh"))
    );
    assert_eq!(recovery_row(&Recovery::None, "m"), None);
}

#[test]
fn retry_row_text_counts_down() {
    const URL: &str = "https://api.example.com/v1";
    let now = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1000);
    let mut retry = ProviderRetry {
        attempt: 2,
        max_attempts: 3,
        delay: Some(std::time::Duration::from_secs(3)),
        retry_at: Some(now + std::time::Duration::from_millis(2500)),
        kind: "rate_limited",
    };
    assert_eq!(
        retry_row(&retry, "anthropic", URL, now),
        "rate limited, retrying in 3s (attempt 2 of 3)"
    );
    assert_eq!(
        retry_row(
            &retry,
            "anthropic",
            URL,
            now + std::time::Duration::from_millis(1600)
        ),
        "rate limited, retrying in 1s (attempt 2 of 3)"
    );
    assert_eq!(
        retry_row(
            &retry,
            "anthropic",
            URL,
            now + std::time::Duration::from_secs(9)
        ),
        "rate limited, retrying in 0s (attempt 2 of 3)"
    );
    retry.kind = "unavailable";
    assert_eq!(
        retry_row(&retry, "anthropic", URL, now),
        "anthropic is not available, retrying in 3s (attempt 2 of 3)"
    );
    retry.kind = "network";
    assert_eq!(
        retry_row(&retry, "anthropic", URL, now),
        "the connection to api.example.com broke, retrying in 3s (attempt 2 of 3)"
    );
    retry.kind = "unreachable";
    assert_eq!(
        retry_row(&retry, "anthropic", URL, now),
        "cannot reach api.example.com, trying again in 3s; esc stops"
    );
}

#[test]
fn enter_on_an_empty_draft_retries_only_retryable_failures() {
    let retryable = ("hello".to_owned(), Recovery::Retry);
    assert_eq!(
        retry_on_enter("", Some(&retryable)).as_deref(),
        Some("hello")
    );
    assert_eq!(
        retry_on_enter("  ", Some(&retryable)).as_deref(),
        Some("hello")
    );
    // A draft is sent as itself, not as the retry.
    assert_eq!(retry_on_enter("queued text", Some(&retryable)), None);
    let refused = ("hello".to_owned(), Recovery::Connect("p".to_owned()));
    assert_eq!(retry_on_enter("", Some(&refused)), None);
    let interrupted = ("hello".to_owned(), Recovery::None);
    assert_eq!(retry_on_enter("", Some(&interrupted)), None);
    assert_eq!(retry_on_enter("", None), None);
}

#[test]
fn a_reported_turn_yields_its_text_as_lines() {
    let host = test_host();
    let outcome = turn::TurnOutcome {
        error: None,
        judge: None,
        stop_reason: StopReason::Completed,
        text: "the answer".to_owned(),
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
    let lines = report_turn(&outcome, &host, "").expect("reported");
    assert!(
        lines.iter().any(|line| line.contains("the answer")),
        "{lines:?}"
    );
}

#[test]
fn reporting_a_step_limit_names_it() {
    let host = test_host();
    let outcome = turn::TurnOutcome {
        error: None,
        judge: None,
        stop_reason: StopReason::StepLimit,
        text: String::new(),
        answer: String::new(),
        narration: Vec::new(),
        reasoning: String::new(),
        usage: rune_net::stream::Usage::default(),
        last_request: rune_net::stream::Usage::default(),
        steps: 40,
        verification: turn::Verification::NotApplicable,
        checks: rune_agent::verify::CheckSummary::default(),
        calls: Vec::new(),
        repairs: Vec::new(),
        repaired_calls: 0,
    };
    let lines = report_turn(&outcome, &host, "").expect("reported");
    assert!(
        lines.iter().any(|line| line.contains("step limit")),
        "{lines:?}"
    );
}

fn summary_call(name: &str, arguments: &serde_json::Value, output: ToolOutput) -> turn::CallResult {
    turn::CallResult {
        call: turn::PreparedCall {
            id: name.to_owned(),
            name: name.to_owned(),
            arguments: arguments.to_string(),
        },
        output,
        executed: true,
    }
}

fn summary_outcome(calls: Vec<turn::CallResult>) -> turn::TurnOutcome {
    turn::TurnOutcome {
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
        calls,
        repairs: Vec::new(),
        repaired_calls: 0,
    }
}

fn test_run(counts: &str) -> turn::CallResult {
    summary_call(
        "shell",
        &serde_json::json!({"command": "cargo test"}),
        ToolOutput::success(format!("[tests: {counts}]\nok\n[exited with status 0]")),
    )
}

#[test]
fn the_summary_lists_files_with_line_counts() {
    let edit = summary_call(
        "edit_file",
        &serde_json::json!({"path": "src/a.rs"}),
        ToolOutput::success("Edited `src/a.rs` (1 replacement, +3 -1, lines 4-6)"),
    );
    let write = summary_call(
        "write_file",
        &serde_json::json!({"path": "src/a.rs"}),
        ToolOutput::success("Wrote `src/a.rs` (+2 -2, lines 1-2)"),
    );
    let created = summary_call(
        "write_file",
        &serde_json::json!({"path": "src/b.rs"}),
        ToolOutput::success("Wrote `src/b.rs` (new file, 10 lines, lines 1-10)"),
    );
    let failed = summary_call(
        "edit_file",
        &serde_json::json!({"path": "src/c.rs"}),
        ToolOutput::failure("no match for the old text (+9 -9)"),
    );
    let patch = summary_call(
        "apply_patch",
        &serde_json::json!({
            "input": "*** Begin Patch\n*** Update File: src/d.rs\n@@\n-x\n+y\n*** End Patch"
        }),
        ToolOutput::success("Updated 1 file:\nM src/d.rs (+1 -1)"),
    );
    // An edit then a write of the same file is one file, counts summed.
    let outcome = summary_outcome(vec![edit.clone(), write]);
    assert_eq!(
        turn_summary(&outcome, None, None, None, 120, false).as_deref(),
        Some("1 file +5 -3")
    );
    let outcome = summary_outcome(vec![edit, created, failed, patch]);
    assert_eq!(
        turn_summary(&outcome, None, None, None, 120, false).as_deref(),
        Some("3 files +14 -2")
    );
    let unchanged = summary_call(
        "edit_file",
        &serde_json::json!({"path": "src/a.rs"}),
        ToolOutput::success("Edited `src/a.rs` (+0 -0, no textual change)"),
    );
    assert_eq!(
        turn_summary(
            &summary_outcome(vec![unchanged]),
            None,
            None,
            None,
            120,
            false
        )
        .as_deref(),
        Some("1 file")
    );
}

#[test]
fn the_summary_reports_the_last_test_run_and_the_run_count() {
    let outcome = summary_outcome(vec![test_run("3 passed, 1 failed")]);
    assert_eq!(
        turn_summary(&outcome, None, None, None, 120, false).as_deref(),
        Some("tests 3/4 passed")
    );
    let mut failing = test_run("10 passed, 2 failed");
    failing.output.is_error = true;
    let outcome = summary_outcome(vec![
        failing,
        summary_call(
            "shell",
            &serde_json::json!({"command": "ls"}),
            ToolOutput::success("a\n[exited with status 0]"),
        ),
        test_run("12 passed"),
    ]);
    assert_eq!(
        turn_summary(&outcome, None, None, None, 120, false).as_deref(),
        Some("tests 12/12 passed (2 runs)")
    );
}

#[test]
fn a_turns_proof_stands_in_its_colour_and_fits_the_width() {
    let host = test_host();
    let width = usize::from(host.width());
    let long = format!("not verified: `{}` failed", "x".repeat(300));
    for (verdict, slot) in [
        (turn::Verification::Verified, Slot::Dim),
        (turn::Verification::Partial, Slot::Warning),
        (turn::Verification::Unverified, Slot::Warning),
        (turn::Verification::Failed, Slot::Error),
    ] {
        let row = host.proof_row(&long, verdict);
        assert!(
            row.starts_with(&format!(
                "{}  not verified",
                host.theme().sgr(slot, host.depth)
            )),
            "{row:?}"
        );
        assert_eq!(rune_term::width::str_width(&row), width);
    }
}

#[test]
fn the_summary_shows_saved_tokens_only_above_five_thousand() {
    let cut = |bytes: usize| {
        let mut output = ToolOutput::success("short");
        output.full_text = Some(format!("short{}", "x".repeat(bytes)));
        summary_call("read_file", &serde_json::json!({"path": "a"}), output)
    };
    let with_usage = |calls| turn::TurnOutcome {
        usage: rune_net::stream::Usage {
            output_tokens: Some(10),
            ..rune_net::stream::Usage::default()
        },
        ..summary_outcome(calls)
    };
    let outcome = with_usage(vec![cut(4 * 4_999)]);
    assert_eq!(
        turn_summary(&outcome, None, None, None, 120, false).as_deref(),
        Some("10 out")
    );
    let outcome = with_usage(vec![cut(4 * 3_000), cut(4 * 3_400)]);
    assert_eq!(
        turn_summary(&outcome, None, None, None, 120, false).as_deref(),
        Some("10 out \u{b7} saved 6.4k")
    );
}

#[test]
fn the_summary_drops_low_priority_segments_when_narrow() {
    let outcome = turn::TurnOutcome {
        verification: turn::Verification::Verified,
        usage: rune_net::stream::Usage {
            input_tokens: Some(18_200),
            output_tokens: Some(1_100),
            cache_read_tokens: Some(15_288),
            ..rune_net::stream::Usage::default()
        },
        ..summary_outcome(vec![
            summary_call(
                "edit_file",
                &serde_json::json!({"path": "src/a.rs"}),
                ToolOutput::success("Edited `src/a.rs` (+3 -1, lines 4-6)"),
            ),
            test_run("12 passed"),
        ])
    };
    let row = |width: usize| {
        turn_summary(
            &outcome,
            Some(std::time::Duration::from_secs(42)),
            Some(4_000),
            Some((3, 5)),
            width,
            false,
        )
    };
    assert_eq!(
        row(120).as_deref(),
        Some(
            "1 file +3 -1 \u{b7} tests 12/12 passed \u{b7} 18.2k in (84% cached) \u{b7} 1.1k out \u{b7} $0.0040 \u{b7} 42.0s \u{b7} plan 3/5"
        )
    );
    assert_eq!(
        row(60).as_deref(),
        Some("1 file +3 -1 \u{b7} tests 12/12 passed \u{b7} $0.0040 \u{b7} 42.0s")
    );
    assert_eq!(
        row(40).as_deref(),
        Some("1 file +3 -1 \u{b7} tests 12/12 passed")
    );
    assert_eq!(row(20).as_deref(), Some("1 file +3 -1"));
    // With usage alone the row is tokens and time.
    let usage_only = turn::TurnOutcome {
        calls: Vec::new(),
        verification: turn::Verification::NotApplicable,
        ..outcome.clone()
    };
    assert_eq!(
        turn_summary(
            &usage_only,
            Some(std::time::Duration::from_millis(3_400)),
            None,
            None,
            40,
            true,
        )
        .as_deref(),
        Some("18.2k in (84% cached), 1.1k out, 3.4s")
    );
}

#[test]
fn a_turn_summary_counts_every_file_a_patch_changed() {
    let patch = turn::CallResult {
        call: turn::PreparedCall {
            id: "p".to_owned(),
            name: "apply_patch".to_owned(),
            arguments: serde_json::json!({
                "input": "*** Begin Patch\n*** Add File: a.rs\n+x\n*** Delete File: b.rs\n*** End Patch"
            })
            .to_string(),
        },
        output: ToolOutput::success("Updated 2 files:\nA a.rs (+1)\nD b.rs"),
        executed: true,
    };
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
        calls: vec![patch],
        repairs: Vec::new(),
        repaired_calls: 0,
    };
    let summary = turn_summary(&outcome, None, None, None, 120, true).expect("summary");
    assert_eq!(summary, "2 files +1 -0");
}

#[test]
fn a_turn_summary_shows_plan_progress() {
    let outcome = turn::TurnOutcome {
        error: None,
        judge: None,
        stop_reason: StopReason::Completed,
        text: String::new(),
        answer: String::new(),
        narration: Vec::new(),
        reasoning: String::new(),
        usage: rune_net::stream::Usage {
            output_tokens: Some(10),
            ..rune_net::stream::Usage::default()
        },
        last_request: rune_net::stream::Usage::default(),
        steps: 1,
        verification: turn::Verification::NotApplicable,
        checks: rune_agent::verify::CheckSummary::default(),
        calls: Vec::new(),
        repairs: Vec::new(),
        repaired_calls: 0,
    };
    assert_eq!(
        turn_summary(&outcome, None, None, Some((1, 3)), 120, true).expect("summary"),
        "10 out, plan 1/3"
    );
    assert_eq!(plan_progress(&History::new()), None);
}

#[test]
fn a_turn_summary_names_calls_changes_tokens_and_time() {
    let edit = turn::CallResult {
        call: turn::PreparedCall {
            id: "e".to_owned(),
            name: "edit_file".to_owned(),
            arguments: r#"{"path":"a.rs"}"#.to_owned(),
        },
        output: ToolOutput::success("Edited `a.rs` (1 replacement)"),
        executed: true,
    };
    let outcome = turn::TurnOutcome {
        error: None,
        judge: None,
        stop_reason: StopReason::Completed,
        text: String::new(),
        answer: String::new(),
        narration: Vec::new(),
        reasoning: String::new(),
        usage: rune_net::stream::Usage {
            input_tokens: Some(12_000),
            output_tokens: Some(640),
            cache_read_tokens: Some(9_000),
            ..rune_net::stream::Usage::default()
        },
        last_request: rune_net::stream::Usage::default(),
        steps: 2,
        verification: turn::Verification::NotApplicable,
        checks: rune_agent::verify::CheckSummary::default(),
        calls: vec![edit.clone(), edit],
        repairs: Vec::new(),
        repaired_calls: 0,
    };
    let summary = turn_summary(
        &outcome,
        Some(std::time::Duration::from_millis(9_400)),
        Some(1_523),
        None,
        120,
        true,
    )
    .expect("summary");
    assert_eq!(
        summary,
        "1 file, 12.0k in (75% cached), 640 out, $0.0015, 9.4s"
    );
}

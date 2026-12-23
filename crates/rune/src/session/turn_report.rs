//! What is said when a turn has ended: its summary, or why it failed and what can
//! be done about it.

use rune_agent::history::History;
use rune_agent::turn::{self, StopReason};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_term::footer::{self, ProviderRetry};
use rune_term::theme::Slot;
use rune_term::transcript::{self, Entry};

use super::saved::event_entries;
use super::screen::RowKind;
use super::text::{format_elapsed, plural, styled};
use super::{SessionHost, go_on};

impl SessionHost {
    /// The row under a turn's summary that says what its result rests on.
    pub(super) fn proof_row(&self, proof: &str, verdict: turn::Verification) -> String {
        const INDENT: usize = 2;
        let theme = self.theme();
        let slot = match verdict {
            turn::Verification::Failed => Slot::Error,
            turn::Verification::Partial | turn::Verification::Unverified => Slot::Warning,
            _ => Slot::Dim,
        };
        let text = transcript::sanitize(proof);
        let width = usize::from(self.width()).saturating_sub(INDENT);
        let (shown, _) = rune_term::width::truncate_to_width(&text, width);
        format!(
            "{}  {shown}{}",
            theme.sgr(slot, self.depth),
            rune_term::engine::Style::RESET
        )
    }

    /// Returns the line the activity line should show for a finished turn.
    #[must_use]
    pub fn activity_line(outcome: &turn::TurnOutcome) -> Option<String> {
        match outcome.stop_reason {
            StopReason::ObjectiveBudget => {
                Some(String::from("exhausted the objective token budget"))
            }
            StopReason::StepLimit => Some(String::from("reached the step limit")),
            StopReason::Cancelled => Some(String::from("interrupted")),
            _ => None,
        }
    }
}

/// One part of the turn summary row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SummarySegment {
    /// Dropped first when the row is too wide: the highest number goes first.
    priority: u8,
    pub(super) text: String,
    /// A colour of its own inside the dim row.
    pub(super) slot: Option<Slot>,
}

/// Bytes the model is taken to read as one token.
const BYTES_PER_TOKEN: usize = 4;

/// Saved tokens below this are not worth a segment.
const SAVED_SHOWN_FROM: usize = 5_000;

/// Summarizes a finished turn in one line: what changed, whether it was
/// tested and verified, what it cost and how long it took.
///
/// Omitted for a turn that used no tool and reported no usage, where the
/// answer is the whole story. The session paints `summary_segments` itself;
/// this is the same row without colour.
#[cfg(test)]
fn turn_summary(
    outcome: &turn::TurnOutcome,
    elapsed: Option<std::time::Duration>,
    cost: Option<u64>,
    plan: Option<(usize, usize)>,
    width: usize,
    ascii: bool,
) -> Option<String> {
    let segments = summary_segments(outcome, elapsed, cost, plan, width, ascii)?;
    Some(
        segments
            .into_iter()
            .map(|segment| segment.text)
            .collect::<Vec<_>>()
            .join(summary_separator(ascii)),
    )
}

pub(super) fn summary_separator(ascii: bool) -> &'static str {
    if ascii { ", " } else { " \u{b7} " }
}

/// Builds the summary's segments in display order, dropping the least
/// important ones until the row fits in `width` less its indent.
pub(super) fn summary_segments(
    outcome: &turn::TurnOutcome,
    elapsed: Option<std::time::Duration>,
    cost: Option<u64>,
    plan: Option<(usize, usize)>,
    width: usize,
    ascii: bool,
) -> Option<Vec<SummarySegment>> {
    let executed: Vec<&turn::CallResult> =
        outcome.calls.iter().filter(|call| call.executed).collect();
    let mut segments = Vec::new();
    macro_rules! push {
        ($priority:expr, $text:expr, $slot:expr $(,)?) => {
            segments.push(SummarySegment {
                priority: $priority,
                text: $text,
                slot: $slot,
            })
        };
    }
    let mut changed: Vec<String> = Vec::new();
    let (mut added, mut removed) = (0usize, 0usize);
    // A command that was stopped may have changed files before it was.
    for call in &outcome.calls {
        let paths = rune_agent::verify::changed_paths(call);
        if paths.is_empty() {
            continue;
        }
        for path in paths {
            if !changed.contains(&path) {
                changed.push(path);
            }
        }
        // What a command prints says nothing about the lines it changed.
        if call.output.changes.is_some() {
            continue;
        }
        let (plus, minus) = changed_line_counts(&call.output.text);
        added = added.saturating_add(plus);
        removed = removed.saturating_add(minus);
    }
    if !changed.is_empty() {
        let counts = if added == 0 && removed == 0 {
            String::new()
        } else {
            format!(" +{added} -{removed}")
        };
        push!(
            1,
            format!("{}{counts}", plural(changed.len(), "file")),
            None
        );
    }
    let runs: Vec<(usize, usize)> = executed
        .iter()
        .filter(|call| call.call.name == "shell")
        .filter_map(|call| test_counts(&call.output.text))
        .collect();
    if let Some((passed, failed)) = runs.last() {
        let more = if runs.len() > 1 {
            format!(" ({} runs)", runs.len())
        } else {
            String::new()
        };
        push!(
            2,
            format!(
                "tests {passed}/{} passed{more}",
                passed.saturating_add(*failed)
            ),
            None,
        );
    }
    if let Some(judge) = &outcome.judge {
        push!(4, format!("judge {}", judge.rounds), None);
    }
    if let Some(input) = outcome.usage.input_tokens {
        let cached = outcome
            .usage
            .cache_read_tokens
            .filter(|cached| *cached > 0 && input > 0)
            .map(|cached| {
                format!(
                    " ({}% cached)",
                    cached
                        .saturating_mul(100)
                        .checked_div(input)
                        .unwrap_or_default()
                )
            })
            .unwrap_or_default();
        push!(
            7,
            format!("{} in{cached}", footer::format_tokens(input)),
            None,
        );
    }
    if let Some(output) = outcome.usage.output_tokens {
        push!(8, format!("{} out", footer::format_tokens(output)), None);
    }
    let saved = outcome
        .calls
        .iter()
        .filter_map(|call| {
            let full = call.output.full_text.as_ref()?;
            Some(full.len().saturating_sub(call.output.text.len()))
        })
        .fold(0usize, usize::saturating_add)
        / BYTES_PER_TOKEN;
    if saved >= SAVED_SHOWN_FROM {
        push!(
            9,
            format!(
                "saved {}",
                footer::format_tokens(u64::try_from(saved).unwrap_or(u64::MAX))
            ),
            None,
        );
    }
    if executed.is_empty() && segments.is_empty() && plan.is_none() {
        return None;
    }
    if let Some(cost) = cost {
        push!(6, format!("${}", rune_net::models_dev::dollars(cost)), None);
    }
    if let Some(elapsed) = elapsed {
        push!(5, format_elapsed(elapsed), None);
    }
    if let Some((done, total)) = plan {
        push!(10, format!("plan {done}/{total}"), None);
    }
    // Display order differs from priority: cost, time and plan close the row.
    let rank = |priority: u8| match priority {
        5 => 11,
        6 => 10,
        10 => 12,
        other => other,
    };
    segments.sort_by_key(|segment| rank(segment.priority));
    let room = width.saturating_sub(2);
    let separator = rune_term::width::str_width(summary_separator(ascii));
    let fits = |segments: &[SummarySegment]| {
        let text: usize = segments
            .iter()
            .map(|segment| rune_term::width::str_width(&segment.text))
            .fold(0, usize::saturating_add);
        text.saturating_add(separator.saturating_mul(segments.len().saturating_sub(1))) <= room
    };
    while !fits(&segments) {
        let Some(at) = segments
            .iter()
            .enumerate()
            .max_by_key(|(_, segment)| segment.priority)
            .map(|(at, _)| at)
        else {
            break;
        };
        segments.remove(at);
    }
    (!segments.is_empty()).then_some(segments)
}

/// Lines added and removed by one change, read from the `(+A -R, ...)` or
/// `(new file, N lines, ...)` detail at the end of each result line.
fn changed_line_counts(text: &str) -> (usize, usize) {
    let (mut added, mut removed) = (0usize, 0usize);
    for line in text.lines() {
        let Some(detail) = line
            .trim_end()
            .strip_suffix(')')
            .and_then(|line| line.rsplit_once('('))
            .map(|(_, detail)| detail)
        else {
            continue;
        };
        let mut parts = detail.split(", ").peekable();
        while let Some(part) = parts.next() {
            if part == "new file" {
                let count = parts
                    .peek()
                    .and_then(|next| next.split_whitespace().next())
                    .and_then(|count| count.parse::<usize>().ok());
                added = added.saturating_add(count.unwrap_or_default());
                continue;
            }
            let Some(rest) = part.strip_prefix('+') else {
                continue;
            };
            let mut numbers = rest.split_whitespace();
            let plus = numbers.next().and_then(|count| count.parse::<usize>().ok());
            let minus = numbers
                .next()
                .and_then(|count| count.strip_prefix('-'))
                .and_then(|count| count.parse::<usize>().ok());
            if let Some(plus) = plus {
                added = added.saturating_add(plus);
                removed = removed.saturating_add(minus.unwrap_or_default());
            }
        }
    }
    (added, removed)
}

/// Passed and failed counts from a shell result's `[tests: ...]` header.
fn test_counts(text: &str) -> Option<(usize, usize)> {
    let counts = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("[tests: ")?.strip_suffix(']'))?;
    let (mut passed, mut failed) = (0usize, 0usize);
    for part in counts.split(", ") {
        let mut words = part.split_whitespace();
        let count = words.next().and_then(|count| count.parse::<usize>().ok());
        match (count, words.next()) {
            (Some(count), Some("passed")) => passed = passed.saturating_add(count),
            (Some(count), Some("failed")) => failed = failed.saturating_add(count),
            _ => {}
        }
    }
    Some((passed, failed))
}

/// Renders what a turn produced, as the lines to print.
///
/// Returns the lines rather than writing them, because the renderer is the only
/// component that writes to the terminal. A line printed beside it would move
/// the rows the live region is drawn at, and in raw mode a bare newline moves
/// down without returning to the first column.
pub(super) fn report_turn(
    outcome: &turn::TurnOutcome,
    host: &SessionHost,
    reasoning: &str,
) -> Result<Vec<String>> {
    // Earlier steps and their calls were written to scrollback as they
    // finished, so what remains is the last step: its reasoning, shown in its
    // own lane above the answer, and the answer itself.
    host.flush_held();
    // An answer that began to reach scrollback while it streamed ends with
    // only the rows not printed yet.
    let answer = host.take_answer_rows();
    let mut entries = event_entries(host);
    if !reasoning.trim().is_empty() {
        entries.push(Entry::reasoning(reasoning.to_owned()));
    }

    if answer.is_none() && !outcome.text.is_empty() {
        entries.push(Entry::assistant(outcome.text.clone()));
    }

    let mut notices = Vec::new();
    match outcome.stop_reason {
        StopReason::ObjectiveBudget => {
            notices.push(Entry::notice("exhausted the objective token budget"));
        }
        StopReason::StepLimit => notices.push(Entry::notice("reached the model step limit")),
        StopReason::Cancelled => notices.push(Entry::notice("interrupted")),
        _ => {}
    }

    let mut rows = host.entry_rows(&entries);
    if let Some(answer) = answer {
        rows.extend(host.spaced(RowKind::Assistant, &answer));
    }
    rows.extend(host.entry_rows(&notices));
    Ok(rows)
}

/// Renders a turn that ended in an error rather than an outcome.
///
/// What streamed before the failure is kept, because the reader watched it
/// arrive and a transcript that dropped it would disagree with the screen.
/// Interrupted answers are also saved and retained in the conversation.
pub(super) fn report_failed_turn(
    err: &RuneError,
    host: &SessionHost,
    diagnostic: Option<&str>,
    provider: &str,
) -> Vec<String> {
    host.flush_held();
    let answer = host.take_answer_rows();
    let entries = event_entries(host);
    let mut after = Vec::new();
    let partial = host.partial_answer();
    if answer.is_none() && !partial.trim().is_empty() {
        after.push(Entry::assistant(partial));
    }
    if let Some(diagnostic) = diagnostic {
        after.push(Entry::notice(diagnostic));
    }
    let recovery_text = if err.code() == ErrorCode::Cancelled {
        after.push(Entry::notice("interrupted"));
        None
    } else {
        after.push(Entry::error(
            err.message().to_owned(),
            err.hint().map(str::to_owned),
        ));
        let recovery = go_on::recovery_here(host, err, provider);
        // A line-mode session has no empty prompt for Enter to retry from.
        if host.accessible && recovery == Recovery::Retry {
            Some("/retry sends the message again".to_owned())
        } else {
            recovery_row(&recovery, &host.model_name())
        }
    };
    if host.accessible
        && let Some(text) = &recovery_text
    {
        after.push(Entry::notice(text.clone()));
    }
    let mut rows = host.entry_rows(&entries);
    if let Some(answer) = answer {
        rows.extend(host.spaced(RowKind::Assistant, &answer));
    }
    rows.extend(host.entry_rows(&after));
    if !host.accessible
        && let Some(text) = recovery_text
    {
        rows.push(styled(&host.theme().sgr(Slot::Dim, host.depth), &text));
    }
    rows
}

/// The message Enter on `draft` sends again: only an empty draft, and only
/// after a failure that retrying may fix.
pub(super) fn retry_on_enter(draft: &str, last: Option<&(String, Recovery)>) -> Option<String> {
    match last {
        Some((text, Recovery::Retry)) if draft.trim().is_empty() => Some(text.clone()),
        _ => None,
    }
}

/// What helps after a failed turn.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) enum Recovery {
    /// Sending the message again may work.
    Retry,
    /// The credential was refused; `/connect` replaces it.
    Connect(String),
    /// The credential was accepted and what it asked for was not allowed.
    Account(String),
    /// The endpoint does not serve the model.
    Model,
    /// The conversation is too long for the model.
    Compact,
    /// The provider declined; another model may not.
    Refused,
    /// A limit of the account is reached; another provider may go on.
    Limit {
        provider: String,
        others: Vec<String>,
    },
    /// Nothing in particular.
    None,
}

/// Chooses the recovery a failure offers from its error code.
pub(super) fn recovery(err: &RuneError, provider: &str) -> Recovery {
    if rune_net::error::is_refusal(err) {
        return Recovery::Refused;
    }
    match err.code() {
        ErrorCode::AuthenticationRequired
            if err.detail().observed.as_deref() == Some("http 403") =>
        {
            Recovery::Account(provider.to_owned())
        }
        ErrorCode::AuthenticationRequired => Recovery::Connect(provider.to_owned()),
        ErrorCode::NotFound if err.message().starts_with("the endpoint returned HTTP ") => {
            Recovery::Model
        }
        ErrorCode::TooLarge => Recovery::Compact,
        ErrorCode::RateLimited
        | ErrorCode::LimitExceeded
        | ErrorCode::TransportFailure
        | ErrorCode::Timeout
        | ErrorCode::IncompleteStream
        | ErrorCode::RequestRejected => Recovery::Retry,
        _ => Recovery::None,
    }
}

/// The row under a failure that names its recovery.
fn recovery_row(recovery: &Recovery, model: &str) -> Option<String> {
    match recovery {
        Recovery::Retry => Some("enter retries   esc dismisses".to_owned()),
        Recovery::Connect(provider) if crate::chatgpt::signs_in(provider) => {
            Some("/connect chatgpt signs in again; enter sends the message again".to_owned())
        }
        Recovery::Account(provider) if crate::chatgpt::signs_in(provider) => {
            Some("/model picks a model of another provider; /connect adds one".to_owned())
        }
        Recovery::Connect(provider) => Some(format!(
            "{provider} refused the credential; /connect stores a new key"
        )),
        Recovery::Account(provider) => Some(format!(
            "{provider} did not allow this; /connect uses another key"
        )),
        Recovery::Model => Some(format!(
            "the endpoint does not serve {model}; /model picks another"
        )),
        Recovery::Compact => Some(
            "the conversation is too long for this model; /compact summarises it, /new starts fresh"
                .to_owned(),
        ),
        Recovery::Refused => {
            Some("/model picks another model; enter sends it the same message".to_owned())
        }
        Recovery::Limit { provider, others } => Some(go_on::limit_row(provider, others)),
        Recovery::None => None,
    }
}

/// The activity row while a provider retry waits: a countdown in whole
/// seconds, or how long the endpoint has been unreachable.
pub(super) fn retry_row(retry: &ProviderRetry, now: std::time::SystemTime) -> String {
    let seconds = retry
        .retry_at
        .and_then(|at| at.duration_since(now).ok())
        .map_or(0, |left| left.as_millis().div_ceil(1000));
    let (attempt, max) = (retry.attempt, retry.max_attempts);
    match retry.kind {
        "rate_limited" | "quota_exceeded" => {
            format!("rate limited, retrying in {seconds}s (attempt {attempt} of {max})")
        }
        "unreachable" => format!(
            "offline, retrying ({})",
            format_elapsed(
                retry
                    .unreachable_since
                    .map_or_else(Default::default, |since| since.elapsed())
            )
        ),
        _ => format!("provider error, retrying in {seconds}s (attempt {attempt} of {max})"),
    }
}

/// Keeps only the answer bytes the turn has not already added to history.
///
/// An interruption can follow completed model steps or a tool call, whose
/// assistant text is already in history. The live answer may include that
/// prefix, so appending it all would repeat those steps on the next request.
pub(super) fn retain_partial_answer(history: &mut History, start: usize, partial: &str) {
    let recorded: String = history.turns()[start..]
        .iter()
        .filter(|turn| turn.role == rune_net::message::Role::Assistant)
        .map(|turn| transcript::sanitize(&turn.text()))
        .collect();
    let unrecorded = partial.strip_prefix(&recorded).unwrap_or(partial);
    if !unrecorded.trim().is_empty() {
        history.push_assistant(vec![rune_net::message::ContentPart::Text {
            text: unrecorded.to_owned(),
        }]);
    }
}

#[cfg(test)]
mod tests {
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
            Some("enter retries   esc dismisses")
        );
        assert_eq!(
            recovery_row(&Recovery::Connect("openai".to_owned()), "m").as_deref(),
            Some("openai refused the credential; /connect stores a new key")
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
        let now = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1000);
        let mut retry = ProviderRetry {
            attempt: 2,
            max_attempts: 3,
            delay: Some(std::time::Duration::from_secs(3)),
            retry_at: Some(now + std::time::Duration::from_millis(2500)),
            kind: "rate_limited",
            unreachable_since: None,
        };
        assert_eq!(
            retry_row(&retry, now),
            "rate limited, retrying in 3s (attempt 2 of 3)"
        );
        assert_eq!(
            retry_row(&retry, now + std::time::Duration::from_millis(1600)),
            "rate limited, retrying in 1s (attempt 2 of 3)"
        );
        assert_eq!(
            retry_row(&retry, now + std::time::Duration::from_secs(9)),
            "rate limited, retrying in 0s (attempt 2 of 3)"
        );
        retry.kind = "unavailable";
        assert_eq!(
            retry_row(&retry, now),
            "provider error, retrying in 3s (attempt 2 of 3)"
        );
        retry.kind = "unreachable";
        retry.unreachable_since = Some(std::time::Instant::now());
        assert!(
            retry_row(&retry, now).starts_with("offline, retrying ("),
            "{}",
            retry_row(&retry, now)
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

    fn summary_call(
        name: &str,
        arguments: &serde_json::Value,
        output: ToolOutput,
    ) -> turn::CallResult {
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
                "1 file +3 -1 \u{b7} tests 12/12 passed \u{b7} 18.2k in (84% cached) \u{b7} 1.1k out \u{b7} $0.004000 \u{b7} 42.0s \u{b7} plan 3/5"
            )
        );
        assert_eq!(
            row(60).as_deref(),
            Some("1 file +3 -1 \u{b7} tests 12/12 passed \u{b7} $0.004000 \u{b7} 42.0s")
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
            "1 file, 12.0k in (75% cached), 640 out, $0.001523, 9.4s"
        );
    }
}

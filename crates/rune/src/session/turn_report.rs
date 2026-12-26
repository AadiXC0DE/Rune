//! What is said when a turn has ended: its summary, or why it failed and what can
//! be done about it.

use rune_agent::history::History;
use rune_agent::turn::{self, StopReason};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_term::footer::{self, ProviderRetry};
use rune_term::theme::Slot;
use rune_term::transcript::{self, Entry};

use super::screen::RowKind;
use super::text::{format_elapsed, plural, styled};
use super::{SessionHost, go_on, lock_value};
use crate::when;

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
        push!(6, rune_net::cost::short_dollars(cost), None);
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
    rune_core::sort::by_key(&mut segments, |segment| rank(segment.priority));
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

/// Said where an answer without any text would otherwise show nothing.
pub(crate) const NO_ANSWER: &str = "the model answered nothing";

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
    let mut entries = Vec::new();
    if !reasoning.trim().is_empty() {
        entries.push(Entry::reasoning(reasoning.to_owned()));
    }

    if answer.is_none() && !outcome.text.is_empty() {
        entries.push(Entry::assistant(outcome.text.clone()));
    }

    let mut notices = Vec::new();
    if answer.is_none()
        && outcome.text.trim().is_empty()
        && matches!(
            outcome.stop_reason,
            StopReason::Completed | StopReason::OutputLimit
        )
    {
        notices.push(Entry::notice(format!(
            "{NO_ANSWER}; send the message again, or /model picks another model"
        )));
    }
    match outcome.stop_reason {
        StopReason::ObjectiveBudget => {
            notices.push(Entry::notice("exhausted the objective token budget"));
        }
        StopReason::StepLimit => notices.push(Entry::notice("reached the model step limit")),
        StopReason::Cancelled => notices.push(Entry::notice("interrupted")),
        // Held to its goal like a run of `rune ask`: only when it ended by itself.
        StopReason::Completed if turn::Host::goal_judge(host).is_some() => {
            let missed = crate::proof::goal_missed(outcome.judge.as_ref());
            notices.extend(missed.map(|words| {
                Entry::warning(words.split_whitespace().collect::<Vec<_>>().join(" "))
            }));
        }
        _ => {}
    }

    let mut rows = host.stopped_rows();
    rows.extend(host.entry_rows(&entries));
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
        let mut recovery = go_on::recovery_here(host, err, provider);
        let too_long = recovery == Recovery::Compact || turn::was_left_out(err);
        if too_long && only_rune_is_too_long(host) {
            recovery = Recovery::Window;
        }
        // The row below says it, and says how here.
        let hint = err.hint().filter(|hint| *hint != turn::OVERFLOW_HINT);
        // What it means comes first, and the vendor's words behind it.
        let said = match &recovery {
            Recovery::Connect(provider) if !crate::chatgpt::signs_in(provider) => {
                let key = host.key_in_use();
                crate::connect_flow::refused_words(provider, Some(&key), err)
            }
            _ => err.message().to_owned(),
        };
        after.push(Entry::error(
            said,
            hint.and_then(rune_net::error::hint_in_session),
        ));
        // A line-mode session has no empty prompt for Enter to retry from.
        match &recovery {
            Recovery::Retry if host.accessible => Some("/retry sends the message again".to_owned()),
            Recovery::Connect(provider) if host.accessible => {
                Some(format!("/connect {provider} takes another one"))
            }
            recovery => recovery_row(recovery, &host.model_name()),
        }
    };
    if host.accessible
        && let Some(text) = &recovery_text
    {
        after.push(Entry::notice(text.clone()));
    }
    let mut rows = host.stopped_rows();
    if let Some(answer) = answer {
        rows.extend(host.spaced(RowKind::Assistant, &answer));
    }
    rows.extend(host.entry_rows(&after));
    if !host.accessible
        && let Some(text) = recovery_text
    {
        let width = usize::from(host.width()).max(1);
        let row = styled(&host.theme().sgr(Slot::Dim, host.depth), &text);
        rows.extend(rune_term::width::wrap(&row, width));
    }
    rows
}

/// Whether what did not fit the model is Rune's own instructions and tools: nothing was
/// answered yet, and what was asked is short.
fn only_rune_is_too_long(host: &SessionHost) -> bool {
    /// Bytes of a message that would fit any window Rune fits as well.
    const SHORT: usize = 4_000;
    let transcript = lock_value(&host.transcript);
    let answered = transcript
        .iter()
        .any(|entry| entry.speaker == transcript::Speaker::Assistant);
    let asked: usize = transcript
        .iter()
        .filter(|entry| entry.speaker == transcript::Speaker::User)
        .map(|entry| entry.text.len())
        .sum();
    !answered && asked < SHORT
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
    /// The credential was refused; Enter asks for another.
    Connect(String),
    /// The credential was accepted and what it asked for was not allowed.
    Account(String),
    /// The endpoint does not serve the model.
    Model,
    /// The conversation is too long for the model.
    Compact,
    /// The model has no room for Rune, whatever is asked.
    Window,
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
        // What was left is short enough: it is the message that has to be another.
        ErrorCode::TooLarge if turn::was_left_out(err) => Recovery::None,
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
        Recovery::Retry => Some("enter retries".to_owned()),
        Recovery::Connect(provider) if crate::chatgpt::signs_in(provider) => {
            Some("enter signs in again and sends the message".to_owned())
        }
        Recovery::Account(provider) if crate::chatgpt::signs_in(provider) => {
            Some("/model picks a model of another provider; /connect adds one".to_owned())
        }
        Recovery::Connect(_) => Some("enter gives another one and sends the message".to_owned()),
        Recovery::Account(provider) => Some(format!(
            "{provider} did not allow this; /connect adds another provider"
        )),
        Recovery::Model => Some(format!(
            "the endpoint does not serve {model}; /model picks another"
        )),
        Recovery::Compact => Some(
            "the conversation is too long for this model; /compact summarises it, /new starts fresh"
                .to_owned(),
        ),
        Recovery::Window => Some(format!(
            "the window of {model} is too small for Rune's own instructions and tools; give the server a larger one, or choose another with /model"
        )),
        Recovery::Refused => {
            Some("/model picks another model; enter sends it the same message".to_owned())
        }
        Recovery::Limit { provider, others } => Some(go_on::limit_row(provider, others)),
        Recovery::None => None,
    }
}

/// The activity row while a provider retry waits: a countdown in whole
/// seconds, with who it is waited for.
pub(super) fn retry_row(
    retry: &ProviderRetry,
    provider: &str,
    base_url: &str,
    now: std::time::SystemTime,
) -> String {
    let seconds = retry
        .retry_at
        .and_then(|at| at.duration_since(now).ok())
        .map_or(0, |left| left.as_millis().div_ceil(1000));
    let (attempt, max) = (retry.attempt, retry.max_attempts);
    match retry.kind {
        footer::LIMIT => {
            let until = retry.retry_at.unwrap_or(now);
            format!(
                "limit reached, going on at {} (in {})",
                when::clock(until),
                when::left_until(until)
            )
        }
        "rate_limited" | "quota_exceeded" => {
            format!("rate limited, retrying in {seconds}s (attempt {attempt} of {max})")
        }
        "unreachable" => format!(
            "cannot reach {}, trying again in {seconds}s; esc stops",
            rune_net::transport::first_stop(base_url)
        ),
        kind => {
            let name = crate::connect_flow::spoken(provider);
            let why = match kind {
                "unavailable" => format!("{name} is not available"),
                "timeout" => format!("{name} did not answer in time"),
                "network" => format!(
                    "the connection to {} broke",
                    rune_net::transport::authority(base_url)
                ),
                "incomplete_stream" => format!("the answer of {name} broke off"),
                _ => format!("{name} had an error"),
            };
            format!("{why}, retrying in {seconds}s (attempt {attempt} of {max})")
        }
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
mod tests;

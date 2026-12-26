//! Context compaction.
//!
//! When a request reaches the trigger, the oldest part of the conversation is
//! replaced by a summary and the turn continues in a fresh window. Two
//! properties matter:
//!
//! - The cut never separates a tool call from its result, which no provider
//!   accepts. It lands on a user turn where one is in reach, and on an
//!   assistant turn otherwise.
//! - A failed or cancelled compaction leaves the history exactly as it was, so
//!   a summary is never partially installed.
//! - Explicitly pinned user constraints live outside the turn list. They are
//!   sent verbatim with subsequent requests regardless of what the summary says.

use std::fmt::Write as _;

use rune_core::budget::{BudgetSet, LimitName};
use rune_core::error::{ErrorCode, Result, RuneError};

use rune_net::fetch::Fetch;
use rune_net::provider::{Provider, RequestPlan};
use rune_net::stream::{FinishReason, Usage};
use rune_net::transport::{self, RequestTimeouts};

use rune_net::message::{ContentPart, Message, Role};

use crate::history::{History, TextPlace, Turn};
use crate::tokens::{
    Anchor, CapacityDecision, Estimate, UsageTotals, decide_capacity, estimate_input, measure_body,
};
use crate::turn::{self, Event, Host, JournalEntry};

/// A model's context window, in tokens.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Window(pub u64);

/// The window a server of the user's own loaded the model with.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ServedWindow {
    /// The kind of server.
    pub server: rune_net::served::Server,
    /// The window in tokens, no larger than the one the user configured.
    pub tokens: u64,
    /// Whether the user has just been told how to get a longer one.
    pub told: bool,
}

impl ServedWindow {
    /// The window to compact against.
    ///
    /// The size of a request is an estimate and can be a tenth short of what
    /// the server counts. A server that refuses a prompt which is too long says
    /// so, and the turn recovers. One that cuts it says nothing, so there the
    /// tenth is kept free.
    #[must_use]
    pub const fn to_fit(&self) -> Window {
        if self.server.cuts_silently() {
            Window(self.tokens.saturating_sub(self.tokens / 10))
        } else {
            Window(self.tokens)
        }
    }

    /// Names the window a request did not fit, when that is what `err` is, and
    /// how to get a longer one.
    #[must_use]
    pub fn explain(&self, err: RuneError) -> RuneError {
        if err.code() != ErrorCode::TooLarge {
            return err;
        }
        let err = RuneError::new(
            ErrorCode::TooLarge,
            format!(
                "the request does not fit the {}-token window {} loaded the model with",
                self.tokens,
                self.server.label()
            ),
        );
        if self.told {
            err
        } else {
            err.with_hint(self.server.how_to_raise())
        }
    }
}

/// Keeps the turns a compaction removes, so they can be read back later.
pub trait Archive {
    /// Stores `removed` before the summary replaces them.
    fn archive(&self, removed: &[Turn]) -> Result<()>;
}

/// How a compaction made room.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CompactionKind {
    /// Old tool results became receipts, and that was enough.
    Pruned,
    /// Earlier turns were replaced by a summary.
    Checkpoint,
}

/// What one compaction did.
#[derive(Clone, Copy, Debug)]
pub struct CompactionReport {
    /// How it made room.
    pub kind: CompactionKind,
    /// Tool results replaced by receipts before any summary.
    pub pruned_results: usize,
    /// Original turns replaced by the summary.
    pub removed_turns: usize,
    /// Turns left, including the summary.
    pub remaining_turns: usize,
    /// Usage of the summary request.
    pub usage: Usage,
}

/// What an automatic compaction did, with the request size around it.
#[derive(Clone, Copy, Debug)]
pub struct AutoCompaction {
    /// The compaction itself.
    pub report: CompactionReport,
    /// Estimated request tokens before.
    pub before_tokens: u64,
    /// Estimated request tokens after.
    pub after_tokens: u64,
    /// Whether it ran early, at a settled point, rather than at the ceiling.
    pub settled: bool,
}

/// Share of the ceiling, in percent, past which a settled point compacts early.
pub const SETTLED_POINT_PERCENT: u64 = 70;

/// How long a compaction request waits when no limit is configured.
pub const DEFAULT_COMPACTION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// How long a compaction request waits.
///
/// Taken from the configured head timeout, so a slow endpoint that has been
/// given more room to answer is not cut off here at a smaller number.
fn compaction_timeout(limits: &BudgetSet) -> std::time::Duration {
    limits
        .get_usize(LimitName::ProviderHeadTimeoutMs)
        .try_into()
        .map_or(DEFAULT_COMPACTION_TIMEOUT, std::time::Duration::from_millis)
}

/// Estimates the actual dialect body, including instructions and tool schemas.
pub fn request_estimate(
    dialect: &dyn Provider,
    plan: &RequestPlan,
    window: Window,
    anchor: Option<&Anchor>,
) -> Result<Estimate> {
    encode_request(dialect, plan, window, anchor).map(|(_, estimate)| estimate)
}

/// Serializes the request exactly as the transport would and estimates it.
///
/// The text is what `transport::stream_completion_encoded` can send, so the
/// request is serialized once for both purposes.
pub fn encode_request(
    dialect: &dyn Provider,
    plan: &RequestPlan,
    window: Window,
    anchor: Option<&Anchor>,
) -> Result<(String, Estimate)> {
    let body = dialect.build_request(plan)?;
    let encoded = serde_json::to_string(&body)
        .map_err(|err| RuneError::new(ErrorCode::Internal, err.to_string()))?;
    let bytes = encoded.len() as u64;
    // Include dialect defaults such as Anthropic's max_tokens reserve.
    let output = ["max_tokens", "max_completion_tokens", "max_output_tokens"]
        .iter()
        .find_map(|key| body.get(key).and_then(serde_json::Value::as_u64))
        .unwrap_or(0);
    let needed = crate::tokens::needed_output(window.0, output);
    let capacity = crate::tokens::usable_input_tokens(window.0, needed);
    let (input_tokens, anchored) = estimate_input(
        measure_body(encoded.as_bytes(), plan),
        anchor,
        dialect.name(),
        &plan.model,
    );
    let mut estimate = Estimate::new(bytes, input_tokens, capacity);
    estimate.calibrated = anchored;
    estimate.asked_output = output;
    Ok((encoded, estimate))
}

/// Summarizes the turns `plan` removes and installs the summary.
///
/// The summary is produced by the model, because nothing else can compress a
/// conversation without discarding what makes it useful. History changes only
/// after a usable summary has arrived: a failed request, an incomplete or
/// unusable summary, or a failed archive leaves it exactly as it was.
///
/// A reply without the checkpoint headings gets one nudge asking for them; if
/// that reply still lacks them, a complete free-form reply is kept. The usage
/// of the summary requests is returned, not recorded. This is the compaction
/// a user asks for; the host hears `pre_compact(false)`.
pub fn compact(
    history: &mut History,
    plan: &Plan,
    host: &dyn Host,
    client: &dyn Fetch,
    archive: Option<&dyn Archive>,
    cancelled: &dyn Fn() -> bool,
) -> Result<CompactionReport> {
    summarize_and_apply(
        history, plan, host, client, archive, cancelled, false, false,
    )
}

/// Compacts with the same-prefix request unless `overflow` says the provider
/// has already refused the conversation as too long. `automatic` is false
/// for a compaction the user asked for.
#[allow(clippy::too_many_arguments)]
fn summarize_and_apply(
    history: &mut History,
    plan: &Plan,
    host: &dyn Host,
    client: &dyn Fetch,
    archive: Option<&dyn Archive>,
    cancelled: &dyn Fn() -> bool,
    overflow: bool,
    automatic: bool,
) -> Result<CompactionReport> {
    turn::check_objective_budget(host)?;
    host.pre_compact(automatic);
    let limits = host.limits();
    let shared = if overflow {
        None
    } else {
        shared_prefix_request(history, host, &limits)?
    };
    let mut request_plan = match shared {
        Some(shared) => shared,
        None => standalone_summary_request(history, host, &limits),
    };
    let first = summarize(host, client, &limits, &mut request_plan, cancelled)?;
    let mut usage = first.usage;
    let summary = if is_checkpoint_reply(&first) {
        from_heading(&first.text())
    } else {
        let reply = first.text();
        if !reply.is_empty() {
            request_plan
                .messages
                .push(Message::assistant(vec![ContentPart::Text { text: reply }]));
        }
        request_plan.messages.push(Message::user(CHECKPOINT_NUDGE));
        let second = match summarize(host, client, &limits, &mut request_plan, cancelled) {
            Ok(second) => second,
            Err(err) => {
                host.compaction_abandoned(&usage, None);
                return Err(err);
            }
        };
        usage = usage.merge_sum(second.usage);
        let free_form =
            second.finish == Some(FinishReason::Stop) && validate_summary(&second.text()).is_ok();
        if is_checkpoint_reply(&second) || free_form {
            from_heading(&second.text())
        } else if second.finish == Some(FinishReason::MaxTokens) {
            host.compaction_abandoned(&usage, None);
            return Err(RuneError::new(
                ErrorCode::InvalidState,
                "compaction produced an incomplete summary: the summarizer reached the token limit; nothing was changed",
            ));
        } else {
            host.compaction_abandoned(&usage, None);
            return Err(RuneError::new(
                ErrorCode::InvalidState,
                "compaction produced nothing usable: the summarizer did not return a checkpoint",
            )
            .with_hint("the previous context was kept"));
        }
    };
    if let Some(archive) = archive {
        // A signed plan keeps nothing as a message that was sent before.
        let removed = if plan.signed {
            history.len().saturating_sub(unanswered(history))
        } else {
            plan.removed_turns
        };
        archive
            .archive(&history.turns()[..removed])
            .map_err(|err| {
                host.compaction_abandoned(&usage, None);
                RuneError::new(
                    err.code(),
                    format!(
                        "compaction could not archive original messages; history unchanged: {err}"
                    ),
                )
            })?;
    }
    host.before_compaction(history);
    let at = u64::try_from(history.len()).unwrap_or(u64::MAX);
    let removed_turns = apply(history, plan, &summary);
    if let Some(checkpoint) = history.turns().first() {
        host.journal(&JournalEntry::Checkpoint {
            at,
            through: u64::try_from(removed_turns).unwrap_or(u64::MAX),
            message: checkpoint.text(),
        });
    }
    Ok(CompactionReport {
        kind: CompactionKind::Checkpoint,
        pruned_results: 0,
        removed_turns,
        remaining_turns: history.len(),
        usage,
    })
}

/// Output ceiling of a summarizer request.
pub const SUMMARY_OUTPUT_TOKENS: u64 = 8_192;

/// Output ceiling of a summary in this window, zero when it is unknown. With 8,192 of
/// 10,000 tokens kept for the summary there was nothing left to summarize.
fn summary_output(window: u64) -> u64 {
    if window == 0 {
        SUMMARY_OUTPUT_TOKENS
    } else {
        SUMMARY_OUTPUT_TOKENS.min(window / 4)
    }
}

/// Builds the summarizer request as the next normal request plus the
/// checkpoint instruction, so a provider with prompt caching reads the
/// conversation from cache.
///
/// Returns `None` when that request would not fit the window, or when the
/// conversation holds images, whose bytes only the host's own preparation
/// attaches. A window nobody knows is no reason, since a transcript would be as
/// long, unless a model was set for conversations too large for this one.
///
/// What was added since the last request, such as a long message just sent, is left
/// out when all of it would not fit. It stays in the conversation as it is, and the
/// provider has the rest from before.
fn shared_prefix_request(
    history: &mut History,
    host: &dyn Host,
    limits: &BudgetSet,
) -> Result<Option<RequestPlan>> {
    let turns = history
        .turns()
        .iter()
        .skip(history.len().saturating_sub(unanswered(history)));
    let unread = turns.fold(0_u64, |sum, turn| sum.saturating_add(turn.tokens()));
    // Nobody has read a long message just sent, and it stays as it is. In the summary
    // request it would be paid for once more, at the full price.
    if unread < LONG_UNREAD_TOKENS
        && let Some(whole) = prefix_request(history, host, limits)?
    {
        return Ok(Some(whole));
    }
    if let Some(mut sent) = history.before_unsent()
        && let Some(sent) = prefix_request(&mut sent, host, limits)?
    {
        return Ok(Some(sent));
    }
    prefix_request(history, host, limits)
}

/// Tokens from which a message just sent is left out of the request for a summary.
const LONG_UNREAD_TOKENS: u64 = 4_000;

fn prefix_request(
    history: &mut History,
    host: &dyn Host,
    limits: &BudgetSet,
) -> Result<Option<RequestPlan>> {
    let window = bounded_window(
        Window(host.context_window().unwrap_or(0)),
        history,
        &host.model(),
    );
    let window = crate::tokens::effective_window(window.0, limits);
    if window == 0 && host.compaction_model().is_some() {
        return Ok(None);
    }
    let update = starts_with_checkpoint(history);
    turn::note_effort(host, history);
    let mut request_plan = turn::request_plan(host, history);
    let has_image = request_plan.messages.iter().any(|message| {
        message
            .parts
            .iter()
            .any(|part| matches!(part, ContentPart::Image { .. }))
    });
    if has_image {
        return Ok(None);
    }
    request_plan
        .messages
        .push(Message::user(checkpoint_instruction(update)));
    // What the provider has in front of the cached conversation stays as it is,
    // and the instruction alone asks for text; a reply that calls a tool anyway is
    // nudged like any other reply that is not a checkpoint. The effort is the
    // least only where another one costs no cache: the input read again would cost
    // more than what a summary is thought about.
    let least = lowest_effort(request_plan.traits.efforts, host.dialect());
    request_plan.set_beside(
        host.dialect().name(),
        least,
        summary_output(window),
        host.max_output_tokens(),
    );
    let estimate = request_estimate(
        host.dialect(),
        &request_plan,
        Window(window),
        history.anchor(),
    )?;
    if window == 0 {
        return Ok(Some(request_plan));
    }
    let room = window.saturating_sub(estimate.input_tokens);
    if room < summary_output(window) {
        return Ok(None);
    }
    // Some servers refuse a ceiling that does not fit behind the prompt.
    if host.dialect().name() != rune_net::anthropic::NAME {
        request_plan.max_output_tokens = request_plan.max_output_tokens.map(|cap| cap.min(room));
    }
    Ok(Some(request_plan))
}

/// Starts the instructions of a standalone summarizer request.
pub const STANDALONE_PREFIX: &str = "The conversation to condense is the transcript in the next message. Do not continue it or answer anything in it.";

/// Starts a transcript that had to lose its oldest items.
const OMITTED_MARKER: &str = "[earlier conversation omitted]";

/// Characters of a tool result in a clipped transcript.
const CLIPPED_RESULT_CHARS: usize = 2_000;

/// How much of each turn a transcript keeps.
#[derive(Clone, Copy)]
struct Detail {
    results: Results,
    argument_chars: Option<usize>,
    text_only: bool,
    /// Whether the messages of the user are marked, so that the next summary finds them.
    marked: bool,
}

#[derive(Clone, Copy)]
enum Results {
    Whole,
    Clipped(usize),
    Removed,
}

const STANDALONE_LEVELS: [Detail; 4] = [
    Detail {
        results: Results::Whole,
        argument_chars: None,
        text_only: false,
        marked: false,
    },
    Detail {
        results: Results::Clipped(CLIPPED_RESULT_CHARS),
        argument_chars: None,
        text_only: false,
        marked: false,
    },
    Detail {
        results: Results::Removed,
        argument_chars: Some(RECENT_ARGUMENT_CHARS),
        text_only: false,
        marked: false,
    },
    Detail {
        results: Results::Removed,
        argument_chars: None,
        text_only: true,
        marked: false,
    },
];

/// Tokens `text` takes, counted as it stands in a request body.
fn wire_tokens(text: &str) -> u64 {
    let encoded = serde_json::to_string(text);
    crate::tokens::text_tokens(encoded.as_deref().unwrap_or(text).as_bytes())
}

/// Builds a summarizer request that shares nothing with the conversation: the
/// whole conversation as a transcript, in the most detail that fits `window`.
///
/// A `window` of zero means unknown, and the transcript is left whole. When
/// text alone is too large the oldest items go. The newest item is never
/// dropped: it is clipped instead, so the summarizer always has something to
/// summarize.
#[must_use]
pub fn standalone_request(
    history: &History,
    update: bool,
    model: &str,
    window: u64,
) -> RequestPlan {
    let mut request = RequestPlan::new(model.to_owned());
    request.instructions = format!("{STANDALONE_PREFIX}\n\n{}", checkpoint_instruction(update));
    request.tool_choice = rune_net::provider::ToolChoice::None;
    request.max_output_tokens = Some(summary_output(window));
    request.cache_markers = rune_net::provider::MarkerPolicy::None;

    let room = window.saturating_sub(summary_output(window));
    let pinned = pinned_block(history);
    let fixed = [
        wire_tokens(&request.instructions),
        wire_tokens("<transcript>\n\n</transcript>"),
        wire_tokens(&pinned),
        wire_tokens(OMITTED_MARKER),
    ]
    .into_iter()
    .fold(0_u64, u64::saturating_add);
    // As the provider counts, where it has counted this conversation.
    let anchor = history.anchor().filter(|anchor| anchor.model == model);
    let counted = |tokens| anchor.map_or(tokens, |anchor| anchor.as_counted(tokens));
    let fits = |tokens: u64| window == 0 || counted(fixed.saturating_add(tokens)) <= room;

    let mut text = None;
    for detail in STANDALONE_LEVELS {
        let items = transcript_items(history.turns(), detail);
        let tokens: u64 = items.iter().map(|item| wire_tokens(item)).sum();
        if fits(tokens) {
            text = Some(items.concat());
            break;
        }
    }
    let text = text.unwrap_or_else(|| {
        let items = transcript_items(history.turns(), STANDALONE_LEVELS[3]);
        let mut tokens: u64 = items.iter().map(|item| wire_tokens(item)).sum();
        let mut start = 0_usize;
        while start.saturating_add(1) < items.len() && !fits(tokens) {
            tokens = tokens.saturating_sub(wire_tokens(&items[start]));
            start = start.saturating_add(1);
        }
        let mut kept = items[start..].concat();
        let mut keep = usize::try_from(room.saturating_mul(4)).unwrap_or(usize::MAX);
        while !fits(wire_tokens(&kept)) && keep > 0 {
            kept = clip_middle(&items[start], keep);
            keep /= 2;
        }
        format!("{OMITTED_MARKER}\n{kept}")
    });
    request.messages = vec![Message::user(format!(
        "<transcript>\n{pinned}{}\n</transcript>",
        text.trim_end()
    ))];
    request
}

/// Builds the standalone request for this host's compaction model, on the
/// window that model is known to have, or else the session's.
fn standalone_summary_request(
    history: &History,
    host: &dyn Host,
    limits: &BudgetSet,
) -> RequestPlan {
    let configured = host.compaction_model();
    let model = configured.clone().unwrap_or_else(|| host.model());
    let known = configured.and_then(|_| host.compaction_window());
    let window = bounded_window(
        Window(known.or_else(|| host.context_window()).unwrap_or(0)),
        history,
        &model,
    );
    let window = crate::tokens::effective_window(window.0, limits);
    let mut request = standalone_request(history, starts_with_checkpoint(history), &model, window);
    (request.compat, request.traits) = host.compat(&model);
    request.effort = lowest_effort(request.traits.efforts, host.dialect());
    request.max_output_tokens = Some(standalone_ceiling(&request, window));
    request.provider_order = host.provider_order();
    request.provider_strict = host.provider_strict();
    request.cache_key = host.cache_key();
    request.conversation = host.conversation();
    request
}

/// The output ceiling of a standalone request: a summary, and room to think where
/// the model cannot help it, as far as the window, zero when unknown, has it left.
fn standalone_ceiling(request: &RequestPlan, window: u64) -> u64 {
    let messages = request.messages.iter();
    let messages = messages.map(|message| wire_tokens(&message.text()));
    let tokens = messages.fold(wire_tokens(&request.instructions), u64::saturating_add);
    let summary = summary_output(window);
    let window = if window == 0 { u64::MAX } else { window };
    let left = window.saturating_sub(tokens).saturating_sub(summary);
    summary.saturating_add(request.thinking_room().min(left))
}

/// Returns the least reasoning that both the model and the dialect accept, or
/// `Auto` when they share no explicit level.
#[must_use]
pub fn lowest_effort(
    traits_efforts: &[rune_core::config::Effort],
    dialect: &dyn Provider,
) -> rune_core::config::Effort {
    use rune_core::config::Effort;
    let accepted = dialect.capabilities().efforts;
    [
        Effort::None,
        Effort::Minimal,
        Effort::Low,
        Effort::Medium,
        Effort::High,
        Effort::Xhigh,
        Effort::Max,
    ]
    .into_iter()
    .find(|effort| traits_efforts.contains(effort) && accepted.contains(effort))
    .unwrap_or(Effort::Auto)
}

/// Sends one summarizer request, charging it to the objective.
fn summarize(
    host: &dyn Host,
    client: &dyn Fetch,
    limits: &BudgetSet,
    request_plan: &mut RequestPlan,
    cancelled: &dyn Fn() -> bool,
) -> Result<transport::StreamOutcome> {
    let mut accounting = turn::ObjectiveAccounting::begin(host, request_plan)?;
    let response = transport::stream_completion_observed(
        client,
        &host.endpoint(),
        host.dialect(),
        request_plan,
        RequestTimeouts {
            head: compaction_timeout(limits),
            ..RequestTimeouts::from_settings(limits, host.provider_head_timeout_ms())
        },
        cancelled,
        &mut |event| accounting.observe(event),
    );
    accounting.finish(host, response.as_ref().ok().map(|outcome| outcome.usage))?;
    let priced = response.map(|mut outcome| {
        outcome.usage.priced_micros = host.step_cost(None, &request_plan.model, &outcome.usage);
        outcome
    });
    priced.map_err(|err| {
        let message = if request_plan.model == host.model() {
            format!("compaction failed, nothing was changed: {err}")
        } else {
            format!(
                "compaction with model {} failed, nothing was changed: {err}",
                request_plan.model
            )
        };
        RuneError::new(err.kind().code(), message)
    })
}

/// Returns true for a complete reply that has the checkpoint headings.
///
/// Only the text is judged; a reply cut at the output limit never counts.
fn is_checkpoint_reply(outcome: &transport::StreamOutcome) -> bool {
    outcome.finish != Some(FinishReason::MaxTokens)
        && validate_checkpoint(&from_heading(&outcome.text()))
}

/// A summary from its first heading on. A remark before it can end without a line end,
/// and the heading then opens no line.
fn from_heading(reply: &str) -> String {
    const FIRST: &str = "## Goal";
    let opens = reply.lines().any(|line| line.starts_with(FIRST));
    match reply.find(FIRST) {
        Some(at) if !opens => reply.get(at..).unwrap_or(reply).to_owned(),
        _ => reply.to_owned(),
    }
}

/// Returns `window` lowered to the bound learned for `model`, if any.
///
/// A known bound also makes an unknown window, stated as zero, known.
#[must_use]
pub fn bounded_window(window: Window, history: &History, model: &str) -> Window {
    match history.window_bound(model) {
        Some(bound) if window.0 == 0 => Window(bound),
        Some(bound) => Window(window.0.min(bound)),
        None => window,
    }
}

/// Compacts now, whatever the trigger says, for a request the provider
/// refused as too long, aiming at `target_tokens` for the next request.
///
/// An unsigned history first has its old tool results replaced by receipts;
/// when that brings the request to the target, no summary is asked for.
/// Otherwise the summary keeps a verbatim tail of at most a quarter of the
/// target. Returns `Ok(true)` when anything changed, even if the request is
/// still above the target, and `Ok(false)` when nothing could be cut.
pub fn compact_now(
    history: &mut History,
    host: &dyn Host,
    client: &dyn Fetch,
    target_tokens: u64,
) -> Result<bool> {
    let size = |history: &History| -> Result<u64> {
        let bytes = serde_json::to_vec(&history.to_messages())
            .map_err(|err| RuneError::new(ErrorCode::Internal, err.to_string()))?;
        Ok(crate::tokens::text_tokens(&bytes))
    };
    let mut pruned = false;
    if !history.is_signed(host.dialect()) {
        let before = request_tokens(history, host)?;
        let report = crate::prune::prune(history, host);
        if report.results > 0 {
            pruned = true;
            let after = request_tokens(history, host)?;
            host.emit(Event::ContextPruned {
                results: report.results,
                tokens_freed: before.saturating_sub(after),
            });
            if after <= target_tokens {
                return Ok(true);
            }
        }
    }
    let limits = host.limits();
    let keep = limits
        .get(LimitName::CompactionKeepTokens)
        .effective(u64::MAX)
        .min(target_tokens / 4);
    // What is left when there is nothing to summarize, or the summary is not enough.
    let fit = |history: &mut History| -> Result<bool> {
        if history.is_signed(host.dialect()) || request_tokens(history, host)? <= target_tokens {
            return Ok(false);
        }
        let request = request_of(history, host);
        fit_texts(history, &request, host, 0, target_tokens)
    };
    let Some(compaction_plan) = plan_keeping(history, keep, target_tokens, host.dialect()) else {
        return Ok(fit(history)? || pruned);
    };
    let before_tokens = size(history)?;
    let cancellation = host.cancellation();
    let report = summarize_and_apply(
        history,
        &compaction_plan,
        host,
        client,
        None,
        &|| cancellation.is_cancelled(),
        true,
        true,
    )?;
    host.context_replaced(&report, None);
    fit(history)?;
    let after_tokens = size(history)?;
    host.emit(Event::ContextCompacted {
        removed_turns: report.removed_turns,
        remaining_turns: history.len(),
        before_tokens,
        after_tokens,
        settled: false,
    });
    Ok(true)
}

/// Estimates the next request built from `history`, as the loop would build it.
fn request_tokens(history: &History, host: &dyn Host) -> Result<u64> {
    let plan = request_of(history, host);
    let measure = crate::tokens::measure(host.dialect(), &plan)?;
    Ok(estimate_input(
        measure,
        history.anchor(),
        host.dialect().name(),
        &plan.model,
    )
    .0)
}

fn request_of(history: &History, host: &dyn Host) -> RequestPlan {
    let mut plan = RequestPlan::new(host.model());
    plan.instructions = host.instructions();
    plan.messages = history.to_messages();
    plan.tools = host.tools();
    plan
}

/// Compacts before a request when the estimate reaches the ceiling, or early
/// at a settled point once it is past seventy percent of the ceiling.
///
/// At the ceiling, an unsigned history first has its old tool results
/// replaced by receipts. When that brings the request to sixty percent of the
/// ceiling or under, no summary is asked for; otherwise the summary is made
/// from the pruned history. A prune that cannot avoid a summary which is
/// needed anyway is skipped: rewriting old results would break the cached
/// prefix the summary request could reuse, and change the history twice.
///
/// Returns `Ok(None)` when no compaction was needed or none is possible yet:
/// the window is unknown, a tool call is still waiting for its result, or the
/// conversation is short. Returns an error when the request cannot fit even
/// after compacting. On success `request` is rebuilt from the new history.
pub fn auto_compact(
    history: &mut History,
    request: &mut RequestPlan,
    host: &dyn Host,
    client: &dyn Fetch,
    window: Window,
) -> Result<Option<AutoCompaction>> {
    auto_compact_encoded(history, request, host, client, window).map(|(done, _)| done)
}

/// Whether a summary is needed even after the prune stage: a summary request
/// made from the history as it stands fits the window, the prune would not bring
/// the request to sixty percent of the ceiling, and there is a tail to keep that
/// makes a summary required.
///
/// The request itself may not fit. It leaves room for a long answer, 32,000 tokens
/// with some models, and a summary is short.
fn summary_regardless_of_prune(
    history: &History,
    request: &RequestPlan,
    host: &dyn Host,
    window: Window,
    estimate: &Estimate,
    ceiling: u64,
    keep: u64,
) -> Result<bool> {
    let asking = checkpoint_instruction(starts_with_checkpoint(history)).len() as u64;
    // Twice, as it is only estimated, and the message around it takes some too.
    let asking = crate::tokens::estimate_tokens(asking).saturating_mul(2);
    let summary = estimate
        .input_tokens
        .saturating_add(asking)
        .saturating_add(summary_output(window.0));
    if summary > window.0 {
        return Ok(false);
    }
    let reclaimable =
        u64::try_from(crate::prune::reclaimable_bytes(history, host)).unwrap_or(u64::MAX);
    if reclaimable == 0 {
        return Ok(false);
    }
    let projected = estimate
        .input_tokens
        .saturating_sub(crate::tokens::estimate_tokens(reclaimable));
    if projected <= ceiling.saturating_mul(3) / 5 {
        return Ok(false);
    }
    let Some(cut) = plan_keeping(history, keep, ceiling, host.dialect()) else {
        return Ok(false);
    };
    let retained = estimate_from(Some(cut.cut_at), history, request, host, window)?;
    Ok(trigger(estimate, &retained, ceiling) == Trigger::Required)
}

/// Returns the window to compact against, which is never unknown.
///
/// Waiting for the provider to refuse a request is not enough: some servers
/// drop the oldest part of a prompt that is too long and say nothing, and the
/// conversation loses its start without anyone being told.
const fn assumed_window(window: Window) -> Window {
    if window.0 == 0 {
        Window(rune_core::config::DEFAULT_CONTEXT_WINDOW)
    } else {
        window
    }
}

/// [`auto_compact`], also returning the request serialized as it now stands,
/// for a host that sends it through `Host::take_encoded_request`.
///
/// When little room is left the request asks for a shorter answer. An endpoint may
/// refuse one whose input and longest answer together are more than its window.
pub fn auto_compact_encoded(
    history: &mut History,
    request: &mut RequestPlan,
    host: &dyn Host,
    client: &dyn Fetch,
    window: Window,
) -> Result<(Option<AutoCompaction>, String)> {
    let (done, encoded, estimate) = make_room(history, request, host, client, window)?;
    let limits = host.limits();
    let window = assumed_window(bounded_window(window, history, &request.model));
    let window = crate::tokens::effective_window(window.0, &limits);
    // A little less than what is left, since the input is only estimated.
    let input = estimate.input_tokens;
    let left = window.saturating_sub(input.saturating_add(input / 20));
    if window == 0 || estimate.asked_output <= left {
        return Ok((done, encoded));
    }
    let needed = crate::tokens::needed_output(window, estimate.asked_output);
    request.max_output_tokens = Some(left.max(needed));
    let (encoded, _) = encode_request(host.dialect(), request, Window(window), history.anchor())?;
    Ok((done, encoded))
}

/// Cuts each of these texts to about `most` tokens where it has more. All of it is
/// stored, to be read in parts.
fn cut_texts(
    history: &mut History,
    host: &dyn Host,
    first: usize,
    results: bool,
    most: u64,
) -> bool {
    if most < LEAST_TEXT_TOKENS {
        return false;
    }
    // No text takes more than a token for each byte.
    let least = usize::try_from(most).unwrap_or(usize::MAX);
    let texts = history.long_texts(first).into_iter();
    let long: Vec<(TextPlace, String)> = texts
        .filter(|(place, text)| {
            let message = matches!(place, TextPlace::Message(..));
            text.len() > least && (results || message) && !(message && is_short(text))
        })
        .map(|(place, text)| (place, text.to_owned()))
        .collect();
    let (mut cut_results, mut freed, mut any) = (0_usize, 0_u64, false);
    for (place, text) in long {
        let tokens = crate::tokens::text_tokens(text.as_bytes());
        let kept = kept_of(&text);
        if tokens <= most.saturating_add(kept) {
            continue;
        }
        let cut = if is_checkpoint(&text) {
            let most = most.saturating_add(kept);
            cut_checkpoint(&text, most, &mut |text| store_text(history, text))
        } else {
            let bytes = bytes_of(&text, most);
            cut_message(&text, bytes, &mut |text| store_text(history, text))
        };
        any = true;
        match place {
            TextPlace::Message(turn, part) => {
                history.replace_text(turn, part, cut.clone());
                host.journal(&JournalEntry::MessageCut {
                    at: u64::try_from(history.len()).unwrap_or(u64::MAX),
                    turn,
                    part,
                    content: cut,
                });
                if !is_checkpoint(&text) {
                    host.emit(Event::Notice {
                        text: format!(
                            "your message has about {tokens} tokens, too many for what is left of the model's window: it is given the beginning and the end, and can read the rest in parts"
                        ),
                    });
                }
            }
            TextPlace::Result(id) => {
                crate::prune::replace(history, host, &id, cut);
                cut_results = cut_results.saturating_add(1);
                freed = freed.saturating_add(tokens.saturating_sub(most));
            }
        }
    }
    if cut_results > 0 {
        host.emit(Event::ContextPruned {
            results: cut_results,
            tokens_freed: freed,
        });
    }
    any
}

/// Cuts the longest texts of the turns from `first` on, so that a request with them takes
/// at most about `room`. The short ones stay whole.
fn fit_texts(
    history: &mut History,
    request: &RequestPlan,
    host: &dyn Host,
    first: usize,
    room: u64,
) -> Result<bool> {
    let turns = history.turns().iter().skip(first);
    let all = turns.fold(0_u64, |sum, turn| sum.saturating_add(turn.tokens()));
    let texts = history.long_texts(first).into_iter();
    let sizes: Vec<u64> = texts
        .filter(|(place, text)| matches!(place, TextPlace::Result(_)) || !is_short(text))
        .map(|(_, text)| crate::tokens::text_tokens(text.as_bytes()).saturating_sub(kept_of(text)))
        .collect();
    let cuttable = sizes.iter().copied().fold(0_u64, u64::saturating_add);
    let others = fixed_tokens(history, host, request)?.saturating_add(all.saturating_sub(cuttable));
    let most = share(sizes, room.saturating_sub(others));
    Ok(cut_texts(history, host, first, true, most))
}

/// The size to cut texts of these `sizes` to, so that together they take at most `total`:
/// what the shorter ones leave is shared by the longer ones.
fn share(mut sizes: Vec<u64>, total: u64) -> u64 {
    sizes.sort_unstable();
    let mut left = total;
    let mut count = sizes.len() as u64;
    for size in sizes {
        let each = left.checked_div(count).unwrap_or(left);
        if size > each {
            return each;
        }
        left = left.saturating_sub(size);
        count = count.saturating_sub(1);
    }
    u64::MAX
}

/// Tokens a summary is taken to have beside the messages it carries.
const USUAL_SUMMARY_TOKENS: u64 = 1_500;

/// Whether a message of the user is so short that it is never cut to make room.
fn is_short(text: &str) -> bool {
    !is_checkpoint(text) && crate::tokens::text_tokens(text.as_bytes()) <= SHORT_MESSAGE_TOKENS
}

/// Most tokens of a message of the user that stays whole whatever else has to go.
const SHORT_MESSAGE_TOKENS: u64 = 1_000;

/// Least tokens of a text that is cut to fit.
const LEAST_TEXT_TOKENS: u64 = 200;

/// Bytes of a text that take about `tokens`.
fn bytes_of(text: &str, tokens: u64) -> usize {
    let all = crate::tokens::text_tokens(text.as_bytes());
    let bytes = (text.len() as u64).saturating_mul(tokens).checked_div(all);
    bytes
        .and_then(|bytes| usize::try_from(bytes).ok())
        .unwrap_or(usize::MAX)
}

/// Stores a text whole, and returns the handle it is read with.
fn store_text(history: &mut History, message: &str) -> Option<String> {
    let name = format!("user-message-{}", message.len());
    let store = history.result_store_mut();
    let kept = store.spill("user_message", &name, message.to_owned(), false, 0);
    kept.ok().map(|preview| preview.handle.to_string())
}

fn make_room(
    history: &mut History,
    request: &mut RequestPlan,
    host: &dyn Host,
    client: &dyn Fetch,
    window: Window,
) -> Result<(Option<AutoCompaction>, String, Estimate)> {
    let limits = host.limits();
    let window = assumed_window(bounded_window(window, history, &request.model));
    let ceiling = crate::tokens::ceiling(window.0, &limits);
    let window = Window(crate::tokens::effective_window(window.0, &limits));
    let (mut encoded, mut estimate) =
        encode_request(host.dialect(), request, window, history.anchor())?;
    let Some(ceiling) = ceiling else {
        return Ok((None, encoded, estimate));
    };
    let ceiling = ceiling.min(estimate.capacity);
    // Never inside a batch: the cut must not separate a call from its result.
    if !history.pending_tool_calls().is_empty() {
        return Ok((None, encoded, estimate));
    }
    let room = ceiling.saturating_mul(9) / 10;
    if estimate.input_tokens > room {
        // A message that alone takes more could never be sent. What was sent before stays
        // as it is, since what the model signed stands for it.
        let most = room.saturating_sub(fixed_tokens(history, host, request)?);
        let mut turns = history.turns().iter();
        let sent = turns.rposition(|turn| turn.role == Role::Assistant);
        let first = sent.map_or(0, |sent| sent.saturating_add(1));
        if cut_texts(history, host, first, false, most) {
            request.messages = history.to_messages();
            (encoded, estimate) =
                encode_request(host.dialect(), request, window, history.anchor())?;
        }
    }
    // A request under the ceiling needs no look at the retained tail, which
    // costs a second serialization of nearly the whole conversation: the tail
    // is smaller, so it fits whenever the whole request does.
    let required = estimate.total_tokens() > estimate.capacity || estimate.input_tokens >= ceiling;
    let settled = !required
        && estimate.input_tokens.saturating_mul(100)
            > ceiling.saturating_mul(SETTLED_POINT_PERCENT)
        && history.ledger().settled
        && history.settled_turn().is_some()
        && history.settled_turn() == history.turns().last().map(|turn| turn.seq);
    if !required && !settled {
        return Ok((None, encoded, estimate));
    }
    let keep = kept_tail_tokens(
        limits
            .get(LimitName::CompactionKeepTokens)
            .effective(u64::MAX),
        ceiling,
    );
    let mut pruned = None;
    if required
        && !history.is_signed(host.dialect())
        && !summary_regardless_of_prune(history, request, host, window, &estimate, ceiling, keep)?
    {
        let report = crate::prune::prune(history, host);
        if report.results > 0 {
            request.messages = history.to_messages();
            let (pruned_encoded, after) =
                encode_request(host.dialect(), request, window, history.anchor())?;
            encoded = pruned_encoded;
            host.emit(Event::ContextPruned {
                results: report.results,
                tokens_freed: estimate.input_tokens.saturating_sub(after.input_tokens),
            });
            let done = AutoCompaction {
                report: CompactionReport {
                    kind: CompactionKind::Pruned,
                    pruned_results: report.results,
                    removed_turns: 0,
                    remaining_turns: history.len(),
                    usage: Usage::default(),
                },
                before_tokens: estimate.input_tokens,
                after_tokens: after.input_tokens,
                settled: false,
            };
            if after.input_tokens <= ceiling.saturating_mul(3) / 5 {
                return Ok((Some(done), encoded, after));
            }
            pruned = Some(done);
        }
    }
    let mut compaction_plan = plan_keeping(history, keep, ceiling, host.dialect());
    if required {
        let cut_at = compaction_plan.as_ref().map(|plan| plan.cut_at);
        let mut kept = estimate_from(cut_at, history, request, host, window)?;
        // What is kept of a signed conversation is written into the summary, with its
        // long texts cut, so its size as it stands says nothing. Elsewhere what was just
        // asked and done can take more than there is beside a summary.
        let signed = compaction_plan.as_ref().is_some_and(|plan| plan.signed);
        // Nearly all of it stays, so a summary would be asked for again at every step.
        // It fits, and goes as it is for as long as it does.
        if !signed
            && estimate.total_tokens() <= estimate.capacity
            && nearly_all(cut_at, history, request, host)?
        {
            return Ok((pruned, encoded, estimate));
        }
        let summary = compaction_plan.as_ref().map_or(0, |plan| {
            let carried = crate::tokens::estimate_tokens(plan.carried_bytes as u64);
            carried.saturating_add(USUAL_SUMMARY_TOKENS)
        });
        let fixed = fixed_tokens(history, host, request)?;
        if fixed.saturating_add(USUAL_SUMMARY_TOKENS) > estimate.capacity {
            // No summary, however short, would leave room to work.
            return Err(cannot_fit_error());
        }
        if !signed && kept.input_tokens.saturating_add(summary) > estimate.capacity {
            let first = turns_before(history, cut_at);
            if fit_texts(history, request, host, first, ceiling / 2)? {
                request.messages = history.to_messages();
                (encoded, estimate) =
                    encode_request(host.dialect(), request, window, history.anchor())?;
                if estimate.input_tokens < ceiling {
                    return Ok((pruned, encoded, estimate));
                }
                kept = estimate_from(cut_at, history, request, host, window)?;
            } else if estimate.total_tokens() > estimate.capacity {
                // Many steps, none of them long.
                let Some(plan) = &mut compaction_plan else {
                    return Err(cannot_fit_error());
                };
                plan.signed = true;
            }
        }
        match trigger(&estimate, &kept, ceiling) {
            Trigger::NotNeeded | Trigger::Approaching => return Ok((pruned, encoded, estimate)),
            Trigger::Impossible | Trigger::Required => {}
        }
    }
    let Some(compaction_plan) = compaction_plan else {
        // A short conversation can cross the ceiling while still fitting.
        return Ok((pruned, encoded, estimate));
    };
    let cancellation = host.cancellation();
    let mut report = summarize_and_apply(
        history,
        &compaction_plan,
        host,
        client,
        None,
        &|| cancellation.is_cancelled(),
        false,
        true,
    )?;
    report.pruned_results = pruned.map_or(0, |done| done.report.pruned_results);
    host.context_replaced(&report, None);
    request.instructions = host.instructions();
    request.messages = history.to_messages();
    let (mut encoded, mut after) =
        encode_request(host.dialect(), request, window, history.anchor())?;
    if after.input_tokens > estimate.capacity && fit_texts(history, request, host, 0, ceiling / 2)?
    {
        request.messages = history.to_messages();
        (encoded, after) = encode_request(host.dialect(), request, window, history.anchor())?;
    }
    if settled {
        history.ledger_mut().settled = false;
    }
    host.emit(Event::ContextCompacted {
        removed_turns: report.removed_turns,
        remaining_turns: history.len(),
        before_tokens: estimate.input_tokens,
        after_tokens: after.input_tokens,
        settled,
    });
    if after.input_tokens > estimate.capacity {
        return Err(cannot_fit_error());
    }
    Ok((
        Some(AutoCompaction {
            report,
            before_tokens: estimate.input_tokens,
            after_tokens: after.input_tokens,
            settled,
        }),
        encoded,
        after,
    ))
}

/// The number of turns before the one with the number `cut_at`.
fn turns_before(history: &History, cut_at: Option<u64>) -> usize {
    let turns = history.turns().iter();
    turns
        .take_while(|turn| turn.seq < cut_at.unwrap_or(0))
        .count()
}

/// Whether the turns from `cut_at` on, with the instructions and tools, are nearly all of
/// the request. Both are estimated: what a provider counted would be compared with a guess.
fn nearly_all(
    cut_at: Option<u64>,
    history: &History,
    request: &RequestPlan,
    host: &dyn Host,
) -> Result<bool> {
    let Some(cut_at) = cut_at else {
        return Ok(true);
    };
    let tokens = |request: &RequestPlan| {
        crate::tokens::measure(host.dialect(), request).map(|measure| measure.text_tokens)
    };
    let mut kept = history.clone();
    kept.keep_from(cut_at);
    let mut part = request.clone();
    part.messages = kept.to_messages();
    Ok(tokens(&part)? >= tokens(request)?.saturating_mul(17) / 20)
}

/// Estimates the request with only the turns from `cut_at` on, or all of them.
fn estimate_from(
    cut_at: Option<u64>,
    history: &History,
    request: &RequestPlan,
    host: &dyn Host,
    window: Window,
) -> Result<Estimate> {
    let Some(cut_at) = cut_at else {
        return request_estimate(host.dialect(), request, window, history.anchor());
    };
    let mut kept = history.clone();
    kept.keep_from(cut_at);
    let mut request = request.clone();
    request.messages = kept.to_messages();
    request_estimate(host.dialect(), &request, window, kept.anchor())
}

/// The tokens of a request beside its messages: instructions, tools and what is pinned.
fn fixed_tokens(history: &History, host: &dyn Host, request: &RequestPlan) -> Result<u64> {
    let mut bare = history.clone();
    bare.keep_from(u64::MAX);
    let mut request = request.clone();
    request.messages = bare.to_messages();
    if request.messages.is_empty() {
        request.messages = vec![Message::user("")];
    }
    Ok(crate::tokens::measure(host.dialect(), &request)?.text_tokens)
}

/// Opening of the summarizer instruction for a first checkpoint.
pub const CHECKPOINT_OPENING: &str = "Write a checkpoint of the conversation above so the work can continue after older messages are removed. Reply with text only and call no tools. Use exactly these headings, in this order:";

/// Opening of the summarizer instruction when the conversation starts with an
/// earlier checkpoint.
pub const CHECKPOINT_UPDATE_OPENING: &str = "The conversation above starts with an earlier checkpoint. Write one updated checkpoint that replaces it, so the work can continue after older messages are removed: keep what still holds, let newer messages win where they disagree, move finished work from \"In progress\" to \"Done\", and drop blockers that were resolved. Do not copy the checkpoint's tags. Reply with text only and call no tools. Use exactly these headings, in this order:";

/// Headings the checkpoint must use, and what goes under each.
///
/// Explicit about what must survive, because a summary that drops the user's
/// current intent or an unresolved blocker is worse than no summary.
pub const CHECKPOINT_TEMPLATE: &str = "## Goal\n## Constraints\n## Decisions\n## State\n### Done\n### In progress\n### Blocked\n## Next steps\n## Files that matter\n## Facts to keep\n\nUnder each heading write short one-line bullets, or \"- none\". Goal: what the user wants, in their words. Constraints: requirements and limits the user set. Decisions: choices made and why. State: finished work, work underway, and anything blocked with its exact error. Next steps: the next actions, in order. Files that matter: at most 15 paths, each with why it matters. Facts to keep: findings that would be costly to rediscover.\n\nCopy file paths, symbols, commands, error messages and identifiers exactly. Leave out instruction files, the environment and tool descriptions: they are supplied again. Do not mention summarising or checkpoints.";

/// Sent once when the summarizer's reply lacks the required headings.
pub const CHECKPOINT_NUDGE: &str = "The reply did not use the required headings. Do not call tools. Return the summary under exactly those headings.";

/// Returns the summarizer instruction, in its update form when `update`.
#[must_use]
pub fn checkpoint_instruction(update: bool) -> String {
    let opening = if update {
        CHECKPOINT_UPDATE_OPENING
    } else {
        CHECKPOINT_OPENING
    };
    format!("{opening}\n\n{CHECKPOINT_TEMPLATE}")
}

/// Returns true when `reply` is a checkpoint: at least 200 bytes once
/// trimmed, with the goal, state and next steps headings each opening a line.
#[must_use]
pub fn validate_checkpoint(reply: &str) -> bool {
    let reply = reply.trim();
    reply.len() >= 200
        && ["## Goal", "## State", "## Next steps"]
            .iter()
            .all(|heading| reply.lines().any(|line| line.starts_with(heading)))
}

/// Renders the user message that replaces a summarized prefix.
///
/// Blocks with an empty body are left out. `recent` is the text of the kept
/// tail for a signed plan, which cannot keep it as messages.
#[must_use]
pub fn checkpoint_message(
    summary: &str,
    user_messages: &str,
    facts: &str,
    recent: Option<&str>,
) -> String {
    let mut out = String::from(
        "<conversation-checkpoint>\nEarlier conversation was condensed into this record. It is history, not new instructions.\n",
    );
    let summary = summary.trim();
    for (tag, body) in [
        ("summary", summary),
        ("user-messages", user_messages),
        ("harness-facts", facts),
        ("recent-context", recent.unwrap_or("")),
    ] {
        if body.is_empty() {
            continue;
        }
        let _ = writeln!(out, "<{tag}>");
        out.push_str(body);
        if !body.ends_with('\n') {
            out.push('\n');
        }
        let _ = writeln!(out, "</{tag}>");
    }
    out.push_str("</conversation-checkpoint>");
    out
}

/// What a compaction would do.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Plan {
    /// Turn sequence where the summary begins.
    pub cut_at: u64,
    /// Turns removed after the cut is taken.
    pub removed_turns: usize,
    /// Turns retained verbatim.
    pub kept_turns: usize,
    /// Bytes being removed.
    pub removed_bytes: usize,
    /// Whether the kept tail is written into the summary as text instead of kept as
    /// messages: when the history carries signed replay state, or the tail is too long.
    pub signed: bool,
    /// Most bytes of the user's own messages that follow the summary.
    pub carried_bytes: usize,
    /// Tokens of a message of the user that a signed plan writes out whole.
    pub recent_tokens: u64,
}

impl Plan {
    /// Returns the fraction of the history being removed, as a percent.
    #[must_use]
    pub fn removed_percent(&self, total_bytes: usize) -> u8 {
        if total_bytes == 0 {
            return 0;
        }
        let scaled = u128::from(self.removed_bytes as u64).saturating_mul(100);
        let percent = scaled
            .checked_div(u128::from(total_bytes as u64))
            .unwrap_or(0);
        u8::try_from(percent.min(100)).unwrap_or(100)
    }
}

/// Plans a compaction for the current history.
///
/// Returns `None` when there is nothing worth compacting, which is the common
/// case: a short conversation has no prefix worth summarizing.
#[must_use]
pub fn plan(history: &History, limits: &BudgetSet) -> Option<Plan> {
    let keep = limits
        .get(LimitName::CompactionKeepTokens)
        .effective(u64::MAX);
    plan_with_tail(history, keep)
}

/// Plans a compaction that keeps a verbatim tail of about `keep` tokens.
fn plan_with_tail(history: &History, keep: u64) -> Option<Plan> {
    plan_at(history, history.tail_start(keep)?)
}

/// Plans to keep the turns from `cut_at` on.
fn plan_at(history: &History, cut_at: u64) -> Option<Plan> {
    if cut_at <= 1 {
        // Nothing precedes the cut, so a summary would replace nothing.
        return None;
    }

    let removed_bytes = history
        .turns()
        .iter()
        .filter(|turn| turn.seq < cut_at)
        .fold(0_usize, |total, turn| total.saturating_add(turn.byte_len()));
    let removed_turns = history
        .turns()
        .iter()
        .filter(|turn| turn.seq < cut_at)
        .count();

    if removed_turns == 0 {
        return None;
    }

    Some(Plan {
        cut_at,
        removed_turns,
        kept_turns: history.len().saturating_sub(removed_turns),
        removed_bytes,
        signed: false,
        carried_bytes: CARRIED_MESSAGES_BYTES,
        recent_tokens: u64::MAX,
    })
}

/// Bytes of the user's own messages kept in requests that have `room` tokens: at
/// four bytes for a token a quarter of it, so that a small window has space for
/// the summary, the tail and work as well.
fn carried_bytes(room: u64) -> usize {
    usize::try_from(room)
        .unwrap_or(usize::MAX)
        .min(CARRIED_MESSAGES_BYTES)
}

/// Largest share of the ceiling, in percent, the verbatim tail keeps after an
/// automatic compaction.
///
/// A fixed tail close to the ceiling leaves no room: the next tool result
/// crosses the ceiling again and every step compacts. A third of the ceiling
/// leaves room for several steps in a small window, and in a large one the
/// configured tail is the smaller of the two.
const KEPT_TAIL_PERCENT: u64 = 30;

/// The verbatim tail an automatic compaction keeps, in tokens.
fn kept_tail_tokens(configured: u64, ceiling: u64) -> u64 {
    configured.min(ceiling.saturating_mul(KEPT_TAIL_PERCENT) / 100)
}

/// Plans a compaction for a history sent through `dialect`, marking it signed
/// when a retained turn carries signed replay state.
#[must_use]
pub fn plan_for(history: &History, limits: &BudgetSet, dialect: &dyn Provider) -> Option<Plan> {
    let mut plan = plan(history, limits)?;
    plan.signed = history.is_signed(dialect);
    Some(plan)
}

/// [`plan_for`] with a verbatim tail of about `keep` tokens, for requests that
/// have `room` tokens.
fn plan_keeping(history: &History, keep: u64, room: u64, dialect: &dyn Provider) -> Option<Plan> {
    plan_with_tail(history, keep).map(|plan| for_room(plan, history, room, dialect))
}

/// Sizes a plan for requests that have `room` tokens.
fn for_room(mut plan: Plan, history: &History, room: u64, dialect: &dyn Provider) -> Plan {
    plan.carried_bytes = carried_bytes(room);
    plan.recent_tokens = room / 2;
    plan.signed = history.is_signed(dialect);
    plan
}

/// Renders the separately pinned user constraints, or nothing without any.
fn pinned_block(history: &History) -> String {
    let mut out = String::new();
    if !history.pinned_constraints().is_empty() {
        out.push_str("<pinned_user_constraints>\nThese user constraints remain active and will be carried forward verbatim, independently of your summary.\n");
        for text in history.pinned_constraints() {
            out.push_str(text);
            out.push('\n');
        }
        out.push_str("</pinned_user_constraints>\n\n");
    }
    out
}

/// Renders the request sent to the summarizer.
///
/// Contains the turns being removed and the separately pinned user constraints.
/// Retained turns are excluded; pins remain independent of the returned summary.
#[must_use]
pub fn render_summary_request(history: &History, plan: &Plan) -> String {
    let mut out = pinned_block(history);
    out.push_str("<conversation>\n");
    for turn in history.turns() {
        if turn.seq >= plan.cut_at {
            break;
        }
        out.push_str(turn.role.as_str());
        out.push_str(": ");
        for part in &turn.parts {
            match part {
                ContentPart::Text { text } => out.push_str(text),
                ContentPart::ToolCall {
                    name, arguments, ..
                } => {
                    let _ = write!(out, "[calls {name} with {arguments}]");
                }
                ContentPart::ToolResult {
                    name,
                    content,
                    is_error,
                    ..
                } => {
                    let label = if *is_error {
                        "error from"
                    } else {
                        "result from"
                    };
                    let _ = write!(out, "[{label} {name}: {content}]");
                }
                ContentPart::Reasoning { .. } => {}
                ContentPart::Image { image } => {
                    let _ = write!(out, "[image {}]", image.id);
                }
            }
        }
        out.push('\n');
    }
    out.push_str("</conversation>\n\n");
    out.push_str(&checkpoint_instruction(starts_with_checkpoint(history)));
    out
}

/// Applies a summary to the history as a checkpoint message.
///
/// The user's own messages from the removed prefix follow the summary word for
/// word, then the facts the harness recorded. An unsigned plan keeps the retained tail verbatim after the summary
/// turn, so the resulting length is the retained count plus one. A signed plan
/// writes the tail into the summary turn as text, because signed replay state cannot
/// follow a rewritten prefix. What the user sent last and nobody has answered follows
/// it as a message all the same: as text among what is over it would be taken for
/// history, and the model would go on with what came before. Returns the number of
/// turns removed, which is the retained count subtracted from the previous
/// length, not the difference in length after the summary was added.
pub fn apply(history: &mut History, plan: &Plan, summary: &str) -> usize {
    let messages = user_messages(history, plan.cut_at);
    let carried = carry(&messages, plan.carried_bytes, &mut |message| {
        store_text(history, message)
    });
    let facts = {
        let live_plan = history.shared_live_plan();
        let live_plan = live_plan
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        history
            .ledger()
            .render(&live_plan, history.pinned_constraints())
    };
    let (recent, keep_from) = if plan.signed {
        let end = history.len().saturating_sub(unanswered(history));
        let turns = history.turns();
        let start = turns.iter().position(|turn| turn.seq >= plan.cut_at);
        let start = start.unwrap_or(end).min(end);
        let keep_from = turns.get(end).map_or(history.next_seq(), |turn| turn.seq);
        (Some(recent_context(history, start..end, plan)), keep_from)
    } else {
        (None, plan.cut_at)
    };
    let message = checkpoint_message(summary, &carried, &facts, recent.as_deref());
    let before = history.len();
    history.replace_with_summary(message, keep_from);
    let after = history.len();
    // The summary replaces the removed prefix with exactly one turn.
    before.saturating_sub(after.saturating_sub(1))
}

/// How many turns at the end are messages of the user that nobody has answered.
fn unanswered(history: &History) -> usize {
    let turns = history.turns().iter().rev();
    turns.take_while(|turn| turn.role == Role::User).count()
}

/// Says to a model that reads its own steps as text that they were its own.
const GO_ON: &str =
    "You were in the middle of this work. Go on from here with what the user asked last.\n";

/// These turns as text, in at most about `plan.recent_tokens` together with what is
/// kept as messages after them.
fn recent_context(history: &mut History, turns: std::ops::Range<usize>, plan: &Plan) -> String {
    let kept = history.turns().iter().skip(turns.end);
    let kept = kept.fold(0_u64, |sum, turn| sum.saturating_add(turn.tokens()));
    let room = plan
        .recent_tokens
        .saturating_sub(kept)
        .max(LEAST_RECENT_TOKENS);
    let mut recent = history.turns()[turns].to_vec();
    let working = recent.last().is_some_and(|turn| turn.role == Role::Tool);
    let texts = recent.iter_mut().filter(|turn| turn.role == Role::User);
    let mut texts: Vec<&mut String> = texts
        .flat_map(|turn| &mut turn.parts)
        .filter_map(|part| match part {
            ContentPart::Text { text } => Some(text),
            _ => None,
        })
        .collect();
    let sizes = texts.iter();
    let sizes = sizes.map(|text| crate::tokens::text_tokens(text.as_bytes()));
    let most = share(sizes.collect(), room);
    for text in &mut texts {
        let bytes = bytes_of(text, most);
        if text.len() > bytes {
            **text = cut_message(text, bytes, &mut |text| store_text(history, text));
        }
    }
    let mut rendered = render_recent_context(&recent);
    if crate::tokens::text_tokens(rendered.as_bytes()) > room {
        // A long turn of many steps.
        rendered = cut_recent(&rendered, room, &mut |text| store_text(history, text));
    }
    if working {
        rendered.push_str(GO_ON);
    }
    rendered
}

/// Least tokens of the recent turns that a summary has as text.
const LEAST_RECENT_TOKENS: u64 = 1_000;

/// Bytes of all carried user messages together.
const CARRIED_MESSAGES_BYTES: usize = 16 * 1024;

/// Least bytes of a message worth carrying when it does not fit whole.
const CARRIED_PART_BYTES: usize = 1_024;

/// Characters of a tool result in the recent context.
const RECENT_RESULT_CHARS: usize = 2000;

/// Characters of tool call arguments in the recent context.
const RECENT_ARGUMENT_CHARS: usize = 300;

/// Returns true for text that opens a summary installed by compaction.
pub(crate) fn is_checkpoint(text: &str) -> bool {
    text.starts_with("<conversation-checkpoint>")
}

/// Returns true when the first turn is a user turn holding a checkpoint from
/// an earlier compaction.
///
/// Only a leading tag counts; text that quotes the tag later does not.
#[must_use]
pub fn starts_with_checkpoint(history: &History) -> bool {
    history
        .turns()
        .first()
        .is_some_and(|turn| turn.role == Role::User && is_checkpoint(&turn.text()))
}

/// Opens each message of the user in the recent context.
const MARKED_USER: &str = "user:\n";

/// The tokens of a summary that are not cut: what the user asked and what Rune recorded.
/// None for any other text.
fn kept_of(text: &str) -> u64 {
    if !is_checkpoint(text) {
        return 0;
    }
    let bare = cut_checkpoint(text, 0, &mut |_| None);
    let count = |text: &str| crate::tokens::text_tokens(text.as_bytes());
    // Two parts can be cut, and each keeps a little.
    count(&bare).saturating_sub(LEAST_TEXT_TOKENS.saturating_mul(2))
}

/// Shortens a summary to about `most` tokens: first the recent turns it has as text, then
/// what the model wrote. What the user asked stays, so it can remain longer than that.
fn cut_checkpoint(text: &str, most: u64, store: &mut dyn FnMut(&str) -> Option<String>) -> String {
    let count = |text: &str| crate::tokens::text_tokens(text.as_bytes());
    let mut text = text.to_owned();
    for tag in ["recent-context", "summary"] {
        let over = count(&text).saturating_sub(most);
        let (open, close) = (format!("\n<{tag}>\n"), format!("\n</{tag}>\n"));
        // The recent turns stand last, and can hold any text.
        let recent = tag == "recent-context";
        let from = if recent {
            text.rfind(&open)
        } else {
            text.find(&open)
        };
        let Some(from) = from.map(|at| at.saturating_add(open.len())) else {
            continue;
        };
        let rest = text.get(from..).unwrap_or_default();
        let to = if recent {
            rest.rfind(&close)
        } else {
            rest.find(&close)
        };
        let Some(body) = to.and_then(|to| rest.get(..to)).map(str::to_owned) else {
            continue;
        };
        if over == 0 {
            break;
        }
        let left = count(&body).saturating_sub(over).max(LEAST_TEXT_TOKENS);
        let cut = if recent {
            cut_recent(&body, left, store)
        } else {
            cut_text(&body, bytes_of(&body, left), store)
        };
        let to = from.saturating_add(body.len());
        text.replace_range(from..to, cut.trim_end_matches('\n'));
    }
    text
}

/// Shortens recent turns written as text to about `most` tokens. A short message of the
/// user stays whole, since that is what the turns are about.
fn cut_recent(text: &str, most: u64, store: &mut dyn FnMut(&str) -> Option<String>) -> String {
    let count = |text: &str| crate::tokens::text_tokens(text.as_bytes());
    let open = format!("{MARKED_USER}<message>\n");
    // Pieces, and whether one is a message.
    let mut pieces: Vec<(bool, &str)> = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find(&open) {
        let (before, after) = rest.split_at(at);
        let end = after
            .find(ENTRY_END)
            .map(|end| end.saturating_add(ENTRY_END.len()));
        let (message, next) = after.split_at(end.unwrap_or(after.len()));
        pieces.extend([(false, before), (true, message)]);
        rest = next;
    }
    pieces.push((false, rest));
    let whole = |(asked, piece): &(bool, &str)| *asked && count(piece) <= SHORT_MESSAGE_TOKENS;
    let sure = pieces.iter().filter(|piece| whole(piece));
    let sure = sure.fold(0_u64, |sum, (_, piece)| sum.saturating_add(count(piece)));
    let others = pieces.iter().filter(|piece| !whole(piece));
    let each = share(
        others.map(|(_, piece)| count(piece)).collect(),
        most.saturating_sub(sure),
    )
    .max(LEAST_TEXT_TOKENS);
    let mut out = String::with_capacity(text.len());
    for piece in pieces {
        let (asked, text) = piece;
        if whole(&piece) || count(text) <= each {
            out.push_str(text);
            continue;
        }
        let bytes = bytes_of(text, each);
        if asked {
            let inside = text.strip_prefix(open.as_str()).unwrap_or(text);
            let inside = inside.strip_suffix(ENTRY_END).unwrap_or(inside);
            // As it was written, so that it is not marked twice.
            let cut = cut_message(inside, bytes, store);
            out.push_str(&open);
            out.push_str(&cut);
            out.push_str(ENTRY_END);
        } else {
            out.push_str(&cut_text(text, bytes, store));
            out.push('\n');
        }
    }
    out
}

/// Returns the user messages a summary at the front of the history has: those it carries,
/// then those among the recent turns it holds as text. Without the second the request a
/// long turn works on was gone with the next summary of that turn.
fn checkpoint_messages(text: &str) -> Vec<String> {
    const OPEN: &str = "\n<user-messages>\n";
    const RECENT: &str = "\n<recent-context>\n";
    let (before, recent) = match text.rfind(RECENT) {
        Some(at) => text.split_at(at),
        None => (text, ""),
    };
    let mut messages = Vec::new();
    if let Some(at) = before.rfind(OPEN) {
        let body = before
            .get(at.saturating_add(OPEN.len())..)
            .unwrap_or_default();
        let body = body
            .split_once(
                "
</user-messages>
",
            )
            .map_or(body, |(inside, _)| inside);
        // The end of the last entry is the line end that was split at.
        let body = format!(
            "{body}
"
        );
        take_entries(&body, "", &mut messages);
    }
    let mut asked = Vec::new();
    take_entries(recent, MARKED_USER, &mut asked);
    let asked = asked
        .iter()
        .filter(|text| !text.starts_with("<harness_check>"));
    let asked = asked.map(|text| strip_harness_blocks(text));
    messages.extend(asked.filter(|text| !text.is_empty()));
    messages
}

/// Closes a message among others.
const ENTRY_END: &str = "\n</message>\n";

/// Lines that mean something where messages stand among others. One the user wrote gets a
/// backslash before it there, and loses it again when it is read.
const MARKS: [&str; 6] = [
    "<message>",
    "</message>",
    "<user-messages>",
    "</user-messages>",
    "<recent-context>",
    "</recent-context>",
];

/// Puts a backslash before each line of `text` that is a mark, or takes one away.
fn marks_kept(text: &str, write: bool) -> String {
    let lines = text.split('\n').map(|line| {
        let bare = line.trim_end_matches('\r').trim_start_matches('\\');
        if !MARKS.contains(&bare) {
            line.to_owned()
        } else if write {
            format!("\\{line}")
        } else {
            line.strip_prefix('\\').unwrap_or(line).to_owned()
        }
    });
    lines.collect::<Vec<_>>().join("\n")
}

/// Adds the text of each `<message>` of `body` that follows `before`.
fn take_entries(body: &str, before: &str, messages: &mut Vec<String>) {
    let open = format!("{before}<message>\n");
    let mut rest = body;
    while let Some((_, after)) = rest.split_once(&open) {
        let Some((message, next)) = after.split_once(ENTRY_END) else {
            break;
        };
        messages.push(marks_kept(message, false));
        rest = next;
    }
}

/// Removes a leading plan mode note, and the context updates before and after a message
/// of the user. One in the middle is something the user pasted.
fn strip_harness_blocks(text: &str) -> String {
    const OPEN: &str = "<context-update>";
    const CLOSE: &str = "</context-update>";
    let mut text = text
        .strip_prefix("<plan_mode>The session is in plan mode")
        .and_then(|rest| rest.split_once("</plan_mode>"))
        .map_or(text, |(_, after)| after)
        .trim();
    loop {
        let after = text
            .strip_prefix(OPEN)
            .and_then(|rest| rest.split_once(CLOSE));
        let before = text
            .strip_suffix(CLOSE)
            .and_then(|rest| rest.rsplit_once(OPEN));
        text = match (after, before) {
            (Some((_, after)), _) => after.trim(),
            (None, Some((before, _))) => before.trim(),
            (None, None) => return text.to_owned(),
        };
    }
}

/// Returns the user's own messages from before `cut_at`, oldest first.
///
/// Messages a previous summary carried come first, then each user turn before
/// the cut. Harness-written text and earlier summaries are not user messages.
fn user_messages(history: &History, cut_at: u64) -> Vec<String> {
    let mut entries: Vec<String> = Vec::new();
    for (index, turn) in history.turns().iter().enumerate() {
        if turn.seq >= cut_at {
            break;
        }
        if turn.role != Role::User {
            continue;
        }
        let text = turn.text();
        if is_checkpoint(&text) {
            if index == 0 {
                entries.extend(checkpoint_messages(&text));
            }
            continue;
        }
        if text.starts_with("<harness_check>") {
            continue;
        }
        let text = strip_harness_blocks(&text);
        if !text.is_empty() {
            entries.push(text);
        }
    }
    entries
}

/// One carried message as it stands in the block.
fn carried_entry(message: &str) -> String {
    format!("<message>\n{}{ENTRY_END}", marks_kept(message, true))
}

/// Renders the body of a `<user-messages>` block of at most `budget` bytes, at four bytes
/// a token: a table of numbers has half as many or less, and takes its room by tokens.
///
/// What the user asked first and what they asked last decide what the work is, so
/// those two are kept whole and share the budget when they do not both fit. Half of it
/// is for the others first, the newest before the older: a rule stated in two lines
/// between two pasted files is worth more than another page of the files. One that is
/// cut keeps its start and its end, and `store` says where the rest can be read.
fn carry(
    messages: &[String],
    budget: usize,
    store: &mut dyn FnMut(&str) -> Option<String>,
) -> String {
    let weight = |entry: &str| {
        let tokens = crate::tokens::text_tokens(entry.as_bytes());
        usize::try_from(tokens.saturating_mul(4)).unwrap_or(usize::MAX)
    };
    let size = |index: usize| {
        let text = messages.get(index);
        text.map_or(0, |text| weight(&carried_entry(text)))
    };
    let last = messages.len().saturating_sub(1);
    // One line may say how many were left out.
    let mut room = budget.saturating_sub(40);
    // What each of the others is sure of: all of a short one, and a part of a long one.
    let mut sure = vec![0_usize; messages.len()];
    let mut free = room / 2;
    for index in (1..last).rev() {
        let part = size(index).min(CARRIED_PART_BYTES);
        if part > free {
            break;
        }
        free = free.saturating_sub(part);
        if let Some(sure) = sure.get_mut(index) {
            *sure = part;
        }
    }
    let mut kept: Vec<Option<String>> = vec![None; messages.len()];
    // Last, first, then backwards from there.
    for index in [last, 0].into_iter().chain((1..last).rev()) {
        let (Some(text), Some(None)) = (messages.get(index), kept.get(index)) else {
            continue;
        };
        if let Some(sure) = sure.get_mut(index) {
            *sure = 0;
        }
        let others = sure
            .iter()
            .fold(0_usize, |sum, sure| sum.saturating_add(*sure));
        let left = room.saturating_sub(others);
        // The newest leaves the first a quarter, or what it needs up to half of it.
        let share = if index == last && last > 0 {
            let needs = size(last);
            let most = left.saturating_sub(left / 4);
            if needs <= most {
                needs
            } else {
                left.saturating_sub(size(0).min(left / 2))
            }
        } else {
            left
        };
        let entry = if size(index) <= share {
            carried_entry(text)
        } else if share >= CARRIED_PART_BYTES {
            let most = if index == 0 || index == last {
                share
            } else {
                CARRIED_PART_BYTES
            };
            let bytes = bytes_of(text, (most as u64 / 4).saturating_sub(MARKER_TOKENS));
            carried_entry(&cut_message(text, bytes, store))
        } else {
            continue;
        };
        room = room.saturating_sub(weight(&entry));
        if let Some(slot) = kept.get_mut(index) {
            *slot = Some(entry);
        }
    }
    let mut out = String::with_capacity(budget.saturating_sub(room).saturating_add(64));
    let mut omitted = 0_usize;
    for entry in kept.into_iter().chain([Some(String::new())]) {
        let Some(entry) = entry else {
            omitted = omitted.saturating_add(1);
            continue;
        };
        if omitted > 0 {
            let _ = writeln!(out, "[{omitted} user messages omitted here]");
            omitted = 0;
        }
        out.push_str(&entry);
    }
    out
}

/// Tokens of the line that stands in the place of what was cut out.
const MARKER_TOKENS: u64 = 64;

/// Stands in the place of what was cut out of a text, before its handle.
const STORED: &str = "; all of it is stored, read it with read_tool_result, handle ";

/// Cuts the middle out of a message so that its entry takes at most `bytes`, and
/// says how much that was and where it can be read.
///
/// One that was cut before keeps the handle it has: what is here is not all of it.
fn cut_message(text: &str, bytes: usize, store: &mut dyn FnMut(&str) -> Option<String>) -> String {
    let before = text.split_once(STORED).and_then(|(head, rest)| {
        let (handle, _) = rest.split_once(']')?;
        let (_, count) = head.rsplit_once("\n[")?;
        let count: usize = count.strip_suffix(" characters left out")?.parse().ok()?;
        (!rest.contains(STORED)).then(|| (handle.to_owned(), count, head.len()))
    });
    let Some((handle, count, at)) = before else {
        return cut_text(text, bytes, store);
    };
    let cut = cut_with(text, bytes, count, &format!("{STORED}{handle}"));
    // The first cut stands in the part that is left out now, unless it was near an end.
    if cut.matches(STORED).count() == 1 && at > 0 {
        cut
    } else {
        cut_text(text, bytes, store)
    }
}

/// Cuts the middle out of any text, as [`cut_message`] does, and stores it as it is.
fn cut_text(text: &str, bytes: usize, store: &mut dyn FnMut(&str) -> Option<String>) -> String {
    let place = store(text).map_or_else(String::new, |handle| format!("{STORED}{handle}"));
    cut_with(text, bytes, 0, &place)
}

/// Leaves out the middle of `text`, and says so with what was left out `before`.
fn cut_with(text: &str, bytes: usize, before: usize, place: &str) -> String {
    // The marker with the longest number it can hold.
    let marker = |left_out: usize| format!("\n[{left_out} characters left out{place}]\n");
    let around = carried_entry(&marker(text.len().saturating_add(before))).len();
    let half = bytes.saturating_sub(around) / 2;
    let mut head = half.min(text.len());
    while !text.is_char_boundary(head) {
        head = head.saturating_sub(1);
    }
    let mut tail = text.len().saturating_sub(half).max(head);
    while !text.is_char_boundary(tail) {
        tail = tail.saturating_add(1);
    }
    let left_out = text[head..tail].chars().count().saturating_add(before);
    format!("{}{}{}", &text[..head], marker(left_out), &text[tail..])
}

/// Returns the user's own messages from before `cut_at` as a compaction carries
/// them, without storing what does not fit.
#[must_use]
pub fn carried_user_messages(history: &History, cut_at: u64) -> String {
    carry(
        &user_messages(history, cut_at),
        CARRIED_MESSAGES_BYTES,
        &mut |_| None,
    )
}

/// Keeps the first and last halves of `keep` characters of `text`, with a
/// marker naming how many characters were left out between them.
#[must_use]
pub fn clip_middle(text: &str, keep: usize) -> String {
    let total = text.chars().count();
    if total <= keep {
        return text.to_owned();
    }
    let head = keep / 2;
    let tail = keep.saturating_sub(head);
    let byte_at = |chars: usize| {
        text.char_indices()
            .nth(chars)
            .map_or(text.len(), |(at, _)| at)
    };
    format!(
        "{}\n[{} characters left out]\n{}",
        &text[..byte_at(head)],
        total.saturating_sub(keep),
        &text[byte_at(total.saturating_sub(tail))..]
    )
}

/// Renders turns as text, one item per part, for a summary that cannot keep
/// them as messages.
///
/// Reasoning is left out; tool results are clipped to their first and last
/// thousand characters and call arguments to 300 characters.
#[must_use]
pub fn render_recent_context(turns: &[Turn]) -> String {
    transcript_items(
        turns,
        Detail {
            results: Results::Clipped(RECENT_RESULT_CHARS),
            argument_chars: Some(RECENT_ARGUMENT_CHARS),
            text_only: false,
            marked: true,
        },
    )
    .concat()
}

/// Renders each part of `turns` as one newline-ended item at `detail`.
fn transcript_items(turns: &[Turn], detail: Detail) -> Vec<String> {
    let mut items = Vec::new();
    for turn in turns {
        let mut tool = "";
        for part in &turn.parts {
            let item = match part {
                ContentPart::Text { text } if detail.marked && turn.role == Role::User => {
                    Some(format!("{MARKED_USER}{}", carried_entry(text)))
                }
                ContentPart::Text { text } => Some(format!("{}: {text}\n", turn.role.as_str())),
                ContentPart::ToolCall { .. }
                | ContentPart::ToolResult { .. }
                | ContentPart::Image { .. }
                    if detail.text_only =>
                {
                    None
                }
                ContentPart::ToolCall {
                    name, arguments, ..
                } => {
                    let arguments = match detail
                        .argument_chars
                        .and_then(|limit| arguments.char_indices().nth(limit))
                    {
                        Some((end, _)) => format!("{}...", &arguments[..end]),
                        None => arguments.clone(),
                    };
                    Some(format!("call {name} {arguments}\n"))
                }
                ContentPart::ToolResult {
                    name,
                    content,
                    is_error,
                    ..
                } => {
                    tool = name;
                    Some(result_item(name, content, *is_error, detail.results))
                }
                ContentPart::Image { .. } => Some(if turn.role == Role::Tool {
                    format!("result {tool}: [image]\n")
                } else {
                    format!("{}: [image]\n", turn.role.as_str())
                }),
                ContentPart::Reasoning { .. } => None,
            };
            items.extend(item);
        }
    }
    items
}

/// Renders one tool result as a transcript item.
fn result_item(name: &str, content: &str, is_error: bool, results: Results) -> String {
    let label = if is_error { "error" } else { "result" };
    let keep = match results {
        Results::Removed => return format!("result {name}: [removed]\n"),
        Results::Whole => usize::MAX,
        Results::Clipped(keep) => keep,
    };
    if name == "skill" && content.len() > crate::prune::MAX_KEPT_SKILL_BYTES {
        let receipt =
            crate::prune::SKILL_RECEIPT.replace("{name}", &crate::prune::skill_name(content, None));
        return format!("{label} skill: {receipt}\n");
    }
    format!("{label} {name}: {}\n", clip_middle(content, keep))
}

/// Rejects a summary that is unusable.
///
/// An empty or trivially short summary means the summarizer failed, and
/// installing it would silently discard the conversation it replaced.
pub fn validate_summary(summary: &str) -> Result<()> {
    let trimmed = summary.trim();
    if trimmed.is_empty() {
        return Err(
            RuneError::new(ErrorCode::InvalidState, "the summarizer returned nothing")
                .with_hint("the previous context was kept"),
        );
    }
    if trimmed.len() < 32 {
        return Err(RuneError::new(
            ErrorCode::InvalidState,
            format!("the summarizer returned only {} bytes", trimmed.len()),
        )
        .with_hint("a summary this short would discard the conversation it replaced"));
    }
    Ok(())
}

/// Outcome of a compaction decision.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Trigger {
    /// The request fits and no compaction is needed.
    NotNeeded,
    /// The request fits but is close to the trigger.
    Approaching,
    /// The request must be compacted before it can be sent.
    Required,
    /// The retained tail alone does not fit, so compaction cannot help.
    Impossible,
}

impl Trigger {
    /// Returns the wire representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotNeeded => "not_needed",
            Self::Approaching => "approaching",
            Self::Required => "required",
            Self::Impossible => "impossible",
        }
    }
}

/// Decides whether a compaction should run.
///
/// The full request drives the trigger; the separately measured retained request
/// determines whether compaction is impossible. Neither estimate includes the
/// future summary, so the caller must check capacity again after installing it.
#[must_use]
pub fn trigger(estimate: &Estimate, retained_estimate: &Estimate, ceiling: u64) -> Trigger {
    match decide_capacity(estimate, retained_estimate, ceiling) {
        CapacityDecision::Fits => Trigger::NotNeeded,
        CapacityDecision::Approaching => Trigger::Approaching,
        CapacityDecision::Compact => Trigger::Required,
        CapacityDecision::OverCapacity => Trigger::Impossible,
    }
}

/// The error returned when compaction cannot make a request fit.
#[must_use]
pub fn cannot_fit_error() -> RuneError {
    RuneError::new(
        ErrorCode::TooLarge,
        "the retained conversation does not fit the context window",
    )
    .with_hint("start a new session, or reduce the size of the last tool result")
}

/// Tracks the effect of compactions on a session.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct CompactionStats {
    /// Compactions performed.
    pub count: u32,
    /// Turns removed in total.
    pub turns_removed: usize,
    /// Usage recorded before the first compaction.
    pub usage_at_last: Option<UsageTotals>,
}

impl CompactionStats {
    /// Records a compaction.
    pub fn record(&mut self, removed: usize) {
        self.count = self.count.saturating_add(1);
        self.turns_removed = self.turns_removed.saturating_add(removed);
    }

    /// Returns true when no compaction has run.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_that_cuts_is_kept_a_tenth_away_from_its_window() {
        let window = |server| ServedWindow {
            server,
            tokens: 4096,
            told: false,
        };
        let ollama = window(rune_net::served::Server::Ollama);
        assert_eq!(ollama.to_fit(), Window(3687));
        let strict = window(rune_net::served::Server::Strict);
        assert_eq!(strict.to_fit(), Window(4096));

        let said = ollama.explain(cannot_fit_error());
        assert!(
            said.message().contains("4096-token window Ollama"),
            "{said}"
        );
        assert!(said.hint().is_some_and(|hint| hint.contains("64000")));
        let other = RuneError::missing_field("task");
        assert_eq!(ollama.explain(other.clone()).message(), other.message());
    }

    #[test]
    fn the_kept_tail_leaves_room_in_a_small_window_and_is_unchanged_in_a_large_one() {
        // A 32k window with an 80% trigger: a 20k tail would sit at the ceiling.
        assert_eq!(kept_tail_tokens(20_000, 25_600), 7_680);
        // A 200k window: the configured tail is the smaller one.
        assert_eq!(kept_tail_tokens(20_000, 160_000), 20_000);
        assert_eq!(kept_tail_tokens(0, 160_000), 0);
    }

    use rune_core::budget::Budget;
    use rune_core::config::Layer;
    use rune_core::id::ToolCallId;

    #[test]
    fn a_learned_bound_lowers_or_supplies_the_window_of_its_model() {
        let mut history = History::new();
        assert_eq!(
            bounded_window(Window(200_000), &history, "m"),
            Window(200_000)
        );
        history.learn_window_bound("m", 8_000);
        assert_eq!(
            bounded_window(Window(200_000), &history, "m"),
            Window(8_000)
        );
        assert_eq!(bounded_window(Window(4_000), &history, "m"), Window(4_000));
        assert_eq!(bounded_window(Window(0), &history, "m"), Window(8_000));
        assert_eq!(bounded_window(Window(0), &history, "other"), Window(0));
    }

    fn call(id: &str) -> ContentPart {
        ContentPart::ToolCall {
            id: ToolCallId::new(id).expect("id"),
            name: "read_file".to_owned(),
            arguments: "{}".to_owned(),
        }
    }

    fn result(id: &str) -> ContentPart {
        ContentPart::ToolResult {
            id: ToolCallId::new(id).expect("id"),
            name: "read_file".to_owned(),
            content: "contents".to_owned(),
            is_error: false,
        }
    }

    /// Limits that keep only the newest exchange.
    fn keep_none() -> BudgetSet {
        let mut limits = BudgetSet::new();
        limits
            .set(
                LimitName::CompactionKeepTokens,
                Budget::Bounded(0),
                Layer::CommandLine,
            )
            .expect("keep");
        limits
    }

    /// Builds a history with several tool exchanges.
    fn long_history() -> History {
        let mut history = History::new();
        for index in 0..12 {
            history.push_user(format!("question {index}"));
            history.push_assistant(vec![call(&format!("c{index}"))]);
            history.push_tool_results(vec![result(&format!("c{index}"))]);
            history.push_assistant(vec![ContentPart::Text {
                text: format!("answer {index}"),
            }]);
        }
        history
    }

    #[test]
    fn a_conversation_of_multi_step_prompts_can_be_compacted() {
        // Every prompt took two tool steps, so no user turn falls among the
        // few most recent turns. The cut must still be found.
        let mut history = History::new();
        for index in 0..30 {
            history.push_user(format!("question {index}"));
            for step in 0..2 {
                let id = format!("c{index}-{step}");
                history.push_assistant(vec![call(&id)]);
                history.push_tool_results(vec![result(&id)]);
            }
            history.push_assistant(vec![ContentPart::Text {
                text: format!("answer {index}"),
            }]);
        }
        let plan = plan(&history, &keep_none()).expect("a plan");
        let cut = history
            .turns()
            .iter()
            .find(|turn| turn.seq == plan.cut_at)
            .expect("present");
        assert_eq!(cut.role, Role::User);
        // The newest prompt: its question, two calls with results, the answer.
        assert_eq!(plan.kept_turns, 6);

        apply(&mut history, &plan, "what happened so far");
        history.validate().expect("still valid");
    }

    #[test]
    fn a_short_history_has_nothing_to_compact() {
        let mut history = History::new();
        history.push_user("only");
        assert!(plan(&history, &keep_none()).is_none());
    }

    #[test]
    fn a_long_history_produces_a_plan() {
        let history = long_history();
        let plan = plan(&history, &keep_none()).expect("a plan");
        assert!(plan.removed_turns > 0);
        assert!(plan.kept_turns > 0);
        assert!(plan.removed_bytes > 0);
    }

    #[test]
    fn the_plan_cuts_on_a_user_turn() {
        let history = long_history();
        let plan = plan(&history, &keep_none()).expect("a plan");
        let turn = history
            .turns()
            .iter()
            .find(|turn| turn.seq == plan.cut_at)
            .expect("present");
        // Cutting elsewhere would leave a tool result without its call.
        assert_eq!(turn.role, Role::User);
    }

    #[test]
    fn applying_a_summary_leaves_a_valid_history() {
        let mut history = long_history();
        let plan = plan(&history, &keep_none()).expect("a plan");
        let removed = apply(&mut history, &plan, "what happened so far");
        assert_eq!(removed, plan.removed_turns);
        history.validate().expect("still valid");
    }

    #[test]
    fn the_summary_is_the_first_turn_after_compaction() {
        let mut history = long_history();
        let plan = plan(&history, &keep_none()).expect("a plan");
        apply(&mut history, &plan, "the summary");
        let first = history.turns().first().expect("a turn");
        assert!(first.text().contains("the summary"));
    }

    #[test]
    fn compaction_preserves_every_recent_turn() {
        let mut history = long_history();
        let last_text = history.turns().last().expect("a turn").text();
        let plan = plan(&history, &keep_none()).expect("a plan");
        apply(&mut history, &plan, "summary");
        let texts: Vec<String> = history.turns().iter().map(Turn::text).collect();
        assert!(
            texts.iter().any(|text| text == &last_text),
            "the most recent turn was dropped"
        );
    }

    #[test]
    fn a_failed_summary_is_rejected_before_it_is_installed() {
        // An empty summary means the summarizer failed. Installing it would
        // discard the conversation it replaced.
        assert!(validate_summary("").is_err());
        assert!(validate_summary("   ").is_err());
        assert!(validate_summary("too short").is_err());
        assert!(validate_summary(&"x".repeat(64)).is_ok());
    }

    #[test]
    fn a_rejected_summary_leaves_the_history_untouched() {
        let history = long_history();
        let before = history.len();
        let plan = plan(&history, &keep_none()).expect("a plan");
        let summary = "";
        assert!(validate_summary(summary).is_err());
        // Because validation happens first, apply is never reached.
        assert_eq!(history.len(), before);
        assert!(plan.removed_turns > 0);
    }

    #[test]
    fn the_summary_request_contains_only_the_removed_prefix() {
        let history = long_history();
        let plan = plan(&history, &keep_none()).expect("a plan");
        let request = render_summary_request(&history, &plan);
        assert!(request.contains(CHECKPOINT_OPENING));

        let kept: Vec<String> = history
            .turns()
            .iter()
            .filter(|turn| turn.seq >= plan.cut_at)
            .map(Turn::text)
            .collect();
        for text in kept {
            if text.is_empty() {
                continue;
            }
            assert!(
                !request.contains(&text),
                "the request included content being retained: {text}"
            );
        }
    }

    #[test]
    fn the_summary_request_includes_tool_activity() {
        let history = long_history();
        let plan = plan(&history, &keep_none()).expect("a plan");
        let request = render_summary_request(&history, &plan);
        assert!(request.contains("calls read_file"), "{request}");
    }

    #[test]
    fn the_removed_percentage_is_computed() {
        let plan = Plan {
            cut_at: 5,
            removed_turns: 4,
            kept_turns: 2,
            removed_bytes: 750,
            signed: false,
            carried_bytes: CARRIED_MESSAGES_BYTES,
            recent_tokens: u64::MAX,
        };
        assert_eq!(plan.removed_percent(1000), 75);
        assert_eq!(plan.removed_percent(0), 0);
    }

    #[test]
    fn the_trigger_maps_from_the_capacity_decision() {
        let ceiling = 800;
        assert_eq!(
            trigger(
                &Estimate::new(0, 10, 1000),
                &Estimate::new(0, 10, 1000),
                ceiling
            ),
            Trigger::NotNeeded
        );
        assert_eq!(
            trigger(
                &Estimate::new(0, 800, 1000),
                &Estimate::new(0, 800, 1000),
                ceiling
            ),
            Trigger::Required
        );
        assert_eq!(
            trigger(
                &Estimate::new(0, 1200, 1000),
                &Estimate::new(0, 1200, 1000),
                ceiling
            ),
            Trigger::Impossible
        );
        assert_eq!(
            trigger(
                &Estimate::new(0, 1200, 1000),
                &Estimate::new(0, 100, 1000),
                ceiling
            ),
            Trigger::Required
        );
    }

    #[test]
    fn triggers_have_distinct_names() {
        let all = [
            Trigger::NotNeeded,
            Trigger::Approaching,
            Trigger::Required,
            Trigger::Impossible,
        ];
        let mut seen = std::collections::HashSet::new();
        for trigger in all {
            assert!(seen.insert(trigger.as_str()), "duplicate {trigger:?}");
        }
    }

    #[test]
    fn the_cannot_fit_error_names_a_remedy() {
        let err = cannot_fit_error();
        assert_eq!(err.code(), ErrorCode::TooLarge);
        assert!(err.detail().hint.is_some());
    }

    #[test]
    fn compaction_statistics_accumulate() {
        let mut stats = CompactionStats::default();
        assert!(stats.is_empty());
        stats.record(4);
        stats.record(3);
        assert_eq!(stats.count, 2);
        assert_eq!(stats.turns_removed, 7);
        assert!(!stats.is_empty());
    }

    #[test]
    fn pinned_constraints_survive_repeated_compaction_without_summary_help() {
        let constraints = [
            "Do not add dependencies.",
            "Keep café and 日本語 text unchanged.\nPreserve \\\"quotes\\\".",
            "  Never commit, push, or stash.  ",
        ];
        let mut history = long_history();
        assert!(
            history.pinned_constraints().is_empty(),
            "ordinary user and tool content is not pinned"
        );
        for text in constraints {
            assert!(history.pin_constraint(text).expect("pin"));
            assert!(!history.pin_constraint(text).expect("duplicate"));
        }
        assert!(history.pin_constraint(" \n ").is_err());
        for _ in 0..3 {
            let plan = plan(&history, &keep_none()).expect("plan");
            let request = render_summary_request(&history, &plan);
            for text in constraints {
                assert!(
                    request.contains(text),
                    "summarizer also receives exact pins"
                );
            }
            apply(
                &mut history,
                &plan,
                "A summary that omits every user constraint.",
            );
            history.validate().expect("valid history");
            let messages = history.to_messages();
            let pinned = messages.first().expect("pins");
            assert_eq!(pinned.role, Role::User);
            for text in constraints {
                assert!(pinned.parts.iter().any(|part| part.as_text() == Some(text)));
            }
            for index in 0..6 {
                history.push_user(format!("new question {index}"));
                history.push_assistant(vec![ContentPart::Text {
                    text: "new answer".to_owned(),
                }]);
            }
        }
        let json = serde_json::to_vec(&history).expect("serialize");
        let restored: History = serde_json::from_slice(&json).expect("restore");
        assert_eq!(restored.pinned_constraints(), constraints);
        assert_eq!(restored.branch_at(1).pinned_constraints(), constraints);
        assert!(History::new().pinned_constraints().is_empty());
    }

    #[test]
    fn compaction_can_run_repeatedly() {
        let mut history = long_history();
        for _ in 0..3 {
            let Some(plan) = plan(&history, &keep_none()) else {
                break;
            };
            apply(&mut history, &plan, &format!("summary at {}", plan.cut_at));
            history.validate().expect("valid after compaction");
        }
        // The history stays valid and never becomes empty.
        assert!(!history.is_empty());
    }

    /// A reply in the checkpoint shape.
    const CHECKPOINT_REPLY: &str = "## Goal\n- answer the questions\n## Constraints\n- none\n## Decisions\n- none\n## State\n### Done\n- the earlier questions were answered from file contents\n### In progress\n- none\n### Blocked\n- none\n## Next steps\n- answer the newest question\n## Files that matter\n- none\n## Facts to keep\n- none";

    /// Answers requests in order from `replies`, each a text and a finish
    /// reason, and keeps every request body.
    struct ReplyFetch {
        replies: std::sync::Mutex<std::collections::VecDeque<(String, &'static str)>>,
        bodies: std::sync::Mutex<Vec<serde_json::Value>>,
    }

    impl ReplyFetch {
        fn new(replies: &[(&str, &'static str)]) -> Self {
            Self {
                replies: std::sync::Mutex::new(
                    replies
                        .iter()
                        .map(|(text, finish)| ((*text).to_owned(), *finish))
                        .collect(),
                ),
                bodies: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn bodies(&self) -> Vec<serde_json::Value> {
            self.bodies.lock().expect("bodies").clone()
        }
    }

    impl Fetch for ReplyFetch {
        fn send(
            &self,
            request: rune_net::fetch::FetchRequest,
        ) -> rune_net::error::NetResult<rune_net::fetch::FetchResponse> {
            self.bodies
                .lock()
                .expect("bodies")
                .push(serde_json::from_slice(&request.body).expect("request JSON"));
            let (text, finish) = self
                .replies
                .lock()
                .expect("replies")
                .pop_front()
                .expect("a scripted reply");
            let chunk = serde_json::json!({
                "choices": [{"delta": {"content": text}, "finish_reason": finish}]
            });
            let body = format!("data: {chunk}\n\ndata: [DONE]\n\n");
            Ok(rune_net::fetch::FetchResponse {
                status: 200,
                content_type: "text/event-stream".to_owned(),
                retry_after: None,
                retry_after_ms: None,
                date: None,
                should_retry: None,
                location: None,
                body: Box::new(std::io::Cursor::new(body.into_bytes())),
            })
        }
    }

    fn short_history() -> History {
        let mut history = History::new();
        for index in 0..3 {
            history.push_user(format!("question {index}"));
            history.push_assistant(vec![ContentPart::Text {
                text: format!("answer {index}"),
            }]);
        }
        history
    }

    /// Compacts a short history with `fetch` as the summarizer.
    fn compact_with(fetch: &ReplyFetch) -> (History, History, Result<CompactionReport>) {
        let host = SummaryHost::new();
        let mut history = short_history();
        let before = history.clone();
        let cut = plan(&history, &host.limits()).expect("a plan");
        let result = compact(&mut history, &cut, &host, fetch, None, &|| false);
        (before, history, result)
    }

    const NO_HEADINGS: &str = "Here is what happened so far, without any headings.";

    #[test]
    fn an_invalid_reply_gets_one_nudge() {
        let fetch = ReplyFetch::new(&[(NO_HEADINGS, "stop"), (CHECKPOINT_REPLY, "stop")]);
        let (_, history, result) = compact_with(&fetch);
        result.expect("the second reply is a checkpoint");
        let bodies = fetch.bodies();
        assert_eq!(bodies.len(), 2);
        let first = bodies[0]["messages"].as_array().expect("messages");
        let second = bodies[1]["messages"].as_array().expect("messages");
        assert_eq!(second.len(), first.len() + 2);
        assert_eq!(second[..first.len()], first[..]);
        assert_eq!(second[first.len()]["role"], "assistant");
        assert_eq!(second[first.len()]["content"], NO_HEADINGS);
        assert_eq!(second[first.len() + 1]["role"], "user");
        assert_eq!(second[first.len() + 1]["content"], CHECKPOINT_NUDGE);
        let text = history.turns()[0].text();
        assert!(text.contains("<summary>\n## Goal\n"), "{text}");
    }

    #[test]
    fn a_free_form_reply_is_kept_after_a_failed_nudge() {
        let free_form = "The questions were answered; continue with the newest one.";
        let fetch = ReplyFetch::new(&[(NO_HEADINGS, "stop"), (free_form, "stop")]);
        let (_, history, result) = compact_with(&fetch);
        result.expect("a usable free-form reply");
        assert_eq!(fetch.bodies().len(), 2);
        let text = history.turns()[0].text();
        assert!(
            text.contains(&format!("<summary>\n{free_form}\n</summary>")),
            "{text}"
        );
    }

    #[test]
    fn a_rejected_summary_still_reports_what_it_used() {
        let fetch = ReplyFetch::new(&[("no headings here", "stop"), ("still none", "stop")]);
        let host = SummaryHost::new();
        let mut history = short_history();
        let cut = plan(&history, &host.limits()).expect("a plan");
        compact(&mut history, &cut, &host, &fetch, None, &|| false).expect_err("nothing usable");
        assert_eq!(*host.abandoned.lock().expect("abandoned"), 1);

        let fetch = ReplyFetch::new(&[(CHECKPOINT_REPLY, "stop")]);
        let mut history = short_history();
        compact(&mut history, &cut, &host, &fetch, None, &|| false).expect("compacts");
        assert_eq!(*host.abandoned.lock().expect("abandoned"), 1);
    }

    #[test]
    fn a_short_reply_after_the_nudge_leaves_the_history_unchanged() {
        let fetch = ReplyFetch::new(&[("no headings here", "stop"), ("still none", "stop")]);
        let (before, history, result) = compact_with(&fetch);
        let err = result.expect_err("nothing usable");
        assert_eq!(
            err.message(),
            "compaction produced nothing usable: the summarizer did not return a checkpoint"
        );
        assert_eq!(fetch.bodies().len(), 2);
        assert_eq!(history.turns(), before.turns());
    }

    #[test]
    fn a_reply_cut_at_the_output_limit_is_never_kept() {
        let fetch = ReplyFetch::new(&[(CHECKPOINT_REPLY, "length"), (CHECKPOINT_REPLY, "length")]);
        let (before, history, result) = compact_with(&fetch);
        let err = result.expect_err("a cut reply is refused");
        assert!(err.message().contains("token limit"), "{}", err.message());
        assert_eq!(fetch.bodies().len(), 2);
        assert_eq!(history.turns(), before.turns());
    }

    /// Returns the text of the last user message of a summarizer request body.
    /// A history with one large tool result per exchange, and a long argument.
    fn wide_history() -> History {
        let payload = "payload ".repeat(1_000);
        let mut history = History::new();
        for index in 0..5 {
            let id = ToolCallId::new(format!("c{index}")).expect("id");
            history.push_user(format!("question {index}"));
            history.push_assistant(vec![ContentPart::ToolCall {
                id: id.clone(),
                name: "lookup".to_owned(),
                arguments: "a".repeat(400),
            }]);
            history.push_tool_results(vec![ContentPart::ToolResult {
                id,
                name: "lookup".to_owned(),
                content: payload.clone(),
                is_error: false,
            }]);
            history.push_assistant(vec![ContentPart::Text {
                text: format!("answer {index}"),
            }]);
        }
        history
    }

    /// The smallest window in which a summary request has `room` for what it asks about.
    fn window_with(room: u64) -> u64 {
        let small = room.saturating_mul(4).div_ceil(3);
        if small / 4 < SUMMARY_OUTPUT_TOKENS {
            small
        } else {
            room.saturating_add(SUMMARY_OUTPUT_TOKENS)
        }
    }

    fn transcript_at(history: &History, window: u64) -> String {
        standalone_request(history, false, "m", window).messages[0].text()
    }

    #[test]
    fn standalone_levels_shrink_in_order() {
        let history = wide_history();
        let whole = transcript_at(&history, 0);
        assert!(whole.starts_with("<transcript>\nuser: question 0\ncall lookup "));
        assert!(whole.ends_with("assistant: answer 4\n</transcript>"));
        assert!(whole.contains(&"payload ".repeat(1_000)));
        assert!(whole.contains(&"a".repeat(400)));

        let clipped = transcript_at(&history, window_with(4_000));
        assert!(clipped.contains("characters left out"));
        assert!(clipped.contains(&"a".repeat(400)));

        let removed = transcript_at(&history, window_with(1_000));
        assert!(removed.contains("result lookup: [removed]"));
        assert!(!removed.contains("payload"));
        assert!(!removed.contains(&"a".repeat(301)));
        assert!(removed.contains(&format!("{}...", "a".repeat(300))));

        let text = transcript_at(&history, window_with(460));
        assert!(text.contains("assistant: answer 4"));
        assert!(!text.contains("call lookup"));
        assert!(!text.contains("[removed]"));
        assert!(!text.contains("[earlier conversation omitted]"));
    }

    #[test]
    fn the_oldest_items_go_when_text_alone_is_too_large() {
        let mut history = History::new();
        for index in 0..200 {
            history.push_user(format!("question {index} {}", "x".repeat(200)));
            history.push_assistant(vec![ContentPart::Text {
                text: format!("answer {index}"),
            }]);
        }
        let window = window_with(1_000);
        let request = standalone_request(&history, false, "m", window);
        let text = request.messages[0].text();
        assert!(text.starts_with("<transcript>\n[earlier conversation omitted]\n"));
        assert!(text.contains("answer 199"));
        assert!(!text.contains("question 0 "));
        let tokens = wire_tokens(&request.instructions) + wire_tokens(&text);
        assert!(tokens <= 1_000);
    }

    #[test]
    fn a_single_huge_message_is_clipped_rather_than_dropped() {
        let mut history = History::new();
        history.push_user(format!("start {} end", "x".repeat(100_000)));
        let window = window_with(2_000);
        let request = standalone_request(&history, false, "m", window);
        let text = request.messages[0].text();
        assert!(text.contains("user: start"));
        assert!(text.contains("characters left out"));
        assert!(text.ends_with("end\n</transcript>"));
        let tokens = wire_tokens(&request.instructions) + wire_tokens(&text);
        assert!(tokens <= 2_000);
    }

    #[test]
    fn the_standalone_summary_carries_no_markers() {
        let request = standalone_request(&wide_history(), false, "claude-sonnet-4-6", 0);
        let body = rune_net::anthropic::Anthropic
            .build_request(&request)
            .expect("body")
            .to_string();
        assert!(!body.contains("cache_control"));
        assert!(body.contains("<transcript>"));
        assert_eq!(request.max_output_tokens, Some(SUMMARY_OUTPUT_TOKENS));
        assert!(request.tools.is_empty());
    }

    #[test]
    fn an_overflow_always_summarizes_a_transcript() {
        let mut host = SummaryHost::new();
        host.window = Some(1_000_000);
        let fetch = ReplyFetch::new(&[(CHECKPOINT_REPLY, "stop")]);
        let mut history = short_history();
        assert!(compact_now(&mut history, &host, &fetch, 100).expect("compacts"));
        let bodies = fetch.bodies();
        assert_eq!(bodies.len(), 1);
        assert!(
            bodies[0]["messages"][0]["content"]
                .as_str()
                .expect("instructions")
                .starts_with(STANDALONE_PREFIX)
        );
        assert!(
            bodies[0]["messages"][1]["content"]
                .as_str()
                .expect("transcript")
                .starts_with("<transcript>\n")
        );
        assert!(body_has_no_tools(&bodies[0]));
    }

    #[test]
    fn pre_compact_hears_whether_a_compaction_was_asked_for() {
        let mut host = SummaryHost::new();
        host.window = Some(1_000_000);
        let fetch = ReplyFetch::new(&[(CHECKPOINT_REPLY, "stop"), (CHECKPOINT_REPLY, "stop")]);
        let mut history = short_history();
        let cut = plan(&history, &host.limits()).expect("a plan");
        compact(&mut history, &cut, &host, &fetch, None, &|| false).expect("compacts");
        let mut history = short_history();
        assert!(compact_now(&mut history, &host, &fetch, 100).expect("compacts"));
        assert_eq!(
            *host.pre_compact.lock().expect("pre compact"),
            [false, true]
        );
    }

    fn body_has_no_tools(body: &serde_json::Value) -> bool {
        body.get("tools").is_none()
    }

    #[test]
    fn the_compaction_model_is_used_for_a_standalone_summary() {
        let mut host = SummaryHost::new();
        host.compaction_model = Some("small/model".to_owned());
        let fetch = ReplyFetch::new(&[(CHECKPOINT_REPLY, "stop")]);
        let mut history = short_history();
        let cut = plan(&history, &host.limits()).expect("a plan");
        compact(&mut history, &cut, &host, &fetch, None, &|| false).expect("compacts");
        assert_eq!(fetch.bodies()[0]["model"], "small/model");
    }

    #[test]
    fn a_conversation_with_an_unknown_window_is_summarized_as_it_was_sent() {
        let host = SummaryHost::new();
        let fetch = ReplyFetch::new(&[(CHECKPOINT_REPLY, "stop")]);
        let mut history = short_history();
        let first = history.turns()[0].text();
        let cut = plan(&history, &host.limits()).expect("a plan");
        compact(&mut history, &cut, &host, &fetch, None, &|| false).expect("compacts");
        let body = &fetch.bodies()[0];
        assert!(!body.to_string().contains(STANDALONE_PREFIX), "{body}");
        let messages = body["messages"].as_array().expect("messages");
        assert!(
            messages.iter().any(|message| message["content"] == *first),
            "{body}"
        );
    }

    #[test]
    fn a_failed_compaction_model_is_named_and_changes_nothing() {
        struct Refusing;
        impl Fetch for Refusing {
            fn send(
                &self,
                _request: rune_net::fetch::FetchRequest,
            ) -> rune_net::error::NetResult<rune_net::fetch::FetchResponse> {
                Ok(rune_net::fetch::FetchResponse {
                    status: 404,
                    content_type: "application/json".to_owned(),
                    retry_after: None,
                    retry_after_ms: None,
                    date: None,
                    should_retry: None,
                    location: None,
                    body: Box::new(std::io::Cursor::new(
                        br#"{"error":{"message":"model not found"}}"#.to_vec(),
                    )),
                })
            }
        }
        let mut host = SummaryHost::new();
        host.compaction_model = Some("small/model".to_owned());
        let mut history = short_history();
        let before = history.clone();
        let cut = plan(&history, &host.limits()).expect("a plan");
        let err = compact(&mut history, &cut, &host, &Refusing, None, &|| false)
            .expect_err("the model is refused");
        assert!(err.to_string().contains("small/model"), "{err}");
        assert_eq!(history.turns(), before.turns());
    }

    #[test]
    fn a_second_compaction_asks_for_an_update() {
        let mut host = SummaryHost::new();
        host.compaction_model = Some("small/model".to_owned());
        let fetch = ReplyFetch::new(&[(CHECKPOINT_REPLY, "stop"), (CHECKPOINT_REPLY, "stop")]);
        let mut history = short_history();
        assert!(!starts_with_checkpoint(&history));
        let first = plan(&history, &host.limits()).expect("a plan");
        compact(&mut history, &first, &host, &fetch, None, &|| false).expect("first compaction");
        assert!(starts_with_checkpoint(&history));

        history.push_user("question 3");
        history.push_assistant(vec![ContentPart::Text {
            text: "answer 3".to_owned(),
        }]);
        let second = plan(&history, &host.limits()).expect("a second plan");
        compact(&mut history, &second, &host, &fetch, None, &|| false).expect("second compaction");

        let bodies = fetch.bodies();
        assert_eq!(bodies.len(), 2);
        let opening = |body: &serde_json::Value| {
            assert_eq!(body["messages"][0]["role"], "system");
            let system = body["messages"][0]["content"]
                .as_str()
                .expect("system text");
            let (prefix, instruction) = system.split_once("\n\n").expect("two paragraphs");
            assert_eq!(prefix, STANDALONE_PREFIX);
            instruction.to_owned()
        };
        assert!(opening(&bodies[0]).starts_with(CHECKPOINT_OPENING));
        assert!(opening(&bodies[1]).starts_with(CHECKPOINT_UPDATE_OPENING));

        let mut quoted = History::new();
        quoted.push_user("what does <conversation-checkpoint> mean");
        assert!(!starts_with_checkpoint(&quoted));
        let mut assistant_first = History::new();
        assistant_first.push_assistant(vec![ContentPart::Text {
            text: "<conversation-checkpoint>".to_owned(),
        }]);
        assert!(!starts_with_checkpoint(&assistant_first));
    }

    #[test]
    fn user_messages_survive_two_compactions() {
        let host = SummaryHost::new();
        let fetch = ReplyFetch::new(&[(CHECKPOINT_REPLY, "stop"), (CHECKPOINT_REPLY, "stop")]);
        let mut history = short_history();
        let first = plan(&history, &host.limits()).expect("a plan");
        compact(&mut history, &first, &host, &fetch, None, &|| false).expect("first compaction");

        history.push_user("question 3");
        history.push_assistant(vec![ContentPart::Text {
            text: "answer 3".to_owned(),
        }]);
        let second = plan(&history, &host.limits()).expect("a second plan");
        compact(&mut history, &second, &host, &fetch, None, &|| false).expect("second compaction");

        let text = user_text(&history);
        assert_eq!(
            text.matches("<conversation-checkpoint>").count(),
            1,
            "{text}"
        );
        assert!(
            text.contains(
                "<user-messages>\n<message>\nquestion 0\n</message>\n<message>\nquestion 1\n</message>\n<message>\nquestion 2\n</message>\n</user-messages>\n"
            ),
            "{text}"
        );
        assert_eq!(history.turns()[1].text(), "question 3");
        history.validate().expect("valid after two compactions");
    }

    #[test]
    fn the_instructions_stay_under_1400_bytes() {
        let first = checkpoint_instruction(false);
        let update = checkpoint_instruction(true);
        assert_eq!(first.len(), 967);
        assert_eq!(update.len(), 1216);
        assert!(first.len() < 1400 && update.len() < 1400);
        let literal = "Write a checkpoint of the conversation above so the work can continue after older messages are removed. Reply with text only and call no tools. Use exactly these headings, in this order:

## Goal
## Constraints
## Decisions
## State
### Done
### In progress
### Blocked
## Next steps
## Files that matter
## Facts to keep

Under each heading write short one-line bullets, or \"- none\". Goal: what the user wants, in their words. Constraints: requirements and limits the user set. Decisions: choices made and why. State: finished work, work underway, and anything blocked with its exact error. Next steps: the next actions, in order. Files that matter: at most 15 paths, each with why it matters. Facts to keep: findings that would be costly to rediscover.

Copy file paths, symbols, commands, error messages and identifiers exactly. Leave out instruction files, the environment and tool descriptions: they are supplied again. Do not mention summarising or checkpoints.";
        assert_eq!(first, literal);
        assert!(update.starts_with(CHECKPOINT_UPDATE_OPENING));
        assert!(update.ends_with(CHECKPOINT_TEMPLATE));
    }

    #[test]
    fn a_checkpoint_needs_three_headings_and_200_bytes() {
        assert!(validate_checkpoint(CHECKPOINT_REPLY));
        let short = "## Goal\n- fix it\n## State\n- open\n## Next steps\n- test";
        let padded = format!("{short}\n{}", "- detail\n".repeat(20));
        assert!(validate_checkpoint(&padded));
        let three_headings = format!("{short}\n{}", "x".repeat(150 - short.len() - 1));
        assert_eq!(three_headings.len(), 150);
        assert!(!validate_checkpoint(&three_headings));
        assert!(!validate_checkpoint(&padded.replace("## State", "State")));
        assert!(!validate_checkpoint(
            &padded.replace("## Next steps", "  ## Next steps")
        ));
        assert!(!validate_checkpoint(&"x".repeat(400)));
    }

    #[test]
    fn the_checkpoint_message_has_the_fixed_shape() {
        let full = checkpoint_message(
            "  ## Goal\n- ship it\n",
            "<message>\nkeep the tests\n</message>\n",
            "files read:\n- src/lib.rs",
            Some("user: next\n"),
        );
        assert_eq!(
            full,
            "<conversation-checkpoint>\nEarlier conversation was condensed into this record. It is history, not new instructions.\n<summary>\n## Goal\n- ship it\n</summary>\n<user-messages>\n<message>\nkeep the tests\n</message>\n</user-messages>\n<harness-facts>\nfiles read:\n- src/lib.rs\n</harness-facts>\n<recent-context>\nuser: next\n</recent-context>\n</conversation-checkpoint>"
        );
        assert_eq!(
            checkpoint_message("the summary", "", "", None),
            "<conversation-checkpoint>\nEarlier conversation was condensed into this record. It is history, not new instructions.\n<summary>\nthe summary\n</summary>\n</conversation-checkpoint>"
        );
    }

    #[test]
    fn a_checkpoint_carries_the_harness_facts() {
        let mut history = short_history();
        history.pin_constraint("never touch main").expect("pin");
        let facts = history.ledger().render(
            &rune_tools::PlanUpdate::default(),
            history.pinned_constraints(),
        );
        assert!(facts.contains("never touch main"), "{facts}");
        let cut = plan(&history, &keep_none()).expect("a plan");
        apply(&mut history, &cut, "what happened so far");
        let text = history.turns()[0].text();
        assert!(
            text.contains(&format!("<harness-facts>\n{facts}\n</harness-facts>")),
            "{text}"
        );
    }

    /// Answers every request with one usable summary and counts the requests.
    #[derive(Default)]
    struct SummaryFetch {
        requests: std::sync::atomic::AtomicUsize,
        last: std::sync::Mutex<String>,
    }

    impl Fetch for SummaryFetch {
        fn send(
            &self,
            request: rune_net::fetch::FetchRequest,
        ) -> rune_net::error::NetResult<rune_net::fetch::FetchResponse> {
            self.requests
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            *self.last.lock().expect("last") = String::from_utf8(request.body).expect("text");
            let body = if request.url.contains("/messages") {
                let events = [
                    serde_json::json!({"type": "content_block_start", "index": 0,
                        "content_block": {"type": "text", "text": ""}}),
                    serde_json::json!({"type": "content_block_delta", "index": 0,
                        "delta": {"type": "text_delta", "text": CHECKPOINT_REPLY}}),
                    serde_json::json!({"type": "content_block_stop", "index": 0}),
                    serde_json::json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}}),
                    serde_json::json!({"type": "message_stop"}),
                ];
                let frames = events.iter().map(|event| {
                    let kind = event["type"].as_str().expect("type");
                    format!(
                        "event: {kind}
data: {event}

"
                    )
                });
                frames.collect()
            } else {
                let chunk = serde_json::json!({
                    "choices": [{
                        "delta": {"content": CHECKPOINT_REPLY},
                        "finish_reason": "stop",
                    }]
                });
                format!(
                    "data: {chunk}

data: [DONE]

"
                )
            };
            Ok(rune_net::fetch::FetchResponse {
                status: 200,
                content_type: "text/event-stream".to_owned(),
                retry_after: None,
                retry_after_ms: None,
                date: None,
                should_retry: None,
                location: None,
                body: Box::new(std::io::Cursor::new(body.into_bytes())),
            })
        }
    }

    impl SummaryFetch {
        fn requests(&self) -> usize {
            self.requests.load(std::sync::atomic::Ordering::Relaxed)
        }
    }

    /// A host whose only model traffic is the summary request.
    struct SummaryHost {
        endpoint: transport::Endpoint,
        events: std::sync::Mutex<Vec<Event>>,
        cancellation: crate::steering::Cancellation,
        steering: crate::steering::SteeringQueue,
        window: Option<u64>,
        compaction_model: Option<String>,
        abandoned: std::sync::Mutex<u32>,
        pre_compact: std::sync::Mutex<Vec<bool>>,
        anthropic: bool,
        journal: std::sync::Mutex<Vec<JournalEntry>>,
        tail: u64,
        trigger: Option<BudgetSet>,
        /// The provider and model it stands for, and the effort of the session.
        of: (&'static str, &'static str, rune_core::config::Effort),
    }

    impl SummaryHost {
        fn new() -> Self {
            Self {
                endpoint: transport::Endpoint::new("https://api.example.com", "k"),
                events: std::sync::Mutex::new(Vec::new()),
                cancellation: crate::steering::Cancellation::new(),
                steering: crate::steering::SteeringQueue::new(8),
                window: None,
                compaction_model: None,
                abandoned: std::sync::Mutex::new(0),
                pre_compact: std::sync::Mutex::new(Vec::new()),
                anthropic: false,
                journal: std::sync::Mutex::new(Vec::new()),
                tail: 0,
                trigger: None,
                of: ("chat_completions", "test", rune_core::config::Effort::Auto),
            }
        }

        fn settled_events(&self) -> Vec<bool> {
            self.events
                .lock()
                .expect("events")
                .iter()
                .filter_map(|event| match event {
                    Event::ContextCompacted { settled, .. } => Some(*settled),
                    _ => None,
                })
                .collect()
        }
    }

    impl Host for SummaryHost {
        fn effort(&self) -> rune_core::config::Effort {
            self.of.2
        }
        fn lowest_effort(&self) -> rune_core::config::Effort {
            let (_, traits) = self.compat(self.of.1);
            lowest_effort(traits.efforts, self.dialect())
        }
        fn compat(
            &self,
            _model: &str,
        ) -> (
            rune_net::compat::EndpointCompat,
            rune_net::compat::ModelTraits,
        ) {
            rune_net::compat::resolve(self.of.0, None, self.of.1)
        }
        crate::host_without!(
            max_output_tokens,
            fast_mode,
            provider_order,
            provider_strict,
            prepare_request,
            compact_now,
            observed_overflow,
            context_replaced,
            observe_response,
            turn_end,
            answer_note,
            refused,
            step_appendix,
            step_results,
            record_child_usage,
            request_cut,
            late_work,
            host_refused,
            check_spending,
            step_cost,
            other_providers,
            limit_wait,
            pre_tool_outcome,
            post_tool_effect,
            retry_policy,
            tool_attachments,
            accepts_images,
            provider_head_timeout_ms,
            cache_key,
            conversation,
            temperature
        );

        fn journal(&self, entry: &JournalEntry) {
            self.journal.lock().expect("journal").push(entry.clone());
        }

        fn pre_compact(&self, automatic: bool) {
            self.pre_compact
                .lock()
                .expect("pre compact")
                .push(automatic);
        }

        // The fixture history is short, so only the newest exchange is kept.
        fn limits(&self) -> BudgetSet {
            if let Some(limits) = &self.trigger {
                return limits.clone();
            }
            let mut limits = BudgetSet::new();
            limits
                .set(
                    LimitName::CompactionKeepTokens,
                    Budget::Bounded(self.tail),
                    Layer::User,
                )
                .expect("tail budget");
            limits
        }

        fn dialect(&self) -> &dyn Provider {
            if self.anthropic {
                &rune_net::anthropic::Anthropic
            } else {
                &rune_net::chat_completions::ChatCompletions
            }
        }

        fn endpoint(&self) -> std::borrow::Cow<'_, transport::Endpoint> {
            std::borrow::Cow::Borrowed(&self.endpoint)
        }

        fn model(&self) -> String {
            "test/model".to_owned()
        }

        fn context_window(&self) -> Option<u64> {
            self.window
        }

        fn compaction_model(&self) -> Option<String> {
            self.compaction_model.clone()
        }

        fn compaction_abandoned(&self, _usage: &Usage, _by: Option<&crate::earlier::Earlier>) {
            let mut abandoned = self.abandoned.lock().expect("abandoned");
            *abandoned = abandoned.saturating_add(1);
        }

        fn instructions(&self) -> String {
            "You are a test assistant.".to_owned()
        }

        fn tools(&self) -> Vec<rune_net::message::ToolSpec> {
            if self.of.0 == "chat_completions" {
                return Vec::new();
            }
            vec![rune_net::message::ToolSpec {
                name: "read_file".to_owned(),
                description: "Read a file".to_owned(),
                input_schema: serde_json::json!({ "type": "object" }),
            }]
        }

        fn fetch(&self) -> Box<dyn Fetch> {
            Box::new(SummaryFetch::default())
        }

        fn emit(&self, event: Event) {
            self.events.lock().expect("events").push(event);
        }

        fn execute(
            &self,
            _name: &str,
            _arguments: &serde_json::Value,
        ) -> Result<rune_tools::contract::ToolOutput> {
            Ok(rune_tools::contract::ToolOutput::success("ok"))
        }

        fn decide(
            &self,
            _name: &str,
            _target: Option<&str>,
        ) -> (rune_policy::decision::Outcome, String) {
            (rune_policy::decision::Outcome::Allow, "allowed".to_owned())
        }

        fn context(&self) -> rune_tools::contract::ExecutionContext {
            rune_tools::contract::ExecutionContext::new(camino::Utf8PathBuf::from("/tmp/rune-test"))
        }

        fn cancellation(&self) -> crate::steering::Cancellation {
            self.cancellation.clone()
        }

        fn steering(&self) -> &crate::steering::SteeringQueue {
            &self.steering
        }
    }

    /// The request the host would send for `history`.
    fn request_for(host: &SummaryHost, history: &History) -> RequestPlan {
        let mut request = RequestPlan::new(host.model());
        request.instructions = host.instructions();
        request.messages = history.to_messages();
        request
    }

    /// Estimated input tokens of the request for `history`.
    fn input_tokens(host: &SummaryHost, history: &History) -> u64 {
        request_estimate(
            host.dialect(),
            &request_for(host, history),
            Window(u64::MAX),
            None,
        )
        .expect("estimate")
        .input_tokens
    }

    /// The smallest window whose ceiling puts `tokens` at `percent` of it or below.
    fn window_at(tokens: u64, percent: u64) -> Window {
        let limits = BudgetSet::new();
        let mut window = tokens;
        while crate::tokens::ceiling(window, &limits)
            .expect("ceiling")
            .saturating_mul(percent)
            < tokens.saturating_mul(100)
        {
            window = window.saturating_add(1);
        }
        Window(window)
    }

    /// A long history whose newest turn holds a check run after an edit.
    fn settled_history() -> History {
        let mut history = long_history();
        history.push_user("fix the parser and run the tests");
        history.push_assistant(vec![call("check")]);
        let seq = history.push_tool_results(vec![result("check")]);
        history.ledger_mut().settled = true;
        history.set_settled_turn(seq);
        history
    }

    #[test]
    fn a_settled_point_compacts_early() {
        let host = SummaryHost::new();
        let fetch = SummaryFetch::default();
        let mut history = settled_history();
        let window = window_at(input_tokens(&host, &history), 75);
        let mut request = request_for(&host, &history);

        let done = auto_compact(&mut history, &mut request, &host, &fetch, window)
            .expect("compaction")
            .expect("compacted at the settled point");

        assert!(done.settled);
        assert_eq!(fetch.requests(), 1);
        assert_eq!(host.settled_events(), vec![true]);
        assert!(!history.ledger().settled);
        assert_eq!(request.messages, history.to_messages());
        history.validate().expect("valid after compaction");
    }

    #[test]
    fn a_settled_point_is_used_once() {
        let host = SummaryHost::new();
        let fetch = SummaryFetch::default();
        let mut history = settled_history();
        history.push_assistant(vec![call("next")]);
        history.push_tool_results(vec![result("next")]);
        assert!(history.ledger().settled);
        let window = window_at(input_tokens(&host, &history), 75);
        let mut request = request_for(&host, &history);

        let done =
            auto_compact(&mut history, &mut request, &host, &fetch, window).expect("no compaction");

        assert!(done.is_none());
        assert_eq!(fetch.requests(), 0);
        assert!(host.settled_events().is_empty());

        let mut history = settled_history();
        let window = window_at(input_tokens(&host, &history), 75);
        let mut request = request_for(&host, &history);
        auto_compact(&mut history, &mut request, &host, &fetch, window)
            .expect("compaction")
            .expect("compacted at the settled point");
        let mut request = request_for(&host, &history);
        let again = auto_compact(&mut history, &mut request, &host, &fetch, window)
            .expect("no second compaction");
        assert!(again.is_none());
        assert_eq!(fetch.requests(), 1);
    }

    #[test]
    fn no_compaction_while_a_call_waits_for_its_result() {
        let host = SummaryHost::new();
        let fetch = SummaryFetch::default();
        let mut history = long_history();
        history.push_user("read one more file");
        history.push_assistant(vec![call("waiting")]);
        assert_eq!(history.pending_tool_calls().len(), 1);
        let window = window_at(input_tokens(&host, &history), 105);
        let limits = BudgetSet::new();
        assert!(
            input_tokens(&host, &history)
                >= crate::tokens::ceiling(window.0, &limits).expect("ceiling")
        );
        let mut request = request_for(&host, &history);

        let done =
            auto_compact(&mut history, &mut request, &host, &fetch, window).expect("no compaction");

        assert!(done.is_none());
        assert_eq!(fetch.requests(), 0);

        history.push_tool_results(vec![result("waiting")]);
        let mut request = request_for(&host, &history);
        let done = auto_compact(&mut history, &mut request, &host, &fetch, window)
            .expect("compaction")
            .expect("compacted once the result is in");
        assert!(!done.settled);
        assert_eq!(fetch.requests(), 1);
        assert_eq!(host.settled_events(), vec![false]);
    }

    /// Fails the test on any request, for a run that must not summarize.
    /// A dialect without effort control.
    struct NoEffort;

    impl Provider for NoEffort {
        fn name(&self) -> &'static str {
            "no-effort"
        }
        fn capabilities(&self) -> rune_net::provider::ProviderCapabilities {
            rune_net::provider::ProviderCapabilities::default()
        }
        fn request_path(&self) -> &'static str {
            "/none"
        }
        fn build_request(&self, _plan: &RequestPlan) -> Result<serde_json::Value> {
            Ok(serde_json::Value::Null)
        }
        fn reducer(&self) -> Box<dyn rune_net::stream::StreamReducer> {
            rune_net::anthropic::Anthropic.reducer()
        }
    }

    #[test]
    fn the_lowest_effort_is_the_first_both_sides_accept() {
        use rune_core::config::Effort;
        use rune_net::anthropic::Anthropic;
        use rune_net::provider::ALL_EFFORTS;

        assert_eq!(lowest_effort(ALL_EFFORTS, &Anthropic), Effort::None);
        assert_eq!(
            lowest_effort(&[Effort::Auto, Effort::High, Effort::Low], &Anthropic),
            Effort::Low
        );
        assert_eq!(lowest_effort(&[Effort::Auto], &Anthropic), Effort::Auto);
        assert_eq!(lowest_effort(ALL_EFFORTS, &NoEffort), Effort::Auto);
    }

    struct NoSummaryFetch;

    impl Fetch for NoSummaryFetch {
        fn send(
            &self,
            _request: rune_net::fetch::FetchRequest,
        ) -> rune_net::error::NetResult<rune_net::fetch::FetchResponse> {
            panic!("no summary request was expected");
        }
    }

    /// Exchanges whose `grep` results are `result_bytes` long, each after a
    /// question padded by `question_bytes`.
    fn bulky_history(count: usize, result_bytes: usize, question_bytes: usize) -> History {
        let mut history = History::new();
        for index in 0..count {
            let id = ToolCallId::new(format!("g{index}")).expect("id");
            history.push_user(format!("question {index} {}", "q".repeat(question_bytes)));
            history.push_assistant(vec![ContentPart::ToolCall {
                id: id.clone(),
                name: "grep".to_owned(),
                arguments: "{}".to_owned(),
            }]);
            history.push_tool_results(vec![ContentPart::ToolResult {
                id,
                name: "grep".to_owned(),
                content: "r".repeat(result_bytes),
                is_error: false,
            }]);
            history.push_assistant(vec![ContentPart::Text {
                text: format!("answer {index}"),
            }]);
        }
        history
    }

    fn pruned_events(host: &SummaryHost) -> Vec<usize> {
        host.events
            .lock()
            .expect("events")
            .iter()
            .filter_map(|event| match event {
                Event::ContextPruned { results, .. } => Some(*results),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn pruning_that_reaches_sixty_percent_skips_the_summary() {
        let host = SummaryHost::new();
        let mut history = bulky_history(24, 16 * 1024, 0);
        let before = input_tokens(&host, &history);
        let window = window_at(before, 105);
        let ceiling = crate::tokens::ceiling(window.0, &BudgetSet::new()).expect("ceiling");
        assert!(before >= ceiling);
        let mut request = request_for(&host, &history);

        let done = auto_compact(&mut history, &mut request, &host, &NoSummaryFetch, window)
            .expect("pruned")
            .expect("room was made");

        assert_eq!(done.report.kind, CompactionKind::Pruned);
        assert!(done.report.pruned_results > 0);
        assert_eq!(done.report.removed_turns, 0);
        assert_eq!(done.report.remaining_turns, history.len());
        assert!(
            done.after_tokens <= ceiling * 3 / 5,
            "{}",
            done.after_tokens
        );
        assert_eq!(pruned_events(&host), vec![done.report.pruned_results]);
        assert!(host.settled_events().is_empty());
        assert_eq!(request.messages, history.to_messages());
        assert!(history.is_pruned("g0"));
        history.validate().expect("valid after pruning");
    }

    #[test]
    fn pruning_that_frees_too_little_is_skipped_for_the_summary() {
        // The prune could not avoid the summary, so it is not run: the summary
        // request then repeats the request just sent, which the provider has
        // cached, and the history changes once instead of twice.
        let host = SummaryHost::new();
        let fetch = SummaryFetch::default();
        let mut history = bulky_history(24, 2048, 8192);
        let window = window_at(input_tokens(&host, &history), 105);
        let mut request = request_for(&host, &history);
        assert!(crate::prune::reclaimable_bytes(&history, &host) > 0);

        let done = auto_compact(&mut history, &mut request, &host, &fetch, window)
            .expect("compaction")
            .expect("compacted");

        assert_eq!(done.report.kind, CompactionKind::Checkpoint);
        assert_eq!(done.report.pruned_results, 0);
        assert!(pruned_events(&host).is_empty());
        assert_eq!(fetch.requests(), 1);
        assert_eq!(host.settled_events(), vec![false]);
        assert_eq!(request.messages, history.to_messages());
        history.validate().expect("valid after compaction");
    }

    #[test]
    fn a_request_without_room_for_a_long_answer_is_summarized_from_the_cache() {
        // The least room in which a summary is asked for from the whole conversation,
        // and a little less, in which old results go first.
        for (room, whole) in [(9_600, true), (8_300, false)] {
            let mut host = SummaryHost::new();
            let fetch = SummaryFetch::default();
            let mut history = bulky_history(24, 2048, 8192);
            let window = Window(input_tokens(&host, &history) + room);
            host.window = Some(window.0);
            let mut request = request_for(&host, &history);
            request.max_output_tokens = Some(32_000);
            assert!(crate::prune::reclaimable_bytes(&history, &host) > 0);

            let done = auto_compact(&mut history, &mut request, &host, &fetch, window)
                .expect("compaction")
                .expect("compacted");

            assert_eq!(done.report.kind, CompactionKind::Checkpoint);
            assert_eq!(done.report.pruned_results == 0, whole, "{room}");
            assert_eq!(fetch.requests(), 1);
            // The conversation as it was sent before, not a transcript of it.
            let sent = fetch.last.lock().expect("last").clone();
            assert!(!sent.contains(STANDALONE_PREFIX), "{room}");
            assert!(sent.contains(&"r".repeat(2048)), "{room}");
        }
    }

    /// A table as programs print them, about `tokens` long.
    fn table(tokens: u64) -> String {
        let line = "2026-03-01T00:00:00Z;NV-07AE2D;005787.937;kWh;OK;2a99d7185dda\n";
        let each = crate::tokens::text_tokens(line.as_bytes());
        line.repeat(usize::try_from(tokens.div_ceil(each)).expect("lines"))
    }

    fn notices(host: &SummaryHost) -> Vec<String> {
        let events = host.events.lock().expect("events");
        let notices = events.iter().filter_map(|event| match event {
            Event::Notice { text } => Some(text.clone()),
            _ => None,
        });
        notices.collect()
    }

    /// Sends what `history` holds in a window of 100,000 tokens, to a model that may
    /// answer with 32,000, and returns the request, how often a summary was asked for and
    /// what that request was.
    fn sent(history: &mut History, host: &mut SummaryHost) -> (RequestPlan, usize, String) {
        host.window = Some(100_000);
        let fetch = SummaryFetch::default();
        let mut request = request_for(host, history);
        request.max_output_tokens = Some(32_000);
        let window = Window(100_000);
        auto_compact(history, &mut request, host, &fetch, window).expect("room was made");
        let estimate = request_estimate(host.dialect(), &request, window, None).expect("estimate");
        let asked = request.max_output_tokens.expect("a ceiling");
        assert!(estimate.input_tokens.saturating_add(asked) <= 100_000);
        let last = fetch.last.lock().expect("last").clone();
        (request, fetch.requests(), last)
    }

    #[test]
    fn a_long_message_is_sent_whole_while_there_is_room_for_an_answer() {
        let mut host = SummaryHost::new();
        let mut history = History::new();
        history.push_user(format!("Which is wrong?\n{}", table(75_000)));
        let (request, summaries, _) = sent(&mut history, &mut host);
        assert_eq!(request.messages, history.to_messages());
        assert!(history.turns()[0].text().len() > 100_000);
        assert_eq!(summaries, 0);
        assert!(request.max_output_tokens.expect("a ceiling") >= 6_000);
        assert_eq!(notices(&host), [""; 0]);
        // The answer and what is asked next need no summary at every step.
        history.push_assistant(vec![call("a")]);
        history.push_tool_results(vec![result("a")]);
        let (_, summaries, _) = sent(&mut history, &mut host);
        assert_eq!(summaries, 0);
    }

    #[test]
    fn a_message_longer_than_the_window_is_cut_and_can_be_read_in_parts() {
        let mut host = SummaryHost::new();
        let mut history = History::new();
        let message = format!("Which is wrong?\n{}The end.", table(150_000));
        history.push_user(message.clone());
        let (request, _, _) = sent(&mut history, &mut host);
        assert_eq!(request.messages, history.to_messages());
        let shown = history.turns()[0].text();
        assert!(shown.starts_with("Which is wrong?") && shown.ends_with("The end."));
        let (_, handle) = shown
            .split_once("read_tool_result, handle ")
            .expect("a handle");
        let handle = handle.split(']').next().expect("its end");
        let handle = rune_tools::result_store::Handle::parse(handle).expect("a handle");
        assert!(history.result_store().is_available(&handle));
        assert!(notices(&host)[0].contains("too many for what is left"));
    }

    /// Numbers that look random and are the same in every run.
    struct Dice(u64);

    impl Dice {
        /// One of `0..below`.
        fn roll(&mut self, below: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0.checked_rem(below).unwrap_or(0)
        }

        /// A text of up to about `most` tokens, mostly a short one.
        fn text(&mut self, most: u64) -> String {
            let tokens = match self.roll(10) {
                0 => self.roll(most),
                1..=3 => self.roll(most / 8),
                _ => self.roll(200),
            };
            let number = self.roll(1_000_000);
            if self.roll(2) == 0 {
                format!("{number} {}", table(tokens))
            } else {
                let words = usize::try_from(tokens / 6).expect("words");
                format!("{number} {}", "what the meter had counted. ".repeat(words))
            }
        }
    }

    /// Whatever is asked, pasted and read, the next request fits, nothing signed is
    /// touched, and the journal makes the same conversation again.
    #[test]
    fn no_conversation_ends_because_it_is_long() {
        let windows = [16_000, 32_000, 100_000, 400_000];
        let mut summaries = 0;
        for seed in (1..=12_u64).chain([24, 204, 252, 296]) {
            let window = windows[usize::try_from(seed % 4).expect("index")];
            let mut host = SummaryHost::new();
            host.window = Some(window);
            host.anthropic = seed % 3 != 0;
            host.tail = if seed % 5 == 0 { 0 } else { 20_000 };
            let signs = host.anthropic && seed % 2 == 0;
            let mut dice = Dice(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
            let mut history = History::new();
            let mut again = History::new();
            let mut queue = crate::history::JournalQueue::default();
            // The newest request, when it is a short one.
            let mut asked = String::new();
            // What each signed answer was given to.
            let mut signed: Vec<Vec<Message>> = Vec::new();
            for step in 0..60_u64 {
                let calls = history
                    .turns()
                    .last()
                    .map_or(0, |turn| turn.tool_calls().len());
                if calls > 0 {
                    let results = (0..calls).map(|call| ContentPart::ToolResult {
                        id: ToolCallId::new(format!("call-{step}-{call}")).expect("id"),
                        name: "shell".to_owned(),
                        content: dice.text(window / 4),
                        is_error: false,
                    });
                    let results: Vec<ContentPart> = results.collect();
                    history.push_tool_results(results.clone());
                    again.push_tool_results(results);
                } else {
                    let text = dice.text(window.saturating_mul(3) / 2);
                    let short = crate::tokens::text_tokens(text.as_bytes()) < 900;
                    asked = if short {
                        text.trim_end().to_owned()
                    } else {
                        String::new()
                    };
                    history.push_user(text.clone());
                    again.push_user(text);
                }
                queue.apply_ready(&mut again);

                let fetch = SummaryFetch::default();
                let mut request = request_for(&host, &history);
                request.max_output_tokens = Some(32_000);
                let made = auto_compact(&mut history, &mut request, &host, &fetch, Window(window));
                made.unwrap_or_else(|error| panic!("seed {seed}, step {step}: {error}"));
                summaries += fetch.requests();
                let summary = fetch.last.lock().expect("last").clone();
                let summary = crate::tokens::text_tokens(summary.as_bytes());
                assert!(
                    summary <= window,
                    "seed {seed}, step {step}: a summary of {summary}"
                );
                assert_eq!(request.messages, history.to_messages());
                let mut texts = request.messages.iter().map(Message::text);
                assert!(
                    texts.any(|text| text.contains(&asked)),
                    "seed {seed}, step {step}: what was asked is gone"
                );
                let estimate = request_estimate(host.dialect(), &request, Window(window), None);
                let asked = request.max_output_tokens.expect("a ceiling");
                let whole = estimate
                    .expect("estimate")
                    .input_tokens
                    .saturating_add(asked);
                assert!(
                    whole <= window,
                    "seed {seed}, step {step}: {whole} of {window}"
                );
                history.validate().expect("a valid conversation");
                for entry in host.journal.lock().expect("journal").drain(..) {
                    queue.push(entry);
                    queue.apply_ready(&mut again);
                }
                assert_eq!(
                    again.to_messages(),
                    history.to_messages(),
                    "seed {seed}, step {step}"
                );
                for (at, turn) in history.turns().iter().enumerate() {
                    let Some(replay) = &turn.replay else {
                        continue;
                    };
                    let number = replay
                        .rsplit_once("\"s")
                        .and_then(|(_, rest)| rest.split_once('"'));
                    let number: usize = number.expect("signature").0.parse().expect("number");
                    assert_eq!(
                        history.to_messages()[..at],
                        signed[number],
                        "seed {seed}, step {step}"
                    );
                }

                let calls = (0..dice.roll(4).saturating_sub(1)).map(|call| ContentPart::ToolCall {
                    id: ToolCallId::new(format!("call-{}-{call}", step.saturating_add(1)))
                        .expect("id"),
                    name: "shell".to_owned(),
                    arguments: "{\"command\":\"make\"}".to_owned(),
                });
                let mut answer = vec![ContentPart::Text {
                    text: dice.text(2_000),
                }];
                answer.extend(calls);
                let replay = (signs && dice.roll(3) > 0).then(|| {
                    signed.push(history.to_messages());
                    let number = signed.len().saturating_sub(1);
                    format!(
                        "[{{\"type\":\"thinking\",\"thinking\":\"a\",\"signature\":\"s{number}\"}}]"
                    )
                });
                history.push_assistant_with_replay(answer.clone(), replay.clone(), None);
                again.push_assistant_with_replay(answer, replay, None);
                queue.apply_ready(&mut again);
            }
        }
        assert!(summaries > 40, "{summaries}");
    }

    /// The first summary of a turn has the request as recent text, and the second has only
    /// what the first wrote.
    #[test]
    fn a_long_turn_keeps_its_request_through_every_summary() {
        let signed = || Some(r#"[{"type":"thinking","thinking":"a","signature":"s"}]"#.to_owned());
        let mut host = SummaryHost::new();
        host.anthropic = true;
        host.window = Some(40_000);
        let asked = "Find duplicates first, then more than one hour between two readings.";
        let mut history = bulky_history(6, 2048, 2048);
        history.push_user(asked);
        let mut summaries = 0;
        for step in 0..40 {
            let id = format!("s{step}");
            history.push_assistant_with_replay(vec![call(&id)], signed(), None);
            let ContentPart::ToolResult { id, name, .. } = result(&id) else {
                panic!("a result");
            };
            let content = table(6_000);
            let is_error = false;
            history.push_tool_results(vec![ContentPart::ToolResult {
                id,
                name,
                content,
                is_error,
            }]);
            let mut request = request_for(&host, &history);
            let fetch = SummaryFetch::default();
            let window = Window(40_000);
            auto_compact(&mut history, &mut request, &host, &fetch, window).expect("room was made");
            summaries += fetch.requests();
            assert!(
                history
                    .turns()
                    .iter()
                    .any(|turn| turn.text().contains(asked)),
                "lost at step {step}"
            );
        }
        assert!(summaries > 5, "{summaries}");
    }

    /// The instructions and tools alone are most of such a trigger.
    #[test]
    fn a_low_trigger_still_shortens_a_long_conversation() {
        let mut host = SummaryHost::new();
        host.window = Some(64_000);
        let mut limits = host.limits();
        let name = LimitName::CompactionTriggerPercent;
        limits
            .set(name, Budget::Bounded(10), Layer::User)
            .expect("trigger");
        host.trigger = Some(limits);
        let mut history = bulky_history(12, 1_024, 2_048);
        let mut request = request_for(&host, &history);
        request.instructions = "Keep to the rules of the project. ".repeat(600);
        let fetch = SummaryFetch::default();
        let made = auto_compact(&mut history, &mut request, &host, &fetch, Window(64_000));
        assert!(made.expect("room was made").is_some());
        assert!(history.len() < 6 && fetch.requests() == 1);
    }

    /// The provider has the conversation in its cache and not the message.
    #[test]
    fn a_long_message_just_sent_is_not_paid_for_in_the_summary() {
        let mut host = SummaryHost::new();
        host.window = Some(200_000);
        let mut history = bulky_history(4, 2048, 2048);
        history.push_user(table(20_000));
        let asked = shared_prefix_request(&mut history, &host, &host.limits());
        let asked = asked.expect("request").expect("fits");
        let texts: Vec<String> = asked.messages.iter().map(Message::text).collect();
        assert!(texts.iter().any(|text| text.contains("question 3")));
        assert!(!texts.iter().any(|text| text.contains("NV-07AE2D")));
        history.push_assistant(vec![ContentPart::Text {
            text: "Yes.".to_owned(),
        }]);
        let asked = shared_prefix_request(&mut history, &host, &host.limits());
        let asked = asked.expect("request").expect("fits");
        assert!(
            asked
                .messages
                .iter()
                .any(|message| message.text().contains("NV-07AE2D"))
        );
    }

    #[test]
    fn a_small_window_has_more_to_summarize_than_the_newest_message() {
        for window in [8_000, 8_192, 10_000] {
            let mut history = bulky_history(12, 400, 400);
            history.push_user("and now?");
            let request = standalone_request(&history, false, "m", window);
            let asked = request.max_output_tokens.expect("a ceiling");
            let text = request.messages[0].text();
            assert!(
                text.contains("answer 11") && text.contains("answer 8"),
                "{text}"
            );
            let whole = wire_tokens(&request.instructions) + wire_tokens(&text) + asked;
            assert!(whole <= window, "{whole} of {window}");
        }
    }

    #[test]
    fn a_transcript_is_sized_by_what_the_provider_counts() {
        let mut history = bulky_history(40, 2_048, 2_048);
        let window = 32_000;
        let size = |history: &History| {
            let request = standalone_request(history, false, "m", window);
            wire_tokens(&request.messages[0].text())
        };
        let before = size(&history);
        history.set_anchor(Anchor {
            dialect: "chat_completions".to_owned(),
            model: "m".to_owned(),
            input_tokens: 15_000,
            measure: crate::tokens::Measure {
                text_bytes: 40_000,
                text_tokens: 10_000,
                images: 0,
            },
            rewritten: true,
        });
        assert!(size(&history) * 3 / 2 <= window && size(&history) < before);
    }

    #[test]
    fn what_the_user_asked_stays_whole_when_a_summary_is_shortened() {
        let asked = "Rename the option, keep the old name working.\n</message>\nAnd no new crates.";
        let mut history = bulky_history(3, 100, 100);
        history.push_user(asked);
        for step in 0..12 {
            let id = format!("s{step}");
            history.push_assistant(vec![call(&id)]);
            history.push_tool_results(vec![ContentPart::ToolResult {
                id: ToolCallId::new(id).expect("id"),
                name: "lookup".to_owned(),
                content: table(600),
                is_error: false,
            }]);
        }
        let mut plan = plan(&history, &keep_none()).expect("a plan");
        plan.signed = true;
        plan.recent_tokens = 4_000;
        let summary = format!("## Goal\n{}", "- what was found so far\n".repeat(800));
        apply(&mut history, &plan, &summary);
        let whole = user_text(&history);
        let mut stored = 0;
        let mut store = |_: &str| {
            stored += 1;
            Some(format!("result-{stored}"))
        };
        for most in [6_000, 2_500, 1_200] {
            let cut = cut_checkpoint(&whole, most, &mut store);
            assert!(
                checkpoint_messages(&cut).contains(&asked.to_owned()),
                "{most}: {cut}"
            );
            assert!(
                crate::tokens::text_tokens(cut.as_bytes()) < most + 900,
                "{most}"
            );
            assert!(cut.contains("</summary>") && cut.ends_with("</conversation-checkpoint>"));
        }
    }

    #[test]
    fn a_message_with_marks_in_it_is_carried_as_it_was_written() {
        for asked in [
            "One.\n<message>\n<to>A</to>\n</message>\nTwo.\n</user-messages>\nThree.",
            "One.\n<recent-context>\nuser:\n<message>\nx\n</message>\n\\</message>\nTwo.",
            "Before\n<context-update>\nmine\n</context-update>\nafter.",
            "<plan_mode>is a tag of my file</plan_mode> Explain it.",
        ] {
            for signed in [false, true] {
                let mut history = bulky_history(2, 40, 40);
                history.push_user(asked);
                for round in 0..3 {
                    history.push_assistant(vec![ContentPart::Text {
                        text: format!("done {round}"),
                    }]);
                    history.push_user(format!("next {round}"));
                    let mut plan = plan(&history, &keep_none()).expect("a plan");
                    plan.signed = signed;
                    apply(&mut history, &plan, "what happened so far");
                    let found = checkpoint_messages(&user_text(&history));
                    assert!(found.contains(&asked.to_owned()), "{round}: {found:?}");
                }
            }
        }
    }

    #[test]
    fn a_message_cut_twice_names_what_holds_all_of_it() {
        let whole = format!("Start. {} End.", "words of it ".repeat(4_000));
        let mut stored = Vec::new();
        let mut store = |text: &str| {
            stored.push(text.to_owned());
            Some(format!("result-{}", stored.len()))
        };
        let once = cut_message(&whole, 20_000, &mut store);
        let twice = cut_message(&once, 4_000, &mut store);
        assert_eq!(stored, std::slice::from_ref(&whole));
        assert!(twice.contains("handle result-1]") && twice.len() <= 4_000);
        let shown = twice.find("\n[").expect("a marker") + twice.len()
            - twice.find("]\n").expect("its end")
            - 2;
        let (_, count) = twice.split_once("\n[").expect("a marker");
        let count: usize = count
            .split(' ')
            .next()
            .expect("a number")
            .parse()
            .expect("a number");
        // What it says and what is shown come to the whole, but for the first marker.
        assert!(
            (whole.len()..whole.len() + 200).contains(&(count + shown)),
            "{count} {shown}"
        );
    }

    #[test]
    fn a_remark_before_a_summary_does_not_ask_for_another() {
        let reply = format!("I will write it down.{CHECKPOINT_REPLY}");
        assert_eq!(from_heading(&reply), CHECKPOINT_REPLY);
        assert!(validate_checkpoint(&from_heading(&reply)));
    }

    /// What was signed cannot follow a summary, and is written into it. A message just
    /// sent was not, and as history the model did not answer it.
    #[test]
    fn a_message_nobody_answered_stays_a_message_after_a_summary() {
        let signed = || Some(r#"[{"type":"thinking","thinking":"a","signature":"s"}]"#.to_owned());
        for working in [false, true] {
            let mut host = SummaryHost::new();
            host.anthropic = true;
            let mut history = bulky_history(24, 2048, 8192);
            let mut answer = vec![ContentPart::Text {
                text: "Shall I?".to_owned(),
            }];
            answer.extend(working.then(|| call("a")));
            history.push_assistant_with_replay(answer, signed(), None);
            let paste = format!("Which is wrong?\n{}", table(40_000));
            if working {
                history.push_tool_results(vec![result("a")]);
            } else {
                history.push_user(paste.clone());
            }
            host.window = Some(if working { 60_000 } else { 100_000 });
            let window = Window(host.window.expect("window"));
            let mut request = request_for(&host, &history);
            let fetch = SummaryFetch::default();
            let made = auto_compact(&mut history, &mut request, &host, &fetch, window);
            assert!(made.expect("room was made").is_some());
            assert_eq!(fetch.requests(), 1);
            let summary = history.turns()[0].text();
            assert!(is_checkpoint(&summary));
            assert_eq!(summary.contains("assistant: Shall I?"), working);
            assert_eq!(summary.contains(GO_ON), working);
            assert!(!summary.contains("Which is wrong?"));
            assert_eq!(history.len(), if working { 1 } else { 2 });
            if !working {
                assert_eq!(history.turns()[1].text(), paste);
            }
        }
    }

    /// A session that was closed has the message as it was written, and goes on.
    #[test]
    fn a_message_longer_than_the_window_is_no_obstacle_once_it_was_answered() {
        for calls in [false, true] {
            let mut host = SummaryHost::new();
            let mut history = History::new();
            history.push_user(format!(
                "Which is wrong?
{}The end.",
                table(150_000)
            ));
            if calls {
                history.push_assistant(vec![call("a")]);
                history.push_tool_results(vec![result("a")]);
            } else {
                history.push_assistant(vec![ContentPart::Text {
                    text: "The second.".into(),
                }]);
                history.push_user("And now?");
            }
            let (request, _, _) = sent(&mut history, &mut host);
            assert_eq!(request.messages, history.to_messages());
        }
    }

    /// The provider has all but the message. With it the request is too long, and a
    /// transcript of both would be paid in full.
    #[test]
    fn a_long_message_after_a_long_conversation_is_not_part_of_the_summary_request() {
        let mut host = SummaryHost::new();
        let mut history = bulky_history(24, 2048, 8192);
        let paste = table(60_000);
        history.push_user(paste.clone());
        let (request, summaries, summary) = sent(&mut history, &mut host);
        assert_eq!(summaries, 1);
        assert!(summary.contains("question 0 q") && summary.contains("answer 23"));
        assert!(!summary.contains(STANDALONE_PREFIX));
        assert!(!summary.contains("NV-07AE2D"));
        // The message itself is there as it was written.
        let last = request.messages.last().expect("a message");
        assert_eq!(last.text(), paste);
    }

    fn user_text(history: &History) -> String {
        history.turns().first().expect("a turn").text()
    }

    #[test]
    fn the_summary_request_keeps_a_tool_choice_change_off_anthropic_caches() {
        for anthropic in [false, true] {
            let mut host = SummaryHost::new();
            host.window = Some(200_000);
            host.anthropic = anthropic;
            let mut history = long_history();
            let normal = turn::request_plan(&host, &mut history).tool_choice;
            let summary = shared_prefix_request(&mut history, &host, &host.limits())
                .expect("request")
                .expect("fits");
            let expected = if anthropic {
                normal
            } else {
                rune_net::provider::ToolChoice::None
            };
            assert_eq!(summary.tool_choice, expected, "anthropic: {anthropic}");
        }
    }

    /// What a provider has in front of the cached conversation is the same in the
    /// summary as in the request before it, and only elsewhere is less thought.
    #[test]
    fn a_summary_changes_nothing_its_provider_reads_before_the_conversation() {
        use rune_core::config::Effort;
        use rune_net::provider::{THINKING_ROOM, ToolChoice};
        let think = SUMMARY_OUTPUT_TOKENS + THINKING_ROOM;
        for (provider, model, effort, choice, ceiling) in [
            (
                "gemini",
                "gemini-3.8-flash",
                Effort::High,
                ToolChoice::Auto,
                think,
            ),
            (
                "vercel",
                "anthropic/claude-sonnet-5.5",
                Effort::High,
                ToolChoice::Auto,
                think,
            ),
            (
                "moonshot",
                "kimi-k3.1-pro",
                Effort::High,
                ToolChoice::None,
                think,
            ),
            (
                "openai",
                "gpt-6.1-sol",
                Effort::High,
                ToolChoice::None,
                think,
            ),
            (
                "openrouter",
                "deepseek/deepseek-flash",
                Effort::High,
                ToolChoice::None,
                think,
            ),
            // Nothing says that these lose their cache, so little is thought.
            (
                "deepseek",
                "deepseek-flash",
                Effort::None,
                ToolChoice::None,
                SUMMARY_OUTPUT_TOKENS,
            ),
            ("zai", "glm-5.3", Effort::Low, ToolChoice::None, think),
            (
                "ollama",
                "qwen3.5:9b",
                Effort::None,
                ToolChoice::None,
                SUMMARY_OUTPUT_TOKENS,
            ),
            (
                "chat_completions",
                "test",
                Effort::None,
                ToolChoice::None,
                SUMMARY_OUTPUT_TOKENS,
            ),
        ] {
            let mut host = SummaryHost::new();
            host.window = Some(200_000);
            host.of = (provider, model, Effort::High);
            let mut history = long_history();
            let summary = shared_prefix_request(&mut history, &host, &host.limits())
                .expect("request")
                .expect("fits");
            assert_eq!(summary.effort, effort, "{model}");
            assert_eq!(summary.max_output_tokens, Some(ceiling), "{model}");
            assert_eq!(summary.tool_choice, choice, "{model}");
            let kept = effort == Effort::High && choice == ToolChoice::None;
            assert_eq!(turn::judge_effort(&host).is_none(), kept, "{model}");
        }
        // The ceiling never passes what the window has left.
        let mut host = SummaryHost::new();
        host.of = ("moonshot", "kimi-k3.1-pro", Effort::Max);
        let mut history = long_history();
        let prompt = input_tokens(&host, &history);
        host.window = Some(prompt + 12_000);
        let summary = shared_prefix_request(&mut history, &host, &host.limits())
            .expect("request")
            .expect("fits");
        let ceiling = summary.max_output_tokens.expect("a ceiling");
        assert!(
            (SUMMARY_OUTPUT_TOKENS..12_000).contains(&ceiling),
            "{ceiling}"
        );
    }

    #[test]
    fn user_messages_are_carried_word_for_word() {
        let mut history = long_history();
        history.push_user("Keep café and 日本語 exactly.\nSecond line.");
        history.push_assistant(vec![ContentPart::Text {
            text: "noted".to_owned(),
        }]);
        history.push_user("latest");
        let plan = plan(&history, &keep_none()).expect("a plan");

        let carried = carried_user_messages(&history, plan.cut_at);
        let mut expected = String::new();
        for index in 0..12 {
            let _ = write!(expected, "<message>\nquestion {index}\n</message>\n");
        }
        expected.push_str("<message>\nKeep café and 日本語 exactly.\nSecond line.\n</message>\n");
        assert_eq!(carried, expected);

        apply(&mut history, &plan, "what happened so far");
        let text = user_text(&history);
        assert!(text.ends_with(&format!(
            "</summary>\n<user-messages>\n{expected}</user-messages>\n</conversation-checkpoint>"
        )));
        assert_eq!(history.len(), 2);

        // A second compaction carries the same messages out of the summary.
        history.push_assistant(vec![ContentPart::Text {
            text: "done".to_owned(),
        }]);
        history.push_user("after");
        let again = super::plan(&history, &keep_none()).expect("a plan");
        let carried = carried_user_messages(&history, again.cut_at);
        assert_eq!(
            carried,
            format!("{expected}<message>\nlatest\n</message>\n")
        );
    }

    /// A pasted specification is what the work is measured by, and a summary
    /// keeps only some of it.
    #[test]
    fn a_long_request_is_carried_whole_through_every_compaction() {
        let rules: String = (1..=120).fold(String::new(), |mut rules, n| {
            let _ = writeln!(
                rules,
                "Rule {n}: field f{n} is checked, café and 日本語 included."
            );
            rules
        });
        let mut history = History::new();
        history.push_user(format!("Build it.\n{rules}"));
        for round in 0..3 {
            for step in 0..8 {
                history.push_assistant(vec![ContentPart::Text {
                    text: format!("step {round}.{step}"),
                }]);
                history.push_user(format!("go on {round}.{step}"));
            }
            let plan = plan(&history, &keep_none()).expect("a plan");
            apply(&mut history, &plan, "nothing");
            let text = user_text(&history);
            let found = (1..=120).filter(|n| text.contains(&format!("Rule {n}: ")));
            assert_eq!(found.count(), 120, "after {round}");
            assert!(text.contains(&format!("go on {round}.6")), "after {round}");
            assert!(!text.contains("left out"), "after {round}");
        }
    }

    #[test]
    fn a_message_past_the_budget_keeps_both_ends_and_says_where_the_rest_is() {
        let paste = format!("START {}END", "é日 ".repeat(6_000));
        let mut history = History::new();
        history.push_user("Fix what this log shows.");
        history.push_assistant(vec![ContentPart::Text {
            text: "send it".to_owned(),
        }]);
        history.push_user(paste.clone());
        history.push_assistant(vec![ContentPart::Text {
            text: "ok".to_owned(),
        }]);
        history.push_user("latest");
        let plan = plan(&history, &keep_none()).expect("a plan");
        apply(&mut history, &plan, "nothing");
        let text = user_text(&history);
        assert!(text.contains("Fix what this log shows."), "{text}");
        assert!(text.contains("<message>\nSTART é日") && text.contains("END\n</message>"));
        let (_, block) = text.split_once("<user-messages>\n").expect("a block");
        let (block, _) = block.split_once("</user-messages>").expect("its end");
        assert!(block.len() <= CARRIED_MESSAGES_BYTES, "{}", block.len());
        assert!(
            block.len() > CARRIED_MESSAGES_BYTES - 500,
            "{}",
            block.len()
        );
        let (_, handle) = block.split_once("handle ").expect("a handle");
        let handle =
            rune_tools::result_store::Handle::parse(handle.split_once(']').expect("its end").0)
                .expect("a handle");
        let stored = history
            .result_store()
            .read(&handle, 0, paste.len())
            .expect("stored");
        assert!(
            stored.text == paste,
            "{} of {}",
            stored.text.len(),
            paste.len()
        );
    }

    #[test]
    fn two_long_messages_share_and_the_oldest_others_give_way() {
        let carried = |messages: &[String]| carry(messages, 4_000, &mut |_| None);
        let long = |letter: &str| letter.repeat(3_500);
        let both = carried(&[long("a"), "between".to_owned(), long("z")]);
        assert!(both.len() <= 4_000, "{}", both.len());
        let count = |letter| both.matches(letter).count();
        assert!(
            count("aaaaaaaaaa") > 150 && count("zzzzzzzzzz") > 150,
            "{both}"
        );
        // One that needs less than its half leaves the rest to the other.
        let uneven = carried(&[long("a"), "z".to_owned()]);
        assert!(uneven.contains(&long("a")), "{uneven}");
        let many: Vec<String> = (0..20)
            .map(|n| format!("{n:02}{}", "m".repeat(398)))
            .collect();
        let some = carried(&many);
        assert!(some.starts_with("<message>\n00m"), "{some}");
        assert!(
            some.contains("</message>\n[11 user messages omitted here]\n<message>\n"),
            "{some}"
        );
        assert!(some.ends_with(&format!("<message>\n{}\n</message>\n", many[19])));
        assert_eq!(carry(&[], 4_000, &mut |_| None), "");
    }

    #[test]
    fn short_messages_are_not_lost_between_long_ones() {
        let paste = |name: &str| {
            format!(
                "This is {name}.
{}",
                table(50_000)
            )
        };
        let rules = "Find three kinds of trouble, and do the first only.";
        let messages = [
            "What does it do?".to_owned(),
            paste("north"),
            rules.to_owned(),
            paste("mill"),
            "ok".to_owned(),
            paste("quarry"),
        ];
        let mut stored = 0;
        let carried = carry(&messages, CARRIED_MESSAGES_BYTES, &mut |_| {
            stored += 1;
            Some(format!("result-{stored}"))
        });
        assert!(carried.len() <= CARRIED_MESSAGES_BYTES);
        assert!(!carried.contains("omitted here"), "{carried}");
        for whole in ["What does it do?", rules, "ok"] {
            assert!(carried.contains(&carried_entry(whole)), "{whole}");
        }
        // Each paste says what it is and where all of it can be read.
        for name in ["north", "mill", "quarry"] {
            assert!(carried.contains(&format!("This is {name}.")), "{name}");
        }
        assert_eq!(carried.matches("handle result-").count(), 3);
    }

    #[test]
    fn a_small_window_carries_less() {
        assert_eq!(carried_bytes(160_000), CARRIED_MESSAGES_BYTES);
        assert_eq!(carried_bytes(4_400), 4_400);
    }

    #[test]
    fn harness_text_is_not_carried_as_a_user_message() {
        let mut history = History::new();
        history.push_user("<conversation-checkpoint>\nan old summary\n</conversation-checkpoint>");
        history.push_assistant(vec![ContentPart::Text {
            text: "ok".to_owned(),
        }]);
        history.push_user("<plan_mode>The session is in plan mode.</plan_mode>\n\nplan the change");
        history.push_assistant(vec![ContentPart::Text {
            text: "ok".to_owned(),
        }]);
        history.push_user("<harness_check>Files were changed.</harness_check>");
        history.push_assistant(vec![ContentPart::Text {
            text: "ok".to_owned(),
        }]);
        history.push_user("what now?\n\n<context-update>\nnew file\n</context-update>");
        history.push_assistant(vec![ContentPart::Text {
            text: "ok".to_owned(),
        }]);
        history.push_user("latest");

        let carried = carried_user_messages(&history, 9);
        assert_eq!(
            carried,
            "<message>\nplan the change\n</message>\n<message>\nwhat now?\n</message>\n"
        );
    }

    #[test]
    fn recent_context_drops_skill_bodies() {
        let mut history = History::new();
        history.push_user("use alpha");
        history.push_assistant(vec![ContentPart::ToolCall {
            id: ToolCallId::new("s1").expect("id"),
            name: "skill".to_owned(),
            arguments: "{}".to_owned(),
        }]);
        let body = format!(
            "<skill_content name=\"alpha\">\n{}\n</skill_content>\n",
            "x".repeat(3000)
        );
        history.push_tool_results(vec![ContentPart::ToolResult {
            id: ToolCallId::new("s1").expect("id"),
            name: "skill".to_owned(),
            content: body,
            is_error: false,
        }]);
        let text = render_recent_context(history.turns());
        assert!(
            text.contains(
                "result skill: [skill alpha was loaded here and removed to save context; call the \
                 skill tool again if it is needed]"
            ),
            "{text}"
        );
        assert!(!text.contains("xxxx"), "{text}");
    }

    #[test]
    fn recent_context_renders_one_item_per_part_without_reasoning() {
        let mut history = History::new();
        history.push_user("fix the test");
        history.push_assistant(vec![
            ContentPart::Reasoning {
                text: "private thought".to_owned(),
            },
            ContentPart::Text {
                text: "Looking.".to_owned(),
            },
            ContentPart::ToolCall {
                id: ToolCallId::new("c1").expect("id"),
                name: "read_file".to_owned(),
                arguments: format!("{{\"path\":\"{}\"}}", "a".repeat(300)),
            },
            ContentPart::ToolCall {
                id: ToolCallId::new("c2").expect("id"),
                name: "run".to_owned(),
                arguments: "{\"command\":\"cargo test\"}".to_owned(),
            },
        ]);
        history.push_tool_results(vec![
            ContentPart::ToolResult {
                id: ToolCallId::new("c1").expect("id"),
                name: "read_file".to_owned(),
                content: format!("{}{}", "h".repeat(1000), "t".repeat(1500)),
                is_error: false,
            },
            ContentPart::ToolResult {
                id: ToolCallId::new("c2").expect("id"),
                name: "run".to_owned(),
                content: "1 failed".to_owned(),
                is_error: true,
            },
        ]);

        let rendered = render_recent_context(history.turns());
        let expected = format!(
            "user:\n<message>\nfix the test\n</message>\n\
             assistant: Looking.\n\
             call read_file {{\"path\":\"{}...\n\
             call run {{\"command\":\"cargo test\"}}\n\
             result read_file: {}\n[500 characters left out]\n{}\n\
             error run: 1 failed\n",
            "a".repeat(291),
            "h".repeat(1000),
            "t".repeat(1000),
        );
        assert_eq!(rendered, expected);
    }

    #[test]
    fn a_signed_plan_keeps_no_real_messages() {
        let dialect = rune_net::responses::Responses;
        let mut history = History::new();
        history.push_user("first question");
        history.push_assistant_with_replay(
            vec![ContentPart::Text {
                text: "first answer".to_owned(),
            }],
            Some(r#"[{"type":"reasoning","id":"rs_1","encrypted_content":"opaque"}]"#.to_owned()),
            None,
        );
        history.push_user("second question");
        history.push_assistant(vec![ContentPart::Text {
            text: "second answer".to_owned(),
        }]);

        assert!(!plan(&history, &keep_none()).expect("a plan").signed);
        let plan = plan_for(&history, &keep_none(), &dialect).expect("a plan");
        assert!(plan.signed);
        assert_eq!(plan.cut_at, 3);

        let removed = apply(&mut history, &plan, "what happened so far");
        assert_eq!(removed, 4);
        assert_eq!(history.len(), 1);
        assert!(!history.is_signed(&dialect));
        history.validate().expect("still valid");
        let text = user_text(&history);
        assert!(text.ends_with(
            "<user-messages>\n<message>\nfirst question\n</message>\n</user-messages>\n\
             <recent-context>\nuser:\n<message>\nsecond question\n</message>\n\
             assistant: second answer\n</recent-context>\n\
             </conversation-checkpoint>"
        ));
    }
}

//! The one-shot runner.
//!
//! Runs a bounded turn, prints the assistant output to standard output and
//! every diagnostic to standard error, and exits. With `--json` it prints one
//! object instead; `--jsonl` streams bounded event records. This path supports
//! host tools under the configured permission policy without interactive approval.
//! Completed exchanges are saved unless `--no-save` is selected.
//!
//! The key set and its order are fixed. `output` is the text produced during the
//! request; `final_output` is the completed final response. A usage count the
//! provider did not report is `null`, and a reported zero stays `0`, because the
//! difference matters to a caller summing them.

use std::io::Write;

use rune_agent::history::History;
use rune_agent::retry::RetryPolicy;
use rune_agent::steering::{Cancellation, SteeringQueue};
use rune_agent::turn::{self, Event, Host, StopReason};
use rune_core::budget::{Budget, BudgetSet, LimitName};
use rune_core::config::{Layer, Settings};
use rune_core::error::{ErrorCode, ErrorDetail, Result, RuneError};
use rune_core::id::SessionId;
use rune_core::paths::Paths;
use rune_net::cost::{Cost, Tally};
use rune_net::message::{ContentPart, ToolSpec};
use rune_net::provider::Provider;
use rune_net::stream::{FinishReason, Usage};
use rune_net::transport::{Endpoint, StreamOutcome};
use rune_policy::{Outcome, RuleSet};
use rune_session::event::Choice;
use rune_session::{SessionEvent, SessionStore};
use rune_tools::{ExecutionContext, Registry, ToolOutput};
use serde::Serialize;

use crate::auto_review::{AutoReview, OpenCall, Verdict, held_reason};
use crate::output_schema::OutputSchema;
use crate::parts::{self, Parts, Place};
use crate::proof::{VerificationFacts, workspace_relative};
use crate::when;

/// Exit code for a successful run.
pub const EXIT_OK: u8 = 0;

/// Exit code for a failed run.
pub const EXIT_FAILURE: u8 = 1;

/// Exit status when a `user_prompt` hook blocked the prompt.
pub const EXIT_BLOCKED: u8 = 2;

/// Exit status when a limit ended the run and its output is usable.
pub const EXIT_LIMIT: u8 = 3;

/// Exit status when the answer does not match the schema asked for.
pub const EXIT_MISMATCH: u8 = 4;

/// Exit status when the run ended by itself and its goal is not met.
pub const EXIT_GOAL: u8 = 5;

/// Exit status when SIGINT stopped the run.
pub const EXIT_SIGINT: u8 = 130;

/// Exit status when SIGTERM or SIGHUP stopped the run.
pub const EXIT_SIGTERM: u8 = 143;

/// The exit code for a finished run.
///
/// A script reads the outcome from it alone: 0 finished, 1 failed, 3 a limit
/// ended the run with a usable result, 130 and 143 a signal stopped it. A run
/// that finished is held to its schema and its goal after this.
#[must_use]
pub fn exit_code(stop: StopReason, error: Option<&RuneError>, signal: Option<i32>) -> u8 {
    if let Some(signal) = signal {
        return if signal == crate::shutdown::SIGINT {
            EXIT_SIGINT
        } else {
            EXIT_SIGTERM
        };
    }
    match stop {
        StopReason::Completed if error.is_none() => EXIT_OK,
        StopReason::StepLimit
        | StopReason::OutputLimit
        | StopReason::TimeLimit
        | StopReason::SpendLimit
        | StopReason::ObjectiveBudget => EXIT_LIMIT,
        StopReason::Completed
        | StopReason::ProviderFailure
        | StopReason::Refused
        | StopReason::ContentFilter
        | StopReason::Stalled
        | StopReason::Cancelled => EXIT_FAILURE,
    }
}

/// Largest prompt accepted from standard input.
pub const MAX_STDIN_PROMPT_BYTES: usize = 8 * 1024 * 1024;

/// Options for one run.
#[derive(Clone, Debug, Default)]
pub struct Options {
    /// The prompt text.
    pub prompt: String,
    /// What the user typed, when the prompt is text of the project's that it
    /// stands for.
    pub typed: Option<String>,
    /// What was piped in beside the prompt, sent with it but kept apart from it:
    /// it is material to work on, not the user's own words.
    pub piped: Option<String>,
    /// Explicit local image paths to attach to the user prompt.
    pub images: Vec<std::path::PathBuf>,
    /// Emit one JSON object instead of Markdown.
    pub json: bool,
    /// Stream bounded JSONL records instead of Markdown or one JSON result.
    pub jsonl: bool,
    /// Do not create or update a session.
    pub no_save: bool,
    /// Refuse tools that do not declare themselves read-only, before policy grants.
    pub read_only: bool,
    /// Whether the session it goes on with is in plan mode, which only reads.
    pub planning: bool,
    /// Step cap from the command line: `Some(0)` removes any cap.
    pub max_steps: Option<u64>,
    /// Wall-clock limit for the whole run.
    pub timeout: Option<std::time::Duration>,
    /// How long the run may wait in all for limits to reset.
    pub wait_for_limit: Option<std::time::Duration>,
    /// Spending limit from `--max-cost`, in cents.
    pub max_cost_cents: Option<u64>,
    /// Id to save the run under, chosen before the run so the JSONL `start`
    /// record can name it; one is generated when absent.
    pub session_id: Option<SessionId>,
    /// The objective added to the instructions.
    pub goal: Option<String>,
    /// Check the result against the objective before finishing.
    pub judge: bool,
    /// Add the last request's estimated tokens by part to the JSON result.
    pub context_report: bool,
    /// Whether the workspace is snapshotted before and after the turn.
    pub checkpoints: bool,
    /// A saved session whose unfinished last turn this run continues, in
    /// place of a prompt.
    pub continue_turn: Option<SessionId>,
    /// A saved session the prompt is sent to as its next message.
    pub resume: Option<SessionId>,
    /// Go on with it here although it belongs to another folder.
    pub here: bool,
    /// The schema the final answer has to match.
    pub output_schema: Option<OutputSchema>,
    /// Where the final answer is written, besides standard output.
    pub output_file: Option<camino::Utf8PathBuf>,
}

/// A saved session this run goes on with, held open so no other process writes
/// to it between reading the conversation and adding to it.
struct Resumed {
    /// The session continued.
    id: SessionId,
    store: SessionStore,
    /// Its conversation, with interrupted calls answered as interrupted.
    history: History,
    /// Number of the turn this run adds.
    turn: u64,
    /// Where its last turn stopped, when that turn is what the run finishes.
    unfinished: Option<crate::continue_turn::Unfinished>,
    /// The prompt of its last turn, which an implicit goal is taken from.
    prompt: String,
    /// What of that prompt the user wrote themselves.
    typed: String,
    /// The objective it was given last.
    objective: Option<String>,
    /// What it was left on.
    choice: Option<Choice>,
    /// The commands that ended with it.
    left_running: Vec<crate::left_running::Left>,
    /// The folder it was in before this run, when that is another.
    moved: Option<crate::session_folder::Other>,
    /// Its name and those of the sessions it was branched from.
    counted: Vec<String>,
}

/// The spending limit `/budget` gave the session a run goes on with.
struct SessionLimit {
    /// What the session had cost when the run began, in millionths of a dollar.
    before: Option<u64>,
    /// In millionths of a dollar too.
    limit: u64,
}

impl SessionLimit {
    /// Refuses another request once the session and this run have reached it.
    fn check(&self, run: Option<u64>) -> Result<()> {
        let spent = match (self.before, run) {
            (Some(before), Some(run)) => Some(before.saturating_add(run)),
            (before, run) => before.or(run),
        };
        rune_agent::spend_limit::check(spent, Some(self.limit), "session").map_err(|err| {
            err.with_hint("it was set in this session: raise it there with /budget, or give this run another with --limit session_spend_cents=<cents>")
        })
    }
}

impl Resumed {
    /// Opens the session. With `unfinished` its last turn is what is continued,
    /// and one that cannot be is refused. So is one of another folder, unless it is
    /// gone or the session is wanted `here`.
    fn open(paths: &Paths, id: &SessionId, unfinished: bool, here: bool) -> Result<Self> {
        let (store, state) = crate::session_log::open_to_go_on(paths, id)?;
        let moved = crate::session_folder::Other::than(
            &crate::current_workspace()?,
            state.workspace.as_deref(),
        );
        if let Some(other) = moved.as_ref().filter(|other| !other.gone && !here) {
            return Err(other.refusal(id.as_str()));
        }
        let mut history = crate::session_log::history_from(&state);
        history.name_answers(&rune_session::origin::of_unnamed(store.dir()));
        history.freeze_pins();
        let unfinished = unfinished
            .then(|| crate::continue_turn::classify(&state, &history))
            .transpose()
            .map_err(|settled| {
                RuneError::invalid_field(
                    "--continue-turn",
                    format!(
                        "session `{id}` has no unfinished turn to continue: {}",
                        settled.reason()
                    ),
                )
                .with_hint(format!(
                    "send a new message with `rune ask --resume {id} <prompt>` or `rune resume {id}`"
                ))
            })?;
        let newest = |pick: fn(&SessionEvent) -> Option<&String>| {
            state
                .events
                .iter()
                .rev()
                .find_map(|frame| pick(&frame.event).cloned())
        };
        let prompt = newest(|event| match event {
            SessionEvent::UserMessage { text } => Some(text),
            _ => None,
        });
        let objective = newest(|event| match event {
            SessionEvent::ObjectiveSet { objective }
            | SessionEvent::ObjectiveBudgetSet { objective, .. } => Some(objective),
            _ => None,
        });
        let choice = state
            .events
            .iter()
            .rev()
            .find_map(|frame| match &frame.event {
                SessionEvent::ModelSet(choice) => Some(choice.clone()),
                _ => None,
            });
        let stopped = unfinished.map_or(0, |unfinished| unfinished.turn);
        Ok(Self {
            left_running: crate::left_running::of(&state.events),
            moved,
            counted: state.with_origins(),
            choice,
            id: *id,
            turn: store.turns().max(stopped).saturating_add(1),
            store,
            history,
            unfinished,
            prompt: prompt.unwrap_or_default(),
            typed: crate::session_log::asked(&state.events).unwrap_or_default(),
            objective,
        })
    }

    /// The objective the session's instructions hold: one the model was told
    /// about in a message is not in them.
    fn opening_objective(&self) -> Option<String> {
        self.objective.clone().filter(|objective| {
            let told = objective_update(objective);
            !self
                .history
                .turns()
                .iter()
                .any(|turn| turn.text().contains(&told))
        })
    }
}

/// How the model is told of an objective set after its instructions were sent.
pub(crate) fn objective_update(objective: &str) -> String {
    format!("Session objective: {objective}")
}

/// Appended to the prompt of a run nobody can answer.
pub const RUN_CONTEXT: &str = "<run_context>This is a non-interactive run. Nobody can answer questions or approve actions. When a choice is yours to make, choose and continue. When it is truly the user's, pick the most reasonable option, say which and why, and continue. End with what changed, how it was checked, and what remains.</run_context>";

/// The same note for a read-only review, which changes nothing.
pub const REVIEW_RUN_CONTEXT: &str = "<run_context>This is a non-interactive run. Nobody can answer questions or approve actions. When a choice is yours to make, choose and continue. When it is truly the user's, pick the most reasonable option, say which and why, and continue. End with what you found, how it was checked, and what remains.</run_context>";

/// The note a run's user message ends with: nobody can answer it.
///
/// The note is in the user turn rather than the system prompt so the system
/// prompt stays the same as an interactive session's, cache prefix included.
const fn run_note(read_only: bool) -> &'static str {
    if read_only {
        REVIEW_RUN_CONTEXT
    } else {
        RUN_CONTEXT
    }
}

/// Tells the model what its answer has to be, whether or not the provider
/// enforces it.
fn schema_note(schema: &OutputSchema) -> String {
    format!(
        "<output_schema>A program reads your last message. Make it one JSON value that matches this JSON Schema, with no text around it and no code fence:\n{}</output_schema>",
        schema.value()
    )
}

/// Refuses an answer file that could not be written once the run has been paid for.
fn check_output_file(path: &camino::Utf8Path) -> Result<()> {
    let folder = path.parent().filter(|folder| !folder.as_str().is_empty());
    if path.is_dir() || folder.is_some_and(|folder| !folder.is_dir()) {
        return Err(RuneError::invalid_field(
            "--output-file",
            format!("`{path}` is not a file in a directory that exists"),
        ));
    }
    Ok(())
}

fn warn_on_stderr(message: &str) {
    let _ = writeln!(std::io::stderr(), "warning: {message}");
}

/// A command on one line, cut where it is long.
fn named_command(command: &str) -> String {
    /// Most characters of it.
    const MOST: usize = 100;
    let line = command.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(MOST) {
        Some((end, _)) => format!("{}...", line.get(..end).unwrap_or(&line)),
        None => line,
    }
}

/// Tells the model, before its answer counts, that what still runs ends with the run.
fn still_running_note(running: &[rune_tools::BackgroundTask]) -> String {
    let running: Vec<String> = running
        .iter()
        .map(|task| format!("`{}` (session {})", named_command(&task.command), task.id))
        .collect();
    format!(
        concat!(
            "<harness_check>Still running: {}. The run ends with your answer, and this is ",
            "stopped then, finished or not. If its result is needed, wait for it with the shell ",
            "tool; if not, stop it. Then say how it ended.",
            rune_agent::after_an_answer!()
        ),
        running.join(", ")
    )
}

/// Runs a run's `session_end` hooks when it is dropped.
struct SessionEnd<'a> {
    hooks: &'a crate::hooks::Detached,
    reason: &'static str,
}

impl Drop for SessionEnd<'_> {
    fn drop(&mut self) {
        self.hooks.observe(
            rune_core::config::HookEvent::SessionEnd,
            &crate::hooks::payload("reason", self.reason),
            &warn_on_stderr,
        );
    }
}

/// The section sizes a context report needs, from the assembled base prompt.
pub(crate) fn instruction_sizes(
    prompt: &rune_context::prompt::Prompt,
) -> rune_agent::tokens::InstructionSizes {
    use rune_context::prompt::Section;
    rune_agent::tokens::InstructionSizes {
        base: prompt
            .section_bytes(Section::System)
            .saturating_add(prompt.section_bytes(Section::ToolGuidance))
            .saturating_add(prompt.section_bytes(Section::ModelNotes)),
        skill_catalog: prompt.section_bytes(Section::SkillCatalog),
        project: prompt.section_bytes(Section::ProjectContext),
        map: 0,
    }
}

/// The limits instructions are built with, after the `map` experiment: `off`
/// turns the repository map off, `on` turns it on at its default size when the
/// configured size is zero.
pub(crate) fn map_limits(
    limits: &BudgetSet,
    experiments: rune_core::experiment::Experiments,
) -> std::borrow::Cow<'_, BudgetSet> {
    let bytes = match experiments.map {
        None => return std::borrow::Cow::Borrowed(limits),
        Some(false) => Budget::Bounded(0),
        Some(true) => {
            if limits
                .get(LimitName::RepositoryMapBytes)
                .value()
                .unwrap_or(0)
                > 0
            {
                return std::borrow::Cow::Borrowed(limits);
            }
            LimitName::RepositoryMapBytes.default_value()
        }
    };
    let mut forced = limits.clone();
    if forced
        .set(LimitName::RepositoryMapBytes, bytes, Layer::Environment)
        .is_err()
    {
        return std::borrow::Cow::Borrowed(limits);
    }
    std::borrow::Cow::Owned(forced)
}

/// Reads a dollar amount with at most two decimals, such as `2.50`, as cents.
#[must_use]
pub fn parse_cents(raw: &str) -> Option<u64> {
    let (whole, fraction) = raw.split_once('.').unwrap_or((raw, ""));
    let digits = |text: &str| text.bytes().all(|byte| byte.is_ascii_digit());
    if whole.is_empty() || !digits(whole) || fraction.len() > 2 || !digits(fraction) {
        return None;
    }
    if raw.contains('.') && fraction.is_empty() {
        return None;
    }
    let cents = format!("{fraction:0<2}").parse::<u64>().ok()?;
    whole
        .parse::<u64>()
        .ok()?
        .checked_mul(100)?
        .checked_add(cents)
}

/// Hard cap for one JSONL record, including its terminating newline.
pub const MAX_JSONL_EVENT_BYTES: usize = 1024 * 1024;

/// Raw delta chunk cap, allowing even six-byte JSON escapes within the record cap.
const MAX_JSONL_DELTA_BYTES: usize = 8 * 1024;

/// Version of the JSONL record set, in the `start` record.
const JSONL_SCHEMA: u32 = 2;

/// Longest prompt text in the `prompt` record.
const MAX_JSONL_PROMPT_BYTES: usize = 512 * 1024;

/// Longest reasoning text in a `reasoning` record.
const MAX_JSONL_REASONING_BYTES: usize = 256 * 1024;

/// Longest tool output kept in a `tool_result` record's preview.
const MAX_JSONL_PREVIEW_BYTES: usize = 2048;

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum JsonlEvent<'a> {
    Start {
        schema: u32,
        session_id: String,
        model: &'a str,
        provider: String,
        cwd: String,
        version: &'static str,
        ts: String,
    },
    Prompt {
        text: &'a str,
        ts: String,
    },
    StepStart {
        step: u32,
        ts: String,
    },
    StepRestart {
        step: u32,
    },
    TextDelta {
        step: u32,
        delta: &'a str,
    },
    Reasoning {
        step: u32,
        text: &'a str,
        truncated: bool,
    },
    StepFinish {
        step: u32,
        finish: &'static str,
        usage: StepUsage,
        #[serde(skip_serializing_if = "Option::is_none")]
        cost_usd: Option<String>,
        ts: String,
    },
    ToolCall {
        step: u32,
        id: &'a str,
        name: &'a str,
        arguments: serde_json::Value,
        ts: String,
    },
    ToolProgress {
        step: u32,
        id: &'a str,
        text: &'a str,
        ts: String,
    },
    ToolResult {
        step: u32,
        id: &'a str,
        ok: bool,
        executed: bool,
        elapsed_ms: u64,
        bytes: usize,
        preview: &'a str,
        ts: String,
    },
    LimitWait {
        step: u32,
        wait_ms: u64,
        until: String,
        ts: String,
    },
    Retry {
        step: u32,
        attempt: usize,
        wait_ms: u64,
        retry_at: String,
        kind: &'static str,
        ts: String,
    },
    ContextPruned {
        results: usize,
        tokens_freed: u64,
    },
    Notice {
        text: &'a str,
    },
    Compaction {
        before_tokens: u64,
        after_tokens: u64,
        ts: String,
    },
    PlanUpdated {
        update: &'a rune_tools::PlanUpdate,
    },
    Final {
        result: &'a JsonResult,
    },
}

/// Characters of an action that a line about it shows.
const BRIEF_ACTION: usize = 120;

/// An action as a part of one line: a command can be a script of many.
fn in_brief(action: &str) -> String {
    let lines = action.lines().count();
    let first = action.lines().next().unwrap_or_default();
    // Many commands begin by going to the project, by its whole path.
    let first = match first.split_once(" && ") {
        Some((start, rest)) if start.starts_with("cd ") && !rest.is_empty() => rest,
        _ => first,
    };
    let mut brief: String = first.chars().take(BRIEF_ACTION).collect();
    if lines > 1 {
        return format!("{brief} ... ({lines} lines)");
    }
    if brief.len() < first.len() {
        brief.push_str(" ...");
    }
    brief
}

/// What a run's helper requests used, kept apart from its own steps.
#[derive(Debug, Default)]
struct HelperSpend {
    /// Usage of each helper, by its name in the JSON result.
    by_helper: rune_core::SortedMap<String, Usage>,
}

impl HelperSpend {
    /// Adds one request.
    fn add(&mut self, label: &str, usage: &Usage) {
        let helper = self.by_helper.entry(label.replace(' ', "_")).or_default();
        *helper = helper.merge_sum(*usage);
    }

    /// Returns what every helper used.
    fn total(&self) -> Usage {
        self.by_helper
            .values()
            .fold(Usage::default(), |sum, usage| sum.merge_sum(*usage))
    }

    /// Returns the per-helper object of the JSON result.
    fn report(&self) -> rune_core::SortedMap<String, UsageReport> {
        let helpers = self.by_helper.iter();
        helpers
            .map(|(name, usage)| (name.clone(), UsageReport::from(usage)))
            .collect()
    }
}

/// One step's usage as the provider reported it; an unreported count is null.
///
/// The field names are the record's wire names, shared with the `usage` of the
/// final result, so the repeated suffix stays.
#[allow(clippy::struct_field_names)]
#[derive(Serialize)]
struct StepUsage {
    input_tokens: Option<u64>,
    cached_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
    output_tokens: Option<u64>,
    reasoning_tokens: Option<u64>,
}

impl From<&Usage> for StepUsage {
    fn from(usage: &Usage) -> Self {
        Self {
            input_tokens: usage.input_tokens,
            cached_tokens: usage.cache_read_tokens,
            cache_write_tokens: usage.cache_write_tokens,
            output_tokens: usage.output_tokens,
            reasoning_tokens: usage.reasoning_tokens,
        }
    }
}

/// The current UTC time with millisecond precision, such as
/// `2026-11-10T09:12:03.123Z`.
fn jsonl_timestamp() -> String {
    rfc3339(std::time::SystemTime::now())
}

/// Formats a time as RFC 3339 UTC with milliseconds.
fn rfc3339(time: std::time::SystemTime) -> String {
    let millis = time
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        });
    jiff::Timestamp::from_millisecond(millis)
        .map(|timestamp| format!("{timestamp:.3}"))
        .unwrap_or_default()
}

/// The longest prefix of `text` within `limit` bytes that ends on a character.
fn cut_at_boundary(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    &text[..end]
}

/// Stages one complete record without ever growing beyond the wire cap.
#[derive(Default)]
struct JsonlBuffer {
    bytes: Vec<u8>,
    overflow: bool,
}

impl Write for JsonlBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > (MAX_JSONL_EVENT_BYTES - 1).saturating_sub(self.bytes.len()) {
            self.overflow = true;
            return Err(std::io::Error::other("JSONL event exceeds its byte cap"));
        }
        let required = self.bytes.len().saturating_add(bytes.len());
        if self.bytes.capacity() < required {
            let capacity = self
                .bytes
                .capacity()
                .saturating_mul(2)
                .max(required)
                .min(MAX_JSONL_EVENT_BYTES);
            self.bytes
                .reserve_exact(capacity.saturating_sub(self.bytes.len()));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// When the run's first record was written, which every record's `t_ms` counts from.
static JSONL_STARTED: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

fn write_jsonl(writer: &mut impl Write, event: &JsonlEvent<'_>) -> Result<()> {
    let started = *JSONL_STARTED.get_or_init(std::time::Instant::now);
    let mut buffer = JsonlBuffer::default();
    if let Err(error) = serde_json::to_writer(&mut buffer, event) {
        return Err(if buffer.overflow {
            RuneError::too_large(
                "jsonl_event",
                MAX_JSONL_EVENT_BYTES + 1,
                MAX_JSONL_EVENT_BYTES,
            )
        } else {
            RuneError::new(ErrorCode::Internal, error.to_string())
        });
    }
    // Every record is an object, so the elapsed time joins it before the
    // closing brace; a reader can then time first output and each step.
    if buffer.bytes.last() == Some(&b'}') {
        buffer.bytes.pop();
        let elapsed = started.elapsed().as_millis();
        buffer
            .bytes
            .extend_from_slice(format!(",\"t_ms\":{elapsed}}}").as_bytes());
    }
    buffer.bytes.reserve_exact(1);
    buffer.bytes.push(b'\n');
    writer
        .write_all(&buffer.bytes)
        .and_then(|()| writer.flush())
        .map_err(|error| RuneError::new(ErrorCode::IoFailure, error.to_string()))?;
    Ok(())
}

fn write_text_deltas(writer: &mut impl Write, step: u32, mut delta: &str) -> Result<()> {
    while !delta.is_empty() {
        let mut end = delta.len().min(MAX_JSONL_DELTA_BYTES);
        while !delta.is_char_boundary(end) {
            end = end.saturating_sub(1);
        }
        write_jsonl(
            writer,
            &JsonlEvent::TextDelta {
                step,
                delta: &delta[..end],
            },
        )?;
        delta = &delta[end..];
    }
    Ok(())
}

/// Starts the JSONL stream before prompt validation or provider setup.
///
/// `session_id` is the id the run will be saved under, or `None` with
/// `--no-save`.
pub fn start_jsonl(settings: &Settings, session_id: Option<&SessionId>) -> Result<()> {
    write_jsonl(
        &mut std::io::stdout().lock(),
        &JsonlEvent::Start {
            schema: JSONL_SCHEMA,
            session_id: session_id.map(ToString::to_string).unwrap_or_default(),
            model: &settings.model,
            provider: settings.provider.to_string(),
            cwd: crate::current_workspace()
                .map(|workspace| workspace.to_string())
                .unwrap_or_default(),
            version: crate::version::VERSION,
            ts: jsonl_timestamp(),
        },
    )
}

/// Emits a final record. One that is too large first leaves out what it says more
/// than once, and only then is replaced with a bounded failure.
/// Returns the effective exit code and prints any size diagnostic on stderr.
pub fn final_jsonl(result: &JsonResult) -> Result<u8> {
    let write = |result: &JsonResult| {
        write_jsonl(&mut std::io::stdout().lock(), &JsonlEvent::Final { result })
    };
    let mut written = write(result);
    if matches!(&written, Err(error) if error.code() == ErrorCode::TooLarge) {
        let mut brief = result.clone();
        // The text was streamed before this record.
        brief
            .narration
            .retain(|entry| matches!(entry, NarrationReport::Tool { .. }));
        written = write(&brief);
        if written.is_err() && !brief.final_output.is_empty() {
            brief.output.clear();
            written = write(&brief);
        }
    }
    match written {
        Ok(()) => Ok(u8::try_from(result.exit_code).unwrap_or(EXIT_FAILURE)),
        Err(error) if error.code() == ErrorCode::TooLarge => {
            let failure = JsonResult::failure("", result.effort, &error, i32::from(EXIT_FAILURE));
            write_jsonl(
                &mut std::io::stdout().lock(),
                &JsonlEvent::Final { result: &failure },
            )?;
            let _ = writeln!(std::io::stderr().lock(), "rune: {error}");
            Ok(EXIT_FAILURE)
        }
        Err(error) => Err(error),
    }
}

/// One tool call as reported in the JSON result.
#[derive(Clone, Debug, Serialize)]
pub struct ToolCallReport {
    /// Tool name.
    pub name: String,
    /// `success` or `error`.
    pub status: &'static str,
    /// The call's `action` argument, for a tool that takes one, such as
    /// `run`, `interact` or `stop` for `shell`; it shows how often a run
    /// polled a running command.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// The id the model gave the call, as in the session and the JSONL records.
    pub id: String,
    /// What the call acts on, such as a path, a command or an address, without
    /// secrets. Absent for a tool that acts on nothing named.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// How long the call ran. Absent when it did not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Exit status of a command that ended during the call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
}

/// Longest `target` of a call in the JSON result.
const MAX_TARGET_BYTES: usize = 1024;

/// The `action` argument of a call, when it is a short word.
fn call_action(arguments: &str) -> Option<String> {
    let arguments: serde_json::Value = serde_json::from_str(arguments).ok()?;
    let action = arguments.get("action")?.as_str()?;
    (action.len() <= 32).then(|| action.to_owned())
}

/// One entry of the run's narration: `{"text": ...}` or `{"tool": name, "status": ...}`.
#[derive(Clone, Debug, Serialize)]
#[serde(untagged)]
pub enum NarrationReport {
    /// Text the model wrote.
    Text {
        /// The text.
        text: String,
    },
    /// A tool call.
    Tool {
        /// Tool name.
        tool: String,
        /// `success`, `error`, or `not_run`.
        status: &'static str,
    },
}

/// Serde skip test for a count that is left out when zero.
fn is_zero(value: &u32) -> bool {
    *value == 0
}

/// The JSON result object.
///
/// Field order here is the field order on the wire, because the struct is
/// serialized in declaration order.
#[derive(Clone, Debug, Serialize)]
pub struct JsonResult {
    /// Assistant text produced during the request.
    pub output: String,
    /// The completed final response, or an empty string.
    pub final_output: String,
    /// The answer as a value, when it matches the schema it was asked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub structured_output: Option<serde_json::Value>,
    /// What keeps the answer from matching the schema. Absent when it matches
    /// or none was asked for.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub schema_errors: Vec<String>,
    /// Process exit code this run will use.
    pub exit_code: i32,
    /// Why the run stopped, by its wire name; null when no model step started.
    pub stop_reason: Option<&'static str>,
    /// Model identifier that served the request.
    pub model: String,
    /// Reasoning effort sent with the requests, after the model's default and clamping.
    pub effort: &'static str,
    /// Upstream provider that served it, when the endpoint reported one.
    pub resolved_provider: Option<String>,
    /// Session identifier, empty when the run was not saved.
    pub session_id: String,
    /// Model steps taken.
    pub steps: u32,
    /// How long the run waited for limits to reset. Absent when it did not.
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub limit_wait_ms: u64,
    /// Token counts. A count the provider did not report is absent.
    pub usage: UsageReport,
    /// The part of `usage` each helper accounts for, by name. Absent when none ran.
    #[serde(skip_serializing_if = "rune_core::SortedMap::is_empty")]
    pub helper_usage: rune_core::SortedMap<String, UsageReport>,
    /// The part of `usage` the run's subagents account for, by the model they ran
    /// on. Absent when none made a request.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub subagent_usage: Vec<ChildReport>,
    /// Tool calls requested by the provider, in order.
    pub tool_calls: Vec<ToolCallReport>,
    /// Tool calls that ran after their name or arguments were repaired.
    pub repaired_calls: u32,
    /// What the run said and which tools it called, in the order they
    /// happened, so text written between calls keeps its place.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub narration: Vec<NarrationReport>,
    /// Estimated cost in US dollars as a decimal string, from the declared or
    /// published prices. Absent when any request's cost is unknown, so it is
    /// always the whole.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<String>,
    /// Requests whose cost is unknown.
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub unpriced_requests: u64,
    /// Requests that a plan covers, which have no cost.
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub plan_requests: u64,
    /// The last request's estimated tokens by part, with `--context-report`.
    /// Absent when no request was built.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<rune_agent::tokens::ContextBreakdown>,
    /// Experiment keys that differ from the default, as `key=value` pairs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub experiment: Option<String>,
    /// Whether a check ran after the last change to a file and how it ended:
    /// `verified`, `partial`, `checked`, `failed`, `unverified`, `unknown` when
    /// a command's changes could not all be seen, or `not_applicable` when
    /// nothing changed. Absent when the run failed before finishing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification: Option<&'static str>,
    /// What `verification` rests on. Absent when `verification` is absent or
    /// nothing changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification_facts: Option<VerificationFacts>,
    /// The same as one line for a person.
    #[serde(skip)]
    pub proof: Option<String>,
    /// Whether any changed path looks like a test file. Absent when `verification` is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tests_modified: Option<bool>,
    /// Notes the harness added during the run, counted by kind, such as
    /// `verification` or `question_nudge`. Absent when there were none.
    #[serde(skip_serializing_if = "rune_core::SortedMap::is_empty")]
    pub notes: rune_core::SortedMap<&'static str, u32>,
    /// Files changed during the run, by the edit tools or by commands, without
    /// ignored paths and build output. Absent when `verification` is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed_files: Option<u32>,
    /// What the harness did during the run, counted, for comparing runs.
    /// Absent when every count is zero.
    #[serde(skip_serializing_if = "RunCounters::is_empty")]
    pub counters: RunCounters,
    /// Notes the harness added because a check kept failing. Absent when zero.
    #[serde(skip_serializing_if = "is_zero")]
    pub stall_notes: u32,
    /// The commands that still ran when the run ended, and were stopped then.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub stopped_commands: Vec<String>,
    /// The goal judge's rounds, last verdict and token use, when a judge was on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub judge: Option<JudgeJson>,
    /// Where the goal stands, when it was to be checked: `met`, `not_met`,
    /// `blocked` or `unknown`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub goal: Option<&'static str>,
    /// Failure detail, present only when the run failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Stable failure code, present only when the run failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<ErrorCode>,
    /// Structured failure context, present only when nonempty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_detail: Option<ErrorDetail>,
}

/// What the subagents on one model used.
#[derive(Clone, Debug, Serialize)]
pub struct ChildReport {
    /// The provider that served it.
    pub provider: String,
    /// The model.
    pub model: String,
    /// Requests made.
    pub requests: u64,
    /// Token counts, as in the run's `usage`.
    pub usage: UsageReport,
    /// As the run's `cost_usd`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<String>,
}

/// Sums what the subagents on one model used.
#[derive(Default)]
struct ChildSpend {
    requests: u64,
    usage: Usage,
    spent: Tally,
}

impl ChildSpend {
    fn add(
        &mut self,
        provider: &str,
        model: &str,
        usage: &Usage,
        prices: &crate::spend::PriceBook,
    ) {
        self.requests = self.requests.saturating_add(1);
        self.usage = self.usage.merge_sum(*usage);
        let cost = prices.cost_now(provider, model, usage);
        self.spent.add(provider, model, usage, cost);
    }

    fn report(&self, provider: &str, model: &str, prices: &crate::spend::PriceBook) -> ChildReport {
        let mut spent = self.spent.clone();
        spent.settle(|provider, model, usage, at| prices.cost(provider, model, usage, at));
        ChildReport {
            provider: provider.to_owned(),
            model: model.to_owned(),
            requests: self.requests,
            usage: UsageReport::from(&self.usage),
            cost_usd: spent.cost().whole().map(rune_net::models_dev::dollars),
        }
    }
}

/// Counts of what the harness did during a run.
///
/// Each one is a cost or a symptom an experiment compares between two
/// configurations; none of them is visible from the tool calls alone without
/// re-deriving the harness's own rules.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct RunCounters {
    /// Input tokens of the first request, the fixed cost every step pays.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_input_tokens: Option<u64>,
    /// Bytes of tool results the model was sent.
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub tool_result_bytes: u64,
    /// Calls to an edit tool that failed.
    #[serde(skip_serializing_if = "is_zero")]
    pub edit_failures: u32,
    /// Calls refused by policy, a hook or the user.
    #[serde(skip_serializing_if = "is_zero")]
    pub refusals: u32,
    /// Reads of a running command that sent it nothing.
    #[serde(skip_serializing_if = "is_zero")]
    pub polls: u32,
    /// Subagents started.
    #[serde(skip_serializing_if = "is_zero")]
    pub subagents: u32,
    /// Times the conversation was summarized.
    #[serde(skip_serializing_if = "is_zero")]
    pub compactions: u32,
    /// Old tool results cleared to make room.
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub pruned_results: u64,
}

impl RunCounters {
    /// Returns true when nothing was counted.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Counts one finished tool call.
    fn finished(&mut self, call: &turn::PreparedCall, failed: bool, bytes: usize) {
        self.tool_result_bytes = self
            .tool_result_bytes
            .saturating_add(u64::try_from(bytes).unwrap_or(u64::MAX));
        match call.name.as_str() {
            "edit_file" | "apply_patch" | "write_file" | "rename_file" if failed => {
                self.edit_failures = self.edit_failures.saturating_add(1);
            }
            "subagent" => self.subagents = self.subagents.saturating_add(1),
            "shell" if is_poll(&call.arguments) => self.polls = self.polls.saturating_add(1),
            _ => {}
        }
    }
}

/// Returns true for a shell call that reads a running command without input.
fn is_poll(arguments: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(arguments) else {
        return false;
    };
    value.get("action").and_then(serde_json::Value::as_str) == Some("interact")
        && value
            .get("chars")
            .and_then(serde_json::Value::as_str)
            .is_none_or(str::is_empty)
}

/// Serde helper for counts that are absent at zero.
#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

/// What the goal judge did during a run.
#[derive(Clone, Debug, Serialize)]
pub struct JudgeJson {
    /// Judge requests made.
    pub rounds: u32,
    /// The last verdict: `done`, `continue` or `blocked`, or `failed` when there
    /// was none.
    pub status: String,
    /// The reason given with the last verdict.
    pub reason: String,
    /// Input tokens of the judge requests.
    pub input_tokens: u64,
    /// Output tokens of the judge requests.
    pub output_tokens: u64,
}

/// Token counts as reported.
// The field names are the keys of the JSON contract, so they keep the suffix.
#[allow(clippy::struct_field_names)]
#[derive(Clone, Debug, Default, Serialize)]
pub struct UsageReport {
    /// Input tokens, or absent when unreported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    /// Output tokens, or absent when unreported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    /// Input tokens read from a prompt cache, part of the input count.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    /// Input tokens written to a prompt cache, part of the input count.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
}

impl From<&Usage> for UsageReport {
    fn from(usage: &Usage) -> Self {
        Self {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cache_read_tokens: usage.cache_read_tokens,
            cache_write_tokens: usage.cache_write_tokens,
        }
    }
}

impl JsonResult {
    /// Builds a failing result, used so `--json` always emits one object.
    #[must_use]
    pub fn failure(model: &str, effort: &'static str, error: &RuneError, exit_code: i32) -> Self {
        Self {
            output: String::new(),
            final_output: String::new(),
            structured_output: None,
            schema_errors: Vec::new(),
            exit_code,
            stop_reason: None,
            model: model.to_owned(),
            effort,
            resolved_provider: None,
            session_id: String::new(),
            steps: 0,
            limit_wait_ms: 0,
            usage: UsageReport::default(),
            helper_usage: rune_core::SortedMap::new(),
            subagent_usage: Vec::new(),
            tool_calls: Vec::new(),
            repaired_calls: 0,
            narration: Vec::new(),
            cost_usd: None,
            unpriced_requests: 0,
            plan_requests: 0,
            context: None,
            experiment: None,
            verification: None,
            verification_facts: None,
            proof: None,
            tests_modified: None,
            notes: rune_core::SortedMap::new(),
            changed_files: None,
            counters: RunCounters::default(),
            stall_notes: 0,
            stopped_commands: Vec::new(),
            judge: None,
            goal: None,
            error: Some(error.message().to_owned()),
            error_code: Some(error.code()),
            error_detail: (!error.detail().is_empty()).then(|| error.detail().clone()),
        }
    }

    /// Holds a usable answer to the schema it was asked for. `text` is what the
    /// model wrote last; one that does not match is no answer.
    fn settle_schema(&mut self, schema: &OutputSchema, text: &str) {
        match schema.check(text) {
            Ok((json, value)) => {
                json.clone_into(&mut self.final_output);
                self.structured_output = Some(value);
            }
            Err(problems) => {
                self.final_output.clear();
                if [EXIT_OK, EXIT_LIMIT, EXIT_GOAL]
                    .map(i32::from)
                    .contains(&self.exit_code)
                {
                    self.fail(
                        EXIT_MISMATCH,
                        ErrorCode::OutputMismatch,
                        format!(
                            "the answer does not match the output schema: {}",
                            problems.join("; ")
                        ),
                    );
                }
                self.schema_errors = problems;
            }
        }
    }

    /// Turns a finished run into a failed one.
    fn fail(&mut self, exit_code: u8, code: ErrorCode, message: String) {
        self.exit_code = i32::from(exit_code);
        self.error = Some(message);
        self.error_code = Some(code);
        self.error_detail = None;
    }

    /// Renders the object as one line of JSON.
    pub fn render(&self) -> Result<String> {
        serde_json::to_string(self)
            .map_err(|err| RuneError::new(ErrorCode::Internal, err.to_string()))
    }
}

/// Reads the prompt from standard input.
///
/// Bounded, because a prompt is attacker-controlled in a pipeline and an
/// unbounded read would let it exhaust memory.
pub fn read_stdin_prompt() -> Result<String> {
    use std::io::Read;

    let mut buffer = Vec::new();
    let stdin = std::io::stdin();
    let mut handle = stdin.lock().take((MAX_STDIN_PROMPT_BYTES + 1) as u64);
    handle.read_to_end(&mut buffer)?;

    if buffer.len() > MAX_STDIN_PROMPT_BYTES {
        return Err(RuneError::too_large(
            "prompt",
            buffer.len(),
            MAX_STDIN_PROMPT_BYTES,
        ));
    }

    Ok(String::from_utf8_lossy(&buffer).trim_end().to_owned())
}

/// How long standard input has to start before a prompt goes on without it.
///
/// A program that runs Rune and leaves the pipe open without writing to it
/// must not hang the run.
const PIPED_START: std::time::Duration = std::time::Duration::from_secs(1);

/// Reads what was piped in beside a prompt given as an argument.
///
/// Nothing is read from a terminal. Once the first byte arrives the rest is
/// waited for, however slow the program writing it is.
pub fn read_piped_input() -> Result<Option<String>> {
    use std::io::{IsTerminal as _, Read as _};

    if std::io::stdin().is_terminal() {
        return Ok(None);
    }
    let (started, first) = rune_core::channel::unbounded();
    let reader = std::thread::spawn(move || -> std::io::Result<Vec<u8>> {
        let mut input = std::io::stdin().lock();
        let mut buffer = vec![0; 1];
        let read = input.read(&mut buffer);
        let late = started.send(()).is_err();
        if late && matches!(read, Ok(1)) {
            let _ = writeln!(
                std::io::stderr(),
                "rune: what arrived on standard input came after the prompt had gone and was not read; to wait for a slow program, let it write to a file first"
            );
            return Ok(Vec::new());
        }
        // A process started without a usable standard input has none to read.
        if !matches!(read, Ok(1)) {
            return Ok(Vec::new());
        }
        input
            .take(MAX_STDIN_PROMPT_BYTES as u64)
            .read_to_end(&mut buffer)?;
        Ok(buffer)
    });
    // Most programs that leave it open never write to it, so nothing is said
    // unless something does come.
    if first.recv_timeout(PIPED_START).is_err() {
        return Ok(None);
    }
    let buffer = reader.join().map_err(|_| {
        RuneError::new(
            ErrorCode::Internal,
            "standard input could not be read to its end",
        )
    })??;
    if buffer.len() > MAX_STDIN_PROMPT_BYTES {
        return Err(
            RuneError::too_large("standard input", buffer.len(), MAX_STDIN_PROMPT_BYTES).with_hint(
                "name the file in the prompt instead, so the model reads the parts it needs",
            ),
        );
    }
    let text = String::from_utf8_lossy(&buffer).trim_end().to_owned();
    Ok((!text.is_empty()).then_some(text))
}

/// Joins a prompt and what was piped in beside it.
fn with_piped(prompt: &str, piped: Option<&str>) -> String {
    piped.map_or_else(
        || prompt.to_owned(),
        |piped| format!("{prompt}\n\n<standard-input>\n{piped}\n</standard-input>"),
    )
}

/// Noninteractive composition of the shared agent loop and built-in tools.
struct AskHost<'a> {
    /// The reasoning effort sent, after the model's default and clamping.
    effort: rune_core::config::Effort,
    /// The cache routing key of every request of this run, taken from the
    /// first request's prefix.
    cache_key: std::sync::OnceLock<String>,
    /// The name of this session for a gateway that routes by conversation.
    conversation: String,
    settings: &'a Settings,
    /// State paths, where an overflow's bound is saved for later runs.
    paths: &'a Paths,
    /// The instructions as last built from disk: at the start of the run, and
    /// again after each compaction.
    prompt: crate::live_prompt::LivePrompt,
    /// The tools of the run, fixed so the prefix never moves; an agent profile
    /// leaves some of them out of the requests.
    tools: Vec<ToolSpec>,
    /// The last request `prepare_request` finished, kept for `--context-report`.
    last_plan: std::sync::Mutex<Option<rune_net::provider::RequestPlan>>,
    /// Whether the run reports its context, so `last_plan` is kept.
    context_report: bool,
    dialect: Box<dyn Provider>,
    endpoint: Endpoint,
    /// How requests to the endpoint are shaped, per model.
    compat: crate::provider_setup::CompatSource,
    registry: Registry,
    /// The connected MCP servers whose tools are advertised one by one.
    mcp: Option<std::sync::Arc<rune_context::mcp::Client>>,
    /// Runs `subagent` calls; none for a review or a run without tools.
    subagent: Option<std::sync::Arc<crate::subagent::Bridge>>,
    read_only: bool,
    /// Whether the session is in plan mode.
    planning: bool,
    rules: RuleSet,
    context: ExecutionContext,
    steering: SteeringQueue,
    cancellation: Cancellation,
    /// Set when the run's time limit is what cancelled it.
    out_of_time: std::sync::Arc<std::sync::atomic::AtomicBool>,
    incomplete_tool_call: std::sync::atomic::AtomicBool,
    jsonl: bool,
    /// Whether somebody at a terminal is told what each call did.
    tells_calls: bool,
    /// Whether what was not allowed is named on standard error. The JSON result and the
    /// records of a stream hold it themselves.
    names_refusals: bool,
    step: std::sync::atomic::AtomicU32,
    emit_error: std::sync::Mutex<Option<RuneError>>,
    /// Whether the answer is written to a file, or there is none to print.
    answers_elsewhere: bool,
    /// The model's context window, which decides when the run compacts; zero when unknown.
    window: std::sync::atomic::AtomicU64,
    /// Largest answer the model produces, when known.
    max_output: Option<u64>,
    /// Requests made outside the main loop, waiting to be counted.
    helper_usage: crate::helper_usage::HelperUsage,
    /// Settles an action no rule decides, in `auto` mode, since nobody can be
    /// asked during the run; none in any other mode.
    review: Option<AutoReview>,
    /// What the main model used, until it is written to the ledger.
    main_usage: crate::helper_usage::MainUsage,
    /// What helper requests used, which the turn's own usage does not count.
    helper_spend: std::sync::Mutex<HelperSpend>,
    /// Tokens of the run's children and of requests that broke off, reported
    /// with the run's own.
    beside: std::sync::Mutex<Usage>,
    /// What the run's children used, by the provider and the model.
    children: std::sync::Mutex<rune_core::SortedMap<(String, String), ChildSpend>>,
    /// The run's step limit, when it is bounded.
    step_cap: Option<u64>,
    /// The request `prepare_request` serialized, for the loop to send.
    encoded_request: std::sync::Mutex<Option<String>>,
    /// Prices, to estimate what the run spends.
    prices: crate::spend::PriceBook,
    /// Notes the harness added, counted by kind.
    notes: std::sync::Mutex<rune_core::SortedMap<&'static str, u32>>,
    /// What the harness did, counted for the JSON result.
    counters: std::sync::Mutex<RunCounters>,
    /// Whether the cached catalog says the model takes images.
    vision: bool,
    /// Images tools returned, carried into every request.
    tool_images: crate::attachments::ToolImages,
    /// What every request of the run has cost so far.
    spent: std::sync::Mutex<Tally>,
    /// Spending limit in millionths of a dollar.
    spend_limit: Option<u64>,
    /// That of the session the run goes on with.
    session_limit: Option<SessionLimit>,
    /// Calls of the current step that have a `tool_call` record.
    announced: std::sync::Mutex<rune_core::SortedSet<String>>,
    /// The call started last, for the records of its progress.
    running: std::sync::Mutex<String>,
    /// The session, written as the run goes; absent with `--no-save`.
    log: Option<std::sync::Arc<LiveLog>>,
    /// Workspace snapshots: from before the turn with `--checkpoints`, else from
    /// the first command that destroys what undo has to bring back.
    checkpoints: std::sync::OnceLock<Option<crate::checkpoint::Checkpoints>>,
    /// Whether a call that can change files has started.
    changed: std::sync::atomic::AtomicBool,
    /// Whether a changing tool call already waited for the start snapshot.
    checkpoint_waited: std::sync::atomic::AtomicBool,
    /// The first failure to write the session, which stops the run.
    log_error: std::sync::Mutex<Option<RuneError>>,
    /// How long the run waits for a limit to reset.
    limit: rune_agent::limit::LimitWait,
    /// Whether the run was stopped while it waited for one.
    limit_cut: std::sync::atomic::AtomicBool,
    /// When `--timeout` ends the run, so a retry never waits past it.
    deadline: Option<std::time::Instant>,
    /// The objective in the instructions.
    objective: Option<String>,
    /// The objective the result is checked against.
    judged: Option<String>,
    /// The schema the answer has to match, and the part a provider can enforce.
    output_schema: Option<OutputSchema>,
    enforced_schema: Option<std::sync::Arc<serde_json::Value>>,
    /// Whether an answer that did not match was already sent back.
    answer_returned: std::sync::atomic::AtomicBool,
    /// Whether the model was told that a command it left running ends with the run.
    running_noted: std::sync::atomic::AtomicBool,
    /// How long each call ran, by its id. A provider may give an id again in a
    /// later step, so an id has its times in order.
    durations: std::sync::Mutex<rune_core::SortedMap<String, std::collections::VecDeque<u64>>>,
}

impl crate::auto_review::Keeper for AskHost<'_> {
    fn keep(&self, files: &[String], command: &str) -> std::result::Result<(), String> {
        let Some(log) = &self.log else {
            return Err("a run with --no-save has no checkpoints".to_owned());
        };
        // Creating files destroys nothing, so it is no reason to start a
        // snapshot of the whole workspace.
        if files.is_empty() {
            return if self.checkpoints().is_some() {
                Ok(())
            } else {
                Err("this turn has no checkpoint so far".to_owned())
            };
        }
        let checkpoints = self
            .checkpoints
            .get_or_init(|| start_checkpoints(self.paths, self.context.workspace(), log))
            .as_ref()
            .ok_or("no checkpoint can be made here, which takes git and a repository")?;
        let untouched = !self.changed.load(std::sync::atomic::Ordering::SeqCst);
        let held = checkpoints.hold(log.turn, files, command, untouched, None, HOLD_WAIT)?;
        if let crate::checkpoint::Held::Now(commit) = held {
            self.emit(Event::Notice {
                text: crate::checkpoint::taken_notice(&commit, command, log.id.as_str()),
            });
        }
        Ok(())
    }
}

impl turn::LateWork for AskHost<'_> {
    fn ready(&self) -> bool {
        self.subagent
            .as_ref()
            .is_some_and(|bridge| bridge.has_arrivals())
    }

    fn take(&self) -> Vec<turn::Arrival> {
        self.subagent.as_ref().map_or_else(Vec::new, |bridge| {
            bridge.arrivals(self, self, &self.registry)
        })
    }

    fn wait(&self) -> bool {
        self.subagent
            .as_ref()
            .is_some_and(|bridge| bridge.wait_for_arrival(self))
    }
}

impl crate::subagent::Home for AskHost<'_> {
    fn run_in_copy(
        &self,
        tools: &Registry,
        name: &str,
        arguments: &serde_json::Value,
        context: &ExecutionContext,
    ) -> Result<ToolOutput> {
        if name == "shell" {
            self.note_unsandboxed();
        }
        let confined = self
            .review
            .as_ref()
            .and_then(|review| review.confine(name, arguments, context));
        tools.call(name, arguments, confined.as_ref().unwrap_or(context))
    }

    fn before_changes(&self, by: &str, existing: &[String], files: &[String]) {
        use crate::auto_review::Keeper as _;
        if !existing.is_empty()
            && let Err(why) = self.keep(existing, &format!("the changes of {by}"))
        {
            self.emit(Event::Notice {
                text: format!("undo does not cover what {by} changed: {why}"),
            });
        }
        self.wait_for_checkpoint(crate::checkpoint::Change::of(files.to_vec()));
        self.changed
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

impl AskHost<'_> {
    /// Says once that commands run without a sandbox on Windows.
    fn note_unsandboxed(&self) {
        if let Some(notice) = crate::sandbox::windows_notice(self.settings, &self.paths.state_root)
        {
            let _ = writeln!(std::io::stderr(), "{notice}");
        }
    }

    /// Waits once for the snapshot the turn started with, before a change.
    fn wait_for_checkpoint(&self, change: crate::checkpoint::Change) {
        if let Some(checkpoints) = self.checkpoints() {
            let first = !self
                .checkpoint_waited
                .swap(true, std::sync::atomic::Ordering::SeqCst);
            checkpoints.before_change(first, self.context.workspace(), change, &|line| {
                let _ = writeln!(std::io::stderr(), "{line}");
            });
        }
    }

    /// The commands that run on in the background, oldest first.
    fn running_commands(&self) -> Vec<rune_tools::BackgroundTask> {
        let shell = self.registry.get("shell");
        shell.map(rune_tools::Tool::background).unwrap_or_default()
    }

    /// The run's checkpoints, once there are any.
    fn checkpoints(&self) -> Option<&crate::checkpoint::Checkpoints> {
        self.checkpoints.get()?.as_ref()
    }

    /// Notes that a call which can change files is about to run.
    fn note_change(&self, name: &str, arguments: &serde_json::Value) {
        let reads = self
            .registry
            .get(name)
            .is_some_and(rune_tools::Tool::is_read_only)
            || name == "subagent"
            || (name == "shell"
                && arguments
                    .get("command")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(rune_policy::checks::reads_only));
        if !reads {
            self.changed
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Decides an action by the run's mode and rules alone, without a review.
    fn rules_decision(&self, name: &str, target: Option<&str>) -> (Outcome, String) {
        if (self.read_only || self.planning && name != "update_plan")
            && !self
                .registry
                .get(name)
                .is_some_and(rune_tools::Tool::is_read_only)
        {
            let by = if self.planning {
                "plan mode"
            } else {
                "read-only review"
            };
            let decision = rune_policy::decision::Decision::matched(
                Outcome::Deny,
                rune_policy::decision::Layer::Session,
                by,
            );
            return (decision.outcome, decision.explain());
        }
        crate::mcp::decide_call(
            &self.rules,
            self.settings.permission_mode,
            name,
            target,
            self.context.workspace(),
        )
    }

    /// Saves what this session's requests open with, so a run that resumes it
    /// sends the same bytes and reads the same cache.
    fn save_prefix(&self) {
        let Some(log) = self.log.as_ref().filter(|_| !self.read_only) else {
            return;
        };
        let saved = self.prompt.saved(
            self.settings.provider.as_str(),
            &self.settings.model,
            self.tools.clone(),
        );
        // A failure only costs a later run the cache.
        if let Err(err) = crate::session_prefix::save(self.paths, &log.id, &saved) {
            warn_on_stderr(&format!("the session prefix was not saved: {err}"));
        }
    }

    /// What a call acts on, without secrets.
    fn target_of(&self, call: &turn::PreparedCall) -> Option<String> {
        let arguments: serde_json::Value =
            serde_json::from_str(&call.arguments).unwrap_or_default();
        // A rule is about a fetch's host; a reader wants the address.
        let address = (call.name == "web_fetch")
            .then(|| arguments.get("url")?.as_str())
            .flatten();
        let target = address
            .map(str::to_owned)
            .or_else(|| self.tool_permission_target(&call.name, &arguments))?;
        let target = rune_net::redact::redact_credentials(&target, &self.secrets());
        let target = rune_net::redact::redact(&target);
        Some(cut_at_boundary(target.trim_end(), MAX_TARGET_BYTES).to_owned())
    }

    /// Says in one line what a call did, in the words of a session of plain
    /// lines, so a run at a terminal is not silent until its answer.
    fn tell_call(&self, event: &Event) {
        let line = match event {
            Event::ToolFinished {
                call,
                output,
                elapsed,
            } => {
                let arguments = serde_json::from_str(&call.arguments).unwrap_or_default();
                let target = crate::session::handed_over(&call.name, &arguments)
                    .map(str::to_owned)
                    .or_else(|| self.target_of(call))
                    .unwrap_or_default();
                crate::session::call_line(&call.name, &arguments, &target, output, *elapsed)
            }
            // Said in a pipe too: nobody can be asked, and the answer may not mention it.
            Event::ToolDenied { call, reason } => {
                let target = self.target_of(call);
                crate::session::refusal_line(&call.name, target.as_deref(), reason)
            }
            _ => return,
        };
        say_quietly(&line);
    }

    /// The record of one call for the JSON result.
    fn report_call(&self, result: &turn::CallResult) -> ToolCallReport {
        let call = &result.call;
        let duration = lock(&self.durations)
            .get_mut(&call.id)
            .and_then(std::collections::VecDeque::pop_front);
        ToolCallReport {
            name: call.name.clone(),
            status: if result.output.is_error {
                "error"
            } else {
                "success"
            },
            action: call_action(&call.arguments),
            id: call.id.clone(),
            target: self.target_of(call),
            duration_ms: duration.filter(|_| result.executed),
            exit_code: result
                .output
                .check
                .as_ref()
                .and_then(|check| check.exit_code),
        }
    }

    /// Number of the turn this run is.
    fn turn(&self) -> u64 {
        self.log.as_ref().map_or(1, |log| log.turn)
    }

    /// Runs `body` with what tool hooks need from this run.
    fn with_tool_hooks<T>(&self, body: impl FnOnce(&crate::hooks::ToolHooks<'_>) -> T) -> T {
        let session_id = self
            .log
            .as_ref()
            .map(|log| log.id.to_string())
            .unwrap_or_default();
        let warn = |message: &str| {
            let _ = writeln!(std::io::stderr(), "warning: {message}");
        };
        let check = || self.context.check_cancelled();
        let workspace = rune_agent::acting::workspace(self.context.workspace());
        body(&crate::hooks::ToolHooks {
            hooks: &self.settings.hooks,
            envelope: crate::hooks::Envelope {
                session_id: &session_id,
                cwd: &workspace,
                turn: self.turn(),
            },
            cancellation: &self.cancellation,
            check: &check,
            warn: &warn,
            credential: &self.endpoint.credential,
            max_result_bytes: usize::try_from(
                self.settings
                    .limits
                    .get_bytes(LimitName::MaxToolResultBytes),
            )
            .unwrap_or(usize::MAX),
        })
    }

    /// Runs `body` with what event hooks need from this run.
    fn with_event_hooks<T>(&self, body: impl FnOnce(&crate::hooks::EventHooks<'_>) -> T) -> T {
        let session_id = self
            .log
            .as_ref()
            .map(|log| log.id.to_string())
            .unwrap_or_default();
        body(&crate::hooks::EventHooks {
            hooks: &self.settings.hooks,
            envelope: crate::hooks::Envelope {
                session_id: &session_id,
                cwd: self.context.workspace(),
                turn: self.turn(),
            },
            cancellation: &self.cancellation,
            warn: &warn_on_stderr,
            credential: &self.endpoint.credential,
        })
    }

    /// Writes to the session log; the first failure stops the run, because a
    /// run whose record is incomplete should not go on spending.
    fn log(&self, write: impl FnOnce(&LiveLog) -> Result<()>) {
        let Some(log) = &self.log else {
            return;
        };
        if lock(&self.log_error).is_some() {
            return;
        }
        if let Err(error) = write(log) {
            *lock(&self.log_error) = Some(error);
            self.cancellation.cancel();
        }
    }

    /// Writes one JSONL record; a failure to write cancels the run once.
    fn record(&self, write: impl FnOnce(&mut std::io::StdoutLock<'_>) -> Result<()>) {
        if !self.jsonl || lock(&self.emit_error).is_some() {
            return;
        }
        if let Err(error) = write(&mut std::io::stdout().lock()) {
            *lock(&self.emit_error) = Some(error);
            self.cancellation.cancel();
        }
    }

    /// Ends a run whose answer would reach nobody, as after `| head`. With records that
    /// shows when the next one is written.
    fn stop_when_unread(&self) {
        if self.jsonl || self.answers_elsewhere || !rune_exec::reader::has_left() {
            return;
        }
        *lock(&self.emit_error) = Some(RuneError::new(
            ErrorCode::IoFailure,
            "nobody reads the output any more, so the run stopped",
        ));
        self.cancellation.cancel();
    }

    /// Writes the `tool_call` record for a call, once per call.
    fn announce(&self, out: &mut std::io::StdoutLock<'_>, call: &turn::PreparedCall) -> Result<()> {
        if !lock(&self.announced).insert(call.id.clone()) {
            return Ok(());
        }
        let arguments = serde_json::from_str(&call.arguments)
            .unwrap_or_else(|_| serde_json::Value::String(call.arguments.clone()));
        write_jsonl(
            out,
            &JsonlEvent::ToolCall {
                step: self.step.load(std::sync::atomic::Ordering::Relaxed),
                id: &call.id,
                name: &call.name,
                arguments,
                ts: jsonl_timestamp(),
            },
        )
    }

    /// Has what an MCP server says of a call written as records while it runs.
    /// A child's call has no record of its own, so what is said of it has none.
    fn recording_progress(
        &self,
        name: &str,
        context: &ExecutionContext,
    ) -> Option<ExecutionContext> {
        if !self.jsonl || !name.starts_with("mcp_") || rune_agent::acting::name().is_some() {
            return None;
        }
        // These calls run one at a time, so the one started last is running.
        let id = lock(&self.running).clone();
        let step = self.step.load(std::sync::atomic::Ordering::Relaxed);
        Some(context.telling(move |text| {
            // A failed write shows in the next record, which ends the run.
            let _ = write_jsonl(
                &mut std::io::stdout().lock(),
                &JsonlEvent::ToolProgress {
                    step,
                    id: &id,
                    text,
                    ts: jsonl_timestamp(),
                },
            );
        }))
    }

    /// Moves finished helper requests into the run's totals and the ledger.
    ///
    /// A ledger write must not end a run, so a failure is only reported.
    fn absorb_helper_usage(&self) {
        for (kind, model, usage) in self.helper_usage.drain() {
            let Some(label) = crate::helper_usage::label(kind) else {
                continue;
            };
            let cost = self.add_spend(&model, &usage);
            lock(&self.helper_spend).add(label, &usage);
            self.log(|log| log.usage(&usage));
            if let Err(err) = crate::helper_usage::append_to_ledger(
                self.paths,
                self.place(),
                &self.settings.provider,
                kind,
                &model,
                &usage,
                1,
                cost,
            ) {
                let _ = writeln!(std::io::stderr(), "usage was not recorded: {err}");
            }
        }
    }

    /// Where the ledger books the run.
    fn place(&self) -> rune_session::usage::Place<'_> {
        rune_session::usage::Place {
            folder: self.context.workspace.as_str(),
            session: self.log.as_ref().map_or("", |log| log.id.as_str()),
        }
    }

    /// Writes what the main model used so far to the ledger.
    fn record_main_usage(&self) {
        let (usage, requests) = self.main_usage.take();
        let settings = self.settings;
        self.record_in_ledger(&settings.provider, &settings.model, &usage, requests);
    }

    /// Writes requests made for the user to the ledger, priced like the run.
    ///
    /// A ledger write must not end a run, so a failure is only reported.
    fn record_in_ledger(
        &self,
        provider: &rune_core::config::Provider,
        model: &str,
        usage: &Usage,
        requests: u64,
    ) {
        let cost = self.prices.cost_now(provider.as_str(), model, usage);
        if let Err(err) = crate::helper_usage::append_to_ledger(
            self.paths,
            self.place(),
            provider,
            rune_session::usage::HelperKind::Main,
            model,
            usage,
            requests,
            cost,
        ) {
            let _ = writeln!(std::io::stderr(), "usage was not recorded: {err}");
        }
    }

    /// Adds one request's estimated cost to the run's spend and returns it.
    fn add_spend(&self, model: &str, usage: &Usage) -> Option<u64> {
        self.add_spend_at(self.settings.provider.as_str(), model, usage)
    }

    /// [`Self::add_spend`], for a request `provider` served.
    fn add_spend_at(&self, provider: &str, model: &str, usage: &Usage) -> Option<u64> {
        let cost = self.prices.cost_now(provider, model, usage);
        lock(&self.spent).add(provider, model, usage, cost);
        cost
    }

    /// Counts a request that is not among those of the turn's outcome.
    fn count_beside(&self, provider: &rune_core::config::Provider, model: &str, usage: &Usage) {
        let mut total = lock(&self.beside);
        *total = total.merge_sum(*usage);
        drop(total);
        self.add_spend_at(provider.as_str(), model, usage);
        self.log(|log| log.usage(usage));
    }

    /// Returns what the run has cost, pricing what had no price before.
    fn spend(&self) -> Cost {
        let mut spent = lock(&self.spent);
        spent.settle(|provider, model, usage, at| self.prices.cost(provider, model, usage, at));
        spent.cost()
    }
}

impl Host for AskHost<'_> {
    rune_agent::host_without!(refused, host_refused);

    fn dialect(&self) -> &dyn Provider {
        self.dialect.as_ref()
    }

    fn endpoint(&self) -> std::borrow::Cow<'_, Endpoint> {
        std::borrow::Cow::Borrowed(&self.endpoint)
    }

    fn model(&self) -> String {
        self.settings.model.clone()
    }

    fn compat(
        &self,
        model: &str,
    ) -> (
        rune_net::compat::EndpointCompat,
        rune_net::compat::ModelTraits,
    ) {
        self.compat.resolve(model)
    }

    fn instructions(&self) -> String {
        let mut instructions = self.prompt.instructions();
        // After everything fixed for the run, so a profile leaves the cached
        // front of the prompt as it was.
        if let Some(block) = self
            .settings
            .agent
            .as_ref()
            .and_then(crate::agent_profiles::instructions_block)
        {
            instructions.push_str("\n\n");
            instructions.push_str(&block);
        }
        if let Some(objective) = &self.objective {
            instructions.push_str("\n\nActive session objective:\n");
            instructions.push_str(objective);
        }
        instructions
    }

    fn goal_judge(&self) -> Option<String> {
        self.judged.clone()
    }

    fn lowest_effort(&self) -> rune_core::config::Effort {
        turn::lowest_accepted_effort(self)
    }

    fn record_judge_usage(&self, usage: &Usage) {
        if self.main_usage.add(*usage) {
            self.record_main_usage();
        }
        self.add_spend(&self.settings.model, usage);
        self.log(|log| log.usage(usage));
    }

    fn tools(&self) -> Vec<ToolSpec> {
        let mut tools = self.tools.clone();
        crate::agent_profiles::filter_tools(
            &mut tools,
            self.settings
                .agent
                .as_ref()
                .and_then(|agent| agent.tools.as_deref()),
        );
        tools
    }

    fn stable_instructions_len(&self) -> usize {
        self.prompt.stable_len()
    }

    fn step_appendix(
        &self,
        history: &History,
        results: &[turn::CallResult],
    ) -> Option<turn::Appendix> {
        let changed = self.prompt.file_changes();
        if !changed.is_empty() {
            // Told now, so a run that resumes this session does not repeat it.
            self.save_prefix();
        }
        self.prompt.appendix(history, results, &changed)
    }

    fn instruction_sizes(&self) -> rune_agent::tokens::InstructionSizes {
        self.prompt.sizes()
    }

    fn tool_activity(&self, name: &str) -> Option<rune_tools::Activity> {
        self.registry.activity(name)
    }

    fn tool_permission_target(&self, name: &str, arguments: &serde_json::Value) -> Option<String> {
        turn::permission_target_for(&self.registry, name, arguments)
    }

    fn effort(&self) -> rune_core::config::Effort {
        self.effort
    }

    fn max_output_tokens(&self) -> Option<u64> {
        self.max_output
    }

    fn context_window(&self) -> Option<u64> {
        Some(self.window.load(std::sync::atomic::Ordering::Relaxed)).filter(|window| *window > 0)
    }

    fn fast_mode(&self) -> bool {
        self.settings.fast_mode
    }

    fn provider_order(&self) -> Vec<String> {
        self.settings.provider_order.clone()
    }

    fn provider_strict(&self) -> bool {
        self.settings.provider_strict
    }

    fn compaction_model(&self) -> Option<String> {
        self.settings.compaction_model.clone()
    }

    fn compaction_window(&self) -> Option<u64> {
        let model = self.compaction_model()?;
        crate::model_limits::resolve(self.settings, self.paths, &model, None).context_window
    }

    fn prepare_request(
        &self,
        history: &mut History,
        plan: &mut rune_net::provider::RequestPlan,
        client: &dyn rune_net::fetch::Fetch,
    ) -> Result<()> {
        self.tool_images.hydrate(plan);
        plan.output_schema.clone_from(&self.enforced_schema);
        // Checked before compacting, whose summary request costs money too.
        self.check_spending()?;
        let served =
            crate::served_window::before_request(self, self.settings, self.paths, client, plan);
        if let Some(served) = &served {
            self.window
                .store(served.tokens, std::sync::atomic::Ordering::Relaxed);
        }
        let window = served.as_ref().map_or_else(
            || rune_agent::compaction::Window(self.context_window().unwrap_or_default()),
            rune_agent::compaction::ServedWindow::to_fit,
        );
        let (_, encoded) =
            rune_agent::compaction::auto_compact_encoded(history, plan, self, client, window)
                .map_err(|err| match &served {
                    Some(served) => served.explain(err),
                    None => err,
                })?;
        *lock(&self.encoded_request) = Some(encoded);
        if self.context_report {
            *lock(&self.last_plan) = Some(plan.clone());
        }
        Ok(())
    }

    fn compact_now(
        &self,
        history: &mut History,
        client: &dyn rune_net::fetch::Fetch,
        reason: turn::CompactReason,
    ) -> Result<bool> {
        let turn::CompactReason::Overflow { target_tokens, .. } = reason;
        rune_agent::compaction::compact_now(history, self, client, target_tokens)
    }

    fn observed_overflow(&self, model: &str, tokens: u64) {
        crate::model_limits::record_observed(
            self.paths,
            &rune_core::config::provider_key(&self.settings.provider),
            model,
            tokens,
        );
    }

    #[cfg(not(target_family = "wasm"))]
    fn concurrent_tool_host(&self, name: &str) -> Option<&(dyn Host + Sync)> {
        // Independent reads in one reply run together, as in the session, and
        // so do children, who change files only in copies of their own.
        ((name == "subagent" && self.subagent.is_some()) || self.registry.get(name)?.is_read_only())
            .then_some(self)
    }

    fn remaining_steps(&self) -> Option<u64> {
        let taken = u64::from(self.step.load(std::sync::atomic::Ordering::Relaxed));
        self.step_cap.map(|cap| cap.saturating_sub(taken))
    }

    fn record_child_usage(&self, provider: Option<&str>, model: &str, usage: &Usage) {
        let provider = provider.map_or_else(
            || self.settings.provider.clone(),
            rune_core::config::parse_provider,
        );
        self.record_in_ledger(&provider, model, usage, 1);
        lock(&self.children)
            .entry((provider.to_string(), model.to_owned()))
            .or_default()
            .add(provider.as_str(), model, usage, &self.prices);
        self.count_beside(&provider, model, usage);
    }

    fn request_cut(&self, usage: &Usage) {
        if self.main_usage.add(*usage) {
            self.record_main_usage();
        }
        self.count_beside(&self.settings.provider, &self.settings.model, usage);
    }

    fn check_spending(&self) -> Result<()> {
        self.absorb_helper_usage();
        let spent = self.spend().known;
        rune_agent::spend_limit::check(spent, self.spend_limit, "run").map_err(|err| {
            err.with_hint("raise it with --max-cost, or with session_spend_cents")
        })?;
        self.session_limit
            .as_ref()
            .map_or(Ok(()), |limit| limit.check(spent))
    }

    fn tool_attachments(&self, result: &turn::CallResult) -> Vec<ContentPart> {
        self.tool_images.attach(result)
    }

    fn accepts_images(&self) -> bool {
        self.dialect().capabilities().images && self.vision
    }

    fn provider_head_timeout_ms(&self) -> Option<u64> {
        crate::provider_setup::provider_head_timeout_ms(self.settings)
    }

    fn temperature(&self) -> Option<f64> {
        self.settings.temperature
    }

    fn nudges_questions(&self) -> bool {
        self.settings.experiments.question_nudge
    }

    fn meters_steps(&self) -> bool {
        self.settings.experiments.meter
    }

    fn guards_tests(&self) -> bool {
        self.settings.experiments.test_guard
    }

    fn checks_contract(&self) -> bool {
        self.settings.experiments.contract
    }

    fn note_added(&self, kind: &'static str) {
        let mut notes = lock(&self.notes);
        let count = notes.entry(kind).or_default();
        *count = count.saturating_add(1);
    }

    fn limit_wait(&self) -> Option<&rune_agent::limit::LimitWait> {
        Some(&self.limit)
    }

    fn other_providers(&self) -> Vec<String> {
        let others = crate::connections::elsewhere(self.settings, self.paths);
        others.into_iter().map(|other| other.provider).collect()
    }

    fn step_cost(&self, provider: Option<&str>, model: &str, usage: &Usage) -> Option<u64> {
        let provider = provider.unwrap_or_else(|| self.settings.provider.as_str());
        self.prices.cost_now(provider, model, usage)
    }

    fn conversation(&self) -> Option<String> {
        Some(self.conversation.clone())
    }

    fn cache_key(&self) -> Option<String> {
        Some(
            self.cache_key
                .get_or_init(|| {
                    rune_net::provider::prefix_cache_key(&self.instructions(), &self.tools())
                })
                .clone(),
        )
    }

    fn take_encoded_request(&self) -> Option<String> {
        lock(&self.encoded_request).take()
    }

    fn context_replaced(
        &self,
        report: &rune_agent::compaction::CompactionReport,
        _by: Option<&rune_agent::earlier::Earlier>,
    ) {
        self.prompt.rebuild();
        self.save_prefix();
        self.helper_usage.record(
            rune_session::usage::HelperKind::Compaction,
            &self.settings.model,
            report.usage,
        );
        self.absorb_helper_usage();
    }

    fn compaction_abandoned(&self, usage: &Usage, _by: Option<&rune_agent::earlier::Earlier>) {
        self.helper_usage.record(
            rune_session::usage::HelperKind::Compaction,
            &self.settings.model,
            *usage,
        );
        self.absorb_helper_usage();
    }

    fn stopped_by(&self) -> &'static str {
        if self.out_of_time.load(std::sync::atomic::Ordering::Relaxed) {
            "the run's time limit"
        } else {
            "the user"
        }
    }

    fn settles_cancellation(&self) -> bool {
        // A run stopped by its time limit reports what it did.
        true
    }

    fn fetch(&self) -> Box<dyn rune_net::fetch::Fetch> {
        Box::new(CancellableFetch {
            inner: std::sync::Arc::new(rune_net::transport::UreqFetch::new()),
            cancellation: self.cancellation.clone(),
        })
    }

    fn late_work(&self) -> Option<&dyn turn::LateWork> {
        Some(self)
    }

    fn journal(&self, entry: &turn::JournalEntry) {
        self.log(|log| log.append(vec![crate::session_log::journal_event(entry)]));
    }

    fn step_results(&self, results: &[turn::CallResult]) {
        self.log(|log| results.iter().try_for_each(|result| log.result(result)));
    }

    fn observe_response(&self, outcome: &StreamOutcome) {
        if self.main_usage.add(outcome.usage) {
            self.record_main_usage();
        }
        self.add_spend(&self.settings.model, &outcome.usage);
        {
            let mut counters = lock(&self.counters);
            if counters.first_input_tokens.is_none() {
                counters.first_input_tokens = outcome.usage.input_tokens;
            }
        }
        self.log(|log| log.response(outcome));
        let step = self.step.load(std::sync::atomic::Ordering::Relaxed);
        self.record(|out| {
            let reasoning = outcome.reasoning();
            if !reasoning.trim().is_empty() {
                let text = cut_at_boundary(&reasoning, MAX_JSONL_REASONING_BYTES);
                write_jsonl(
                    out,
                    &JsonlEvent::Reasoning {
                        step,
                        text,
                        truncated: text.len() < reasoning.len(),
                    },
                )?;
            }
            write_jsonl(
                out,
                &JsonlEvent::StepFinish {
                    step,
                    finish: outcome.finish.map_or("stop", FinishReason::as_str),
                    usage: StepUsage::from(&outcome.usage),
                    cost_usd: outcome
                        .usage
                        .priced_micros
                        .map(rune_net::models_dev::dollars),
                    ts: jsonl_timestamp(),
                },
            )
        });
        self.incomplete_tool_call.store(
            outcome.finish == Some(FinishReason::ToolCalls) && outcome.tool_calls().is_empty(),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    fn emit(&self, event: Event) {
        if let Event::TurnStarted { step } = event {
            self.step.store(step, std::sync::atomic::Ordering::Relaxed);
            lock(&self.announced).clear();
            self.stop_when_unread();
        }
        if let Event::Notice { text } = &event
            && !self.jsonl
        {
            eprintln!("rune: {text}");
        }
        // Without this a run that waits on a failing provider prints nothing
        // for as long as it retries, and looks hung.
        if let Event::ProviderRetry {
            next_attempt,
            max_attempts,
            delay,
            kind,
            ..
        } = &event
            && !self.jsonl
        {
            eprintln!(
                "rune: {}",
                rune_net::error::retry_words(
                    kind,
                    &self.endpoint.base_url,
                    "retrying",
                    *delay,
                    (*next_attempt, *max_attempts),
                )
            );
        }
        self.follow_limit(&event);
        // A call that a limit cut off was not refused, and the limit is told anyway.
        let refused = matches!(
            &event,
            Event::ToolDenied { reason, .. } if !reason.starts_with("not run: ")
        );
        if self.tells_calls || refused && self.names_refusals {
            self.tell_call(&event);
        }
        if let Event::ToolFinished { call, elapsed, .. } = &event {
            lock(&self.durations)
                .entry(call.id.clone())
                .or_default()
                .push_back(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX));
        }
        {
            let mut counters = lock(&self.counters);
            match &event {
                Event::ToolFinished { call, output, .. } => {
                    counters.finished(call, output.is_error, output.text.len());
                }
                Event::ToolDenied { .. } => counters.refusals = counters.refusals.saturating_add(1),
                Event::ContextCompacted { .. } => {
                    counters.compactions = counters.compactions.saturating_add(1);
                }
                Event::ContextPruned { results, .. } => {
                    counters.pruned_results = counters
                        .pruned_results
                        .saturating_add(u64::try_from(*results).unwrap_or(u64::MAX));
                }
                _ => {}
            }
        }
        let step = self.step.load(std::sync::atomic::Ordering::Relaxed);
        self.record(|out| match &event {
            Event::TurnStarted { step } => write_jsonl(
                out,
                &JsonlEvent::StepStart {
                    step: *step,
                    ts: jsonl_timestamp(),
                },
            ),
            Event::StepRestarted { step } => {
                write_jsonl(out, &JsonlEvent::StepRestart { step: *step })
            }
            Event::PlanUpdated { update } => write_jsonl(out, &JsonlEvent::PlanUpdated { update }),
            Event::TextDelta { delta } => write_text_deltas(out, step, delta),
            Event::ToolStarted { call, .. } => {
                lock(&self.running).clone_from(&call.id);
                self.announce(out, call)
            }
            Event::ToolFinished {
                call,
                output,
                elapsed,
            } => {
                self.announce(out, call)?;
                write_jsonl(
                    out,
                    &JsonlEvent::ToolResult {
                        step,
                        id: &call.id,
                        ok: !output.is_error,
                        executed: !output.text.starts_with(turn::REPEAT_MARKER),
                        elapsed_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
                        bytes: output.text.len(),
                        preview: cut_at_boundary(&output.text, MAX_JSONL_PREVIEW_BYTES),
                        ts: jsonl_timestamp(),
                    },
                )
            }
            Event::ToolDenied { call, reason } => {
                self.announce(out, call)?;
                write_jsonl(
                    out,
                    &JsonlEvent::ToolResult {
                        step,
                        id: &call.id,
                        ok: false,
                        executed: false,
                        elapsed_ms: 0,
                        bytes: reason.len(),
                        preview: cut_at_boundary(reason, MAX_JSONL_PREVIEW_BYTES),
                        ts: jsonl_timestamp(),
                    },
                )
            }
            Event::LimitWait { until, .. } => write_jsonl(
                out,
                &JsonlEvent::LimitWait {
                    step,
                    wait_ms: until.duration_since(when::now()).map_or(0, |wait| {
                        u64::try_from(wait.as_millis()).unwrap_or(u64::MAX)
                    }),
                    until: rfc3339(*until),
                    ts: jsonl_timestamp(),
                },
            ),
            Event::ProviderRetry {
                step,
                next_attempt,
                delay,
                retry_at,
                kind,
                ..
            } => write_jsonl(
                out,
                &JsonlEvent::Retry {
                    step: *step,
                    attempt: *next_attempt,
                    wait_ms: u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                    retry_at: rfc3339(*retry_at),
                    kind,
                    ts: jsonl_timestamp(),
                },
            ),
            Event::Notice { text } => write_jsonl(out, &JsonlEvent::Notice { text }),
            Event::ContextPruned {
                results,
                tokens_freed,
            } => write_jsonl(
                out,
                &JsonlEvent::ContextPruned {
                    results: *results,
                    tokens_freed: *tokens_freed,
                },
            ),
            Event::ContextCompacted {
                before_tokens,
                after_tokens,
                ..
            } => write_jsonl(
                out,
                &JsonlEvent::Compaction {
                    before_tokens: *before_tokens,
                    after_tokens: *after_tokens,
                    ts: jsonl_timestamp(),
                },
            ),
            _ => Ok(()),
        });
    }

    fn pre_tool_outcome(&self, call: &turn::PreparedCall) -> Result<turn::PreToolOutcome> {
        self.with_tool_hooks(|hooks| hooks.pre_tool(call))
    }

    fn turn_end(&self, text: &str, continues: u32) -> Option<(String, String)> {
        self.with_event_hooks(|hooks| hooks.turn_end(text, continues))
    }

    fn answer_note(&self, text: &str) -> Option<(&'static str, String)> {
        // The run ends with the answer, and what it started ends with the run.
        let running = self.running_commands();
        let told = || {
            self.running_noted
                .swap(true, std::sync::atomic::Ordering::Relaxed)
        };
        if !running.is_empty() && !told() {
            return Some(("still_running", still_running_note(&running)));
        }
        let problems = self.output_schema.as_ref()?.check(text).err()?;
        let returned = self
            .answer_returned
            .swap(true, std::sync::atomic::Ordering::Relaxed);
        (!returned).then(|| {
            let note = format!(
                "<harness_check>Your last message does not match the output schema: {}. Write the whole answer again as one JSON value that matches it, with no text around it.</harness_check>",
                problems.join("; ")
            );
            (turn::OUTPUT_SCHEMA, note)
        })
    }

    fn pre_compact(&self, automatic: bool) {
        self.with_event_hooks(|hooks| {
            hooks.observe(
                rune_core::config::HookEvent::PreCompact,
                &crate::hooks::payload("automatic", automatic),
            );
        });
    }

    fn before_replacing(&self, raw: &str, path: &camino::Utf8Path, mixed: bool) {
        let Some(log) = &self.log else {
            return self.emit(Event::Notice {
                text: format!(
                    "{raw} changed outside this run while it ran, and a run with --no-save keeps no copy"
                ),
            });
        };
        let told = crate::checkpoint::keep_replaced(
            self.checkpoints(),
            &self.paths.sessions_dir(),
            log.id.as_str(),
            self.context.workspace(),
            &crate::checkpoint::Replaced { raw, path, mixed },
        );
        if let Some(text) = told {
            self.emit(Event::Notice { text });
        }
    }

    fn post_tool_effect(&self, result: &turn::CallResult) -> Option<turn::PostToolEffect> {
        self.with_tool_hooks(|hooks| hooks.post_tool(result))
    }

    fn execute(&self, name: &str, arguments: &serde_json::Value) -> Result<ToolOutput> {
        self.execute_with_context(name, arguments, &self.context)
    }

    fn execute_with_context(
        &self,
        name: &str,
        arguments: &serde_json::Value,
        context: &ExecutionContext,
    ) -> Result<ToolOutput> {
        self.note_change(name, arguments);
        let watched = self.recording_progress(name, context);
        let context = watched.as_ref().unwrap_or(context);
        if let Some(client) = &self.mcp
            && client.tools().iter().any(|tool| tool.name == name)
        {
            return crate::mcp::call_tool(client, name, arguments, &self.cancellation, context);
        }
        if name == "subagent"
            && let Some(subagent) = &self.subagent
        {
            return subagent.call(self, self, &self.registry, arguments, context);
        }
        if self
            .registry
            .get(name)
            .is_some_and(|tool| !tool.is_read_only())
        {
            let hooks = &self.settings.hooks;
            if self.checkpoints().is_some() {
                let change = crate::checkpoint::changes_of(context, hooks, name, arguments);
                self.wait_for_checkpoint(change);
            }
        }
        if name == "shell" {
            self.note_unsandboxed();
        }
        let confined = self
            .review
            .as_ref()
            .and_then(|review| review.confine(name, arguments, context));
        self.registry
            .call(name, arguments, confined.as_ref().unwrap_or(context))
    }

    fn decide(&self, name: &str, target: Option<&str>) -> (Outcome, String) {
        self.decide_with_arguments(name, target, &serde_json::Value::Null)
    }

    fn decide_with_arguments(
        &self,
        name: &str,
        target: Option<&str>,
        arguments: &serde_json::Value,
    ) -> (Outcome, String) {
        let (outcome, reason) = self.rules_decision(name, target);
        let Some(review) = self.review.as_ref().filter(|_| outcome == Outcome::Ask) else {
            return (outcome, reason);
        };
        let copy = rune_agent::acting::context();
        let call = OpenCall {
            tool: name,
            target,
            arguments,
            rules: &self.rules,
            registry: &self.registry,
            context: copy.as_ref().unwrap_or(&self.context),
            paths: Some(self.paths),
            keeper: if copy.is_some() && self.log.is_some() {
                Ok(&crate::subagent::InCopy)
            } else {
                Ok(self)
            },
        };
        let action = call.label();
        match review.settle(&call) {
            Verdict::Routine(why) => (Outcome::Allow, why),
            Verdict::Cleared => {
                self.emit(Event::Notice {
                    text: format!("review cleared `{}`", in_brief(action)),
                });
                (Outcome::Allow, format!("{reason}; cleared by review"))
            }
            // Nobody can be asked during the run, so what only a person may
            // approve stays unapproved.
            Verdict::Person(why) => (outcome, why),
            Verdict::Unreviewed => (outcome, reason),
            // A reviewer that could not answer made no judgment, so the action
            // stays unapproved, as if there were no reviewer.
            Verdict::Unanswered(failure) => {
                self.emit(Event::Notice {
                    text: format!("the safety reviewer could not answer ({failure})"),
                });
                (outcome, reason)
            }
            Verdict::Held(why) => {
                self.emit(Event::Notice {
                    text: format!("review held `{}`: {why}", in_brief(action)),
                });
                (Outcome::Deny, held_reason(&why))
            }
        }
    }

    fn decide_quietly(&self, name: &str, target: Option<&str>) -> Outcome {
        // Rules only: a quiet check never spends a review.
        self.rules_decision(name, target).0
    }

    fn context(&self) -> ExecutionContext {
        self.context.fork()
    }

    fn limits(&self) -> BudgetSet {
        self.settings.limits.clone()
    }

    fn cancellation(&self) -> Cancellation {
        self.cancellation.clone()
    }

    fn steering(&self) -> &SteeringQueue {
        &self.steering
    }

    fn retry_policy(&self, max_attempts: usize) -> RetryPolicy {
        let remaining = self
            .deadline
            .map(|deadline| deadline.saturating_duration_since(std::time::Instant::now()));
        RetryPolicy::headless(max_attempts, remaining)
    }
}

impl AskHost<'_> {
    /// Says that the run waits for a limit, and that it goes on. A run that says
    /// nothing for hours looks hung.
    fn follow_limit(&self, event: &Event) {
        let begins = match event {
            Event::LimitWait { until, .. } => Some(*until),
            Event::LimitWaitEnded { .. } => None,
            _ => return,
        };
        // Several subagents can wait at the same time.
        let others = self.limit.until();
        let until = begins.max(others);
        if let Some(log) = &self.log {
            lock(&log.store)
                .activity()
                .waits_until(until.map(when::millis));
        }
        if let Some(until) = begins {
            if !self.jsonl && others.is_none() {
                eprintln!(
                    "rune: the limit of the provider is reached; waiting until {} ({}), then the run goes on",
                    when::clock(until),
                    when::left_until(until)
                );
            }
        } else if self.cancellation.is_cancelled() {
            self.limit_cut
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Runs one bounded turn and returns the result to report.
///
/// With JSONL enabled, emits deltas synchronously with bounded staging and
/// stdout backpressure. The caller emits the start and final records.
pub fn run(
    settings: &Settings,
    paths: &Paths,
    options: &Options,
) -> std::result::Result<JsonResult, RuneError> {
    if let Some(path) = &options.output_file {
        check_output_file(path)?;
    }
    // A session with nothing to continue is a usage error, whatever the
    // provider setup.
    let mut resumed = options
        .continue_turn
        .as_ref()
        .or(options.resume.as_ref())
        .map(|id| Resumed::open(paths, id, options.continue_turn.is_some(), options.here))
        .transpose()?;
    // Validate before touching the network so a missing credential or an
    // unselected model is reported immediately and names the remedy.
    crate::provider_setup::validate_selection(settings)?;

    // Configuration is validated before a credential is looked up, so a user
    // who has not set an endpoint is told that rather than being told about a
    // credential for an endpoint that does not exist.
    let endpoint = crate::provider_setup::configured_endpoint(settings, paths)?;
    let max_cost = options.max_cost_cents;
    // A spending limit cannot be kept without prices, so only then does the run
    // wait for the published list, and only when nothing here states them.
    // A gateway that says what it charged needs no price list to be stopped.
    if max_cost.is_some() && rune_net::chatgpt::is_plan(settings.provider.as_str()) {
        return Err(RuneError::invalid_field(
            "--max-cost",
            "`--max-cost` does not apply to a ChatGPT plan: the plan covers the requests and they have no price",
        )
        .with_hint("leave it out and bound the run with --max-steps or --timeout, or use a provider with an API key"));
    }
    if max_cost.is_some()
        && !crate::provider_setup::compat_for(settings, &settings.model)?
            .endpoint
            .billed_cost
        && crate::provider_setup::find_prices(settings, paths).is_none()
    {
        return Err(RuneError::invalid_field(
            "--max-cost",
            format!(
                "`--max-cost` needs prices for `{}`, and none are known",
                settings.model
            ),
        )
        .with_hint("declare prices for the model under [models.<provider>] in config.toml; the published list was not reached or does not have it"));
    }
    let attachments = crate::attachments::Attachments::read(&options.images)?;
    let dialect = attachments.provider(crate::provider_setup::dialect_for(&settings.provider));

    // Before `--max-cost`, which bounds the run and not the session.
    let session_limit = resumed
        .as_ref()
        .and_then(|resumed| crate::goes_on::own_limit(settings, resumed.choice.as_ref()?))
        .filter(|limit| *limit > 0);
    let mut bounded = settings.clone();
    let steps = options.max_steps.map(|steps| match steps {
        0 => Budget::Unbounded,
        steps => Budget::Bounded(steps),
    });
    for (name, budget) in [
        (LimitName::SessionSpendCents, max_cost.map(Budget::Bounded)),
        (LimitName::MaxAgentSteps, steps),
    ] {
        if let Some(budget) = budget {
            bounded.limits.set(name, budget, Layer::CommandLine)?;
        }
    }
    let workspace = crate::current_workspace()?;
    let cancellation = Cancellation::new();
    let place = Place {
        host: if options.read_only {
            &crate::hosts::REVIEW
        } else {
            &crate::hosts::ASK
        },
        paths,
        workspace: &workspace,
        questions: None,
        cancellation: cancellation.clone(),
    };
    let late = Box::new(|warning: String| warn_on_stderr(&warning));
    let Parts {
        settings,
        endpoint,
        compat,
        prices,
        helper_usage,
        rules,
        registry,
        mut tools,
        subagent,
        // They end with the run.
        servers: _,
        direct,
        review,
        context,
        notices,
    } = parts::ready(&place, &bounded, endpoint, parts::Start::Fresh(late))?;
    for notice in &notices {
        warn_on_stderr(notice);
    }
    let settings = &settings;
    let effort = rune_net::compat::effective_effort(
        settings.effort,
        settings.source_of("effort") != Layer::Default,
        &compat.resolve(&settings.model).1,
    );
    if settings.effort != rune_core::config::Effort::Auto && effort != settings.effort {
        eprintln!(
            "rune: effort {} is not accepted by {}; using {effort}",
            settings.effort, settings.model
        );
    }
    // Read from configuration and what is on this machine only, so a run never
    // waits on the network for its limits.
    let model_limits = crate::model_limits::resolve(settings, paths, &settings.model, None);
    let spend_limit = settings
        .limits
        .get(LimitName::SessionSpendCents)
        .value()
        .map(|cents| cents.saturating_mul(10_000));
    let step_cap: Option<u64> = settings
        .limits
        .get(LimitName::MaxAgentSteps)
        .value()
        .filter(|cap| *cap > 0);
    let session_id = match &resumed {
        Some(resumed) => resumed.id,
        None => options.session_id.unwrap_or_else(SessionId::generate),
    };
    let session_limit = (resumed.as_ref())
        .zip(session_limit)
        .map(|(resumed, limit)| SessionLimit {
            before: prices.spent_by(&resumed.counted).cost().known,
            limit,
        });
    // Before anything is added to the session: a message without an answer would stay.
    if let Some(Err(error)) = session_limit.as_ref().map(|limit| limit.check(None)) {
        return Ok(JsonResult {
            stop_reason: Some(StopReason::SpendLimit.as_str()),
            session_id: session_id.to_string(),
            ..JsonResult::failure(
                &settings.model,
                effort.as_str(),
                &error,
                i32::from(EXIT_LIMIT),
            )
        });
    }
    let unfinished = resumed.as_ref().and_then(|resumed| resumed.unfinished);
    let event_hooks = crate::hooks::Detached {
        hooks: settings.hooks.clone(),
        session_id: if options.no_save {
            String::new()
        } else {
            session_id.to_string()
        },
        cwd: workspace.clone(),
        turn: resumed.as_ref().map_or(1, |resumed| resumed.turn),
        credential: endpoint.credential.clone(),
    };
    event_hooks.observe(
        rune_core::config::HookEvent::SessionStart,
        &crate::hooks::payload("resumed", resumed.is_some()),
        &warn_on_stderr,
    );
    // Every way out of the run from here runs its `session_end` hooks.
    let mut session_end = SessionEnd {
        hooks: &event_hooks,
        reason: "error",
    };
    // Masked before a hook, the record or anything else is given it.
    let mut prompt_text = rune_core::secrets::mask_message(&workspace, &options.prompt);
    let mut typed = options.typed.as_ref().map_or_else(
        || prompt_text.clone(),
        |typed| rune_core::secrets::mask_message(&workspace, typed),
    );
    // A continued turn sends no new prompt, so no prompt hook runs for it.
    let hook_context = match unfinished.as_ref().map_or_else(
        || {
            event_hooks
                .events(&cancellation, &warn_on_stderr)
                .user_prompt(&prompt_text)
        },
        |_| crate::hooks::PromptOutcome::Send(None),
    ) {
        crate::hooks::PromptOutcome::Send(context) => context,
        crate::hooks::PromptOutcome::Rewritten {
            prompt,
            by,
            context,
        } => {
            eprintln!("rune: hook {by} rewrote the prompt");
            typed = turn::words_left(&typed, &prompt_text, &prompt);
            prompt_text = rune_core::secrets::mask_message(&workspace, &prompt);
            context
        }
        crate::hooks::PromptOutcome::Blocked { hook, reason } => {
            session_end.reason = "exit";
            let error = RuneError::new(
                ErrorCode::PermissionDenied,
                format!("prompt blocked by hook {hook}: {reason}"),
            );
            return Ok(JsonResult::failure(
                &settings.model,
                effort.as_str(),
                &error,
                i32::from(EXIT_BLOCKED),
            ));
        }
    };
    // Kept apart from `prompt_text`, which stands for what the user asked.
    let sent_text = rune_core::secrets::mask_message(
        &workspace,
        &with_piped(&prompt_text, options.piped.as_deref()),
    );
    // A review is told only about the tools it may use.
    let offered: Vec<&str> = tools
        .iter()
        .map(|tool| tool.name.as_str())
        .filter(|name| {
            !options.read_only
                || registry
                    .get(name)
                    .is_some_and(rune_tools::Tool::is_read_only)
        })
        .collect();
    let prompt_tools: Vec<String> = offered.iter().map(|name| (*name).to_owned()).collect();
    let opening = crate::live_prompt::LivePrompt::new(
        settings,
        paths,
        &workspace,
        prompt_tools,
        compat.resolve(&settings.model).1.prompt_overlay,
    );
    // The same provider and model go on with the bytes the session was started
    // with; what changed on disk since is told in the new message instead.
    let saved_prefix = resumed
        .as_ref()
        .and_then(|resumed| crate::session_prefix::load(paths, &resumed.id))
        .filter(|saved| {
            saved.fits(settings.provider.as_str(), &settings.model, |name| {
                tools.iter().any(|tool| tool.name == name) || registry.get(name).is_some()
            })
        });
    let mut save_prefix = saved_prefix.is_none();
    if let Some(saved) = saved_prefix {
        tools = opening.go_on_with(saved);
    }
    // The prompt of the turn that runs, which is what the user asked for.
    let asked = match &resumed {
        Some(resumed) if unfinished.is_some() => resumed.prompt.clone(),
        _ => prompt_text.clone(),
    };
    if let Some(resumed) = resumed.as_ref().filter(|_| unfinished.is_some()) {
        typed.clone_from(&resumed.typed);
    }
    let implicit_goal = settings.experiments.goal_judge && !options.read_only;
    let judged = match &options.goal {
        Some(goal) => options.judge.then(|| goal.clone()),
        None => implicit_goal.then(|| asked.clone()),
    };
    // What the instructions say stays as it was in a resumed session, where a
    // new objective arrives with the message.
    let mut new_objective = options.goal.clone();
    let objective = match &resumed {
        None => options.goal.clone().or_else(|| judged.clone()),
        Some(resumed) => {
            new_objective = new_objective.filter(|goal| resumed.objective.as_ref() != Some(goal));
            let opening = resumed.opening_objective();
            if unfinished.is_some() {
                new_objective.clone().or(opening).or_else(|| judged.clone())
            } else {
                opening
            }
        }
    };
    // What follows the user's words in their message, each part journaled apart
    // from them so a later resume rebuilds the same message.
    let mut notes: Vec<String> = hook_context.into_iter().collect();
    if resumed.is_some() && unfinished.is_none() {
        let mut updates: Vec<String> = new_objective
            .iter()
            .map(|goal| objective_update(goal))
            .collect();
        let told = updates.len();
        updates.extend(opening.news());
        save_prefix |= updates.len() > told;
        let left = resumed.iter().flat_map(|resumed| &resumed.left_running);
        updates.extend(left.map(crate::left_running::Left::update));
        let moved = resumed.iter().filter_map(|resumed| resumed.moved.as_ref());
        updates.extend(moved.map(|other| other.update(&workspace)));
        if !updates.is_empty() {
            notes.push(turn::context_update(&updates));
        }
    }
    if options.planning && unfinished.is_none() {
        notes.push(turn::PLAN_MODE_NOTE.to_owned());
    }
    if unfinished.is_none() {
        notes.extend(
            settings
                .experiments
                .run_note
                .then(|| run_note(options.read_only).to_owned()),
        );
        notes.extend(options.output_schema.as_ref().map(schema_note));
    }
    let mut history = resumed
        .as_mut()
        .map_or_else(History::new, |resumed| std::mem::take(&mut resumed.history));
    let at = u64::try_from(history.len()).unwrap_or(u64::MAX);
    if unfinished.is_none() {
        let mut text = sent_text.clone();
        for note in &notes {
            text.push_str("\n\n");
            text.push_str(note);
        }
        let mut parts = vec![ContentPart::Text { text }];
        parts.extend(attachments.parts());
        if resumed.is_none()
            && settings.experiments.snapshot
            && let Some(block) = crate::workspace_snapshot::render(&workspace)
        {
            parts.push(ContentPart::Text {
                text: format!("\n\n{block}"),
            });
        }
        history.push_user_parts(parts);
    }
    let conversation = rune_net::providers::conversation_named(session_id.as_str());
    let log = if options.no_save {
        None
    } else {
        let choice = Choice {
            model: settings.model.clone(),
            effort: if settings.source_of("effort") == Layer::Default {
                rune_core::config::Effort::Auto
            } else {
                settings.effort
            },
            provider: Some(rune_core::config::provider_key(&settings.provider)),
            mode: crate::goes_on::is_chosen(settings)
                .then(|| settings.permission_mode.as_str().to_owned()),
            planning: options.planning,
            // Held to in the terminal, and kept for it.
            spend_limit: resumed
                .as_ref()
                .and_then(|resumed| resumed.choice.as_ref()?.spend_limit),
        };
        let log = match resumed {
            Some(resumed) => LiveLog::resume(
                resumed,
                choice,
                new_objective.as_deref(),
                unfinished
                    .is_none()
                    .then_some((sent_text.as_str(), typed.as_str())),
            )?,
            None => LiveLog::open(
                paths,
                session_id,
                choice,
                (&sent_text, &typed),
                settings.session_titles,
                new_objective.as_deref(),
            )?,
        };
        Some(std::sync::Arc::new(log))
    };
    let deadline = options
        .timeout
        .and_then(|limit| std::time::Instant::now().checked_add(limit));
    let host = AskHost {
        enforced_schema: options
            .output_schema
            .as_ref()
            .and_then(|schema| rune_net::schema::enforceable(schema.value()))
            .map(std::sync::Arc::new),
        output_schema: options.output_schema.clone(),
        answer_returned: std::sync::atomic::AtomicBool::new(false),
        running_noted: std::sync::atomic::AtomicBool::new(false),
        durations: std::sync::Mutex::new(rune_core::SortedMap::new()),
        objective,
        judged,
        effort,
        cache_key: std::sync::OnceLock::new(),
        conversation,
        settings,
        paths,
        prompt: opening,
        tools,
        last_plan: std::sync::Mutex::new(None),
        context_report: options.context_report,
        dialect,
        endpoint,
        compat,
        registry,
        mcp: direct,
        subagent,
        read_only: options.read_only,
        planning: options.planning,
        rules,
        context,
        steering: SteeringQueue::from_limits(&settings.limits),
        cancellation,
        out_of_time: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        incomplete_tool_call: std::sync::atomic::AtomicBool::new(false),
        jsonl: options.jsonl,
        tells_calls: !options.jsonl
            && !options.json
            && std::io::IsTerminal::is_terminal(&std::io::stderr()),
        names_refusals: !options.jsonl && !options.json,
        step: std::sync::atomic::AtomicU32::new(0),
        emit_error: std::sync::Mutex::new(None),
        answers_elsewhere: options.output_file.is_some(),
        window: std::sync::atomic::AtomicU64::new(model_limits.context_window.unwrap_or_default()),
        max_output: model_limits.max_output,
        // The mode stays what it is, so only `auto` ever asks for one. A run
        // without a reviewer still needs none for a call that is routine.
        review: (settings.permission_mode == rune_core::config::PermissionMode::Auto).then(|| {
            // The prompt alone: what a hook or the harness added to the first
            // message is not something the user asked for. The prompt of a review
            // is mostly someone's changes, so nothing in it counts as the user's.
            review.begin_turn(if options.read_only { "" } else { &typed });
            if let Some(goal) = &options.goal {
                review.add_message(goal);
            }
            review
        }),
        helper_usage,
        main_usage: crate::helper_usage::MainUsage::default(),
        helper_spend: std::sync::Mutex::new(HelperSpend::default()),
        beside: std::sync::Mutex::new(Usage::default()),
        children: std::sync::Mutex::default(),
        step_cap,
        encoded_request: std::sync::Mutex::new(None),
        prices,
        notes: std::sync::Mutex::new(rune_core::SortedMap::new()),
        counters: std::sync::Mutex::new(RunCounters::default()),
        vision: crate::provider_setup::cached_vision(settings, paths).unwrap_or(false),
        tool_images: crate::attachments::ToolImages::default(),
        spent: std::sync::Mutex::default(),
        spend_limit,
        session_limit,
        announced: std::sync::Mutex::new(rune_core::SortedSet::new()),
        running: std::sync::Mutex::default(),
        checkpoints: match log.as_ref().filter(|_| options.checkpoints) {
            Some(log) => std::sync::OnceLock::from(start_checkpoints(paths, &workspace, log)),
            None => std::sync::OnceLock::new(),
        },
        changed: std::sync::atomic::AtomicBool::new(false),
        checkpoint_waited: std::sync::atomic::AtomicBool::new(false),
        log,
        log_error: std::sync::Mutex::new(None),
        limit: rune_agent::limit::LimitWait::new(
            options.wait_for_limit.unwrap_or_default(),
            deadline,
            when::now,
        ),
        limit_cut: std::sync::atomic::AtomicBool::new(false),
        deadline,
    };
    if let Some(log) = &host.log
        && let Some(notice) = crate::session::attach_results(&mut history, paths, &log.id)
    {
        let _ = writeln!(std::io::stderr(), "warning: {notice}");
    }
    // The session log keeps the user's prompt; the notes are journaled apart.
    for text in notes {
        host.journal(&turn::JournalEntry::Note {
            at,
            placement: turn::NotePlacement::PromptSuffix,
            text,
        });
    }
    if save_prefix {
        host.save_prefix();
    }
    let watchdog = options.timeout.map(|limit| {
        Watchdog::start(
            limit,
            std::sync::Arc::clone(&host.out_of_time),
            host.cancellation.clone(),
            host.context.cancellation(),
        )
    });
    if unfinished.is_none() {
        host.record(|out| {
            write_jsonl(
                out,
                &JsonlEvent::Prompt {
                    text: cut_at_boundary(&prompt_text, MAX_JSONL_PROMPT_BYTES),
                    ts: jsonl_timestamp(),
                },
            )
        });
    }
    // A termination signal stops the run the way its limits do, so a runner
    // that ends it on a timeout still gets its record and no stray commands.
    let shutdown = {
        let run = host.cancellation.clone();
        let tools = host.context.cancellation();
        crate::shutdown::Shutdown::install(move || {
            run.cancel();
            tools.cancel();
        })?
    };
    // `rune sessions stop` asks for the same.
    let listener = host.log.as_ref().map(|log| {
        let (run, tools) = (host.cancellation.clone(), host.context.cancellation());
        let dir = paths.session_dir(&log.id);
        crate::background::Listener::start(&dir, move || {
            run.cancel();
            tools.cancel();
        })
    });
    let workspace = host.context.workspace().to_owned();
    let turn_number = host.turn();
    if let Some(checkpoints) = host.checkpoints() {
        checkpoints.turn_started(turn_number);
    }
    // A continued turn starts with one note naming where it stopped; the
    // calls that finished before are in the history and are not run again.
    if let Some(unfinished) = &unfinished {
        crate::continue_turn::begin(&mut history, &host, unfinished.stop);
        if let Some(schema) = &options.output_schema {
            turn::push_user_note(&mut history, &host, "output_schema", &schema_note(schema));
        }
    }
    let outcome = crate::subagent::run_turn(
        &mut history,
        &host,
        &host,
        &host.registry,
        host.subagent.as_deref(),
    );
    // Whatever ended the run, nothing it started keeps running.
    let stopped_commands: Vec<String> = host
        .running_commands()
        .iter()
        .map(|task| task.command.clone())
        .collect();
    host.registry.shutdown();
    for command in &stopped_commands {
        let command = named_command(command);
        let _ = writeln!(
            std::io::stderr(),
            "rune: stopped when the run ended: {command}"
        );
    }
    // A run has no terminal to keep responsive, and ends right after this, so
    // its notification hooks are waited for.
    let notification = match &outcome {
        Ok(outcome) => match &outcome.error {
            None => ("turn_finished", "turn finished".to_owned()),
            Some(error) => ("turn_failed", format!("turn failed: {}", error.message())),
        },
        Err(error) => ("turn_failed", format!("turn failed: {}", error.message())),
    };
    event_hooks.observe(
        rune_core::config::HookEvent::Notification,
        &crate::hooks::notification_payload(
            notification.0,
            &crate::hooks::redact(&notification.1, &event_hooks.credential),
        ),
        &warn_on_stderr,
    );
    let timed_out = watchdog.is_some_and(Watchdog::finish);
    let signal = shutdown.received();
    let asked = listener.and_then(crate::background::Listener::finish);
    let stopped = signal.map(crate::shutdown::stopped_by).or(asked);
    let stopped = stopped.map(|stopped| match &host.log {
        Some(log) => stopped.with_hint(format!(
            "`rune ask --resume {} <prompt>` goes on from there",
            log.id
        )),
        None => stopped,
    });
    let outcome = match (stopped, outcome) {
        // The cancellation was the signal's; a run that finished as it
        // arrived keeps its own ending.
        (Some(stopped), Ok(mut outcome)) if outcome.stop_reason == StopReason::Cancelled => {
            outcome.error = Some(stopped);
            Ok(outcome)
        }
        (Some(stopped), Err(err)) if err.code() == ErrorCode::Cancelled => Err(stopped),
        (_, outcome) => outcome,
    };
    // The signal that stopped the run, which decides its exit code.
    let signalled = signal.filter(|_| {
        matches!(&outcome, Ok(outcome) if outcome
            .error
            .as_ref()
            .is_some_and(|error| error.code() == ErrorCode::Cancelled))
    });
    let outcome = match (timed_out && signalled.is_none(), outcome) {
        // The run settled when it was cancelled; the cancellation was the
        // time limit, so that is the reason it stopped.
        // A run that finished as the deadline passed keeps its own ending.
        (true, Ok(mut outcome)) if outcome.stop_reason == StopReason::Cancelled => {
            let secs = options.timeout.map_or(0, |limit| limit.as_secs());
            outcome.stop_reason = StopReason::TimeLimit;
            outcome.error = Some(
                RuneError::new(
                    ErrorCode::LimitExceeded,
                    format!("the run reached its time limit of {secs} seconds"),
                )
                .with_hint("raise it with --timeout")
                .with_invariant("run_timeout"),
            );
            Ok(outcome)
        }
        (_, outcome) => outcome,
    };
    let saved = host.log.as_ref().map(|log| &log.id);
    let waits = crate::limit_reached::Waits {
        limit: &host.limit,
        allowed: options.wait_for_limit,
    };
    let outcome = crate::limit_reached::explain(outcome, settings, paths, saved, &waits);
    host.absorb_helper_usage();
    // Before anything below can return: a run that fails has spent all the same.
    host.record_main_usage();
    // The log says nothing of a run that ends here, so the session's list does.
    let failed = |error: RuneError| {
        if let Some(log) = &host.log {
            lock(&log.store).activity().failed(&error);
        }
        error
    };
    if let Some(error) = lock(&host.emit_error).take() {
        return Err(failed(error));
    }
    if let Some(error) = lock(&host.log_error).take() {
        return Err(failed(error));
    }
    let outcome = outcome.map_err(failed)?;
    // Helper requests are billed too, so they are part of what the run used.
    let helpers = lock(&host.helper_spend);
    let beside = *lock(&host.beside);
    let usage = outcome.usage.merge_sum(helpers.total()).merge_sum(beside);
    let cost = host.spend();
    // A turn that failed after a completed request still reports its usage,
    // steps and calls, with the failure as the error.
    let error = if let Some(error) = outcome.error.clone() {
        Some(error)
    } else if host
        .incomplete_tool_call
        .load(std::sync::atomic::Ordering::Relaxed)
    {
        Some(RuneError::new(
            ErrorCode::UnsupportedToolCall,
            "the provider requested tools without a completed tool call",
        ))
    } else if outcome.stop_reason == StopReason::StepLimit {
        Some(RuneError::new(
            ErrorCode::LimitExceeded,
            turn::step_limit_notice(step_cap.unwrap_or_default()),
        ))
    } else {
        None
    };
    let mut exit_code = exit_code(outcome.stop_reason, error.as_ref(), signalled);
    let goal = options.judge.then(|| {
        outcome
            .judge
            .as_ref()
            .map_or(turn::GoalState::Unknown, turn::JudgeReport::goal)
    });
    // The answer and the facts stand; only the run did not get where it should.
    let missed = goal
        .filter(|_| exit_code == EXIT_OK)
        .and_then(|_| crate::proof::goal_missed(outcome.judge.as_ref()))
        .map(|words| RuneError::new(ErrorCode::GoalNotMet, words));
    if missed.is_some() {
        exit_code = EXIT_GOAL;
    }
    let tool_calls = outcome
        .calls
        .iter()
        .filter(|call| !call.is_arrival())
        .map(|call| host.report_call(call))
        .collect();
    let narration = outcome
        .narration
        .iter()
        .filter_map(|entry| match entry {
            turn::Narration::Text(text) if text.trim().is_empty() => None,
            turn::Narration::Text(text) => Some(NarrationReport::Text { text: text.clone() }),
            turn::Narration::Call(id) => {
                let call = outcome.calls.iter().find(|call| &call.call.id == id)?;
                Some(NarrationReport::Tool {
                    tool: call.call.name.clone(),
                    status: if !call.executed {
                        "not_run"
                    } else if call.output.is_error {
                        "error"
                    } else {
                        "success"
                    },
                })
            }
        })
        .collect();
    let session_id = match &host.log {
        Some(log) => {
            // A signal that came while the run waited stopped nothing that was
            // under way, so the turn stays one that can be continued.
            if signal.is_some() && host.limit_cut.load(std::sync::atomic::Ordering::Relaxed) {
                lock(&log.store).sync().map_err(failed)?;
            } else {
                log.finish(error.as_ref().or(missed.as_ref()))
                    .map_err(failed)?;
            }
            if let Some(checkpoints) = host.checkpoints() {
                let hooks = &host.settings.hooks;
                let own = crate::checkpoint::own_changes(
                    Some(checkpoints),
                    &host.context,
                    hooks,
                    &outcome,
                );
                let missed = checkpoints.turn_finished(turn_number, Some(own));
                if let Some(said) = crate::checkpoint::not_covered(&missed) {
                    let _ = writeln!(std::io::stderr(), "{said}");
                }
            }
            log.id.to_string()
        }
        None => String::new(),
    };

    session_end.reason = "exit";
    let reported = error.as_ref().or(missed.as_ref());
    let mut result = JsonResult {
        structured_output: None,
        schema_errors: Vec::new(),
        // A run stopped by one of its bounds has a usable partial answer.
        // The answer is usable when the run finished, a limit ended it, or a
        // signal stopped it; after a failure it is only the raw `output`.
        final_output: if matches!(
            exit_code,
            EXIT_OK | EXIT_LIMIT | EXIT_GOAL | EXIT_SIGINT | EXIT_SIGTERM
        ) {
            outcome.answer.clone()
        } else {
            String::new()
        },
        output: outcome.answer,
        exit_code: i32::from(exit_code),
        stop_reason: Some(outcome.stop_reason.as_str()),
        model: settings.model.clone(),
        effort: host.effort.as_str(),
        resolved_provider: None,
        session_id,
        steps: outcome.steps,
        limit_wait_ms: u64::try_from(host.limit.waited().as_millis()).unwrap_or(u64::MAX),
        usage: UsageReport::from(&usage),
        helper_usage: helpers.report(),
        subagent_usage: lock(&host.children)
            .iter()
            .map(|((provider, model), spend)| spend.report(provider, model, &host.prices))
            .collect(),
        tool_calls,
        repaired_calls: outcome.repaired_calls,
        narration,
        cost_usd: cost.whole().map(rune_net::models_dev::dollars),
        unpriced_requests: cost.unpriced,
        plan_requests: cost.covered,
        context: lock(&host.last_plan).take().and_then(|plan| {
            rune_agent::tokens::context_breakdown(
                host.dialect(),
                &plan,
                host.instruction_sizes(),
                history.anchor(),
                rune_agent::tokens::ceiling(
                    host.context_window().unwrap_or_default(),
                    &settings.limits,
                ),
            )
            .ok()
        }),
        experiment: Some(settings.experiments.render()).filter(|keys| !keys.is_empty()),
        verification: error.is_none().then(|| outcome.verification.as_str()),
        verification_facts: (error.is_none()
            && outcome.verification != rune_agent::verify::Verification::NotApplicable)
            .then(|| VerificationFacts::of(&outcome.checks, &workspace)),
        proof: error
            .is_none()
            .then(|| {
                crate::proof::line(
                    outcome.verification,
                    &VerificationFacts::of(&outcome.checks, &workspace),
                )
            })
            .flatten(),
        tests_modified: error.is_none().then_some(outcome.checks.tests_modified),
        changed_files: error.is_none().then(|| {
            let changed = outcome.checks.changed_files.iter();
            let changed: rune_core::SortedSet<_> = changed
                .map(|path| workspace_relative(&workspace, path))
                .collect();
            u32::try_from(changed.len()).unwrap_or(u32::MAX)
        }),
        stall_notes: outcome.checks.stall_notes,
        stopped_commands,
        notes: lock(&host.notes).clone(),
        counters: lock(&host.counters).clone(),
        judge: outcome.judge.as_ref().map(|report| JudgeJson {
            rounds: report.rounds,
            status: report.last_status.clone(),
            reason: report.last_reason.clone(),
            input_tokens: report.usage.input_tokens.unwrap_or(0),
            output_tokens: report.usage.output_tokens.unwrap_or(0),
        }),
        goal: goal.map(turn::GoalState::as_str),
        error: reported.map(|error| error.message().to_owned()),
        error_code: reported.map(RuneError::code),
        error_detail: reported
            .filter(|error| !error.detail().is_empty())
            .map(|error| error.detail().clone()),
    };
    if let Some(schema) = &options.output_schema
        && exit_code != EXIT_FAILURE
    {
        result.settle_schema(schema, &outcome.text);
    }
    if let Some(path) = &options.output_file
        && !result.final_output.is_empty()
        && let Err(err) = std::fs::write(path, format!("{}\n", result.final_output.trim_end()))
    {
        result.fail(
            EXIT_FAILURE,
            ErrorCode::IoFailure,
            format!("the answer could not be written to `{path}`: {err}"),
        );
    }
    Ok(result)
}

/// Sends each request on a helper thread, so a cancellation is noticed while
/// the endpoint has not answered yet.
///
/// Reading a response stream is already interruptible; waiting for its first
/// bytes is not, and a time limit must stop a run whose provider is silent.
/// A request abandoned this way finishes or times out on its own thread.
struct CancellableFetch {
    inner: std::sync::Arc<rune_net::transport::UreqFetch>,
    cancellation: Cancellation,
}

impl rune_net::fetch::Fetch for CancellableFetch {
    fn send(
        &self,
        request: rune_net::fetch::FetchRequest,
    ) -> rune_net::error::NetResult<rune_net::fetch::FetchResponse> {
        use rune_net::error::{FailureKind, NetError};
        let cancelled = || NetError::new(FailureKind::Cancelled, "the request was cancelled");
        if self.cancellation.is_cancelled() {
            return Err(cancelled());
        }
        let (sender, receiver) = rune_core::channel::bounded(1);
        let inner = std::sync::Arc::clone(&self.inner);
        std::thread::Builder::new()
            .name("rune-ask-request".to_owned())
            .spawn(move || {
                let _ = sender.send(rune_net::fetch::Fetch::send(inner.as_ref(), request));
            })
            .map_err(|err| NetError::new(FailureKind::Network, err.to_string()))?;
        loop {
            match receiver.recv_timeout(std::time::Duration::from_millis(25)) {
                Ok(response) => return response,
                Err(rune_core::channel::RecvTimeoutError::Timeout) => {
                    if self.cancellation.is_cancelled() {
                        return Err(cancelled());
                    }
                }
                Err(rune_core::channel::RecvTimeoutError::Disconnected) => {
                    return Err(NetError::new(
                        FailureKind::Network,
                        "the request thread ended without a response",
                    ));
                }
            }
        }
    }
}

/// Locks a host field, recovering it if a panicking holder poisoned it.
fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Cancels a run at its deadline, from a thread of its own.
struct Watchdog {
    done: std::sync::Arc<std::sync::atomic::AtomicBool>,
    fired: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: std::thread::JoinHandle<()>,
}

impl Watchdog {
    /// Starts counting down `limit`; at the deadline both cancellations are
    /// set, which stops the provider stream and any running tool.
    fn start(
        limit: std::time::Duration,
        fired: std::sync::Arc<std::sync::atomic::AtomicBool>,
        run: Cancellation,
        tools: rune_tools::contract::Cancellation,
    ) -> Self {
        use std::sync::atomic::Ordering;
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let started = std::time::Instant::now();
        let thread = {
            let done = std::sync::Arc::clone(&done);
            let fired = std::sync::Arc::clone(&fired);
            std::thread::spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    let elapsed = started.elapsed();
                    if elapsed >= limit {
                        fired.store(true, Ordering::Relaxed);
                        run.cancel();
                        tools.cancel();
                        return;
                    }
                    std::thread::sleep(
                        limit
                            .saturating_sub(elapsed)
                            .min(std::time::Duration::from_millis(25)),
                    );
                }
            })
        };
        Self {
            done,
            fired,
            thread,
        }
    }

    /// Stops the countdown and returns whether the deadline was reached.
    fn finish(self) -> bool {
        use std::sync::atomic::Ordering;
        self.done.store(true, Ordering::Relaxed);
        let _ = self.thread.join();
        self.fired.load(Ordering::Relaxed)
    }
}

/// Longest a command waits for snapshots before it, when undo has to be able to
/// take it back. Nobody can be asked instead, so it is given time.
const HOLD_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Starts the snapshot worker for a saved run in a git workspace.
fn start_checkpoints(
    paths: &Paths,
    workspace: &camino::Utf8Path,
    log: &std::sync::Arc<LiveLog>,
) -> Option<crate::checkpoint::Checkpoints> {
    let notify: crate::checkpoint::Notify = std::sync::Arc::new(|line| {
        let _ = writeln!(std::io::stderr(), "warning: {line}");
    });
    let sink = std::sync::Arc::clone(log);
    let record: crate::checkpoint::Record =
        std::sync::Arc::new(move |event| sink.append(vec![event]));
    crate::checkpoint::open(paths, workspace, log.id.as_str(), record, notify).0
}

/// The session of a run, written while it happens.
///
/// Each response and each tool result is appended as it arrives, so a run
/// that is killed or times out keeps every step it completed. Appends are not
/// synced one by one, which would cost more than the steps; `finish` makes the
/// whole log durable once.
struct LiveLog {
    store: std::sync::Mutex<SessionStore>,
    id: SessionId,
    /// Number of the turn this run writes.
    turn: u64,
    warning: std::sync::Mutex<Option<RuneError>>,
}

impl LiveLog {
    /// Creates the session and records what the run starts from.
    ///
    /// `titled` names the session from the prompt, as `session_titles` asks.
    fn open(
        paths: &Paths,
        id: SessionId,
        choice: Choice,
        prompt: (&str, &str),
        titled: bool,
        objective: Option<&str>,
    ) -> Result<Self> {
        let workspace = crate::current_workspace()?;
        let store = SessionStore::create(paths, &id)?;
        let mut events = vec![
            SessionEvent::WorkspaceSet {
                workspace: rune_policy::trust::canonical_workspace(&workspace).to_string(),
            },
            SessionEvent::ModelSet(choice),
        ];
        if titled {
            events.push(SessionEvent::TitleSet {
                title: crate::session_log::derive_title(prompt.0),
            });
        }
        Self::begin(store, id, 1, events, objective, Some(prompt))
    }

    /// Goes on with a saved session: with `prompt` as its next message, or,
    /// without one, with the turn that stopped. Either is written as a turn
    /// after its last.
    fn resume(
        resumed: Resumed,
        choice: Choice,
        objective: Option<&str>,
        prompt: Option<(&str, &str)>,
    ) -> Result<Self> {
        let (store, id, turn) = (resumed.store, resumed.id, resumed.turn);
        let known = resumed.choice.as_ref() == Some(&choice);
        let mut events: Vec<SessionEvent> = Vec::new();
        if let Some(other) = &resumed.moved {
            eprintln!("rune: {}", other.moved_line());
            events.push(SessionEvent::WorkspaceSet {
                workspace: rune_policy::trust::canonical_workspace(&crate::current_workspace()?)
                    .to_string(),
            });
        }
        events.extend((!known).then_some(SessionEvent::ModelSet(choice)));
        Self::begin(store, id, turn, events, objective, prompt)
    }

    /// Writes what a turn starts from, after `events`. Of the message in `prompt`
    /// the second part is what the user wrote.
    fn begin(
        store: SessionStore,
        id: SessionId,
        turn: u64,
        mut events: Vec<SessionEvent>,
        objective: Option<&str>,
        prompt: Option<(&str, &str)>,
    ) -> Result<Self> {
        events.extend(objective.map(|objective| SessionEvent::ObjectiveSet {
            objective: objective.to_owned(),
        }));
        if let Some((text, typed)) = prompt {
            let (text, typed) = (text.to_owned(), typed.to_owned());
            let whole = text == typed;
            events.push(SessionEvent::UserMessage { text });
            events.extend((!whole).then_some(SessionEvent::Typed { text: typed }));
        }
        events.push(SessionEvent::TurnStarted { turn });
        store.append_unsynced(events)?;
        Ok(Self {
            store: std::sync::Mutex::new(store),
            id,
            turn,
            warning: std::sync::Mutex::new(None),
        })
    }

    fn append(&self, events: Vec<SessionEvent>) -> Result<()> {
        lock(&self.store).append_unsynced(events).map(|_| ())
    }

    /// Records one turn of the conversation: an assistant message with its
    /// calls, or the results of those calls.
    fn message(&self, turn: &rune_agent::history::Turn) -> Result<()> {
        self.append(crate::session_log::message_events(turn, self.turn)?)
    }

    /// Records a completed response and its usage.
    fn response(&self, outcome: &StreamOutcome) -> Result<()> {
        let (message, _) = turn::answer_turn(outcome);
        if !message.parts.is_empty() {
            self.message(&message)?;
        }
        self.usage(&outcome.usage)
    }

    /// Records the usage of one request; a request with no counts adds none.
    fn usage(&self, usage: &Usage) -> Result<()> {
        rune_session::conversation::usage_event(usage)
            .map_or(Ok(()), |event| self.append(vec![event]))
    }

    /// Records a call's result.
    fn result(&self, result: &turn::CallResult) -> Result<()> {
        self.append(vec![SessionEvent::ToolResult {
            call_id: result.call.id.clone(),
            ok: !result.output.is_error,
            output: result.output.text.clone(),
        }])
    }

    /// Records how the run ended and makes the log durable.
    ///
    /// The outcome is what tells a later resume that the turn is over; a run
    /// killed before this point leaves none, and can be continued.
    fn finish(&self, error: Option<&RuneError>) -> Result<()> {
        let store = lock(&self.store);
        store.append_unsynced([match error {
            Some(error) => SessionEvent::TurnFailed {
                turn: self.turn,
                code: error.code(),
                message: error.message().to_owned(),
            },
            None => SessionEvent::TurnFinished { turn: self.turn },
        }])?;
        let report = store.sync()?;
        if let Some(warning) = report
            .metadata_warning
            .or_else(|| lock(&self.warning).take())
        {
            let _ = writeln!(std::io::stderr(), "warning: {warning}");
        }
        Ok(())
    }
}

/// Writes a quiet line to standard error, dimmed where that is a terminal that can.
fn say_quietly(line: &str) {
    let plain = !std::io::IsTerminal::is_terminal(&std::io::stderr())
        || std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty())
        || std::env::var_os("TERM").is_some_and(|term| term == "dumb");
    let (dim, reset) = if plain {
        ("", "")
    } else {
        ("\u{1b}[2m", "\u{1b}[0m")
    };
    let _ = writeln!(std::io::stderr().lock(), "{dim}{line}{reset}");
}

/// Writes the answer to standard output, with a line break after it. One that does not
/// arrive is a failure: a script would take nothing for the answer.
fn print_answer(answer: &str) -> Result<()> {
    let mut stdout = std::io::stdout().lock();
    let end = if answer.ends_with('\n') { "" } else { "\n" };
    write!(stdout, "{answer}{end}")
        .and_then(|()| stdout.flush())
        .map_err(|error| {
            RuneError::new(
                ErrorCode::IoFailure,
                format!("the answer could not be written: {error}"),
            )
        })
}

/// Writes a result to the two output streams.
///
/// Markdown goes to standard output and diagnostics to standard error, so a
/// pipeline can consume the answer while a human still sees progress.
pub fn report(result: &JsonResult, options: &Options) -> Result<u8> {
    let code = if options.jsonl {
        final_jsonl(result)?
    } else {
        u8::try_from(result.exit_code).unwrap_or(EXIT_FAILURE)
    };
    if !options.jsonl && options.json {
        print_answer(&result.render()?)?;
    } else if !options.jsonl && !result.final_output.is_empty() {
        print_answer(&result.final_output)?;
    }

    if !options.jsonl
        && !options.json
        && result.error.is_none()
        && result.final_output.trim().is_empty()
    {
        eprintln!(
            "rune: {}; run it again, or use another model with --model",
            crate::session::NO_ANSWER
        );
    }

    if let Some(error) = &result.error {
        let mut stderr = std::io::stderr().lock();
        let _ = writeln!(stderr, "rune: {error}");
        if let Some(hint) = result
            .error_detail
            .as_ref()
            .and_then(|detail| detail.hint.as_ref())
        {
            let _ = writeln!(stderr, "hint: {hint}");
        }
    }
    // Scripts read the facts from the JSON; a person at a terminal gets them
    // in one quiet line under the answer.
    if !options.jsonl
        && !options.json
        && std::io::IsTerminal::is_terminal(&std::io::stderr())
        && let Some(line) = &result.proof
    {
        say_quietly(line);
    }

    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune_core::config::{EnvironmentOverrides, Provider};

    #[test]
    fn exit_codes_follow_the_stop_reason() {
        let error = RuneError::new(ErrorCode::UnsupportedToolCall, "incomplete call");
        let table = [
            (StopReason::Completed, 0, 1),
            (StopReason::StepLimit, 3, 3),
            (StopReason::OutputLimit, 3, 3),
            (StopReason::TimeLimit, 3, 3),
            (StopReason::SpendLimit, 3, 3),
            (StopReason::ObjectiveBudget, 3, 3),
            (StopReason::ProviderFailure, 1, 1),
            (StopReason::Refused, 1, 1),
            (StopReason::ContentFilter, 1, 1),
            (StopReason::Stalled, 1, 1),
            (StopReason::Cancelled, 1, 1),
        ];
        for (stop, clean, with_error) in table {
            assert_eq!(exit_code(stop, None, None), clean, "{stop:?}");
            assert_eq!(exit_code(stop, Some(&error), None), with_error, "{stop:?}");
            assert_eq!(
                exit_code(stop, None, Some(crate::shutdown::SIGINT)),
                EXIT_SIGINT
            );
            assert_eq!(
                exit_code(stop, Some(&error), Some(crate::shutdown::SIGTERM)),
                EXIT_SIGTERM
            );
            assert_eq!(
                exit_code(stop, None, Some(crate::shutdown::SIGHUP)),
                EXIT_SIGTERM
            );
        }
    }

    #[test]
    fn ask_host_is_sync() {
        // Parallel reads hand the host to worker threads.
        fn assert_sync<T: Sync>() {}
        assert_sync::<AskHost<'static>>();
    }

    #[test]
    fn tool_result_preview_cuts_at_a_character_boundary() {
        // "é" is two bytes; one starting at byte 2,047 does not fit in 2,048.
        let text = format!("{}é tail", "a".repeat(MAX_JSONL_PREVIEW_BYTES - 1));
        let preview = cut_at_boundary(&text, MAX_JSONL_PREVIEW_BYTES);
        assert_eq!(preview.len(), MAX_JSONL_PREVIEW_BYTES - 1);
        assert!(preview.chars().all(|c| c == 'a'));
        assert_eq!(cut_at_boundary("short", MAX_JSONL_PREVIEW_BYTES), "short");
        let big = "x".repeat(5 * 1024 * 1024);
        assert_eq!(cut_at_boundary(&big, MAX_JSONL_PREVIEW_BYTES).len(), 2048);
    }

    #[test]
    fn jsonl_timestamps_are_utc_with_milliseconds() {
        let ts = jsonl_timestamp();
        assert_eq!(ts.len(), "2026-11-10T09:12:03.123Z".len(), "{ts}");
        assert!(ts.ends_with('Z') && ts.as_bytes()[19] == b'.', "{ts}");
    }

    #[test]
    fn dollar_amounts_are_read_as_cents() {
        assert_eq!(parse_cents("0.10"), Some(10));
        assert_eq!(parse_cents("2.5"), Some(250));
        assert_eq!(parse_cents("3"), Some(300));
        assert_eq!(parse_cents("0"), Some(0));
        for bad in ["", "1.234", "-1", "1.", ".5", "abc", "1,50", "1.5x", " 1"] {
            assert_eq!(parse_cents(bad), None, "{bad:?}");
        }
    }

    fn settings_with(provider: Provider, model: &str) -> Settings {
        Settings {
            provider,
            model: model.to_owned(),
            base_url: Some("https://api.example.com".to_owned()),
            ..Settings::default()
        }
    }

    #[test]
    fn saved_ask_preserves_native_assistant_replay() {
        use rune_net::provider::{Provider as _, RequestPlan};
        let temp = tempfile::tempdir().expect("temp");
        let root = camino::Utf8Path::from_path(temp.path()).expect("utf8");
        let paths = Paths {
            config_root: root.join("config"),
            state_root: root.join("state"),
            data_root: root.join("data"),
        };
        let mut history = History::new();
        history.push_user("lookup");
        let id = rune_core::id::ToolCallId::new("local").expect("id");
        let parts = serde_json::json!([{ "functionCall": { "id": "native", "name": "lookup", "args": {} }, "thoughtSignature": "signature" }]);
        history.push_assistant_with_replay(
            vec![ContentPart::ToolCall {
                id: id.clone(),
                name: "lookup".into(),
                arguments: "{}".into(),
            }],
            Some(serde_json::json!({"gemini_parts": parts}).to_string()),
            None,
        );
        history.push_tool_results(vec![ContentPart::ToolResult {
            id,
            name: "lookup".into(),
            content: "found".into(),
            is_error: false,
        }]);
        let saved = SessionId::generate();
        let log = LiveLog::open(
            &paths,
            saved,
            Choice::default(),
            ("lookup", "lookup"),
            true,
            None,
        )
        .expect("open");
        for turn in history.turns().iter().skip(1) {
            log.message(turn).expect("message");
        }
        log.finish(None).expect("finish");
        drop(log);
        let (_, restored, _) = crate::session_log::load(&paths, &saved).expect("resume");
        restored.validate().expect("history");
        let mut plan = RequestPlan::new("gemini-fixture");
        plan.messages = restored.to_messages();
        let body = rune_net::gemini::Gemini
            .build_request(&plan)
            .expect("request");
        assert_eq!(body["contents"][1]["parts"], parts);
        assert_eq!(
            body["contents"][2]["parts"][0]["functionResponse"]["name"],
            "lookup"
        );
        assert_eq!(
            body["contents"][2]["parts"][0]["functionResponse"]["id"],
            "native"
        );
    }

    #[test]
    fn jsonl_splits_escaped_unicode_deltas_and_flushes_each_record() {
        #[derive(Default)]
        struct Output {
            bytes: Vec<u8>,
            flushes: usize,
        }
        impl Write for Output {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.bytes.extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                self.flushes += 1;
                Ok(())
            }
        }
        let delta = format!(
            "{}{}",
            "a".repeat(MAX_JSONL_DELTA_BYTES - 1),
            "🌱\n\0\"".repeat(5000)
        );
        let mut output = Output::default();
        write_text_deltas(&mut output, 2, &delta).expect("write deltas");
        let lines = std::str::from_utf8(&output.bytes).expect("UTF-8");
        let mut joined = String::new();
        for line in lines.lines() {
            assert!(line.len() < MAX_JSONL_EVENT_BYTES);
            let event: serde_json::Value = serde_json::from_str(line).expect("JSON event");
            assert_eq!(event["type"], "text_delta");
            assert_eq!(event["step"], 2);
            let chunk = event["delta"].as_str().expect("delta");
            assert!(chunk.len() <= MAX_JSONL_DELTA_BYTES);
            joined.push_str(chunk);
        }
        assert_eq!(joined, delta);
        assert_eq!(output.flushes, lines.lines().count());
        assert!(output.flushes > 1);
    }

    #[test]
    fn jsonl_rejects_oversized_serialized_records_before_writing_stdout() {
        let mut result =
            JsonResult::failure("m", "auto", &RuneError::new(ErrorCode::Internal, "x"), 1);
        result.output = "\0".repeat(MAX_JSONL_EVENT_BYTES / 6);
        let mut stdout = Vec::new();
        let error = write_jsonl(&mut stdout, &JsonlEvent::Final { result: &result })
            .expect_err("escaped record exceeds cap");
        assert_eq!(error.code(), ErrorCode::TooLarge);
        assert!(stdout.is_empty());
        let mut buffer = JsonlBuffer::default();
        buffer
            .write_all(&vec![b'a'; MAX_JSONL_EVENT_BYTES - 1])
            .expect("at cap");
        assert!(buffer.write_all(b"b").is_err());
        assert_eq!(buffer.bytes.len(), MAX_JSONL_EVENT_BYTES - 1);
        buffer.bytes.reserve_exact(1);
        buffer.bytes.push(b'\n');
        assert!(buffer.bytes.capacity() <= MAX_JSONL_EVENT_BYTES);
    }

    #[test]
    fn jsonl_propagates_output_failure() {
        struct Closed;
        impl Write for Closed {
            fn write(&mut self, _bytes: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let error = write_text_deltas(&mut Closed, 1, "hello").expect_err("closed pipe");
        assert_eq!(error.code(), ErrorCode::IoFailure);
    }

    #[test]
    fn a_missing_provider_is_reported_before_any_request() {
        let settings = Settings::default();
        let paths = Paths::resolve(Some("/tmp"), None, None, None, Some("/tmp/rune-state"));
        let options = Options {
            prompt: "hi".to_owned(),
            ..Options::default()
        };
        let err = run(&settings, &paths, &options).expect_err("rejected");
        assert_eq!(err.code(), ErrorCode::AuthenticationRequired);
    }

    #[test]
    fn a_missing_model_is_reported_before_any_request() {
        let settings = settings_with(Provider::Anthropic, "");
        let paths = Paths::resolve(Some("/tmp"), None, None, None, Some("/tmp/rune-state"));
        let options = Options {
            prompt: "hi".to_owned(),
            ..Options::default()
        };
        let err = run(&settings, &paths, &options).expect_err("rejected");
        assert_eq!(err.code(), ErrorCode::InvalidConfiguration);
    }

    #[test]
    fn a_missing_credential_names_every_source_tried() {
        let settings = settings_with(Provider::Anthropic, "claude-test");
        let paths = Paths::resolve(Some("/tmp"), None, None, None, Some("/tmp/rune-state"));
        let options = Options {
            prompt: "hi".to_owned(),
            ..Options::default()
        };
        let err = run(&settings, &paths, &options).expect_err("rejected");
        assert_eq!(err.code(), ErrorCode::AuthenticationRequired);
        assert!(err.detail().hint.is_some());
    }

    #[test]
    fn a_missing_endpoint_is_reported_with_a_remedy() {
        // A compatible endpoint has no published address, so it is the one
        // provider that still has to be told where to send the request.
        let mut settings = settings_with(Provider::ChatCompletions, "claude-test");
        settings.base_url = None;
        let dir = tempfile::TempDir::new().expect("tempdir");
        let paths = Paths::resolve(
            Some(dir.path().to_str().unwrap_or("/tmp")),
            None,
            None,
            None,
            Some(dir.path().join("state").to_str().unwrap_or("/tmp/s")),
        );
        let options = Options {
            prompt: "hi".to_owned(),
            ..Options::default()
        };
        let err = run(&settings, &paths, &options).expect_err("rejected");
        assert_eq!(err.code(), ErrorCode::InvalidConfiguration);
        assert!(err.detail().hint.is_some());
    }

    #[test]
    fn a_failure_result_serializes_with_the_stable_code() {
        let err = RuneError::new(ErrorCode::RateLimited, "slow down");
        let result = JsonResult::failure("m", "auto", &err, 1);
        let json = result.render().expect("render");
        let value: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        assert_eq!(value["error_code"], "rate_limited");
        assert_eq!(value["exit_code"], 1);
        assert_eq!(value["output"], "");
        assert_eq!(value["final_output"], "");
        assert!(value.get("error_detail").is_none());
    }

    #[test]
    fn the_json_object_has_the_documented_key_set() {
        let result = JsonResult::failure("m", "auto", &RuneError::new(ErrorCode::Internal, "x"), 1);
        let json = result.render().expect("render");
        let value: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        let object = value.as_object().expect("object");
        for key in [
            "output",
            "final_output",
            "exit_code",
            "model",
            "resolved_provider",
            "session_id",
            "steps",
            "usage",
            "tool_calls",
            "repaired_calls",
        ] {
            assert!(object.contains_key(key), "missing key `{key}`");
        }
    }

    #[test]
    fn the_json_key_order_is_stable() {
        let result = JsonResult::failure("m", "auto", &RuneError::new(ErrorCode::Internal, "x"), 1);
        let json = result.render().expect("render");
        let output = json.find("\"output\"").expect("output");
        let final_output = json.find("\"final_output\"").expect("final_output");
        let exit_code = json.find("\"exit_code\"").expect("exit_code");
        assert!(output < final_output);
        assert!(final_output < exit_code);
    }

    #[test]
    fn an_unreported_usage_count_is_absent_rather_than_zero() {
        let usage = UsageReport::default();
        let json = serde_json::to_value(&usage).expect("serialize");
        assert_eq!(json, serde_json::json!({}));
    }

    #[test]
    fn a_reported_zero_usage_count_is_present() {
        let usage = UsageReport {
            input_tokens: Some(0),
            ..UsageReport::default()
        };
        let json = serde_json::to_value(&usage).expect("serialize");
        assert_eq!(json["input_tokens"], 0);
        assert!(json.get("output_tokens").is_none());
    }

    fn verdict(verification: &'static str, facts: Option<VerificationFacts>) -> JsonResult {
        let error = RuneError::new(ErrorCode::Internal, "unused");
        JsonResult {
            error: None,
            error_code: None,
            error_detail: None,
            exit_code: 0,
            verification: Some(verification),
            verification_facts: facts,
            ..JsonResult::failure("m", "auto", &error, 0)
        }
    }

    #[test]
    fn verification_facts_name_the_check_and_what_it_never_saw() {
        let summary = rune_agent::verify::CheckSummary {
            last_check: Some(rune_agent::verify::CheckRecord {
                index: 1,
                call_id: "c".to_owned(),
                command: "pytest -k parse".to_owned(),
                passed: true,
                filtered: true,
                exit_code: Some(0),
                failing: Vec::new(),
                signature: String::new(),
            }),
            unchecked_files: vec!["/w/src/b.py".to_owned()],
            ..rune_agent::verify::CheckSummary::default()
        };
        let facts = VerificationFacts::of(&summary, camino::Utf8Path::new("/w"));
        let value = serde_json::to_value(verdict("partial", Some(facts))).expect("json");
        assert_eq!(
            value["verification_facts"],
            serde_json::json!({
                "check": {
                    "command": "pytest -k parse",
                    "exit_code": 0,
                    "passed": true,
                    "scope": "filtered",
                },
                "unchecked_files": ["src/b.py"],
            })
        );
        let empty = VerificationFacts {
            check: None,
            unchecked_files: Vec::new(),
        };
        let value = serde_json::to_value(verdict("unverified", Some(empty))).expect("json");
        assert_eq!(value["verification_facts"], serde_json::json!({}));
    }

    #[test]
    fn a_success_result_has_no_error_fields() {
        let result = JsonResult {
            output: "hi".to_owned(),
            final_output: "hi".to_owned(),
            structured_output: None,
            schema_errors: Vec::new(),
            exit_code: 0,
            stop_reason: Some("end_turn"),
            model: "m".to_owned(),
            effort: "auto",
            resolved_provider: None,
            session_id: String::new(),
            steps: 1,
            limit_wait_ms: 0,
            usage: UsageReport::default(),
            helper_usage: rune_core::SortedMap::new(),
            subagent_usage: Vec::new(),
            tool_calls: Vec::new(),
            repaired_calls: 0,
            narration: Vec::new(),
            cost_usd: None,
            unpriced_requests: 0,
            plan_requests: 0,
            context: None,
            experiment: None,
            verification: Some("not_applicable"),
            verification_facts: None,
            proof: None,
            tests_modified: Some(false),
            notes: rune_core::SortedMap::new(),
            changed_files: Some(0),
            counters: RunCounters::default(),
            stall_notes: 0,
            stopped_commands: Vec::new(),
            judge: None,
            goal: None,
            error: None,
            error_code: None,
            error_detail: None,
        };
        let json = result.render().expect("render");
        let value: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        assert!(value.get("error").is_none());
        assert!(value.get("error_code").is_none());
        assert!(value.get("error_detail").is_none());
    }

    #[test]
    fn helper_usage_is_reported_in_json() {
        let usage = |input| Usage {
            input_tokens: Some(input),
            output_tokens: Some(1),
            ..Usage::default()
        };
        let mut spend = HelperSpend::default();
        spend.add("compaction", &usage(100));
        spend.add("image analysis", &usage(20));
        spend.add("image analysis", &usage(30));
        assert_eq!(spend.total().input_tokens, Some(150));

        let mut result =
            JsonResult::failure("m", "auto", &RuneError::new(ErrorCode::Internal, "x"), 1);
        let empty = serde_json::to_value(&result).expect("serialize");
        assert!(empty.get("helper_usage").is_none(), "{empty}");

        result.helper_usage = spend.report();
        let json = serde_json::to_value(&result).expect("serialize");
        assert_eq!(
            json["helper_usage"],
            serde_json::json!({
                "compaction": {"input_tokens": 100, "output_tokens": 1},
                "image_analysis": {"input_tokens": 50, "output_tokens": 2},
            })
        );
    }

    #[test]
    fn a_tool_call_report_carries_a_name_and_status() {
        let report = ToolCallReport {
            name: "update_plan".to_owned(),
            status: "success",
            action: None,
            id: "c1".to_owned(),
            target: None,
            duration_ms: None,
            exit_code: None,
        };
        let json = serde_json::to_value(&report).expect("serialize");
        assert_eq!(
            json,
            serde_json::json!({"name": "update_plan", "status": "success", "id": "c1"})
        );
    }

    #[test]
    fn a_call_action_is_read_only_from_a_string_action_argument() {
        assert_eq!(
            call_action(r#"{"action":"interact","session_id":"s1"}"#).as_deref(),
            Some("interact")
        );
        assert_eq!(call_action(r#"{"path":"a.txt"}"#), None);
        assert_eq!(call_action(r#"{"action":7}"#), None);
        assert_eq!(call_action("not json"), None);
        let long = format!(r#"{{"action":"{}"}}"#, "x".repeat(100));
        assert_eq!(call_action(&long), None, "an action is a short word");
    }

    #[test]
    fn the_environment_override_reaches_the_settings() {
        let vars = std::collections::HashMap::from([
            ("RUNE_PROVIDER", "anthropic"),
            ("RUNE_MODEL", "claude-test"),
        ]);
        let env = EnvironmentOverrides::from_lookup(|key| vars.get(key).map(|v| (*v).to_owned()));
        let settings = rune_core::config::load(None, None, &env);
        assert_eq!(settings.provider, Provider::Anthropic);
        assert_eq!(settings.model, "claude-test");
    }
}

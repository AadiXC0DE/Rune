//! `/compact`: shortening the conversation, or showing what that would do.

use std::sync::Mutex;

use rune_agent::history::History;
use rune_agent::turn::Host;
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_term::shell::InputSource;

use super::commands::{Step, report};
use super::screen::{LockedSink, flush_lines};
use super::text::{error_note, output_lines};
use super::turns::{close_turn, run_accessible, run_steerable};
use super::{SessionHost, lock_value};
use crate::session_log::Recorder;

/// Reports the manual compaction plan without changing the conversation.
pub(super) fn preview_compaction(
    host: &SessionHost,
    history: &History,
    sink: &mut LockedSink,
) -> Result<Step> {
    let (summarized, retained) = rune_agent::compaction::plan(history, &host.limits)
        .map_or((0, history.len()), |plan| {
            (plan.removed_turns, plan.kept_turns)
        });
    report(
        host,
        sink,
        &format!(
            "compaction preview (history unchanged)\n{summarized} record(s) would be summarized\n{retained} record(s) retained verbatim"
        ),
    )
}

/// Summarizes older turns and installs the summary.
///
/// The summary is produced by the model, because nothing else can compress a
/// conversation without discarding what makes it useful. When the request fails
/// the history is left exactly as it was, so a failed compaction costs nothing
/// but the attempt. It runs as a turn does, so the same keys stop it.
pub(super) fn compact_history(
    host: &SessionHost,
    history: &mut History,
    sink: &mut LockedSink,
    reader: &mut rune_term::input::KeyReader,
    gesture: &mut rune_term::shell::EscapeGesture,
    line_input: Option<&mut dyn InputSource>,
) -> Result<Step> {
    let Some(plan) = rune_agent::compaction::plan_for(history, &host.limits, host.dialect.as_ref())
    else {
        return report(
            host,
            sink,
            "nothing to compact: the conversation is short enough to leave as it is",
        );
    };

    if lock_value(&host.endpoint).offline {
        return report(
            host,
            sink,
            "cannot compact while outbound requests are disabled",
        );
    }

    if let Err(err) = host.check_spend() {
        return report(host, sink, &error_note(&err));
    }

    let work = |taken: &mut History| {
        compact_session(host, taken, &plan, &rune_net::transport::agent(), true)
    };
    let steered = if let Some(input) = line_input {
        run_accessible(history, host, input, work)
    } else {
        if reader.is_active() {
            host.draw_notice("compacting the conversation; esc stops it");
        }
        run_steerable(history, host, reader, gesture, None, work)
    };
    host.clear_events();
    let said = match steered.outcome {
        Ok(_) => {
            // The meter keeps the largest reading, so without a reset it would
            // go on showing the size of the conversation before compaction;
            // `context_replaced` cleared it.
            if let Err(err) = host.estimate_context(history) {
                host.draw_notice(&format!("context size was not estimated: {err}"));
            }
            shortened(host).to_owned()
        }
        Err(err) if err.code() == ErrorCode::Cancelled => {
            "compaction stopped; the conversation is as it was".to_owned()
        }
        Err(err) => err.message().to_owned(),
    };
    let mut lines: Vec<String> = steered.diagnostic.into_iter().collect();
    lines.extend(output_lines(said.as_bytes()));
    flush_lines(host, sink, &lines)?;
    close_turn(
        host,
        sink,
        reader,
        &[],
        None,
        &steered.unsent,
        steered.interrupted || steered.failed,
    )?;
    Ok(Step::Continue)
}

/// What is said once earlier messages were summarized.
pub(super) const fn shortened(host: &SessionHost) -> &'static str {
    if host.accessible {
        "the earlier messages are now a summary for the model"
    } else {
        "the earlier messages are now a summary for the model; ctrl-o shows them"
    }
}

/// Estimates the actual dialect body, including instructions and tool schemas.
pub(super) fn request_estimate(
    host: &SessionHost,
    plan: &rune_net::provider::RequestPlan,
    anchor: Option<&rune_agent::tokens::Anchor>,
) -> Result<rune_agent::tokens::Estimate> {
    rune_agent::compaction::request_estimate(
        host.dialect.as_ref(),
        plan,
        rune_agent::compaction::Window(host.meter.limit.load(std::sync::atomic::Ordering::Relaxed)),
        anchor,
    )
}

/// Keeps the turns a manual compaction removes in the session's archive.
struct RecorderArchive<'a>(&'a Mutex<Recorder>);

impl rune_agent::compaction::Archive for RecorderArchive<'_> {
    fn archive(&self, removed: &[rune_agent::history::Turn]) -> Result<()> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .archive_messages(removed)
    }
}

/// Runs the shared summarizer for this session, archiving the removed turns
/// first when `archive` is set, and records what it did.
fn compact_session(
    host: &SessionHost,
    history: &mut History,
    plan: &rune_agent::compaction::Plan,
    client: &dyn rune_net::fetch::Fetch,
    archive: bool,
) -> Result<rune_agent::compaction::CompactionReport> {
    let recorder = if archive {
        Some(host.recorder.as_ref().ok_or_else(|| {
            RuneError::new(
                ErrorCode::InvalidState,
                "manual compaction requires a session archive",
            )
        })?)
    } else {
        None
    };
    let archive = recorder.map(|recorder| RecorderArchive(recorder));
    let archive: Option<&dyn rune_agent::compaction::Archive> = archive
        .as_ref()
        .map(|archive| -> &dyn rune_agent::compaction::Archive { archive });
    let report = rune_agent::compaction::compact(history, plan, host, client, archive, &|| {
        host.cancellation.is_cancelled()
    })?;
    host.context_replaced(&report, None);
    Ok(report)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use camino::{Utf8Path, Utf8PathBuf};
    use rune_agent::turn::{self, Event, StopReason};
    use rune_core::id::SessionId;
    use rune_core::paths::Paths;
    use rune_tools::inventory;

    use super::*;
    use crate::session::commands::{Handled, handle_command};
    use crate::session::saved::history_entries;
    use crate::session::test_support::{
        SharedBuffer, SummaryFixture, compaction_fixture, empty_commands, test_host, test_info,
    };
    use crate::session::turn_report::retain_partial_answer;

    #[test]
    fn compaction_charges_the_objective_and_refuses_an_exhausted_budget() {
        let (mut host, mut history, _) = compaction_fixture();
        let root = tempfile::tempdir().expect("root");
        let base = Utf8PathBuf::from_path_buf(root.path().to_owned()).expect("utf8");
        let paths = Paths {
            config_root: base.join("config"),
            state_root: base.join("state"),
            data_root: base.join("data"),
        };
        let mut recorder = Recorder::create(&paths, &SessionId::generate()).expect("create");
        recorder.set_budgeted_objective("work", 1).expect("goal");
        host.recorder = Some(Arc::new(Mutex::new(recorder)));
        let client = SummaryFixture::new(CHECKPOINT_REPLY);
        let plan = rune_agent::compaction::plan(&history, &host.limits).expect("plan");
        compact_session(&host, &mut history, &plan, &client, false).expect("summary");
        assert_eq!(host.objective_tokens_remaining(), Some(0));
        let err = compact_session(&host, &mut history, &plan, &client, false)
            .expect_err("blocked summary");
        assert_eq!(
            err.detail().invariant.as_deref(),
            Some("objective_token_budget")
        );
        assert_eq!(client.requests.lock().expect("requests").len(), 1);
        let outcome = turn::run_turn(&mut history, &host).expect("blocked model");
        assert_eq!(outcome.stop_reason, StopReason::ObjectiveBudget);
        assert_eq!(outcome.steps, 0);
    }

    #[test]
    fn compaction_preview_matches_the_applied_plan_and_preserves_history() {
        let (host, mut history, _) = compaction_fixture();
        lock_value(&host.endpoint).offline = true;
        let before = serde_json::to_value(&history).expect("history");
        let plan = rune_agent::compaction::plan(&history, &host.limits).expect("plan");
        let captured = Arc::new(Mutex::new(Vec::new()));
        let mut sink = LockedSink {
            stream: Arc::new(Mutex::new(SharedBuffer(Arc::clone(&captured)))),
        };
        preview_compaction(&host, &history, &mut sink).expect("preview");
        let text = String::from_utf8(captured.lock().expect("lock").clone()).expect("utf8");
        for line in [
            "compaction preview (history unchanged)",
            "8 record(s) would be summarized",
            "1 record(s) retained verbatim",
        ] {
            assert!(text.contains(line), "{text}");
        }
        assert_eq!(serde_json::to_value(&history).expect("history"), before);
        assert!(host.events.lock().expect("events").is_empty());
        let retained = history.turns()[plan.removed_turns..].to_vec();
        let removed = rune_agent::compaction::apply(&mut history, &plan, "test summary");
        // Only the newest prompt is kept: four exchanges are summarized.
        assert_eq!(removed, 8);
        assert_eq!(history.len(), 1 + 1);
        // Applying renumbers sequence positions, but retains content verbatim.
        for (after, before) in history.turns()[1..].iter().zip(retained) {
            assert_eq!(after.role, before.role);
            assert_eq!(after.parts, before.parts);
            assert_eq!(after.replay, before.replay);
        }
    }

    #[test]
    fn compact_preview_arguments_dispatch_without_starting_compaction() {
        for (arguments, expected) in [
            ("preview", Handled::CompactPreview),
            ("  preview  ", Handled::CompactPreview),
            ("", Handled::Compact),
        ] {
            let mut output = Vec::new();
            assert_eq!(
                handle_command(
                    "compact",
                    arguments,
                    &empty_commands(),
                    None,
                    Utf8Path::new("/w"),
                    &test_info(),
                    &mut output,
                )
                .expect("handled"),
                expected,
            );
        }
    }

    #[test]
    fn compacting_a_short_conversation_says_so_rather_than_failing() {
        let host = test_host();
        let mut history = History::new();
        history.push_user("hello");
        let captured: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let mut sink = LockedSink {
            stream: Arc::new(Mutex::new(SharedBuffer(Arc::clone(&captured)))),
        };
        compact_history(
            &host,
            &mut history,
            &mut sink,
            &mut rune_term::input::KeyReader::line_mode(),
            &mut rune_term::shell::EscapeGesture::default(),
            None,
        )
        .expect("compacted");
        let text = String::from_utf8(captured.lock().expect("lock").clone()).expect("utf8");
        assert!(text.contains("nothing to compact"), "{text}");
        assert_eq!(history.len(), 1, "the conversation was changed anyway");
    }

    /// A summarizer reply in the checkpoint shape.
    const CHECKPOINT_REPLY: &str = "## Goal\n- finish the fixture task\n## Constraints\n- none\n## Decisions\n- none\n## State\n### Done\n- the earlier fixture exchanges established the task and its progress\n### In progress\n- none\n### Blocked\n- none\n## Next steps\n- continue using the retained conversation\n## Files that matter\n- none\n## Facts to keep\n- none";

    #[test]
    fn failed_manual_archive_keeps_history_and_previous_records() {
        let (mut host, mut history, _) = compaction_fixture();
        let temp = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(temp.path()).expect("utf8");
        let paths = Paths {
            state_root: root.join("state"),
            config_root: root.join("config"),
            data_root: root.join("data"),
        };
        let id = "archivefail1".parse().expect("id");
        let recorder = Recorder::create(&paths, &id).expect("recorder");
        let archive = paths.session_dir(&id).join("compaction-archive.json");
        rune_core::paths::write_private(&archive, "broken archive").expect("fixture");
        host.recorder = Some(Arc::new(Mutex::new(recorder)));
        let before = history.clone();
        let plan = rune_agent::compaction::plan(&history, &host.limits).expect("plan");
        let fetch = SummaryFixture::new(CHECKPOINT_REPLY);
        let error = compact_session(&host, &mut history, &plan, &fetch, true)
            .expect_err("archive failure must prevent replacement");
        assert_eq!(error.code(), ErrorCode::CorruptRecord);
        assert!(error.message().contains("history unchanged"));
        assert_eq!(history.turns(), before.turns());
        assert_eq!(
            std::fs::read_to_string(archive).expect("old archive"),
            "broken archive"
        );
        assert_eq!(
            *host.transcript.lock().expect("transcript"),
            history_entries(before.turns())
        );
    }

    #[test]
    fn automatic_compaction_keeps_three_exact_pins_in_every_following_provider_request() {
        let constraints = [
            "Never commit.",
            "Preserve café and 日本語.\nKeep whitespace.",
            "  No new dependencies.  ",
        ];
        let (host, mut history, mut plan) = compaction_fixture();
        for constraint in constraints {
            history.pin_constraint(constraint).expect("pin");
        }
        let mut fetch = SummaryFixture::new(CHECKPOINT_REPLY);
        fetch.events = Some(Arc::clone(&host.events));
        for round in 0..3 {
            if round > 0 {
                for index in 0..4 {
                    history.push_user(format!("round {round} question {index}"));
                    history.push_assistant(vec![rune_net::message::ContentPart::Text {
                        text: "earlier answer ".repeat(100),
                    }]);
                }
                history.push_user("continue the fixture");
            }
            plan.messages = history.to_messages();
            let before = fetch.requests.lock().expect("requests").len();
            host.prepare_request(&mut history, &mut plan, &fetch)
                .expect("automatic compaction");
            assert_eq!(fetch.requests.lock().expect("requests").len(), before + 1);
            for constraint in constraints {
                let requests = fetch.requests.lock().expect("requests");
                let messages = requests.last().expect("summary request")["messages"]
                    .as_array()
                    .expect("summary messages");
                assert!(messages.iter().any(|message| {
                    message["role"] == "user"
                        && message["content"]
                            .as_str()
                            .is_some_and(|text| text.contains(constraint))
                }));
            }
            assert_eq!(history.pinned_constraints(), constraints);
            rune_net::transport::stream_completion(
                &fetch,
                &lock_value(&host.endpoint),
                host.dialect.as_ref(),
                &plan,
                rune_net::transport::RequestTimeouts::from_settings(&host.limits, None),
                &|| false,
            )
            .expect("following provider request");
            let requests = fetch.requests.lock().expect("requests");
            let messages = requests.last().expect("following request")["messages"]
                .as_array()
                .expect("messages");
            let user_text: Vec<&str> = messages
                .iter()
                .filter(|message| message["role"] == "user")
                .filter_map(|message| message["content"].as_str())
                .collect();
            for constraint in constraints {
                assert!(
                    user_text.iter().any(|text| text.contains(constraint)),
                    "missing exact pin: {constraint}"
                );
            }
        }
    }

    #[test]
    fn pins_that_exceed_retained_capacity_block_compaction_without_dropping_constraints() {
        let (host, mut history, mut plan) = compaction_fixture();
        history
            .pin_constraint("exact pinned text ".repeat(2_000))
            .expect("pin");
        plan.messages = history.to_messages();
        let before = history.to_messages();
        let fetch =
            SummaryFixture::new("An unused summary because the pins cannot fit in the window.");
        assert_eq!(
            host.prepare_request(&mut history, &mut plan, &fetch)
                .expect_err("pins exceed capacity")
                .code(),
            ErrorCode::TooLarge
        );
        assert!(fetch.requests.lock().expect("requests").is_empty());
        assert_eq!(history.to_messages(), before);
        assert_eq!(plan.messages, before);
    }

    #[test]
    fn crossing_the_configured_trigger_compacts_before_the_next_request() {
        let (host, mut history, mut plan) = compaction_fixture();
        let mut fetch = SummaryFixture::new(CHECKPOINT_REPLY);
        fetch.events = Some(Arc::clone(&host.events));
        let before = history.clone();
        let cut = rune_agent::compaction::plan(&history, &host.limits)
            .expect("plan")
            .removed_turns;
        let estimate = request_estimate(&host, &plan, None).expect("estimate");
        assert!(estimate.used_percent() >= 50 && estimate.used_percent() < 80);
        host.prepare_request(&mut history, &mut plan, &fetch)
            .expect("automatic compaction");
        assert_eq!(fetch.requests.lock().expect("requests").len(), 1);
        assert!(
            fetch.requests.lock().expect("requests")[0]
                .to_string()
                .contains("Write a checkpoint of the conversation")
        );
        assert_eq!(plan.messages, history.to_messages());
        assert!(
            history.turns()[0]
                .text()
                .contains("<conversation-checkpoint>")
        );
        for (retained, original) in history.turns()[1..].iter().zip(&before.turns()[cut..]) {
            assert_eq!(retained.parts, original.parts);
        }
        assert!(matches!(
            host.events.lock().expect("events").last(),
            Some(Event::ContextCompacted { .. })
        ));
        assert!(
            request_estimate(&host, &plan, None)
                .expect("estimate")
                .used_percent()
                < 50
        );
        host.capture_history(&history);
        assert_eq!(
            *host.transcript.lock().expect("transcript"),
            history_entries(before.turns()),
            "compaction must preserve the visible transcript without inserting the handoff"
        );
        history.validate().expect("compacted history is valid");
        rune_net::transport::stream_completion(
            &fetch,
            &lock_value(&host.endpoint),
            host.dialect.as_ref(),
            &plan,
            rune_net::transport::RequestTimeouts::from_settings(&host.limits, None),
            &|| false,
        )
        .expect("next model request");
        assert_eq!(fetch.requests.lock().expect("requests").len(), 2);
    }

    #[test]
    fn an_oversized_removable_prefix_compacts_with_a_small_retained_tail() {
        let (host, _, mut plan) = compaction_fixture();
        let mut history = History::new();
        history.push_user("earlier task");
        history.push_assistant(vec![rune_net::message::ContentPart::Text {
            text: "old answer ".repeat(10_000),
        }]);
        for index in 0..4 {
            history.push_user(format!("recent question {index}"));
            history.push_assistant(vec![rune_net::message::ContentPart::Text {
                text: "recent answer".to_owned(),
            }]);
        }
        history.push_user("continue the fixture");
        plan.messages = history.to_messages();
        plan.instructions = "preserve the current task".to_owned();
        plan.tools = inventory::advertisement(&host.registry);
        plan.max_output_tokens = Some(128);
        host.meter
            .limit
            .store(10_000, std::sync::atomic::Ordering::Relaxed);
        let estimate = request_estimate(&host, &plan, None).expect("estimate");
        assert!(estimate.input_tokens > estimate.capacity);
        let cut = rune_agent::compaction::plan(&history, &host.limits).expect("cut");
        let retained = history.to_messages()[cut.removed_turns..].to_vec();
        let fetch = SummaryFixture::new(CHECKPOINT_REPLY);

        host.prepare_request(&mut history, &mut plan, &fetch)
            .expect("the removable prefix can be compacted");

        assert_eq!(fetch.requests.lock().expect("requests").len(), 1);
        assert_eq!(&history.to_messages()[1..], retained);
        assert_eq!(plan.messages, history.to_messages());
        assert!(
            request_estimate(&host, &plan, None)
                .expect("estimate")
                .input_tokens
                <= estimate.capacity
        );
        assert!(matches!(
            host.events.lock().expect("events").last(),
            Some(Event::ContextCompacted { .. })
        ));
        history.validate().expect("valid retained tail");
    }

    #[test]
    fn oversized_retained_requests_are_refused_before_summarizing() {
        for overhead in ["tail", "instructions", "tools"] {
            let (host, mut history, mut plan) = compaction_fixture();
            plan.max_output_tokens = Some(128);
            let cut = rune_agent::compaction::plan(&history, &host.limits).expect("cut");
            let mut retained_plan = plan.clone();
            retained_plan.messages.drain(..cut.removed_turns);
            let tail_tokens = request_estimate(&host, &retained_plan, None)
                .expect("tail estimate")
                .input_tokens;
            match overhead {
                "instructions" => plan.instructions = "instructions ".repeat(1000),
                "tools" => plan.tools = inventory::advertisement(&host.registry),
                _ => {}
            }
            retained_plan.instructions.clone_from(&plan.instructions);
            retained_plan.tools.clone_from(&plan.tools);
            let retained_tokens = request_estimate(&host, &retained_plan, None)
                .expect("retained request estimate")
                .input_tokens;
            if overhead != "tail" {
                assert!(retained_tokens > tail_tokens);
            }
            host.meter.limit.store(
                retained_tokens - 1 + 128,
                std::sync::atomic::Ordering::Relaxed,
            );
            let before = history.to_messages();
            let fetch = SummaryFixture::new("unused");

            let error = host
                .prepare_request(&mut history, &mut plan, &fetch)
                .expect_err("retained request cannot fit");

            assert_eq!(error.code(), ErrorCode::TooLarge, "{overhead}");
            assert!(fetch.requests.lock().expect("requests").is_empty());
            assert_eq!(history.to_messages(), before);
            assert_eq!(plan.messages, before);
            assert!(host.events.lock().expect("events").is_empty());
        }
    }

    #[test]
    fn an_only_message_that_is_too_long_is_cut_rather_than_refused() {
        let (host, _, mut plan) = compaction_fixture();
        let mut history = History::new();
        history.push_user("large prompt ".repeat(1000));
        plan.messages = history.to_messages();
        host.meter
            .limit
            .store(1000, std::sync::atomic::Ordering::Relaxed);
        assert!(rune_agent::compaction::plan(&history, &host.limits).is_none());
        let fetch = SummaryFixture::new("unused");

        host.prepare_request(&mut history, &mut plan, &fetch)
            .expect("the message is cut");

        assert!(fetch.requests.lock().expect("requests").is_empty());
        assert_eq!(plan.messages, history.to_messages());
        assert!(history.turns()[0].text().contains("characters left out"));
        let estimate = request_estimate(&host, &plan, None).expect("estimate");
        assert!(estimate.input_tokens <= estimate.capacity);
    }

    #[test]
    fn below_the_trigger_no_summary_request_is_sent() {
        let (host, mut history, mut plan) = compaction_fixture();
        host.meter
            .limit
            .store(100_000, std::sync::atomic::Ordering::Relaxed);
        let fetch = SummaryFixture::new("unused");
        let before = history.to_messages();
        host.prepare_request(&mut history, &mut plan, &fetch)
            .expect("fits");
        assert!(fetch.requests.lock().expect("requests").is_empty());
        assert_eq!(history.to_messages(), before);
        assert!(host.events.lock().expect("events").is_empty());
    }

    #[test]
    fn failed_automatic_compaction_preserves_history_and_blocks_the_model_request() {
        for (reply, status) in [("", 200), ("too short", 200), ("provider error", 500)] {
            let (host, mut history, mut plan) = compaction_fixture();
            let mut fetch = SummaryFixture::new(reply);
            fetch.status = status;
            let before = history.to_messages();
            assert!(
                host.prepare_request(&mut history, &mut plan, &fetch)
                    .is_err()
            );
            assert_eq!(history.to_messages(), before);
            assert_eq!(plan.messages, before);
            assert!(host.events.lock().expect("events").is_empty());
        }
    }

    #[test]
    fn max_tokens_compaction_summary_preserves_history_with_an_incomplete_summary_error() {
        for automatic in [false, true] {
            let (host, mut history, mut request_plan) = compaction_fixture();
            let reply =
                "This summary was stopped halfway through its account of the work completed.";
            rune_agent::compaction::validate_summary(reply).expect("otherwise usable summary");
            let mut fetch = SummaryFixture::new(reply);
            fetch.finish_reason = "length";
            let before = history.clone();
            let error = if automatic {
                host.prepare_request(&mut history, &mut request_plan, &fetch)
                    .expect_err("automatic compaction must reject a truncated summary")
            } else {
                let plan = rune_agent::compaction::plan(&history, &host.limits).expect("plan");
                compact_session(&host, &mut history, &plan, &fetch, false)
                    .expect_err("the shared summarizer must reject a truncated summary")
            };
            assert_eq!(error.code(), ErrorCode::InvalidState);
            assert!(error.message().contains("incomplete summary"), "{error}");
            assert!(error.message().contains("token limit"), "{error}");
            assert!(error.message().contains("nothing was changed"), "{error}");
            assert_eq!(history.turns(), before.turns());
            assert_eq!(request_plan.messages, before.to_messages());
            // The cut reply is never kept; the nudge gets the same answer.
            assert_eq!(fetch.requests.lock().expect("requests").len(), 2);
            assert!(host.events.lock().expect("events").is_empty());
            assert_eq!(
                *host.transcript.lock().expect("transcript"),
                history_entries(before.turns()),
            );
        }
    }

    #[test]
    fn compaction_estimates_include_instructions_tools_and_dialect_output_reserve() {
        let mut host = test_host();
        host.dialect = Box::new(rune_net::anthropic::Anthropic);
        host.meter
            .limit
            .store(20_000, std::sync::atomic::Ordering::Relaxed);
        let mut plan = rune_net::provider::RequestPlan::new(host.model());
        plan.messages = rune_net::transport::one_shot_messages("hello");
        let small = request_estimate(&host, &plan, None).expect("estimate");
        plan.instructions = "instructions ".repeat(100);
        plan.tools = inventory::advertisement(&host.registry);
        let full = request_estimate(&host, &plan, None).expect("estimate");
        assert!(full.input_tokens > small.input_tokens);
        let asked = rune_net::anthropic::DEFAULT_MAX_TOKENS;
        assert_eq!(full.asked_output, asked);
        let kept = rune_agent::tokens::needed_output(20_000, asked);
        assert_eq!(full.capacity, 20_000 - kept);
        assert_eq!(
            full.output_tokens, 0,
            "output reserve is subtracted exactly once"
        );
    }

    #[test]
    fn compaction_during_a_turn_keeps_new_transcript_entries_and_partial_answers() {
        let (host, mut history, mut plan) = compaction_fixture();
        history.push_assistant(vec![rune_net::message::ContentPart::Text {
            text: "completed step".to_owned(),
        }]);
        history.push_user("steered correction");
        plan.messages = history.to_messages();
        let fetch = SummaryFixture::new(CHECKPOINT_REPLY);
        host.prepare_request(&mut history, &mut plan, &fetch)
            .expect("compacted");
        let start = host
            .transcript_history_len
            .load(std::sync::atomic::Ordering::Relaxed);
        retain_partial_answer(&mut history, start, "partial next step");
        host.capture_history(&history);
        let entries = host.transcript.lock().expect("transcript");
        for text in ["completed step", "steered correction", "partial next step"] {
            assert_eq!(entries.iter().filter(|entry| entry.text == text).count(), 1);
        }
    }
}

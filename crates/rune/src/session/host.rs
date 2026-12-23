//! What the agent loop asks of a session while a turn runs.

use camino::Utf8Path;
use rune_agent::history::History;
use rune_agent::steering::{Cancellation, SteeringQueue};
use rune_agent::turn::{self, Event, Host};
use rune_core::budget::BudgetSet;
use rune_core::config::Effort;
use rune_core::error::Result;
use rune_net::message::ToolSpec;
use rune_net::provider::Provider;
use rune_net::transport::Endpoint;
use rune_policy::decision::Outcome;
use rune_session::usage::HelperKind;
use rune_term::footer::{self, ProviderRetry};
use rune_term::theme::Slot;
use rune_term::transcript::{self, Entry};
use rune_tools::contract::{ExecutionContext, ToolOutput};
use rune_tools::registry::Registry;

use super::approval::approval_preview;
use super::calls::{HeldRow, Running};
use super::compaction::request_estimate;
use super::models::lock_model;
use super::permissions::lock_rules;
use super::plan_block::{accessible_plan, plan_rows};
use super::prefix::FrozenObjective;
use super::screen::RowKind;
use super::stream::{LazyRows, ReasoningMode};
use super::undo::{HOLD_WAIT, mutating_path, rename_snapshot};
use super::{SessionHost, lock_value};
use crate::context_watch;

impl Host for SessionHost {
    rune_agent::host_without!(answer_note);

    fn refused(&self, category: Option<&str>) {
        *lock_value(&self.refusal) = category.map(str::to_owned);
    }

    /// Someone is there to watch the retries and to stop them.
    fn retry_policy(&self, max_attempts: usize) -> rune_agent::retry::RetryPolicy {
        rune_agent::retry::RetryPolicy::interactive(max_attempts)
    }

    fn dialect(&self) -> &dyn Provider {
        self.dialect.as_ref()
    }

    fn endpoint(&self) -> std::borrow::Cow<'_, Endpoint> {
        std::borrow::Cow::Owned(lock_value(&self.endpoint).clone())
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

    fn model(&self) -> String {
        lock_model(&self.model).clone()
    }

    fn instructions(&self) -> String {
        let base = lock_value(&self.prefix.instructions).clone();
        let mut instructions = self.prefix.mapped.get(
            &base,
            self.context.workspace(),
            &crate::ask::map_limits(&self.limits, self.permission_settings.experiments),
        );
        // Fixed with the rest of the prefix: a goal set later reaches the
        // model as an update, and is written here at the next rebuild.
        let objective = {
            let mut frozen = lock_value(&self.prefix.objective);
            if *frozen == FrozenObjective::Unread {
                *frozen = FrozenObjective::Fixed(
                    self.recorder
                        .as_ref()
                        .and_then(|recorder| lock_value(recorder).objective().map(str::to_owned)),
                );
            }
            match &*frozen {
                FrozenObjective::Fixed(objective) => objective.clone(),
                FrozenObjective::Unread => None,
            }
        };
        if let Some(block) = lock_value(&self.prefix.agent).as_deref() {
            instructions.push_str("\n\n");
            instructions.push_str(block);
        }
        if let Some(objective) = objective {
            instructions.push_str("\n\nActive session objective:\n");
            instructions.push_str(&objective);
        }
        instructions
    }

    fn stable_instructions_len(&self) -> usize {
        self.prefix
            .stable_len
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    fn instruction_sizes(&self) -> rune_agent::tokens::InstructionSizes {
        let base = lock_value(&self.prefix.instructions).clone();
        let mapped = self.prefix.mapped.get(
            &base,
            self.context.workspace(),
            &crate::ask::map_limits(&self.limits, self.permission_settings.experiments),
        );
        // The map follows the base after a blank line.
        let map = mapped.len().saturating_sub(base.len().saturating_add(2));
        rune_agent::tokens::InstructionSizes {
            map,
            ..*lock_value(&self.prefix.sizes)
        }
    }

    fn step_appendix(
        &self,
        history: &History,
        results: &[turn::CallResult],
    ) -> Option<turn::Appendix> {
        self.watch_instruction_files();
        let lines = self.take_updates();
        let rules = self.permission_settings.context.then(|| {
            context_watch::scoped_rules(history, results, self.context.workspace(), &self.limits)
        });
        let mut appendix = rules.flatten().unwrap_or_default();
        if !lines.is_empty() {
            let update = turn::context_update(&lines);
            appendix.text = if appendix.text.is_empty() {
                update
            } else {
                format!("{update}\n{}", appendix.text)
            };
        }
        (!appendix.text.is_empty()).then_some(appendix)
    }

    fn goal_judge(&self) -> Option<String> {
        if !self.goal_judge.load(std::sync::atomic::Ordering::Relaxed) {
            return None;
        }
        self.recorder
            .as_ref()?
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .objective()
            .map(str::to_owned)
    }

    fn lowest_effort(&self) -> Effort {
        turn::lowest_accepted_effort(self)
    }

    fn objective_tokens_remaining(&self) -> Option<u64> {
        let recorder = self
            .recorder
            .as_ref()?
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        recorder
            .objective_budget()
            .map(|(budget, tokens)| budget.saturating_sub(tokens))
    }

    fn account_objective_tokens(&self, tokens: u64) -> Result<()> {
        if let Some(recorder) = &self.recorder {
            recorder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .account_objective_tokens(tokens)?;
        }
        Ok(())
    }

    fn tools(&self) -> Vec<ToolSpec> {
        let mut tools = self.tools.clone();
        if let Some(agent) = lock_value(&self.agent).as_ref() {
            crate::agent_profiles::filter_tools(&mut tools, agent.tools.as_deref());
        }
        tools
    }

    fn tool_activity(&self, name: &str) -> Option<rune_tools::Activity> {
        self.registry.activity(name)
    }

    fn tool_permission_target(&self, name: &str, arguments: &serde_json::Value) -> Option<String> {
        turn::permission_target_for(&self.registry, name, arguments)
    }

    #[cfg(not(target_family = "wasm"))]
    fn concurrent_tool_host(&self, name: &str) -> Option<&(dyn Host + Sync)> {
        // Children read, or change files in a copy of their own, so leading
        // `subagent` calls run together too.
        (name == "subagent" || self.registry.get(name)?.is_read_only()).then_some(self)
    }

    fn tool_attachments(&self, result: &turn::CallResult) -> Vec<rune_net::message::ContentPart> {
        self.tool_images.attach(result)
    }

    fn provider_head_timeout_ms(&self) -> Option<u64> {
        crate::provider_setup::provider_head_timeout_ms(&self.permission_settings)
    }

    fn temperature(&self) -> Option<f64> {
        self.permission_settings.temperature
    }

    fn meters_steps(&self) -> bool {
        self.permission_settings.experiments.meter
    }

    fn guards_tests(&self) -> bool {
        self.permission_settings.experiments.test_guard
    }

    fn other_providers(&self) -> Vec<String> {
        let others = self
            .usage_paths
            .as_ref()
            .map(|paths| crate::connections::elsewhere(&self.permission_settings, paths));
        others
            .into_iter()
            .flatten()
            .map(|other| other.provider)
            .collect()
    }

    fn step_cost(
        &self,
        provider: Option<&str>,
        model: &str,
        usage: &rune_net::stream::Usage,
    ) -> Option<u64> {
        let provider = provider.unwrap_or_else(|| self.provider_name());
        self.prices.cost_now(provider, model, usage)
    }

    fn conversation(&self) -> Option<String> {
        Some(rune_net::providers::conversation_named(
            &self.session_id_name(),
        ))
    }

    fn record_judge_usage(&self, usage: &rune_net::stream::Usage) {
        self.costs.main_usage.add(*usage);
        self.log_usage(usage);
    }

    fn cache_key(&self) -> Option<String> {
        Some(
            lock_value(&self.prefix.cache_key)
                .get_or_insert_with(|| {
                    rune_net::provider::prefix_cache_key(&self.instructions(), &self.tools())
                })
                .clone(),
        )
    }

    fn accepts_images(&self) -> bool {
        if !self.dialect().capabilities().images {
            return false;
        }
        if self.vision.load(std::sync::atomic::Ordering::Relaxed) {
            return true;
        }
        let Some(paths) = &self.usage_paths else {
            return false;
        };
        let mut settings = self.permission_settings.clone();
        settings.model = self.model_name();
        crate::provider_setup::cached_vision(&settings, paths).unwrap_or(false)
    }

    fn effort(&self) -> Effort {
        let (requested, effective) = self.effective_effort();
        if requested != Effort::Auto && effective != requested {
            let model = self.model_name();
            let fresh = self
                .effort_noticed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert((model.clone(), requested.as_str()));
            if fresh {
                self.draw_notice(&format!(
                    "effort {requested} is not accepted by {model}; using {effective}"
                ));
            }
        }
        effective
    }

    fn max_output_tokens(&self) -> Option<u64> {
        Some(self.output_limit.load(std::sync::atomic::Ordering::Relaxed))
            .filter(|limit| *limit > 0)
    }

    fn context_window(&self) -> Option<u64> {
        Some(self.meter.limit.load(std::sync::atomic::Ordering::Relaxed))
    }

    fn fast_mode(&self) -> bool {
        self.fast_mode
    }

    fn compaction_model(&self) -> Option<String> {
        self.permission_settings.compaction_model.clone()
    }

    fn compaction_window(&self) -> Option<u64> {
        let model = self.compaction_model()?;
        let paths = self.usage_paths.as_ref()?;
        crate::model_limits::resolve(&self.permission_settings, paths, &model, None).context_window
    }

    fn prepare_request(
        &self,
        history: &mut History,
        plan: &mut rune_net::provider::RequestPlan,
        client: &dyn rune_net::fetch::Fetch,
    ) -> Result<()> {
        self.warming.state.stop();
        // The terminal shows reasoning as it streams.
        plan.show_reasoning = true;
        self.tool_images.hydrate(plan);
        self.check_spend()?;
        let estimate = request_estimate(self, plan, history.anchor())?;
        if self.meter.used.load(std::sync::atomic::Ordering::Relaxed) == 0
            || self
                .meter
                .source
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some()
        {
            self.record_context_estimate(estimate.input_tokens);
        }
        let served = self.usage_paths.as_ref().and_then(|paths| {
            crate::served_window::before_request(
                self,
                &self.permission_settings,
                paths,
                client,
                plan,
            )
        });
        if let Some(served) = &served {
            self.adopt_context_window(Some(served.tokens), false);
        }
        let window = served.as_ref().map_or_else(
            || {
                rune_agent::compaction::Window(
                    self.meter.limit.load(std::sync::atomic::Ordering::Relaxed),
                )
            },
            rune_agent::compaction::ServedWindow::to_fit,
        );
        if let Some(earlier) = lock_value(&self.earlier).take() {
            rune_agent::earlier::make_room(history, plan, self, client, window, &earlier)?;
        }
        if let Some(done) = rune_agent::compaction::auto_compact(
            history, plan, self, client, window,
        )
        .map_err(|err| match &served {
            Some(served) => served.explain(err),
            None => err,
        })? {
            self.record_context_estimate(done.after_tokens);
        }
        self.remember_plan(plan);
        self.asides.remember(plan);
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
        if let Some(paths) = &self.usage_paths {
            crate::model_limits::record_observed(
                paths,
                &rune_core::config::provider_key(&self.permission_settings.provider),
                model,
                tokens,
            );
        }
    }

    fn before_compaction(&self, history: &History) {
        self.capture_history(history);
    }

    fn context_replaced(
        &self,
        report: &rune_agent::compaction::CompactionReport,
        by: Option<&rune_agent::earlier::Earlier>,
    ) {
        // The history prefix changed, so the cache is already lost; this is
        // where a fresh map and fresh instructions cost nothing extra.
        self.rebuild_prefix();
        self.forget_context();
        self.transcript_history_len
            .store(report.remaining_turns, std::sync::atomic::Ordering::Relaxed);
        self.charge_summary(&report.usage, by);
    }

    fn compaction_abandoned(
        &self,
        usage: &rune_net::stream::Usage,
        by: Option<&rune_agent::earlier::Earlier>,
    ) {
        self.charge_summary(usage, by);
    }

    fn host_refused(
        &self,
        host: &str,
        _arguments: &serde_json::Value,
    ) -> rune_tools::hosts::HostAnswer {
        self.ask_about_host(host)
    }

    fn late_work(&self) -> Option<&dyn turn::LateWork> {
        Some(self)
    }

    fn record_child_usage(&self, model: &str, usage: &rune_net::stream::Usage) {
        self.charge(HelperKind::Main, model, usage, 1);
        if let Some(recorder) = &self.recorder {
            let mut recorder = recorder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Err(error) = recorder.child_usage(usage) {
                recorder.journal_failed(error);
            }
        }
    }

    fn request_cut(&self, usage: &rune_net::stream::Usage) {
        self.costs.main_usage.add(*usage);
        self.log_usage(usage);
    }

    /// What a child may still spend counts the turn that started it, which is
    /// priced only once it ends.
    fn check_spending(&self) -> Result<()> {
        let running = self.step_cost(None, &self.model(), &self.costs.main_usage.pending());
        self.check_spend_with(running.unwrap_or_default())
    }

    fn observe_response(&self, outcome: &rune_net::transport::StreamOutcome) {
        self.costs.main_usage.add(outcome.usage);
        if let Some(recorder) = &self.recorder {
            let mut recorder = recorder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Err(error) = recorder.response(outcome) {
                recorder.journal_failed(error);
            }
        }
    }

    fn step_results(&self, results: &[turn::CallResult]) {
        if let Some(recorder) = &self.recorder {
            let mut recorder = recorder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Err(error) = recorder.step_results(results) {
                recorder.journal_failed(error);
            }
        }
    }

    fn journal(&self, entry: &turn::JournalEntry) {
        if let Some(recorder) = &self.recorder {
            let mut recorder = recorder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Err(error) = recorder.journal(entry) {
                recorder.journal_failed(error);
            }
        }
    }

    fn emit(&self, event: Event) {
        // Text is accumulated as it arrives and drawn straight away, which is
        // what makes an answer appear while it is being written rather than
        // after the whole response has been received.
        //
        // Each delta is sanitized on its own before it is kept. Model output can
        // carry sequences a terminal acts on, such as a clipboard write or a
        // screen clear, and the rows drawn from this text reach the terminal
        // as they are. A sequence split across two deltas loses its introducer
        // in the first, so what arrives in the second is plain text.
        if !self.keeps_hold(&event) {
            self.flush_held();
        }
        match &event {
            Event::ProviderRetry {
                next_attempt,
                max_attempts,
                delay,
                retry_at,
                kind,
                ..
            } => {
                let mut slot = self
                    .provider_retry
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                // The offline time counts from the first unreachable retry.
                let unreachable_since = (*kind == "unreachable").then(|| {
                    slot.and_then(|retry| retry.unreachable_since)
                        .unwrap_or_else(std::time::Instant::now)
                });
                *slot = Some(ProviderRetry {
                    attempt: *next_attempt,
                    max_attempts: *max_attempts,
                    delay: Some(*delay),
                    retry_at: Some(*retry_at),
                    kind,
                    unreachable_since,
                });
                drop(slot);
                self.request_frame();
            }
            Event::ProviderRetryFinished { .. }
            | Event::TurnStarted { .. }
            | Event::Finished { .. } => {
                if matches!(event, Event::TurnStarted { .. })
                    && let Ok(mut started) = self.turn_started.lock()
                {
                    if started.is_none() {
                        self.set_progress(3);
                        self.set_title_state("working");
                    }
                    started.get_or_insert_with(std::time::Instant::now);
                }
                if self.clear_provider_retry() {
                    self.request_frame();
                }
            }
            Event::TextDelta { delta } => {
                let delta = transcript::sanitize(delta);
                if !self.journal_text(Some(&delta)) {
                    return;
                }
                // The answer has begun, so collapsed reasoning becomes its one row.
                if let Some(summary) = self.settle_reasoning() {
                    self.commit(&[summary]);
                }
                let mut reasoning = String::new();
                let rows = match self.stream.text.lock() {
                    Ok(mut streaming) => {
                        streaming.answer.push_str(&delta);
                        let rows = self.sealed_answer_rows(&mut streaming);
                        // Reasoning shown in full is above the answer, so it
                        // reaches scrollback first.
                        if !rows.is_empty()
                            && *lock_value(&self.stream.reasoning_mode) == ReasoningMode::Full
                        {
                            reasoning = std::mem::take(&mut streaming.reasoning);
                            streaming.reasoning_rows = LazyRows::default();
                        }
                        rows
                    }
                    Err(_) => Vec::new(),
                };
                if rows.is_empty() {
                    self.request_frame();
                } else {
                    let mut lines = Vec::new();
                    if !reasoning.trim().is_empty() {
                        lines = self.entry_rows(&[Entry::reasoning(reasoning)]);
                    }
                    lines.extend(self.spaced(RowKind::Assistant, &rows));
                    self.commit_lines(&lines);
                }
            }
            Event::ReasoningDelta { delta } => {
                lock_value(&self.stream.reasoning_started)
                    .get_or_insert_with(std::time::Instant::now);
                if let Ok(mut streaming) = self.stream.text.lock() {
                    streaming.reasoning.push_str(&transcript::sanitize(delta));
                }
                self.request_frame();
            }
            Event::StepRestarted { .. } => {
                if !self.journal_text(None) {
                    return;
                }
                let committed = self
                    .stream
                    .text
                    .lock()
                    .is_ok_and(|streaming| streaming.committed > 0);
                self.clear_streaming();
                if let Some(retry) = self
                    .provider_retry
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_mut()
                {
                    retry.delay = None;
                }
                if committed {
                    // What reached scrollback stays there: it was shown and is
                    // true of the attempt that failed.
                    self.commit(&[Entry::notice(
                        "the response restarted; the text above is from the failed attempt",
                    )]);
                } else {
                    self.request_frame();
                }
            }
            Event::ToolStarted { call, activity } => {
                // What the model said before calling a tool is finished, so it
                // moves into scrollback ahead of the call it led to.
                let lines = self.narration_rows();
                lock_value(&self.calls.live_tail).clear();
                if let Ok(mut running) = self.calls.running.lock() {
                    running.push(Running {
                        id: call.id.clone(),
                        label: self.running_label(call, *activity),
                        started: std::time::Instant::now(),
                        tail: call.name == "shell",
                    });
                }
                if lines.is_empty() {
                    self.draw_stream();
                } else {
                    self.commit_lines(&lines);
                }
            }
            Event::ToolFinished {
                call,
                output,
                elapsed,
            } => {
                self.touch_tool_paths(call);
                if let Ok(mut running) = self.calls.running.lock() {
                    running.retain(|running| running.id != call.id);
                }
                // A plan change is reported by its own event.
                if call.name == "update_plan" && !output.is_error {
                    self.request_frame();
                } else if let Some(activity) = self.held_activity(call, output) {
                    lock_value(&self.calls.held).push(HeldRow {
                        activity,
                        row: self.finished_row(call, output, *elapsed),
                        elapsed: *elapsed,
                    });
                    // Drawn at once, as a committed row would be.
                    self.draw_stream();
                } else {
                    self.commit_finished(call, output, *elapsed);
                }
            }
            Event::ToolDenied { call, reason } => {
                let mut lines = self.narration_rows();
                lines.extend(
                    self.entry_rows(&[Entry::notice(format!("refused {}: {reason}", call.name))]),
                );
                self.commit_lines(&lines);
            }
            Event::PlanUpdated { update } => {
                *lock_value(&self.plan_block.update) = Some(update.clone());
                if self.accessible {
                    self.draw_notice(&accessible_plan(update));
                } else {
                    let sgr = |slot| self.theme().sgr(slot, self.depth);
                    let rows = plan_rows(
                        update,
                        usize::from(self.width()),
                        &sgr(Slot::Dim),
                        &sgr(Slot::Accent),
                        self.ascii,
                    );
                    self.commit_as(RowKind::Tool, &rows);
                }
            }
            Event::Notice { text } => self.draw_notice(text),
            Event::ContextPruned {
                results,
                tokens_freed,
            } => self.draw_notice(&format!(
                "replaced {results} old tool results with receipts, about {} tokens freed",
                footer::format_tokens(*tokens_freed)
            )),
            Event::ContextCompacted {
                removed_turns,
                remaining_turns,
                settled,
                ..
            } => self.draw_notice(&format!(
                "compacted {removed_turns} earlier turn(s); {remaining_turns} turn(s) remain{}",
                if *settled { " at a settled point" } else { "" }
            )),
            // A queued message is reported once the turn ends, from the events.
            // The drain takes every pending message, oldest first.
            // Each correction is written where it entered the conversation,
            // so a resumed session sees it before the steps that followed it.
            Event::SteeringApplied { count, .. } => {
                let mut pending = lock_value(&self.lanes.steered);
                let taken = (*count).min(pending.len());
                let applied: Vec<String> = pending.drain(..taken).collect();
                drop(pending);
                for text in &applied {
                    self.review.add_message(text);
                }
                if let Some(recorder) = &self.recorder {
                    let mut recorder = recorder
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    for text in &applied {
                        if let Err(error) = recorder.correction(text) {
                            recorder.journal_failed(error);
                        }
                    }
                }
            }
            // The result ends with a note saying what ran.
            Event::CallRepaired { .. } | Event::ToolRewritten { .. } => {}
            // Said in scrollback, so the reader knows why the turn went on.
            Event::VerificationRequested => {
                let mut lines = self.narration_rows();
                lines.extend(self.entry_rows(&[Entry::notice(
                    "files changed with no check since; asked for one before finishing",
                )]));
                self.commit_lines(&lines);
            }
        }
        if let Ok(mut events) = self.events.lock() {
            events.push(event);
        }
    }

    fn pre_tool_outcome(&self, call: &turn::PreparedCall) -> Result<turn::PreToolOutcome> {
        self.with_tool_hooks(|hooks| hooks.pre_tool(call))
    }

    fn turn_end(&self, text: &str, continues: u32) -> Option<(String, String)> {
        self.with_event_hooks(&self.cancellation, |hooks| hooks.turn_end(text, continues))
    }

    fn pre_compact(&self, automatic: bool) {
        self.with_event_hooks(&self.cancellation, |hooks| {
            hooks.observe(
                rune_core::config::HookEvent::PreCompact,
                &crate::hooks::payload("automatic", automatic),
            );
        });
    }

    fn post_tool_effect(&self, result: &turn::CallResult) -> Option<turn::PostToolEffect> {
        self.with_tool_hooks(|hooks| hooks.post_tool(result))
    }

    fn execute(&self, name: &str, arguments: &serde_json::Value) -> Result<ToolOutput> {
        // The session's network choice is read per call, so `/network` and an
        // answer to the network question reach the next command.
        let context = self
            .context()
            .with_accepts_images(name.starts_with("mcp_") && self.accepts_images());
        if let Some(client) = &self.mcp
            && client.tools().iter().any(|tool| tool.name == name)
        {
            return crate::mcp::call_tool(client, name, arguments, &self.cancellation, &context);
        }
        if name == "subagent"
            && let Some(subagent) = &self.subagent
        {
            return subagent.call(self, self, &self.registry, arguments, &context);
        }
        self.wait_for_checkpoint(name);
        if name == "shell" {
            self.note_command_without_repository();
            self.note_unsandboxed();
        }
        // Captured before the call so the bytes that were there can be put
        // back. A capture failure is not fatal: the call still runs, and `/undo`
        // reports that it had nothing to restore for this file.
        if let Some(path) = mutating_path(name, arguments) {
            self.remember(path);
        }
        if name == "apply_patch"
            && let Some(input) = arguments.get("input").and_then(serde_json::Value::as_str)
        {
            for path in rune_tools::apply_patch::paths(input) {
                self.remember(Utf8Path::new(&path));
            }
        }
        if name == "rename_file"
            && let (Some(source), Some(destination)) = (
                arguments.get("path").and_then(serde_json::Value::as_str),
                arguments
                    .get("new_path")
                    .and_then(serde_json::Value::as_str),
            )
        {
            // Keep the source preimage, but record only successful renames so
            // a refused directory or destination cannot pollute `/undo`.
            let source = rune_tools::resolve(&context, source)?.path;
            let destination = rune_tools::resolve(&context, destination)?.path;
            let before = match rename_snapshot(&source) {
                Ok(bytes) => Some(bytes),
                Err(error) => return Ok(ToolOutput::from_error(&error)),
            };
            let output = self.registry.call(name, arguments, &context)?;
            if !output.is_error {
                let mut undo = self
                    .undo
                    .before
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                undo.entry(source).or_insert(before);
                undo.entry(destination).or_insert(None);
            }
            return Ok(output);
        }
        let context = self
            .review
            .confine(name, arguments, &context)
            .unwrap_or(context);
        let output = rune_tools::hosts::run_asking(
            &context,
            arguments,
            |context| self.registry.call(name, arguments, context),
            |host| self.ask_about_host(host),
        )?;
        if name == "shell" && self.allow_network_after(&output) {
            // The first output is discarded: the rerun is the call's result.
            let context = self.context();
            let context = self
                .review
                .confine(name, arguments, &context)
                .unwrap_or(context);
            return self.registry.call(name, arguments, &context);
        }
        Ok(output)
    }

    fn execute_with_context(
        &self,
        name: &str,
        arguments: &serde_json::Value,
        context: &ExecutionContext,
    ) -> Result<ToolOutput> {
        if context.outside_sandbox {
            self.note_command_without_repository();
        }
        if context.outside_sandbox || matches!(name, "web_fetch" | "update_plan" | "read_file") {
            self.wait_for_checkpoint(name);
            return self.registry.call(name, arguments, context);
        }
        self.execute(name, arguments)
    }

    fn decide_private_network(&self, target: Option<&str>) -> (Outcome, String) {
        let (outcome, reason) = turn::private_network_by_rules(&lock_rules(&self.rules), target);
        if outcome != Outcome::Ask {
            return (outcome, reason);
        }
        let target = target.unwrap_or("web_fetch_private");
        self.request_approval("web_fetch_private", target, reason)
    }

    fn decide_outside_sandbox(
        &self,
        command: Option<&str>,
        arguments: &serde_json::Value,
    ) -> (Outcome, String) {
        let _one = self.subagent.as_ref().map(|bridge| bridge.one_decision());
        *lock_value(&self.approvals.cwd) = Some(
            arguments
                .get("cwd")
                .and_then(serde_json::Value::as_str)
                .map_or_else(|| self.shown_workspace(), str::to_owned),
        );
        let decision = self.request_approval_with(
            rune_tools::shell::OUTSIDE_SANDBOX,
            command.unwrap_or_default(),
            "it can then change and delete any file of yours; this covers this one command"
                .to_owned(),
            Some("run this command outside the sandbox?"),
        );
        lock_value(&self.approvals.cwd).take();
        decision
    }

    fn decide_quietly(&self, name: &str, target: Option<&str>) -> Outcome {
        if self.refused_by_plan(name) {
            return Outcome::Deny;
        }
        crate::mcp::decide_call(
            &lock_rules(&self.rules),
            self.mode(),
            name,
            target,
            self.context.workspace(),
        )
        .0
    }

    fn decide(&self, name: &str, target: Option<&str>) -> (Outcome, String) {
        self.settle(name, target, &serde_json::Value::Null)
    }

    fn decide_with_arguments(
        &self,
        name: &str,
        target: Option<&str>,
        arguments: &serde_json::Value,
    ) -> (Outcome, String) {
        let _one = self.subagent.as_ref().map(|bridge| bridge.one_decision());
        let workspace = rune_agent::acting::workspace(self.context.workspace());
        let preview = approval_preview(
            name,
            arguments,
            &workspace,
            usize::from(self.width()),
            self.ascii,
        );
        if let Ok(mut slot) = self.approvals.preview.lock() {
            *slot = preview;
        }
        *lock_value(&self.approvals.cwd) = (name == "shell").then(|| {
            arguments
                .get("cwd")
                .and_then(serde_json::Value::as_str)
                .map_or_else(|| self.shown_workspace(), str::to_owned)
        });
        let decision = self.settle(name, target, arguments);
        if let Ok(mut slot) = self.approvals.preview.lock() {
            slot.clear();
        }
        lock_value(&self.approvals.cwd).take();
        decision
    }

    fn context(&self) -> ExecutionContext {
        // Sharing the cancellation flag is what lets a cancel reach every tool
        // in the turn rather than only the one running when it arrived.
        self.turn_context()
            .with_network(self.network.load(std::sync::atomic::Ordering::Relaxed))
    }

    fn limits(&self) -> BudgetSet {
        self.limits.clone()
    }

    fn cancellation(&self) -> Cancellation {
        self.cancellation.clone()
    }

    fn steering(&self) -> &SteeringQueue {
        &self.steering
    }

    fn provider_order(&self) -> Vec<String> {
        self.provider_order.clone()
    }

    fn provider_strict(&self) -> bool {
        self.provider_strict
    }
}

impl crate::auto_review::Keeper for SessionHost {
    fn keep(&self, files: &[String], command: &str) -> std::result::Result<(), String> {
        let checkpoints = self
            .undo
            .checkpoints
            .as_ref()
            .ok_or("this session has no checkpoints")?;
        let held = checkpoints.hold(checkpoints.turn(), files, command, false, HOLD_WAIT)?;
        self.show_checkpoint_notices();
        if let crate::checkpoint::Held::Now(commit) = held {
            self.checkpoint_notice(crate::checkpoint::taken_notice(
                &commit,
                command,
                &self.session_id_name(),
            ));
        }
        Ok(())
    }
}

impl turn::LateWork for SessionHost {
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

impl crate::subagent::Home for SessionHost {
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
        let call = |context: &ExecutionContext| {
            let confined = self.review.confine(name, arguments, context);
            tools.call(name, arguments, confined.as_ref().unwrap_or(context))
        };
        let output = call(context)?;
        if name == "shell" && self.allow_network_after(&output) {
            return call(&context.fork().with_network(true));
        }
        Ok(output)
    }

    fn child_returned(&self, _host: &dyn Host, name: &str, output: &ToolOutput) {
        // What the model said before it waited comes first.
        let said = self.narration_rows();
        if !said.is_empty() {
            self.commit_lines(&said);
        }
        let call = turn::PreparedCall {
            id: name.to_owned(),
            name: "subagent".to_owned(),
            arguments: "{}".to_owned(),
        };
        self.commit_finished(&call, output, std::time::Duration::ZERO);
    }

    fn before_changes(&self, by: &str, existing: &[String], files: &[String]) {
        use crate::auto_review::Keeper as _;
        self.wait_for_checkpoint("subagent");
        if self.undo.checkpoints.is_some()
            && !existing.is_empty()
            && let Err(why) = self.keep(existing, &format!("the changes of {by}"))
        {
            self.checkpoint_notice(format!("undo may not take back all {by} changed: {why}"));
        }
        for file in files {
            self.remember(Utf8Path::new(file));
            self.touch(file);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use camino::Utf8PathBuf;
    use rune_agent::turn::StopReason;
    use rune_core::id::SessionId;
    use rune_core::paths::Paths;

    use super::*;
    use crate::session::test_support::test_host;
    use crate::session::turn_report::report_turn;
    use crate::session_log::{self, Recorder};

    #[test]
    fn objective_budget_stops_real_session_requests_after_resume() {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        let address = listener.local_addr().expect("address");
        let server = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().expect("accept");
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .expect("timeout");
                let mut reader = BufReader::new(&mut stream);
                let mut line = String::new();
                let mut length = 0;
                loop {
                    line.clear();
                    reader.read_line(&mut line).expect("header");
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().expect("length");
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).expect("request body");
                requests.push(serde_json::from_slice::<serde_json::Value>(&body).expect("JSON"));
                let response = concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"answer\"},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}\n\n",
                    "data: [DONE]\n\n"
                );
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).expect("response");
            }
            requests
        });
        let root = tempfile::tempdir().expect("root");
        let base = Utf8PathBuf::from_path_buf(root.path().to_owned()).expect("utf8");
        let paths = Paths {
            config_root: base.join("config"),
            state_root: base.join("state"),
            data_root: base.join("data"),
        };
        let id = SessionId::generate();
        let mut recorder = Recorder::create(&paths, &id).expect("create");
        recorder
            .set_budgeted_objective("fixture objective", 30)
            .expect("goal");
        let mut host = test_host();
        *lock_value(&host.endpoint) = Endpoint::new(format!("http://{address}/v1"), "test-key");
        host.recorder = Some(Arc::new(Mutex::new(recorder)));
        let mut history = History::new();
        for index in 1..=2 {
            let recorder = host.recorder.as_ref().expect("recorder");
            {
                let mut recorder = recorder.lock().expect("lock");
                recorder.user_message("work").expect("user");
                recorder.begin_turn().expect("begin");
            }
            history.push_user("work");
            let outcome = turn::run_turn(&mut history, &host).expect("turn");
            assert_eq!(
                outcome.stop_reason,
                if index == 1 {
                    StopReason::Completed
                } else {
                    StopReason::ObjectiveBudget
                }
            );
            recorder.lock().expect("lock").turn(&outcome).expect("save");
            host.recorder = None;
            let (recorder, resumed) = session_log::load(&paths, &id).expect("resume");
            assert_eq!(recorder.objective_budget(), Some((30, index * 15)));
            host.recorder = Some(Arc::new(Mutex::new(recorder)));
            history = resumed;
        }
        history.push_user("continue");
        let stopped = turn::run_turn(&mut history, &host).expect("stop before fetch");
        assert_eq!(stopped.stop_reason, StopReason::ObjectiveBudget);
        assert_eq!(stopped.steps, 0);
        assert!(
            report_turn(&stopped, &host, "")
                .expect("notice")
                .join("\n")
                .contains("exhausted the objective token budget")
        );
        let requests = server.join().expect("server");
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0]["max_tokens"], 30);
        assert_eq!(requests[1]["max_tokens"], 15);
        assert!(
            requests
                .iter()
                .all(|body| body.to_string().contains("fixture objective"))
        );
    }
}

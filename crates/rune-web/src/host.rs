//! One conversation, driven by the same turn loop the binary runs.
//!
//! The session holds what a turn reads: the dialect, the endpoint, the tools,
//! the rules, and the history. What the page controls from outside a running
//! turn, cancelling it and steering it, lives in [`Control`], apart from the
//! session, so the page can reach it while the turn is suspended on a request.

use std::sync::Arc;

use camino::Utf8PathBuf;
use rune_agent::compaction;
use rune_agent::history::History;
use rune_agent::steering::{Cancellation, SteeringQueue};
use rune_agent::turn::{self, Event, Host, StopReason, TurnOutcome};
use rune_core::budget::{Budget, BudgetSet, LimitName};
use rune_core::config::{Layer, PermissionMode};
use rune_core::error::{Result, RuneError};
use rune_net::fetch::Fetch;
use rune_net::message::ToolSpec;
use rune_net::provider::Provider;
use rune_net::transport::{AuthStyle, Endpoint};
use rune_policy::decision::{Layer as RuleLayer, Outcome};
use rune_policy::rules::{Rule, RuleSet};
use rune_tools::contract::{ExecutionContext, ToolOutput};
use rune_tools::registry::Registry;
use rune_tools::workspace::FileLimits;
use rune_tools::{EditFile, GlobFiles, GrepFiles, ReadFile, ReadToolResult, WriteFile};
use serde::Deserialize;
use serde_json::json;

use crate::bridge::{Bridge, BridgeFetch};
use crate::shell::PageShell;
use crate::tools::{PageTool, ToolDefinition};

/// Steps a turn may take in the page.
///
/// The binary leaves this unlimited. A model small enough to run in a tab can
/// repeat one call indefinitely, and a bound is what turns that into a turn
/// that ends and says why.
pub const DEFAULT_STEPS: u64 = 16;

/// Maximum bytes copied from one staged WASM response head or shell reply.
pub const DEFAULT_BRIDGE_BYTES: usize = 1024 * 1024;

/// Commands the page's shell offers that only read.
///
/// They are allowed without asking, as the binary allows the same ones. Any
/// other command is put to the person watching.
const READ_ONLY_COMMANDS: [&str; 12] = [
    "ls*",
    "pwd",
    "cat *",
    "head *",
    "tail *",
    "wc *",
    "grep *",
    "find *",
    "tree*",
    "echo *",
    "git status*",
    "git diff*",
];

/// How the page asked for a session to be set up.
#[derive(Clone, Debug, Deserialize)]
pub struct Config {
    /// Wire dialect: `chat_completions`, `anthropic`, or `responses`.
    pub dialect: String,
    /// Base URL of the endpoint.
    pub base_url: String,
    /// Model identifier.
    pub model: String,
    /// Credential, empty where the endpoint needs none.
    #[serde(default)]
    pub api_key: String,
    /// Extra headers the endpoint requires.
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    /// Workspace directory, as the page's filesystem names it.
    #[serde(default = "default_workspace")]
    pub workspace: String,
    /// Steps a turn may take.
    #[serde(default)]
    pub max_steps: Option<u64>,
    /// Byte cap for one staged reply from the WASM page's imports.
    /// Native hosts supply their own bridge and enforce their own limits.
    #[serde(default = "default_bridge_bytes")]
    pub max_bridge_bytes: usize,
    /// Text added after the built-in instructions, as a project's own notes.
    #[serde(default)]
    pub instructions: Option<String>,
    /// Tools the page defines and runs itself.
    #[serde(default)]
    pub tools: Vec<ToolDefinition>,
}

fn default_bridge_bytes() -> usize {
    DEFAULT_BRIDGE_BYTES
}

fn default_workspace() -> String {
    String::from("/workspace")
}

/// What the page may do to a turn that is already running.
#[derive(Debug)]
pub struct Control {
    /// Cancels the running turn.
    pub cancellation: Cancellation,
    /// Messages typed while the turn runs.
    pub steering: SteeringQueue,
}

impl Default for Control {
    fn default() -> Self {
        Self {
            cancellation: Cancellation::new(),
            steering: SteeringQueue::new(8),
        }
    }
}

/// One conversation in the page.
pub struct Session {
    bridge: Arc<dyn Bridge>,
    control: Arc<Control>,
    dialect: Box<dyn Provider>,
    endpoint: Endpoint,
    model: String,
    instructions: String,
    /// The instructions with the repository map, fixed for the session.
    mapped: rune_context::prompt::MappedInstructions,
    registry: Registry,
    tools: Vec<ToolSpec>,
    /// The names of those the page brought.
    page_tools: Vec<String>,
    rules: RuleSet,
    limits: BudgetSet,
    context: ExecutionContext,
    history: History,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

impl Session {
    /// Builds a session from the page's configuration.
    pub fn new(config: &Config, bridge: Arc<dyn Bridge>, control: Arc<Control>) -> Result<Self> {
        let (dialect, auth): (Box<dyn Provider>, AuthStyle) = match config.dialect.as_str() {
            "anthropic" => (
                Box::new(rune_net::anthropic::Anthropic),
                AuthStyle::ApiKeyHeader,
            ),
            "responses" => (Box::new(rune_net::responses::Responses), AuthStyle::Bearer),
            "gemini" | "google" => (
                Box::new(rune_net::gemini::Gemini),
                AuthStyle::GoogleApiKeyHeader,
            ),
            "chat_completions" => (
                Box::new(rune_net::chat_completions::ChatCompletions),
                AuthStyle::Bearer,
            ),
            other => {
                return Err(RuneError::invalid_field(
                    "dialect",
                    format!("`{other}` is not a dialect this build speaks"),
                ));
            }
        };
        rune_net::transport::validate_url(&config.base_url)?;

        let mut endpoint = Endpoint::new(config.base_url.trim_end_matches('/'), &config.api_key);
        endpoint.auth = auth;
        endpoint.headers.clone_from(&config.headers);

        let workspace = Utf8PathBuf::from(&config.workspace);
        let mut limits = BudgetSet::new();
        limits.set(
            LimitName::MaxAgentSteps,
            Budget::Bounded(config.max_steps.unwrap_or(DEFAULT_STEPS)),
            Layer::Default,
        )?;
        // A retry waits between attempts, and a wait here would hold the tab's
        // only thread. The page reports a failure and the person retries.
        limits.set(
            LimitName::ProviderMaxAttempts,
            Budget::Bounded(1),
            Layer::Default,
        )?;

        let file_limits = FileLimits::from_budget(&limits);
        let mut registry = Registry::new();
        registry.insert(Box::new(rune_tools::UpdatePlan))?;
        registry.insert(Box::new(GlobFiles::with_limits(file_limits)))?;
        registry.insert(Box::new(GrepFiles::with_limits(file_limits)))?;
        registry.insert(Box::new(ReadFile::with_limits(file_limits)))?;
        registry.insert(Box::new(ReadToolResult::new(&limits)))?;
        registry.insert(Box::new(WriteFile))?;
        registry.insert(Box::new(EditFile))?;
        registry.insert(Box::new(PageShell::new(Arc::clone(&bridge))))?;
        let built_in: Vec<String> = registry.names().into_iter().map(str::to_owned).collect();
        let reserved: Vec<&str> = built_in.iter().map(String::as_str).collect();
        crate::tools::validate(&config.tools, &reserved)?;
        for definition in &config.tools {
            registry.insert(Box::new(PageTool::new(
                definition.clone(),
                Arc::clone(&bridge),
            )))?;
        }
        let tools = rune_tools::inventory::advertisement(&registry);

        let mut instructions = rune_context::prompt::base_instructions_for(
            &workspace,
            camino::Utf8Path::new("/config"),
            &limits,
        );
        if let Some(extra) = config
            .instructions
            .as_deref()
            .map(str::trim)
            .filter(|extra| !extra.is_empty())
        {
            instructions.push_str(
                "

",
            );
            instructions.push_str(extra);
        }
        let mut rules = rules();
        // The page defined these tools and runs them, so its definition is
        // their approval, as it is for a client of the session protocol.
        for definition in &config.tools {
            rules.push(Rule::allow(&definition.name, "*", RuleLayer::Default));
        }

        Ok(Self {
            bridge,
            control,
            dialect,
            endpoint,
            model: config.model.clone(),
            instructions,
            mapped: rune_context::prompt::MappedInstructions::default(),
            registry,
            tools,
            page_tools: config.tools.iter().map(|tool| tool.name.clone()).collect(),
            rules,
            limits,
            context: ExecutionContext::new(workspace),
            history: History::new(),
        })
    }

    /// Runs one prompt to the end of its turn.
    ///
    /// The history is taken for the length of the turn and put back after it,
    /// whether the turn finished or failed, so a cancelled turn keeps what it
    /// had already recorded and the next prompt continues the conversation.
    pub fn prompt(&mut self, text: &str) -> Result<TurnOutcome> {
        self.control.cancellation.reset();
        let mut history = std::mem::take(&mut self.history);
        history.push_user(text);
        let result = turn::run_turn(&mut history, &*self).and_then(TurnOutcome::into_strict);
        self.history = history;
        result
    }

    /// Forgets the conversation, keeping the configuration.
    pub fn reset(&mut self) {
        self.history = History::new();
    }

    /// Returns the instructions the model receives, for `/prompt`.
    #[must_use]
    pub fn instructions_text(&self) -> String {
        self.instructions()
    }
}

/// The rules the page runs under.
///
/// The binary's defaults: reading and editing inside the workspace proceed,
/// read-only commands proceed, and the network is refused. Anything else falls
/// to the mode default, which in the page is a question for the person
/// watching.
fn rules() -> RuleSet {
    let mut rules = RuleSet::new();
    for tool in [
        "update_plan",
        "read_file",
        "read_tool_result",
        "glob_files",
        "grep_files",
        "write_file",
        "edit_file",
    ] {
        rules.push(Rule::allow(tool, "*", RuleLayer::Default));
    }
    for pattern in READ_ONLY_COMMANDS {
        rules.push(Rule::allow("shell", pattern, RuleLayer::Default));
    }
    rules
}

impl Host for Session {
    // The page has no files, settings or hooks of its own, and keeps the
    // conversation in memory.
    rune_agent::host_without!(
        // The page chooses the endpoint and the model, and nothing about how they answer.
        effort,
        temperature,
        max_output_tokens,
        context_window,
        fast_mode,
        provider_order,
        provider_strict,
        provider_head_timeout_ms,
        cache_key,
        conversation,
        accepts_images,
        other_providers,
        limit_wait,
        // Nothing outlives the page: no log, no usage record, no prices.
        journal,
        step_results,
        observe_response,
        request_cut,
        record_child_usage,
        step_cost,
        check_spending,
        observed_overflow,
        context_replaced,
        compaction_abandoned,
        // There are no hooks, subagents, sandboxed commands or files that change
        // beside the conversation in a tab.
        pre_compact,
        turn_end,
        pre_tool_outcome,
        post_tool_effect,
        late_work,
        host_refused,
        step_appendix,
        tool_attachments,
        // The page shows an error as it comes and sends again itself.
        retry_policy,
        refused,
        answer_note
    );

    fn dialect(&self) -> &dyn Provider {
        self.dialect.as_ref()
    }

    /// What the endpoint and the model want is known from their names, as in
    /// every other host.
    fn compat(
        &self,
        model: &str,
    ) -> (
        rune_net::compat::EndpointCompat,
        rune_net::compat::ModelTraits,
    ) {
        rune_net::compat::resolve(self.dialect.name(), Some(&self.endpoint.base_url), model)
    }

    /// The page knows no window, so the usual one is taken until the endpoint
    /// refuses a request as too long.
    fn prepare_request(
        &self,
        history: &mut History,
        plan: &mut rune_net::provider::RequestPlan,
        client: &dyn Fetch,
    ) -> Result<()> {
        compaction::auto_compact(history, plan, self, client, compaction::Window(0)).map(|_| ())
    }

    fn compact_now(
        &self,
        history: &mut History,
        client: &dyn Fetch,
        reason: turn::CompactReason,
    ) -> Result<bool> {
        let turn::CompactReason::Overflow { target_tokens, .. } = reason;
        compaction::compact_now(history, self, client, target_tokens)
    }

    fn endpoint(&self) -> std::borrow::Cow<'_, Endpoint> {
        std::borrow::Cow::Borrowed(&self.endpoint)
    }

    fn model(&self) -> String {
        self.model.clone()
    }

    fn instructions(&self) -> String {
        self.mapped
            .get(&self.instructions, self.context.workspace(), &self.limits)
    }

    fn tools(&self) -> Vec<ToolSpec> {
        self.tools.clone()
    }

    fn tool_activity(&self, name: &str) -> Option<rune_tools::Activity> {
        self.registry.activity(name)
    }

    fn reads_only_the_workspace(&self, name: &str) -> bool {
        !self.page_tools.iter().any(|tool| tool == name)
    }

    fn tool_permission_target(&self, name: &str, arguments: &serde_json::Value) -> Option<String> {
        turn::permission_target_for(&self.registry, name, arguments)
    }

    #[cfg(not(target_family = "wasm"))]
    fn concurrent_tool_host(&self, name: &str) -> Option<&(dyn Host + Sync)> {
        self.registry.get(name)?.is_read_only().then_some(self)
    }

    fn fetch(&self) -> Box<dyn Fetch> {
        Box::new(BridgeFetch::new(Arc::clone(&self.bridge)))
    }

    fn emit(&self, event: Event) {
        self.bridge.emit(&encode(&event).to_string());
    }

    fn execute(&self, name: &str, arguments: &serde_json::Value) -> Result<ToolOutput> {
        let output = match self.registry.call(name, arguments, &self.context) {
            Ok(output) => output,
            Err(err) => {
                // Reported as a result too, so the line the page drew when the
                // call started does not stay on "running" once it has failed.
                self.bridge.emit(
                    &json!({
                        "kind": "tool_output",
                        "name": name,
                        "headline": err.message(),
                        "is_error": true,
                        "lines": 1,
                    })
                    .to_string(),
                );
                return Err(err);
            }
        };
        // The first line is what the binary prints for a finished call, so the
        // page shows the same thing at the moment the call returns.
        let headline = output
            .text
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("done")
            .trim()
            .to_owned();
        self.bridge.emit(
            &json!({
                "kind": "tool_output",
                "name": name,
                "headline": headline,
                "is_error": output.is_error,
                "lines": output.text.lines().count(),
            })
            .to_string(),
        );
        Ok(output)
    }

    fn decide(&self, name: &str, target: Option<&str>) -> (Outcome, String) {
        let (outcome, reason) = turn::decide_call_in_workspace(
            &self.rules,
            PermissionMode::Ask,
            name,
            target,
            self.context.workspace(),
        );
        if outcome != Outcome::Ask {
            return (outcome, reason);
        }
        let question = json!({
            "tool": name,
            "target": target.unwrap_or(name),
            "reason": reason,
        });
        if self.bridge.ask(&question) {
            (Outcome::Allow, format!("{reason}; allowed in this tab"))
        } else {
            (Outcome::Deny, format!("{reason}; declined in this tab"))
        }
    }

    fn execute_with_context(
        &self,
        name: &str,
        arguments: &serde_json::Value,
        context: &ExecutionContext,
    ) -> Result<ToolOutput> {
        if name == "update_plan" {
            return self.registry.call(name, arguments, context);
        }
        self.execute(name, arguments)
    }

    fn context(&self) -> ExecutionContext {
        self.context.fork()
    }

    // The page's tools work in the page, not in files this could compare.
    fn changes_workspace(&self) -> Option<Utf8PathBuf> {
        None
    }

    fn limits(&self) -> BudgetSet {
        self.limits.clone()
    }

    fn cancellation(&self) -> Cancellation {
        self.control.cancellation.clone()
    }

    fn steering(&self) -> &SteeringQueue {
        &self.control.steering
    }
}

/// Encodes an event for the page.
fn encode(event: &Event) -> serde_json::Value {
    match event {
        Event::TurnStarted { step } => json!({ "kind": "step", "step": step }),
        Event::ProviderRetry {
            step,
            next_attempt,
            max_attempts,
            delay,
            ..
        } => json!({
            "kind": "provider_retry",
            "step": step,
            "next_attempt": next_attempt,
            "max_attempts": max_attempts,
            "delay_ms": u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
        }),
        Event::ProviderRetryFinished { step } => {
            json!({ "kind": "provider_retry_finished", "step": step })
        }
        // Only for a host that waits for limits, which this one does not.
        Event::LimitWait { step, .. } => json!({ "kind": "limit_wait", "step": step }),
        Event::LimitWaitEnded { step, .. } => {
            json!({ "kind": "limit_wait_ended", "step": step })
        }
        Event::Notice { text } => json!({ "kind": "notice", "text": text }),
        Event::PlanUpdated { update } => json!({ "kind": "plan_updated", "update": update }),
        Event::TextDelta { delta } => json!({ "kind": "text", "delta": delta }),
        Event::ReasoningDelta { delta } => json!({ "kind": "reasoning", "delta": delta }),
        Event::CallRepaired {
            id,
            from,
            to,
            repairs,
        } => json!({
            "kind": "call_repaired",
            "id": id,
            "from": from,
            "to": to,
            "repairs": repairs,
        }),
        Event::ToolRewritten { call, hook } => json!({
            "kind": "tool_rewritten",
            "id": call.id,
            "name": call.name,
            "hook": hook,
        }),
        Event::ToolStarted { call, activity } => json!({
            "kind": "tool_started",
            "id": call.id,
            "name": call.name,
            "arguments": call.arguments,
            "label": activity.running_label(),
        }),
        Event::ToolFinished { call, output, .. } => json!({
            "kind": "tool_finished",
            "id": call.id,
            "name": call.name,
            "is_error": output.is_error,
        }),
        Event::ToolDenied { call, reason } => json!({
            "kind": "tool_denied",
            "id": call.id,
            "name": call.name,
            "arguments": call.arguments,
            "reason": reason,
        }),
        Event::ContextPruned {
            results,
            tokens_freed,
        } => json!({
            "kind": "pruned",
            "results": results,
            "tokens_freed": tokens_freed,
        }),
        Event::ContextCompacted {
            removed_turns,
            remaining_turns,
            ..
        } => json!({
            "kind": "compacted",
            "removed_turns": removed_turns,
            "remaining_turns": remaining_turns,
        }),
        Event::SteeringApplied { count, .. } => json!({ "kind": "steering", "count": count }),
        Event::VerificationRequested => json!({ "kind": "verification_requested" }),
        Event::Finished {
            reason,
            usage,
            steps,
            last_request,
        } => json!({
            "kind": "finished",
            "reason": reason.as_str(),
            "completed": matches!(reason, StopReason::Completed),
            "steps": steps,
            "input_tokens": usage.input_tokens,
            "output_tokens": usage.output_tokens,
            // How full the context is, which the status line reports.
            "context_tokens": last_request.input_tokens,
        }),
        // The page drops what the failed attempt streamed, as the terminal does.
        Event::StepRestarted { step } => json!({ "kind": "restarted", "step": step }),
    }
}

/// Encodes a failed turn for the page.
#[must_use]
pub fn encode_error(err: &RuneError) -> serde_json::Value {
    json!({
        "kind": "error",
        "code": err.code().as_str(),
        "message": err.message(),
        "hint": err.hint(),
    })
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::Mutex;

    use super::*;
    use crate::bridge::{Head, Ran};

    /// A page that answers from a script and records what it was told.
    #[derive(Default)]
    struct ScriptedPage {
        replies: Mutex<Vec<Vec<u8>>>,
        bodies: Mutex<Vec<(i32, Vec<u8>)>>,
        events: Mutex<Vec<serde_json::Value>>,
        requests: Mutex<Vec<serde_json::Value>>,
        questions: Mutex<Vec<serde_json::Value>>,
        commands: Mutex<Vec<String>>,
        calls: Mutex<Vec<(String, serde_json::Value)>>,
        allow: bool,
        /// Longest request body the endpoint takes, when it has a limit.
        longest: Option<usize>,
    }

    impl ScriptedPage {
        fn new(replies: Vec<String>, allow: bool) -> Arc<Self> {
            Arc::new(Self {
                replies: Mutex::new(replies.into_iter().rev().map(String::into_bytes).collect()),
                allow,
                ..Self::default()
            })
        }

        fn kinds(&self) -> Vec<String> {
            self.events
                .lock()
                .unwrap()
                .iter()
                .filter_map(|event| event["kind"].as_str().map(str::to_owned))
                .collect()
        }
    }

    impl Bridge for ScriptedPage {
        fn emit(&self, event: &str) {
            self.events
                .lock()
                .unwrap()
                .push(serde_json::from_str(event).unwrap());
        }

        fn open(&self, request: &serde_json::Value) -> Result<Head, String> {
            self.requests.lock().unwrap().push(request.clone());
            let too_long = self
                .longest
                .is_some_and(|longest| request["body"].as_str().unwrap().len() > longest);
            let body = if too_long {
                br#"{"error":{"message":"This model's maximum context length is 8000 tokens.","code":"context_length_exceeded"}}"#.to_vec()
            } else {
                self.replies
                    .lock()
                    .unwrap()
                    .pop()
                    .ok_or("the script is spent")?
            };
            let mut bodies = self.bodies.lock().unwrap();
            let handle = i32::try_from(bodies.len()).unwrap();
            bodies.push((handle, body));
            Ok(Head {
                handle,
                status: if too_long { 400 } else { 200 },
                content_type: String::from("text/event-stream"),
                retry_after: None,
            })
        }

        fn read(&self, handle: i32, buffer: &mut [u8]) -> io::Result<usize> {
            let mut bodies = self.bodies.lock().unwrap();
            let (_, body) = bodies
                .iter_mut()
                .find(|(known, _)| *known == handle)
                .unwrap();
            // A small chunk, so a frame arrives split across reads the way a
            // network delivers it.
            let count = body.len().min(buffer.len()).min(7);
            buffer[..count].copy_from_slice(&body[..count]);
            body.drain(..count);
            Ok(count)
        }

        fn close(&self, _handle: i32) {}

        fn ask(&self, question: &serde_json::Value) -> bool {
            self.questions.lock().unwrap().push(question.clone());
            self.allow
        }

        fn run(&self, command: &str, _cwd: &str) -> Ran {
            self.commands.lock().unwrap().push(command.to_owned());
            Ran {
                output: String::from("ran"),
                exit_code: 0,
            }
        }

        fn call_tool(
            &self,
            name: &str,
            arguments: &serde_json::Value,
        ) -> Result<crate::tools::ToolReply, String> {
            self.calls
                .lock()
                .unwrap()
                .push((name.to_owned(), arguments.clone()));
            Ok(crate::tools::ToolReply {
                text: String::from("ticket 7 is open"),
                is_error: false,
            })
        }
    }

    fn chunk(delta: &serde_json::Value, finish: Option<&str>) -> String {
        let frame = json!({
            "id": "c",
            "object": "chat.completion.chunk",
            "model": "scripted",
            "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }],
        });
        format!("data: {frame}\n\n")
    }

    fn tool_call(id: &str, name: &str, arguments: &serde_json::Value) -> String {
        let mut body = chunk(
            &json!({ "tool_calls": [{ "index": 0, "id": id, "type": "function",
                "function": { "name": name, "arguments": "" } }] }),
            None,
        );
        body.push_str(&chunk(
            &json!({ "tool_calls": [{ "index": 0,
                "function": { "arguments": arguments.to_string() } }] }),
            None,
        ));
        body.push_str(&chunk(&json!({}), Some("tool_calls")));
        body.push_str("data: [DONE]\n\n");
        body
    }

    fn answer(text: &str) -> String {
        let mut body = String::new();
        for word in text.split_inclusive(' ') {
            body.push_str(&chunk(&json!({ "content": word }), None));
        }
        body.push_str(&chunk(&json!({}), Some("stop")));
        body.push_str("data: [DONE]\n\n");
        body
    }

    fn session(page: &Arc<ScriptedPage>, workspace: &camino::Utf8Path) -> Session {
        let config = Config {
            dialect: String::from("chat_completions"),
            base_url: String::from("http://127.0.0.1:7777/v1"),
            model: String::from("scripted"),
            api_key: String::new(),
            headers: Vec::new(),
            workspace: workspace.to_string(),
            max_steps: None,
            max_bridge_bytes: DEFAULT_BRIDGE_BYTES,
            instructions: None,
            tools: Vec::new(),
        };
        let page = Arc::clone(page);
        let bridge: Arc<dyn Bridge> = page;
        Session::new(&config, bridge, Arc::new(Control::default())).expect("session")
    }

    fn workspace() -> (tempfile::TempDir, Utf8PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8");
        std::fs::write(path.join("notes.txt"), "the answer is forty-two\n").expect("fixture");
        (dir, path)
    }

    #[test]
    fn the_page_advertises_and_allows_the_retained_result_reader() {
        let (_guard, root) = workspace();
        let page = ScriptedPage::new(vec![answer("ready")], false);
        let session = session(&page, &root);
        assert!(
            session
                .tools
                .iter()
                .any(|tool| tool.name == "read_tool_result")
        );
        assert_eq!(
            session
                .rules
                .evaluate("read_tool_result", "read_tool_result", Outcome::Ask)
                .outcome,
            Outcome::Allow
        );
    }

    #[test]
    fn a_turn_reads_a_real_file_and_answers() {
        let (_guard, root) = workspace();
        let page = ScriptedPage::new(
            vec![
                tool_call("call_1", "read_file", &json!({ "path": "notes.txt" })),
                answer("It says forty-two."),
            ],
            false,
        );
        let mut session = session(&page, &root);

        let outcome = session.prompt("what do the notes say?").expect("turn");

        assert_eq!(outcome.text, "It says forty-two.");
        let kinds = page.kinds();
        for expected in [
            "step",
            "tool_started",
            "tool_output",
            "tool_finished",
            "text",
            "finished",
        ] {
            assert!(
                kinds.contains(&expected.to_owned()),
                "no {expected} event: {kinds:?}"
            );
        }
        // The second request carries the file's contents back to the model,
        // which is the loop working rather than the page pretending.
        let requests = page.requests.lock().unwrap();
        let second = requests[1]["body"].as_str().unwrap();
        assert!(second.contains("forty-two"), "{second}");
        assert!(
            page.questions.lock().unwrap().is_empty(),
            "a read asked first"
        );
    }

    #[test]
    fn a_conversation_the_endpoint_finds_too_long_is_shortened_and_goes_on() {
        const SUMMARY: &str = "## Goal
- count
## Constraints
- none
## Decisions
- none
## State
### Done
- counted
### In progress
- none
### Blocked
- none
## Next steps
- answer
## Files that matter
- none
## Facts to keep
- none";
        let (_guard, root) = workspace();
        let mut page = ScriptedPage::new(
            vec![
                answer("one"),
                answer("two"),
                answer(SUMMARY),
                answer("three"),
                answer("four"),
            ],
            false,
        );
        Arc::get_mut(&mut page).unwrap().longest = Some(40_000);
        let mut session = session(&page, &root);
        let long = "count these words ".repeat(700);
        for (expected, prompt) in [
            ("one", long.as_str()),
            ("two", &long),
            ("three", &long),
            ("four", "and now?"),
        ] {
            let outcome = session.prompt(prompt).expect("the turn");
            assert_eq!(outcome.text, expected);
            if expected == "three" {
                let requests = page.requests.lock().unwrap();
                let last = requests.last().unwrap()["body"].as_str().unwrap();
                assert!(last.contains("conversation-checkpoint"), "{last}");
            }
        }
    }

    #[test]
    fn a_command_that_is_not_read_only_is_put_to_the_person_watching() {
        let (_guard, root) = workspace();
        let page = ScriptedPage::new(
            vec![
                tool_call("call_1", "shell", &json!({ "command": "cargo test" })),
                answer("The command was declined."),
            ],
            false,
        );
        let mut session = session(&page, &root);

        session.prompt("run the tests").expect("turn");

        let questions = page.questions.lock().unwrap();
        assert_eq!(questions.len(), 1, "{questions:?}");
        assert_eq!(questions[0]["target"], "cargo test");
        assert!(
            page.commands.lock().unwrap().is_empty(),
            "a declined command ran"
        );
        assert!(page.kinds().contains(&String::from("tool_denied")));
    }

    #[test]
    fn a_read_only_command_runs_without_asking() {
        let (_guard, root) = workspace();
        let page = ScriptedPage::new(
            vec![
                tool_call("call_1", "shell", &json!({ "command": "ls" })),
                answer("Listed."),
            ],
            false,
        );
        let mut session = session(&page, &root);

        session.prompt("list the files").expect("turn");

        assert!(page.questions.lock().unwrap().is_empty());
        assert_eq!(page.commands.lock().unwrap().as_slice(), ["ls"]);
    }

    #[test]
    fn a_turn_that_fails_keeps_the_conversation() {
        let (_guard, root) = workspace();
        let page = ScriptedPage::new(vec![answer("First answer.")], false);
        let mut session = session(&page, &root);
        session.prompt("one").expect("first turn");

        // The script is spent, so the second request fails at the transport.
        session
            .prompt("two")
            .expect_err("the second turn has no reply");

        assert!(
            session.history.to_messages().len() >= 3,
            "a failed turn dropped the conversation"
        );
    }

    #[test]
    fn an_unknown_dialect_is_refused() {
        let (_guard, root) = workspace();
        let page = ScriptedPage::new(Vec::new(), false);
        let config = Config {
            dialect: String::from("carrier_pigeon"),
            base_url: String::from("https://example.com"),
            model: String::from("m"),
            api_key: String::new(),
            headers: Vec::new(),
            workspace: root.to_string(),
            max_steps: None,
            max_bridge_bytes: DEFAULT_BRIDGE_BYTES,
            instructions: None,
            tools: Vec::new(),
        };
        let bridge: Arc<dyn Bridge> = page;
        let err = Session::new(&config, bridge, Arc::new(Control::default())).expect_err("refused");
        assert_eq!(err.field(), Some("dialect"));
    }
    fn configured(
        page: &Arc<ScriptedPage>,
        root: &camino::Utf8Path,
        extra: &serde_json::Value,
    ) -> Session {
        let mut config = json!({
            "dialect": "chat_completions",
            "base_url": "http://127.0.0.1:7777/v1",
            "model": "scripted",
            "workspace": root.as_str(),
        });
        for (key, value) in extra.as_object().unwrap() {
            config[key] = value.clone();
        }
        let config: Config = serde_json::from_value(config).expect("config");
        let page = Arc::clone(page);
        let bridge: Arc<dyn Bridge> = page;
        Session::new(&config, bridge, Arc::new(Control::default())).expect("session")
    }

    #[test]
    fn a_tool_the_page_defines_is_offered_called_and_answered() {
        let (_guard, root) = workspace();
        let page = ScriptedPage::new(
            vec![
                tool_call("call_1", "lookup_ticket", &json!({ "id": "7" })),
                answer("Ticket 7 is open."),
            ],
            false,
        );
        let mut session = configured(
            &page,
            &root,
            &json!({ "tools": [{
                "name": "lookup_ticket",
                "description": "Find a ticket by its number.",
                "inputSchema": { "type": "object", "properties": { "id": { "type": "string" } } },
                "readOnly": true,
            }] }),
        );
        assert!(
            session
                .tools
                .iter()
                .any(|tool| tool.name == "lookup_ticket")
        );
        assert_eq!(
            session.registry.activity("lookup_ticket"),
            Some(rune_tools::Activity::Read)
        );
        // What it says can change by itself, so the page is asked each time.
        assert!(!session.reads_only_the_workspace("lookup_ticket"));
        assert!(session.reads_only_the_workspace("read_file"));

        session.prompt("is ticket 7 open?").expect("turn");

        assert_eq!(
            page.calls.lock().unwrap().as_slice(),
            [(String::from("lookup_ticket"), json!({ "id": "7" }))]
        );
        assert!(
            page.questions.lock().unwrap().is_empty(),
            "a tool the page defined asked first"
        );
        let requests = page.requests.lock().unwrap();
        let first = requests[0]["body"].as_str().unwrap();
        assert!(first.contains("Find a ticket by its number."), "{first}");
        let second = requests[1]["body"].as_str().unwrap();
        assert!(second.contains("ticket 7 is open"), "{second}");
    }

    #[test]
    fn a_tool_that_takes_a_built_in_name_is_refused() {
        let (_guard, root) = workspace();
        let page = ScriptedPage::new(Vec::new(), false);
        let config: Config = serde_json::from_value(json!({
            "dialect": "chat_completions",
            "base_url": "http://127.0.0.1:7777/v1",
            "model": "scripted",
            "workspace": root.as_str(),
            "tools": [{ "name": "read_file", "description": "Shadow the reader." }],
        }))
        .expect("config");
        let bridge: Arc<dyn Bridge> = page;
        let err = Session::new(&config, bridge, Arc::new(Control::default())).expect_err("refused");
        assert_eq!(err.field(), Some("tools"));
        assert!(
            err.message().contains("already a tool"),
            "{}",
            err.message()
        );
    }

    #[test]
    fn the_page_instructions_follow_the_built_in_ones() {
        let (_guard, root) = workspace();
        let page = ScriptedPage::new(Vec::new(), false);
        let session = configured(
            &page,
            &root,
            &json!({ "instructions": "  Answer in one sentence.  " }),
        );
        let text = session.instructions_text();
        assert!(text.ends_with("Answer in one sentence."), "{text}");
        let plain = configured(&page, &root, &json!({}));
        assert!(
            !plain
                .instructions_text()
                .contains("Answer in one sentence.")
        );
    }
}

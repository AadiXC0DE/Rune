//! What the tests of several parts of a session share: a host with nothing around
//! it, a stream that can be read back, and a few fixtures.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use camino::{Utf8Path, Utf8PathBuf};
use rune_agent::Host;
use rune_agent::history::History;
use rune_agent::steering::SteeringQueue;
use rune_agent::turn::Event;
use rune_context::prompt;
use rune_core::budget::BudgetSet;
use rune_core::config::{Effort, PermissionMode, Settings};
use rune_core::paths::Paths;
use rune_net::transport::Endpoint;
use rune_policy::approval::Grants;
use rune_term::footer::StatusField;
use rune_term::notify::Channel;
use rune_term::theme::{ColorDepth, Theme};
use rune_term::transcript;
use rune_tools::ask_user::Question;
use rune_tools::contract::ExecutionContext;
use rune_tools::registry::Registry;

use super::{
    FrozenObjective, LiveSink, ReasoningMode, RowKind, SessionHost, SessionInfo, StreamingText,
    TerminalQuestions, Totals, request_estimate, setup,
};
use crate::auto_review::AutoReview;
use crate::context_watch;

pub(super) fn appendix_text(host: &SessionHost) -> Option<String> {
    host.step_appendix(&History::new(), &[])
        .map(|appendix| appendix.text)
}

/// A writer that appends to a shared buffer, for asserting on what a draw
/// actually wrote.
pub(super) struct SharedSink(pub(super) Arc<Mutex<Vec<u8>>>);

/// Lets the next stream frame draw at once, as though the frame interval
/// had passed since the last one.
pub(super) fn end_frame_interval(host: &SessionHost) {
    *host.last_frame.lock().expect("last frame") = None;
}

impl std::io::Write for SharedSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("lock").extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(super) fn written(sink: &Arc<Mutex<Vec<u8>>>) -> String {
    String::from_utf8_lossy(&sink.lock().expect("lock")).into_owned()
}

pub(super) fn plain_rows(rows: &[String]) -> Vec<String> {
    rows.iter().map(|row| transcript::sanitize(row)).collect()
}

pub(super) fn fixture_question() -> Question {
    Question {
        text: "Which choice?".to_owned(),
        options: vec![
            rune_tools::ask_user::Choice {
                label: "Alpha".to_owned(),
                description: None,
            },
            rune_tools::ask_user::Choice {
                label: "Beta".to_owned(),
                description: Some("The second choice".to_owned()),
            },
        ],
    }
}

/// Prepares the next request as the loop does before sending it.
pub(super) fn prepare_next(host: &SessionHost, history: &mut History) {
    let mut plan = rune_net::provider::RequestPlan::new(host.model());
    plan.instructions = "Be brief.".to_owned();
    plan.messages = history.to_messages();
    host.prepare_request(history, &mut plan, &SummaryFixture::new("unused"))
        .expect("prepared");
}

pub(super) struct SummaryFixture {
    reply: String,
    pub(super) status: u16,
    pub(super) finish_reason: &'static str,
    pub(super) requests: Mutex<Vec<serde_json::Value>>,
    pub(super) events: Option<Arc<Mutex<Vec<Event>>>>,
}

impl SummaryFixture {
    pub(super) fn new(reply: &str) -> Self {
        Self {
            reply: reply.to_owned(),
            status: 200,
            finish_reason: "stop",
            requests: Mutex::new(Vec::new()),
            events: None,
        }
    }
}

impl rune_net::fetch::Fetch for SummaryFixture {
    fn send(
        &self,
        request: rune_net::fetch::FetchRequest,
    ) -> rune_net::error::NetResult<rune_net::fetch::FetchResponse> {
        let body: serde_json::Value = serde_json::from_slice(&request.body).expect("request JSON");
        if body.to_string().contains("<conversation-checkpoint>") {
            let events = self
                .events
                .as_ref()
                .expect("event observer")
                .lock()
                .expect("events");
            assert!(
                events
                    .iter()
                    .any(|event| matches!(event, Event::ContextCompacted { .. })),
                "the compaction event must precede the next model request"
            );
        }
        self.requests.lock().expect("requests").push(body);
        let body = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            serde_json::json!({
                "choices": [{"delta": {"content": self.reply}, "finish_reason": self.finish_reason}]
            })
        );
        Ok(rune_net::fetch::FetchResponse {
            status: self.status,
            content_type: "text/event-stream".to_owned(),
            retry_after: None,
            retry_after_ms: None,
            should_retry: None,
            location: None,
            body: Box::new(std::io::Cursor::new(body.into_bytes())),
        })
    }
}

pub(super) fn compaction_fixture() -> (SessionHost, History, rune_net::provider::RequestPlan) {
    let mut host = test_host();
    for (name, value) in [
        (rune_core::budget::LimitName::MaxToolResultBytes, 16 * 1024),
        (rune_core::budget::LimitName::CompactionTriggerPercent, 50),
        (rune_core::budget::LimitName::CompactionKeepTokens, 0),
    ] {
        host.limits
            .set(
                name,
                rune_core::budget::Budget::Bounded(value),
                rune_core::config::Layer::User,
            )
            .expect("limit");
    }
    let mut history = History::new();
    for index in 0..4 {
        history.push_user(format!("fixture question {index}"));
        history.push_assistant(vec![rune_net::message::ContentPart::Text {
            text: "earlier answer ".repeat(100),
        }]);
    }
    history.push_user("continue the fixture");
    host.capture_history(&history);
    let mut plan = rune_net::provider::RequestPlan::new(host.model());
    plan.messages = history.to_messages();
    let tokens = request_estimate(&host, &plan, None)
        .expect("estimate")
        .input_tokens;
    host.context_limit.store(
        tokens.saturating_mul(100).saturating_div(60),
        std::sync::atomic::Ordering::Relaxed,
    );
    (host, history, plan)
}

/// A sink that appends to a buffer the test can read back.
pub(super) struct SharedBuffer(pub(super) Arc<Mutex<Vec<u8>>>);

impl std::io::Write for SharedBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("lock").extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Builds an empty command set.
pub(super) fn empty_commands() -> rune_context::commands::Discovery {
    rune_context::commands::Discovery::default()
}

/// Builds a host with no network, for rendering tests.
pub(super) fn test_info() -> SessionInfo<'static> {
    test_info_with(Totals::default())
}

/// Builds the same report with a chosen spend, for the cost assertions.
pub(super) fn test_info_with(totals: Totals) -> SessionInfo<'static> {
    SessionInfo {
        model: "test".to_owned(),
        provider: "chat_completions",
        endpoint: "https://example.invalid/v1",
        mode: PermissionMode::Auto,
        effort: Effort::Auto,
        session_id: "sessiontest1".to_owned(),
        workspace: "/w",
        terminal: rune_term::probe::TerminalCaps::default().summary(),
        depth: ColorDepth::Ansi256,
        context_used: 0,
        context_source: None,
        context_limit: rune_net::catalog::DEFAULT_CONTEXT_WINDOW,
        counted: totals.cost(),
        totals,
        spend_limit: None,
    }
}

/// Attaches a sink to `host` and returns the bytes written to it.
pub(super) fn capture_output(host: &SessionHost) -> Arc<Mutex<Vec<u8>>> {
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let out: LiveSink = Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes))));
    *host.live_out.lock().expect("output lock") = Some(out);
    bytes
}

pub(super) fn test_host() -> SessionHost {
    let mut registry = Registry::new();
    registry
        .insert(Box::new(rune_tools::ReadFile::new()))
        .expect("registered");
    let questions = Arc::new(TerminalQuestions::default());
    SessionHost {
        cache_key: Mutex::default(),
        usage_paths: None,
        hooks: Vec::new(),
        accessible: false,
        ascii: false,
        recorder: None,
        endpoint: Mutex::new(Endpoint::new("https://example.invalid", "k")),
        compat: crate::provider_setup::CompatSource::default(),
        dialect: Box::new(rune_net::chat_completions::ChatCompletions),
        model: Mutex::new("test".to_owned()),
        instructions: Mutex::new(String::new()),
        mapped: prompt::MappedInstructions::default(),
        stable_instructions_len: std::sync::atomic::AtomicUsize::new(0),
        frozen_objective: Mutex::new(FrozenObjective::Unread),
        pending_updates: Mutex::new(Vec::new()),
        user_shell: Mutex::new(Vec::new()),
        watched: Mutex::new(context_watch::Watched::default()),
        instruction_sizes: Mutex::new(rune_agent::tokens::InstructionSizes::default()),
        tools: Vec::new(),
        rules: Mutex::new(crate::permissions::validated(&Settings::default()).expect("rules")),
        mode: Mutex::new(PermissionMode::Auto),
        permission_settings: Settings::default(),
        user_rules: Mutex::new(Vec::new()),
        effort: Mutex::new(Effort::Auto),
        effort_set: std::sync::atomic::AtomicBool::new(false),
        effort_noticed: Mutex::new(std::collections::BTreeSet::new()),
        fast_mode: false,
        limits: BudgetSet::new(),
        context: ExecutionContext::new(Utf8PathBuf::from("/tmp")),
        turn_context: Mutex::new(ExecutionContext::new(Utf8PathBuf::from("/tmp"))),
        registry,
        mcp: None,
        mcp_panel: Mutex::new(crate::mcp::Panel::new(None, Vec::new())),
        subagent: None,
        cancellation: questions.cancellation.clone(),
        steering: SteeringQueue::new(4),
        queued: Mutex::new(std::collections::VecDeque::new()),
        model_ids: Mutex::new(Vec::new()),
        recent_models: Mutex::new(vec!["test".to_owned()]),
        last_failed: Mutex::new(None),
        continue_offer: Mutex::new(None),
        refusal: Mutex::new(None),
        plan: Mutex::new(None),
        plan_visible: std::sync::atomic::AtomicBool::new(true),
        files: crate::file_index::SharedIndex::default(),
        touched: Mutex::new(std::collections::BTreeSet::new()),
        cleared: Mutex::new(std::collections::VecDeque::new()),
        escape_armed: Mutex::new(None),
        on_chip: std::sync::atomic::AtomicBool::new(false),
        pending_steer: Mutex::new(Vec::new()),
        events: Arc::new(Mutex::new(Vec::new())),
        goal_judge: std::sync::atomic::AtomicBool::new(false),
        provider_retry: Mutex::new(None),
        context_used: std::sync::atomic::AtomicU64::new(0),
        prices: crate::spend::PriceBook::new(
            &Settings::default(),
            &Paths::resolve(Some("/nonexistent/rune-test"), None, None, None, None),
        ),
        vision: std::sync::atomic::AtomicBool::new(false),
        tool_images: crate::attachments::ToolImages::default(),
        spend_limit: Mutex::new(None),
        network: std::sync::atomic::AtomicBool::new(false),
        network_asked: std::sync::atomic::AtomicBool::new(false),
        output_limit: std::sync::atomic::AtomicU64::new(0),
        context_source: Mutex::new(None),
        context_limit: std::sync::atomic::AtomicU64::new(rune_net::catalog::DEFAULT_CONTEXT_WINDOW),
        theme: Mutex::new(Theme::no_color()),
        theme_name: Mutex::new("auto".to_owned()),
        session_id: Mutex::new("sessiontest1".to_owned()),
        workspace: "/tmp".to_owned(),
        caps: rune_term::probe::TerminalCaps::default(),
        reduced_motion: false,
        progress_supported: false,
        title_enabled: false,
        window_title: Mutex::new(String::new()),
        pending_escapes: Mutex::new(Vec::new()),
        depth: ColorDepth::Ansi256,
        width: std::sync::atomic::AtomicU16::new(80),
        height: std::sync::atomic::AtomicU16::new(24),
        pinned_size: Some((80, 24)),
        applied_size: Mutex::new((0, 0)),
        pending_size: Mutex::new(None),
        inline: Mutex::new(rune_term::inline::Inline::new(80)),
        frame: Mutex::new(()),
        transcript: Mutex::new(Vec::new()),
        results: Mutex::new(None),
        transcript_history_len: std::sync::atomic::AtomicUsize::new(0),
        transcript_open: std::sync::atomic::AtomicBool::new(false),
        viewer_cache: transcript::SharedBodies::default(),
        withheld: Mutex::new(Vec::new()),
        hints: Mutex::new(crate::hints::Hints::load(Utf8Path::new(
            "/nonexistent/rune-test-state",
        ))),
        hint_shown: std::sync::atomic::AtomicBool::new(false),
        echo_as: Mutex::new(None),
        autosave: Mutex::new(None),
        images: crate::attachments::SessionImages::default(),
        next_image: std::sync::atomic::AtomicU64::new(1),
        model_vision: Mutex::new(None),
        pending_images: Mutex::new(Vec::new()),
        typed: Mutex::new((String::new(), 0)),
        provider_order: Vec::new(),
        provider_strict: false,
        streaming: Arc::new(Mutex::new(StreamingText::default())),
        running: Mutex::new(Vec::new()),
        held: Mutex::new(Vec::new()),
        collapse: true,
        live_tail: Arc::new(Mutex::new(Vec::new())),
        hyperlinks: false,
        notify_channel: Channel::None,
        last_tick: Mutex::new(None),
        frame_dirty: std::sync::atomic::AtomicBool::new(false),
        last_frame: Mutex::new(None),
        turn_started: Mutex::new(None),
        live_out: Arc::new(Mutex::new(None)),
        reasoning: Mutex::new("\u{1b}[2m".to_owned()),
        reasoning_mode: Mutex::new(ReasoningMode::Full),
        reasoning_started: Mutex::new(None),
        last_kind: Mutex::new(RowKind::Start),
        review: AutoReview::new(None, &BudgetSet::new()),
        helper_usage: crate::helper_usage::HelperUsage::default(),
        main_usage: crate::helper_usage::MainUsage::default(),
        totals: Mutex::new(Totals::default()),
        spending: Mutex::default(),
        undo: Mutex::new(BTreeMap::new()),
        checkpoints: None,
        checkpoint_waited: std::sync::atomic::AtomicU64::new(0),
        checkpoint_notices: Arc::default(),
        preimage_dir: Mutex::new(None),
        preimage_count: std::sync::atomic::AtomicUsize::new(0),
        command_notice_shown: std::sync::atomic::AtomicBool::new(false),
        hook_notices: Arc::default(),
        approval_requests: Mutex::new(None),
        approval_preview: Mutex::new(Vec::new()),
        approval_cwd: Mutex::new(None),
        approval_hint: Mutex::new(None),
        grants: Mutex::new(Grants::new()),
        planning: std::sync::atomic::AtomicBool::new(false),
        typed_command: std::sync::atomic::AtomicBool::new(false),
        unsandboxed: false,
        branch: Mutex::new(None),
        statusline: Mutex::new(StatusField::ALL.to_vec()),
        questions,
        last_plan: Mutex::new(None),
        asides: Arc::default(),
        warming: Arc::default(),
        warm_interval: std::time::Duration::from_millis(50),
        pending_model: Mutex::new(None),
        earlier: Mutex::new(None),
        ignored_reported: Mutex::new(std::collections::BTreeSet::new()),
        agent: Mutex::new(None),
        frozen_agent: Mutex::new(None),
        setup: setup::Setup::new(true),
    }
}

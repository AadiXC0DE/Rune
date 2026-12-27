//! What the tests of several parts of a session share: a host with nothing around
//! it, a stream that can be read back, and a few fixtures.

use std::sync::{Arc, Mutex};

use camino::{Utf8Path, Utf8PathBuf};
use rune_agent::Host;
use rune_agent::history::History;
use rune_agent::steering::SteeringQueue;
use rune_agent::turn::Event;
use rune_core::budget::BudgetSet;
use rune_core::config::{Effort, PermissionMode, Settings};
use rune_core::paths::Paths;
use rune_net::transport::Endpoint;
use rune_term::footer::StatusField;
use rune_term::notify::Channel;
use rune_term::theme::{ColorDepth, Theme};
use rune_term::transcript;
use rune_tools::ask_user::Question;
use rune_tools::contract::ExecutionContext;
use rune_tools::registry::Registry;

use super::approval::Approvals;
use super::calls::Calls;
use super::compaction::request_estimate;
use super::composer::Drafts;
use super::context_meter::Meter;
use super::costs::{Costs, Totals};
use super::plan_block::PlanBlock;
use super::prefix::Prefix;
use super::questions::TerminalQuestions;
use super::screen::{LiveSink, Screen};
use super::status::SessionInfo;
use super::stream::{ReasoningMode, Stream};
use super::turns::Lanes;
use super::undo::Undo;
use super::warming::Warming;
use super::{SessionHost, setup};
use crate::auto_review::AutoReview;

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
    *host.screen.last_frame.lock().expect("last frame") = None;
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

/// A request as the policy would put it, to a host with nothing around it.
pub(super) fn request(tool: &str, target: &str, reason: &str) -> super::approval::ApprovalRequest {
    let host = test_host();
    let rememberable = super::approval::rememberable(tool, target);
    super::approval::ApprovalRequest {
        tool: tool.to_owned(),
        target: target.to_owned(),
        act: host.act(tool, target, &serde_json::Value::Null),
        why: host.why(tool, target, reason),
        rememberable,
        project_pattern: rememberable
            .then(|| rune_policy::approval::project_pattern(tool, target))
            .flatten(),
        covers: target.to_owned(),
        preview: Vec::new(),
        who: None,
        cwd: None,
        answer: rune_core::channel::bounded(1).0,
    }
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
            date: None,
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
    host.meter.limit.store(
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
        unsandboxed: false,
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
        turns: 0,
        spend_limit: None,
    }
}

/// Attaches a sink to `host` and returns the bytes written to it.
pub(super) fn capture_output(host: &SessionHost) -> Arc<Mutex<Vec<u8>>> {
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let out: LiveSink = Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes))));
    *host.screen.live_out.lock().expect("output lock") = Some(out);
    bytes
}

pub(super) fn test_host() -> SessionHost {
    let mut registry = Registry::new();
    registry
        .insert(Box::new(rune_tools::ReadFile::new()))
        .expect("registered");
    let questions = Arc::new(TerminalQuestions::default());
    SessionHost {
        prefix: Prefix::default(),
        usage_paths: None,
        hooks: Vec::new(),
        accessible: false,
        ascii: false,
        recorder: None,
        endpoint: Mutex::new(Endpoint::new("https://example.invalid", "k")),
        compat: crate::provider_setup::CompatSource::default(),
        dialect: Box::new(rune_net::chat_completions::ChatCompletions),
        model: Mutex::new("test".to_owned()),
        user_shell: Mutex::new(Vec::new()),
        tools: Vec::new(),
        rules: Mutex::new(crate::permissions::validated(&Settings::default()).expect("rules")),
        mode: Mutex::new(PermissionMode::Auto),
        permission_settings: Settings::default(),
        user_rules: Mutex::new(Vec::new()),
        effort: Mutex::new(Effort::Auto),
        effort_set: std::sync::atomic::AtomicBool::new(false),
        mode_set: std::sync::atomic::AtomicBool::new(false),
        effort_noticed: Mutex::new(rune_core::SortedSet::new()),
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
        lanes: Lanes::default(),
        model_ids: Mutex::new(Vec::new()),
        recent_models: Mutex::new(vec!["test".to_owned()]),
        last_failed: Mutex::new(None),
        continue_offer: Mutex::new(None),
        refusal: Mutex::new(None),
        plan_block: PlanBlock::new(true),
        files: crate::file_index::SharedIndex::default(),
        touched: Mutex::new(rune_core::SortedSet::new()),
        drafts: Drafts::default(),
        events: Arc::new(Mutex::new(Vec::new())),
        goal_judge: std::sync::atomic::AtomicBool::new(false),
        provider_retry: Mutex::new(None),
        limit: rune_agent::limit::LimitWait::new(std::time::Duration::ZERO, None, crate::when::now),
        limit_wait_stopped: std::sync::atomic::AtomicBool::new(false),
        meter: Meter::new(0, None, rune_net::catalog::DEFAULT_CONTEXT_WINDOW),
        prices: crate::spend::PriceBook::new(
            &Settings::default(),
            &Paths::resolve(Some("/nonexistent/rune-test"), None, None, None, None),
        ),
        vision: std::sync::atomic::AtomicBool::new(false),
        tool_images: crate::attachments::ToolImages::default(),
        costs: Costs::default(),
        network: std::sync::atomic::AtomicBool::new(false),
        approvals: Approvals::default(),
        output_limit: std::sync::atomic::AtomicU64::new(0),
        theme: Mutex::new(Theme::no_color()),
        theme_name: Mutex::new("auto".to_owned()),
        session_id: Mutex::new("sessiontest1".to_owned()),
        workspace: "/tmp".to_owned(),
        caps: rune_term::probe::TerminalCaps::default(),
        late_background: Mutex::new(None),
        calls: Calls::new(true, Arc::default(), false),
        screen: Screen::pinned(80, 24),
        depth: ColorDepth::Ansi256,
        transcript: Mutex::new(Vec::new()),
        results: Mutex::new(None),
        transcript_history_len: std::sync::atomic::AtomicUsize::new(0),
        viewer_cache: transcript::SharedBodies::default(),
        hints: Mutex::new(crate::hints::Hints::load(Utf8Path::new(
            "/nonexistent/rune-test-state",
        ))),
        hint_shown: std::sync::atomic::AtomicBool::new(false),
        images: crate::attachments::SessionImages::default(),
        next_image: std::sync::atomic::AtomicU64::new(1),
        model_vision: Mutex::new(None),
        typed: Mutex::new((String::new(), 0)),
        provider_order: Vec::new(),
        provider_strict: false,
        stream: Stream::new("\u{1b}[2m".to_owned(), ReasoningMode::Full),
        hyperlinks: false,
        notify_channel: Channel::None,
        turn_started: Mutex::new(None),
        review: AutoReview::new(None, &BudgetSet::new()),
        helper_usage: crate::helper_usage::HelperUsage::default(),
        undo: Undo::default(),
        hook_notices: Arc::default(),
        hook_failures: Mutex::default(),
        starting: Mutex::default(),
        ended: Mutex::default(),
        had_turn: std::sync::atomic::AtomicBool::new(false),
        planning: std::sync::atomic::AtomicBool::new(false),
        left_to_plan: Mutex::new(None),
        unsandboxed: false,
        branch: Mutex::new(None),
        statusline: Mutex::new(StatusField::ALL.to_vec()),
        questions,
        warming: Warming::new(std::time::Duration::from_millis(50)),
        asides: Arc::default(),
        pending_model: Mutex::new(None),
        earlier: Mutex::new(None),
        ignored_reported: Mutex::new(rune_core::SortedSet::new()),
        agent: Mutex::new(None),
        setup: setup::Setup::new(true),
    }
}

/// A host whose workspace is a git repository with checkpoints on.
/// None when git is not installed.
pub(super) fn checkpointed_host() -> Option<(tempfile::TempDir, Utf8PathBuf, SessionHost)> {
    let present = std::process::Command::new("git")
        .args(["--version"])
        .output()
        .is_ok_and(|output| output.status.success());
    if !present {
        eprintln!("skipped: git is not installed");
        return None;
    }
    let root = tempfile::tempdir().expect("tempdir");
    let base =
        Utf8PathBuf::from_path_buf(root.path().canonicalize().expect("canonical")).expect("utf8");
    let workspace = base.join("work");
    std::fs::create_dir(&workspace).expect("workspace");
    let init = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&workspace)
        .status()
        .expect("git init");
    assert!(init.success());
    std::fs::write(workspace.join("a.txt"), "first\n").expect("file");
    let paths = Paths {
        config_root: base.join("config"),
        state_root: base.join("state"),
        data_root: base.join("data"),
    };
    let shadow = crate::checkpoint::Shadow::open(&paths, &workspace)
        .expect("open")
        .expect("shadow");
    let record: crate::checkpoint::Record = Arc::new(|_| Ok(()));
    let notify: crate::checkpoint::Notify = Arc::new(|line| panic!("unexpected: {line}"));
    let mut host = test_host();
    host.context = ExecutionContext::new(workspace.clone());
    host.undo.checkpoints = Some(crate::checkpoint::Checkpoints::start(
        shadow,
        "session".to_owned(),
        record,
        notify,
    ));
    Some((root, workspace, host))
}

/// Runs one turn whose work is `change`, with both boundary snapshots.
pub(super) fn checkpointed_turn(host: &SessionHost, turn: u64, change: impl FnOnce()) {
    let checkpoints = host.undo.checkpoints.as_ref().expect("checkpoints");
    checkpoints.turn_started(turn);
    assert!(checkpoints.wait_for_start(std::time::Duration::from_secs(30)));
    change();
    checkpoints.turn_finished(turn, None);
    assert!(checkpoints.wait_idle(std::time::Duration::from_secs(30)));
}

/// A file nobody can read for as long as this is held, as one that is open in a program
/// that lets nobody else at it.
pub(crate) struct Unreadable {
    #[cfg(windows)]
    _open: std::fs::File,
    #[cfg(unix)]
    path: Utf8PathBuf,
}

impl Unreadable {
    /// `None` where that cannot be had: some users can read any file.
    pub(crate) fn new(path: &Utf8Path) -> Option<Self> {
        #[cfg(windows)]
        let closed = {
            use std::os::windows::fs::OpenOptionsExt as _;
            let open = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(path);
            Self {
                _open: open.expect("the file alone"),
            }
        };
        #[cfg(unix)]
        let closed = {
            use std::os::unix::fs::PermissionsExt as _;
            let nobody = std::fs::Permissions::from_mode(0o000);
            std::fs::set_permissions(path, nobody).expect("permissions");
            Self {
                path: path.to_owned(),
            }
        };
        std::fs::read(path).is_err().then_some(closed)
    }
}

#[cfg(unix)]
impl Drop for Unreadable {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o644));
    }
}

/// A file in a folder of its own that can be read and not replaced for as long as this is
/// held, as one that is open in another program.
pub(crate) struct Stuck {
    #[cfg(windows)]
    _open: std::fs::File,
    #[cfg(unix)]
    folder: Utf8PathBuf,
}

impl Stuck {
    /// `None` where that cannot be had: some users can write anywhere.
    pub(crate) fn new(path: &Utf8Path) -> Option<Self> {
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            let open = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(path);
            Some(Self {
                _open: open.expect("the file"),
            })
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let folder = path.parent().expect("a folder").to_owned();
            let closed = std::fs::Permissions::from_mode(0o555);
            std::fs::set_permissions(&folder, closed).expect("permissions");
            let stuck = Self { folder };
            let tried = std::fs::write(stuck.folder.join("tried"), "");
            tried.is_err().then_some(stuck)
        }
    }
}

#[cfg(unix)]
impl Drop for Stuck {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&self.folder, std::fs::Permissions::from_mode(0o755));
        let _ = std::fs::remove_file(self.folder.join("tried"));
    }
}

//! The interactive session.
//!
//! Connects the terminal shell loop to the agent. One turn runs at a time; a
//! line typed while a turn is running is queued rather than refused, which is
//! what makes the shell usable while the model is working.
//!
//! This file says what a session is and holds its loop, [`converse`]. What it
//! does is in the files of `session/`, each with the state it owns:
//! - starting: `opening`, `setup`, `reconnect`, `saved`, `past`, `prefix`;
//! - the prompt: `composer`, `completing`, `mentions`, `prompt_search`, `pickers`;
//! - what a line does: `line`, `commands`, `message`, `typed`, `aside`;
//! - a turn: `turns`, `host`, `approval`, `questions`, `hooks`, `turn_report`;
//! - what is drawn: `screen`, `stream`, `calls`, `plan_block`, `status`, `viewer`;
//! - what the terminal and a program around it are told: `doing`;
//! - one file for each of the larger commands, by its name.

use std::io::Write as _;
use std::sync::{Arc, Mutex};

use camino::{Utf8Path, Utf8PathBuf};
use rune_agent::history::History;
use rune_agent::steering::{Cancellation, SteeringQueue};
use rune_agent::turn::{self, Event};
use rune_context::mcp::Client as McpClient;
use rune_core::budget::BudgetSet;
use rune_core::config::{Effort, PermissionMode, Settings};
use rune_core::error::Result;
use rune_core::id::SessionId;
use rune_core::paths::Paths;
use rune_net::message::ToolSpec;
use rune_net::provider::Provider;
use rune_net::transport::Endpoint;
use rune_policy::rules::RuleSet;
use rune_term::footer::{ProviderRetry, StatusField};
use rune_term::notify::Channel;
use rune_term::shell::{Action, ExitReason, Input, InputSource, Shell};
use rune_term::theme::{ColorDepth, Theme};
use rune_term::transcript::{self, Entry};
use rune_tools::ask_user::Answerer;
use rune_tools::contract::{ExecutionContext, ToolOutput};
use rune_tools::registry::Registry;

use crate::auto_review::AutoReview;
use crate::parts::{self, Parts, Place};
use crate::session_log::Recorder;
use approval::Approvals;
use background::{choose_task, task_list};
use calls::Calls;
use commands::Step;
use completing::command_candidates;
use composer::{Drafts, await_submission, take_submission};
use context_meter::Meter;
use costs::Costs;
use hooks::SessionEnd;
use line::{Conversation, Keys, leaving, typed_line};
use opening::NewerRelease;
use pickers::confirm_choice;
use plan_block::PlanBlock;
use prefix::Prefix;
use prompt_search::{RecordedPrompts, all_prompts, recorded_prompts};
use questions::TerminalQuestions;
use screen::{LiveSink, LockedSink, RowKind, Screen, flush_lines, write_sequence};
use stream::Stream;
use theme::{THEME_USAGE, choose_theme};
use turn_report::Recovery;
use turns::Lanes;
use undo::{Undo, report_undo};
use warming::Warming;

mod answer;
mod approval;
mod aside;
mod asked;
mod background;
mod calls;
mod card;
mod commands;
mod compaction;
mod completing;
mod composer;
mod context_meter;
mod costs;
mod did;
mod doing;
mod export;
mod go_on;
mod hooks;
mod host;
mod hosts;
mod line;
mod local_models;
mod mentions;
mod message;
mod model_picker;
mod models;
mod opening;
mod past;
mod permissions;
mod pickers;
mod plan_block;
mod plan_model;
mod plan_ready;
mod plan_sign_in;
mod prefix;
mod profile;
mod prompt_search;
mod questions;
mod reconnect;
mod review;
mod rewind;
mod saved;
mod screen;
mod servers;
mod setup;
mod spending;
mod status;
mod stream;
#[cfg(test)]
pub(crate) mod test_support;
mod text;
mod theme;
mod turn_report;
mod turns;
mod typed;
mod undo;
mod viewer;
mod warming;
mod went_wrong;

pub(crate) use calls::{call_line, handed_over, refusal_line};
pub(crate) use export::call_subject;
pub use opening::run;
pub(crate) use past::recorded_change;
pub(crate) use rune_tools::contract::base64_encode;
pub(crate) use saved::attach_results;
pub(crate) use screen::supports_progress;
pub use setup::{can_open_unconnected, prepare_unconnected};
pub use theme::check_theme;
pub(crate) use turn_report::NO_ANSWER;

/// Loads the settings a session continues with on the connection it is given.
pub type Reload = Box<dyn Fn(&crate::provider_setup::Selection) -> Result<Settings>>;

/// Lines to show between two turns.
type Notices = Arc<Mutex<Vec<String>>>;

/// Everything a session needs to run.
pub struct SessionConfig {
    /// What every host is given.
    parts: Parts,
    /// Use canonical line input and append-only labelled output.
    pub accessible: bool,
    /// State paths, used for the session log.
    pub paths: Paths,
    /// Session to resume, when the launch asked to resume one.
    pub resume: Option<SessionId>,
    /// A line to say at the start, about what the launch asked for.
    pub note: Option<String>,
    /// Whether the session opens in plan mode, as it was left.
    pub planning: bool,
    /// The spending limit that was set in it, as the log keeps it.
    pub spend_limit: Option<u64>,
    /// The prompt given on the command line, sent before anything is typed.
    pub first_prompt: Option<String>,
    /// Primary workspace.
    pub workspace: Utf8PathBuf,
    /// Question bridge, enabled only while terminal input is being polled.
    questions: Arc<TerminalQuestions>,
    /// What went wrong meanwhile and was not said yet.
    late: Notices,
    /// Whether the endpoint is a provider's. A session without one opens all the
    /// same, sends nothing, and offers to connect one.
    connected: bool,
    /// Why there is no connection, when there was meant to be one.
    problem: Option<String>,
    /// What was configured, where the session could not be opened on it.
    wanted: Option<Box<Settings>>,
    /// How to load the settings for another connection; without it they are
    /// read from the files and the environment.
    pub reload: Option<Reload>,
}

/// Host state for a turn.
struct SessionHost {
    /// Whether the active objective is checked before a turn finishes.
    goal_judge: std::sync::atomic::AtomicBool,
    prefix: Prefix,
    usage_paths: Option<Paths>,
    /// Every configured hook, in the order they run.
    hooks: Vec<rune_core::config::Hook>,
    accessible: bool,
    ascii: bool,
    recorder: Option<Arc<Mutex<Recorder>>>,
    /// Where requests go; `/connect` replaces the credential while the
    /// session runs.
    endpoint: Mutex<Endpoint>,
    /// How requests to the endpoint are shaped, per model.
    compat: crate::provider_setup::CompatSource,
    dialect: Box<dyn Provider>,
    /// Model the session sends to, changeable while the session runs.
    ///
    /// Behind a lock because a slash command changes it from the input loop
    /// while a turn reads it on the turn's own thread. It is read once per
    /// request attempt, so the lock is not on the streaming path.
    model: Mutex<String>,
    /// Commands the user ran with `!` since the last prompt, oldest first.
    user_shell: Mutex<Vec<String>>,
    tools: Vec<ToolSpec>,
    rules: Mutex<RuleSet>,
    mode: Mutex<PermissionMode>,
    /// The settings the rules were built from, so `/permissions` can rebuild
    /// them for another mode.
    permission_settings: Settings,
    /// The user file's rules as this session has them: the ones loaded, plus
    /// rules saved from a prompt, less rules deleted with `/permissions`.
    user_rules: Mutex<Vec<rune_core::config::ConfiguredRule>>,
    /// Behind a lock because `/effort` changes it between turns.
    effort: Mutex<Effort>,
    /// Whether the user chose the effort, in the settings or with `/effort`;
    /// otherwise the model's default applies.
    effort_set: std::sync::atomic::AtomicBool,
    /// Whether the permission mode was chosen for this session, by a flag or in it;
    /// otherwise it is that of the settings, whatever they say when it is opened again.
    mode_set: std::sync::atomic::AtomicBool,
    /// The model and requested level pairs whose clamping was already told.
    effort_noticed: Mutex<rune_core::SortedSet<(String, &'static str)>>,
    fast_mode: bool,
    limits: BudgetSet,
    context: ExecutionContext,
    /// The context every tool of the current turn forks, so one interrupt
    /// reaches all of them; replaced with a fresh flag when a turn starts.
    turn_context: Mutex<ExecutionContext>,
    registry: Registry,
    /// MCP connections live until the session host is dropped.
    mcp: Option<Arc<McpClient>>,
    /// Every MCP server of the session, for `/mcp`.
    mcp_panel: Mutex<crate::mcp::Panel>,
    subagent: Option<Arc<crate::subagent::Bridge>>,
    cancellation: Cancellation,
    steering: SteeringQueue,
    lanes: Lanes,
    /// The model ids of the newest catalog the session saw, for `/model`'s
    /// value menu.
    model_ids: Mutex<Vec<String>>,
    /// The models this session has used, newest first, which the model key
    /// steps through when the `model_cycle` setting names none.
    recent_models: Mutex<Vec<String>>,
    /// The message of the last failed or interrupted turn and how it can be
    /// recovered, for `/retry` and Enter on an empty draft.
    last_failed: Mutex<Option<(String, Recovery)>>,
    /// Where the resumed session's last turn stopped, while Enter on an empty
    /// draft can still continue it.
    continue_offer: Mutex<Option<crate::continue_turn::StopPoint>>,
    /// What the running turn's refusal was for, as the provider named it.
    refusal: Mutex<Option<String>>,
    plan_block: PlanBlock,
    /// Workspace paths offered by `@` mentions and Tab completion.
    files: crate::file_index::SharedIndex,
    /// Workspace-relative paths this session read, changed or mentioned.
    touched: Mutex<rune_core::SortedSet<String>>,
    drafts: Drafts,
    events: Arc<Mutex<Vec<Event>>>,
    /// The pending or active retry, drawn only through the live footer.
    provider_retry: Mutex<Option<ProviderRetry>>,
    /// The wait for a limit to reset, which only the user agrees to.
    limit: rune_agent::limit::LimitWait,
    /// Whether the user stopped such a wait, so that nothing came of the turn.
    limit_wait_stopped: std::sync::atomic::AtomicBool,
    meter: Meter,
    /// Largest answer the current model produces, or zero when unknown.
    output_limit: std::sync::atomic::AtomicU64,
    /// What the provider's models cost.
    prices: crate::spend::PriceBook,
    /// Whether the fetched catalog says the current model takes images.
    vision: std::sync::atomic::AtomicBool,
    /// Images tools returned, carried into every request.
    tool_images: crate::attachments::ToolImages,
    costs: Costs,
    /// Whether sandboxed shell commands may use the network; `/network` sets it.
    network: std::sync::atomic::AtomicBool,
    approvals: Approvals,
    /// Theme the status line is drawn with.
    theme: Mutex<Theme>,
    /// The theme name in force, as the user wrote it.
    theme_name: Mutex<String>,
    /// Session identifier, shown shortened in the status line.
    ///
    /// Behind a lock because `/new` replaces it while the session runs, and the
    /// status line reads it through `&self`.
    session_id: Mutex<String>,
    /// Workspace, shown as given.
    workspace: String,
    /// What the terminal reported at startup.
    caps: rune_term::probe::TerminalCaps,
    /// The background, when the terminal named it only after the start.
    late_background: Mutex<Option<(u8, u8, u8)>>,
    calls: Calls,
    screen: Screen,
    /// How many colors the terminal renders.
    depth: ColorDepth,
    /// Complete recorded conversation, retained even when model context compacts.
    transcript: Mutex<Vec<Entry>>,
    /// The conversation's stored tool results as of the last finished turn,
    /// which the transcript viewer reads full outputs from.
    results: Mutex<Option<rune_tools::result_store::Store>>,
    /// History turns already captured, adjusted whenever compaction renumbers it.
    transcript_history_len: std::sync::atomic::AtomicUsize,
    /// Viewer rows of collapsed entries, kept between openings.
    viewer_cache: transcript::SharedBodies,
    /// The one-time hints used and shown.
    hints: Mutex<crate::hints::Hints>,
    /// Images attached in this session, put into every request.
    images: crate::attachments::SessionImages,
    /// The id the next attached image gets.
    next_image: std::sync::atomic::AtomicU64,
    /// Whether the model accepts images, when its catalog entry said.
    model_vision: Mutex<Option<bool>>,
    /// Whether this turn has shown a hint already.
    hint_shown: std::sync::atomic::AtomicBool,
    /// The line being typed while a turn runs, with the caret's display column.
    ///
    /// Held on the host because the streaming thread redraws the whole frame
    /// for every token, and a frame drawn without this would put an empty
    /// prompt over the correction the user is halfway through typing. The
    /// column is the reader's rather than one worked out from the text, because
    /// the caret may be mid-line and a wide character takes two columns.
    typed: Mutex<(String, usize)>,
    /// Ordered upstream provider preference.
    provider_order: Vec<String>,
    /// Whether requests are restricted to that preference.
    provider_strict: bool,
    stream: Stream,
    /// Whether file targets are written as terminal hyperlinks.
    hyperlinks: bool,
    /// How the user is notified while the terminal is unfocused.
    notify_channel: Channel,
    /// When the turn now running sent its first request.
    turn_started: Mutex<Option<std::time::Instant>>,
    /// Settles actions no rule decides, in `auto` mode.
    review: AutoReview,
    /// Requests made outside the main loop, waiting to be counted.
    helper_usage: crate::helper_usage::HelperUsage,
    undo: Undo,
    /// Failures of hooks run on their own thread, not yet in the transcript.
    hook_notices: Arc<Mutex<Vec<String>>>,
    /// How often each hook has failed in this session.
    hook_failures: Mutex<rune_core::SortedMap<String, u64>>,
    /// The `session_start` hooks, until they were waited for.
    starting: Mutex<Option<hooks::Starting>>,
    /// Commands left running that have ended, until `/tasks` showed them.
    ended: Mutex<Vec<rune_tools::EndedTask>>,
    /// Whether the session on screen has had a turn here, which makes it the
    /// one that `rune -c` opens.
    had_turn: std::sync::atomic::AtomicBool,
    /// Whether the session is planning: only reads and plan updates may run.
    planning: std::sync::atomic::AtomicBool,
    /// What plan mode left when it moved to its own model.
    left_to_plan: Mutex<Option<plan_model::Left>>,
    /// Whether commands run without a sandbox: none works here and the user
    /// allowed that. Decided once, at the start.
    unsandboxed: bool,
    /// Branch of the workspace's repository, read at the start and after
    /// each turn.
    branch: Mutex<Option<String>>,
    /// Status row fields shown, highest priority first; `/statusline` changes it.
    statusline: Mutex<Vec<StatusField>>,
    questions: Arc<TerminalQuestions>,
    /// The questions asked with `/btw`.
    asides: Arc<aside::Asides>,
    warming: Warming,
    /// Model a custom command chose for the next prompt only.
    pending_model: Mutex<Option<String>>,
    /// The model that held the conversation until another was chosen, until the
    /// next request: it shortens a conversation the new one cannot hold.
    earlier: Mutex<Option<rune_agent::earlier::Earlier>>,
    /// Custom commands whose ignored directives were already reported.
    ignored_reported: Mutex<rune_core::SortedSet<String>>,
    /// The agent profile in force; its allow list filters the advertised tools.
    agent: Mutex<Option<rune_core::agent_profile::AgentProfile>>,
    /// Whether there is a connection, and the card that sets one up.
    setup: setup::Setup,
}

impl SessionHost {
    /// Puts a finished call's row in scrollback, with what it changed under it.
    fn commit_finished(
        &self,
        call: &turn::PreparedCall,
        output: &ToolOutput,
        elapsed: std::time::Duration,
    ) {
        self.commit_as(RowKind::Tool, &self.finished_lines(call, output, elapsed));
    }

    /// A finished call's row, with what it changed under it.
    fn finished_lines(
        &self,
        call: &turn::PreparedCall,
        output: &ToolOutput,
        elapsed: std::time::Duration,
    ) -> Vec<String> {
        if call.name == "ask_user_question" && !output.is_error {
            return self.answered_rows(&output.text);
        }
        let row = self.finished_row(call, output, elapsed);
        if self.accessible {
            // Words for glyphs, and the plain separators with them.
            let mut lines = transcript::accessible_lines(&[Entry::tool(row.plain(true))]);
            if !output.is_error {
                lines.extend(Self::accessible_changes(call, output));
            }
            return lines;
        }
        let mut lines = self.styled_tool_rows(&row);
        if !output.is_error {
            lines.extend(self.change_preview(call, output));
        }
        lines
    }
}

/// A session between two turns, with everything that outlives a change of
/// connection.
struct Live {
    reader: rune_term::input::KeyReader,
    source: Box<dyn InputSource>,
    out: LiveSink,
    /// Whether keys are read one at a time.
    keyed: bool,
    limits: BudgetSet,
    recorder: Arc<Mutex<Recorder>>,
    history: History,
    history_file: Option<crate::prompt_history::History>,
    commands: rune_context::commands::Discovery,
    /// Whether the next prompt names the session.
    is_first_prompt: bool,
    /// A message to send before anything is read.
    retry_next: Option<String>,
    /// Whether a newer release is still to be looked for.
    looks_for_upgrades: bool,
    config: Standing,
    /// Last, so it is dropped before what it draws through.
    host: SessionHost,
}

/// What a session was started with that is still asked about while it runs.
struct Standing {
    accessible: bool,
    /// Whether the session has a provider to send to.
    connected: bool,
    /// The settings of the connection in use.
    settings: Settings,
    /// Those of the one that was configured and is not in use, for want of a key.
    wanted: Option<Box<Settings>>,
    paths: Paths,
    workspace: Utf8PathBuf,
    reload: Option<Reload>,
}

impl Standing {
    /// The settings a new connection starts from: the address and the model that were
    /// set for a provider are for its key, also while there is none.
    fn to_connect(&self) -> &Settings {
        self.wanted.as_deref().unwrap_or(&self.settings)
    }
}

/// How a conversation came to stop reading input.
enum Ended {
    /// The session is over, with this exit code.
    Left(u8),
    /// It goes on, on this other connection.
    Moved(Box<Live>, Box<reconnect::Destination>),
}

/// Reads input and runs turns on one connection, until the session ends or
/// moves to another one.
fn converse(live: Live) -> Result<Ended> {
    let Live {
        mut reader,
        mut source,
        out,
        keyed,
        limits,
        recorder,
        mut history,
        mut history_file,
        commands,
        mut is_first_prompt,
        mut retry_next,
        looks_for_upgrades,
        config,
        host,
    } = live;
    let provider_name = config.settings.provider.to_string();
    let endpoint_url = lock_value(&host.endpoint).base_url.clone();
    // Every way out of the session from here runs its `session_end` hooks.
    let mut session_end = SessionEnd {
        host: &host,
        reason: Some("error"),
    };

    // The Escape gesture spans presses, so it outlives a single read.
    let mut cancellation_gesture = rune_term::shell::EscapeGesture::default();

    // A session with no model asks for one now, before the first turn, because
    // a turn cannot be sent without an identifier. A terminal drives the picker,
    // and a caller that cannot answer is refused here rather than at the
    // endpoint, where an empty model comes back as an opaque protocol error.
    let mut pick_first = config.connected && !config.settings.has_model();
    if pick_first && !keyed {
        return Err(rune_core::config::unconfigured_model_error());
    }
    if !config.connected && keyed {
        host.open_card(None);
    }

    let mut completion_context = ExecutionContext::new(config.workspace.clone());
    for root in &config.settings.additional_directories {
        completion_context = completion_context.with_root(root.clone());
    }
    let completion_limits = rune_tools::workspace::FileLimits::from_budget(&limits);
    let completions = command_candidates(&commands.commands);

    // The prompts already recorded in this workspace, oldest first, which is
    // the order the up arrow walks backwards through. Refreshed after each
    // turn so a prompt typed now is recallable next, and read from the file
    // rather than kept beside it so there is one source of truth.
    let mut recall = recorded_prompts(history_file.as_ref(), &config.workspace);
    // Every recorded prompt, for a history search across workspaces.
    let mut everywhere = all_prompts(history_file.as_ref());

    let mut talk = Conversation {
        host: &host,
        config: &config,
        commands: &commands,
        recorder: &recorder,
        history: &mut history,
        history_file: &mut history_file,
        is_first_prompt: &mut is_first_prompt,
        provider_name,
        endpoint_url,
    };

    let mut newer = NewerRelease::look(
        &config,
        looks_for_upgrades && keyed && !config.settings.offline,
    );

    // Set when the session goes on with another connection instead of ending.
    let mut moving: Option<Box<reconnect::Destination>> = None;
    let reason = if keyed {
        // Each keystroke redraws the prompt, so the line and the cursor follow
        // what was typed rather than waiting for the terminal to decide the
        // line is finished.
        let mut reason = ExitReason::EndOfInput;
        // Whether what a message in line waits for was asked for.
        let mut offered = false;
        loop {
            write_sequence(&out, crate::program_resume::report(&host.session_id_name()));
            crate::herdr::session(&host.session_id_name());
            newer.name_once(&host);
            // A message queued during the last turn starts the next one by
            // itself. A turn that failed or was interrupted has already put
            // the queue back in the draft, so nothing is left here then.
            let stuck = host.is_stuck();
            let next = || lock_value(&host.lanes.queued).pop_front();
            lock_value(&host.drafts.sending).take();
            // It is asked once for what it waits for, and then on Enter.
            if stuck && !std::mem::replace(&mut offered, true) {
                if host.setup.is_connected() {
                    pick_first = true;
                } else if !host.setup.is_asking() {
                    host.open_card(None);
                }
            }
            offered &= stuck;
            let input = if let Some(text) = retry_next.take() {
                Input::Prompt(text)
            } else if std::mem::take(&mut pick_first) {
                setup::pick_model()
            } else if let Some(input) = setup::send_held(&host, &mut reader) {
                input
            } else if let Some(message) = (!stuck).then(next).flatten() {
                let input = Input::parse(&message.text);
                take_submission(&host, &input, message.files());
                host.keep_typed_now(&reader.expanded_line());
                input
            } else {
                match await_submission(
                    &completions,
                    &commands,
                    &mut reader,
                    &host,
                    &out,
                    RecordedPrompts {
                        here: &recall,
                        all: &everywhere,
                    },
                    &completion_context,
                    &completion_limits,
                )? {
                    Some(input) => input,
                    None => break,
                }
            };
            if !host.can_send() && setup::needs_connection(&input) {
                setup::hold_input(&host, &mut reader, input);
                pick_first = host.setup.is_connected();
                continue;
            }
            hooks::wait_for_start(&host, &mut reader, &out, &input)?;
            let mut sink = LockedSink {
                stream: Arc::clone(&out),
            };
            match talk.handle(
                input,
                &mut sink,
                &mut Keys {
                    reader: &mut reader,
                    gesture: &mut cancellation_gesture,
                    lines: None,
                },
            )? {
                Step::Exit => {
                    reason = ExitReason::Requested;
                    break;
                }
                Step::PickModel(_) | Step::UseModel { .. } if !host.setup.is_connected() => {
                    host.open_card(None);
                }
                Step::PickModel(query) => {
                    match model_picker::choose(
                        &mut reader,
                        &host,
                        &out,
                        &config,
                        false,
                        None,
                        &query,
                    )? {
                        // A message that waited for the model is a draft again.
                        model_picker::Picked::Nothing => host.setup.release(),
                        model_picker::Picked::Here | model_picker::Picked::Wait => {}
                        model_picker::Picked::Add => host.setup.open_again(true),
                        model_picker::Picked::Elsewhere(after) => {
                            moving = follow(&host, &mut sink, after)?;
                        }
                    }
                }
                Step::AnotherModel { elsewhere, resets } => {
                    let next = go_on::offer(&mut reader, &host, &out, &config, elsewhere, resets)?;
                    if let Some(after) = next.after {
                        moving = follow(&host, &mut sink, after)?;
                    }
                    if next.send {
                        retry_next = Some(String::new());
                    }
                }
                Step::UseModel { model, keep } => {
                    let after = model_picker::named_elsewhere(&host, &config, &model, keep);
                    if let Some(after) = after {
                        moving = follow(&host, &mut sink, after)?;
                    }
                }
                Step::Retry(text) => retry_next = Some(text),
                Step::MoveFirst { to, text } => {
                    moving = Some(to);
                    retry_next = Some(text);
                }
                Step::Connect(None) => host.setup.open_again(false),
                Step::Connect(Some(name)) => {
                    let after = setup::connect(&mut reader, &host, &out, &config, &name)?;
                    moving = follow(&host, &mut sink, after)?;
                    if let Some(to) = &moving
                        && !host.is_holding()
                        && let Some(text) = host.failed_message()
                        // A key given in place of a refused one was given for this.
                        && (host.wanted_key_of(to.provider())
                            || confirm_choice(
                                &mut reader,
                                &host,
                                &out,
                                "retry the failed message now?",
                            )?)
                    {
                        retry_next = Some(text);
                    }
                }
                Step::PickTheme => {
                    let line = choose_theme(&mut reader, &host, &out, &config.paths)?;
                    if let Some(line) = line {
                        flush_lines(&host, &mut sink, &[line])?;
                    }
                }
                Step::Tasks => {
                    let lines = choose_task(&mut reader, &host, &out)?;
                    flush_lines(&host, &mut sink, &lines)?;
                }
                Step::Restore(ask) => {
                    report_undo(&host, &mut sink, ask)?;
                }
                Step::Continue => {}
            }
            if moving.is_some() {
                break;
            }
            // Re-read so a prompt submitted above is recallable with the up
            // arrow. The file is the source of truth, so it is read rather than
            // appended to a copy that could drift from it.
            recall = recorded_prompts(talk.history_file.as_ref(), &config.workspace);
            everywhere = all_prompts(talk.history_file.as_ref());
        }
        reason
    } else if config.accessible {
        // The numbered questions start by themselves, as the card does.
        let mut connect_first = !config.connected;
        loop {
            let input = if let Some(text) = retry_next.take() {
                Input::Prompt(text)
            } else if std::mem::take(&mut connect_first) {
                Input::Command {
                    name: "connect".to_owned(),
                    arguments: String::new(),
                }
            } else if let Some(text) = setup::held_line(&host) {
                Input::Prompt(text)
            } else if let Some(text) = host.ask_about_plan(&mut *source) {
                Input::Prompt(text)
            } else {
                host.look_around();
                host.show(&transcript::append_lines(&[
                    "Input: enter a prompt or slash command".to_owned(),
                ]));
                let Some(line) = source.next_line()? else {
                    break ExitReason::EndOfInput;
                };
                if line.trim() == "/cancel" {
                    host.show(&transcript::append_lines(&transcript::accessible_lines(&[
                        Entry::notice("no turn is running"),
                    ])));
                    continue;
                }
                typed_line(&line)
            };
            if !host.can_send() && setup::needs_connection(&input) {
                if let Input::Prompt(text) = &input
                    && host.setup.hold(text, true)
                {
                    host.show(&transcript::append_lines(&transcript::accessible_lines(&[
                        Entry::notice("your message is kept until a provider is connected"),
                    ])));
                }
                connect_first = true;
                continue;
            }
            let mut sink = LockedSink {
                stream: Arc::clone(&out),
            };
            match talk.handle(
                input,
                &mut sink,
                &mut Keys {
                    reader: &mut reader,
                    gesture: &mut cancellation_gesture,
                    lines: Some(&mut *source),
                },
            )? {
                Step::Exit => break ExitReason::Requested,
                Step::Restore(ask) => report_undo(&host, &mut sink, ask)?,
                Step::Retry(text) => retry_next = Some(text),
                Step::MoveFirst { to, text } => {
                    moving = Some(to);
                    retry_next = Some(text);
                }
                Step::Connect(provider) => {
                    let after =
                        setup::connect_by_number(&host, &mut *source, &config, provider.as_deref());
                    moving = follow(&host, &mut sink, after)?;
                }
                Step::PickModel(_) => {
                    flush_lines(&host, &mut sink, &model_picker::as_lines(&host, &config))?;
                }
                Step::UseModel { model, keep } => {
                    let after = model_picker::named_elsewhere(&host, &config, &model, keep);
                    if let Some(after) = after {
                        moving = follow(&host, &mut sink, after)?;
                    } else {
                        flush_lines(&host, &mut sink, &[CONNECT_FIRST.to_owned()])?;
                    }
                }
                Step::PickTheme => {
                    flush_lines(&host, &mut sink, &[THEME_USAGE.to_owned()])?;
                }
                Step::Tasks => {
                    flush_lines(&host, &mut sink, &task_list(&host))?;
                }
                Step::AnotherModel {
                    resets: Some(until),
                    ..
                } => {
                    if go_on::offer_by_line(&host, &mut *source, until) {
                        retry_next = Some(String::new());
                    }
                }
                // What helps was said with the failure.
                Step::AnotherModel { .. } | Step::Continue => {}
            }
            if moving.is_some() {
                break ExitReason::Requested;
            }
        }
    } else {
        let mut shell = Shell::new(&mut *source);
        // A pipe has no keystrokes to drive a picker, so a model change is
        // reported instead of silently doing nothing.
        shell.run(|input| {
            let mut sink = LockedSink {
                stream: Arc::clone(&out),
            };
            match talk.handle(
                leaving(input),
                &mut sink,
                &mut Keys {
                    reader: &mut reader,
                    gesture: &mut cancellation_gesture,
                    lines: None,
                },
            )? {
                Step::Exit => Ok(Action::Exit),
                Step::AnotherModel { .. } | Step::Continue => Ok(Action::Continue),
                Step::Restore(ask) => {
                    report_undo(&host, &mut sink, ask)?;
                    Ok(Action::Continue)
                }
                Step::PickModel(_) => {
                    let _ = writeln!(
                        sink,
                        "a model picker needs a terminal; use /model <id> and run `rune models` to list ids"
                    );
                    Ok(Action::Continue)
                }
                Step::PickTheme => {
                    let _ = writeln!(sink, "{THEME_USAGE}");
                    Ok(Action::Continue)
                }
                Step::Tasks => {
                    for line in task_list(&host) {
                        let _ = writeln!(sink, "{line}");
                    }
                    Ok(Action::Continue)
                }
                Step::Retry(text) => {
                    match talk.handle(
                        Input::Prompt(text),
                        &mut sink,
                        &mut Keys {
                            reader: &mut reader,
                            gesture: &mut cancellation_gesture,
                            lines: None,
                        },
                    )? {
                        Step::Exit => Ok(Action::Exit),
                        _ => Ok(Action::Continue),
                    }
                }
                Step::UseModel { .. } | Step::MoveFirst { .. } => {
                    let _ = writeln!(sink, "changing the provider needs a terminal; run `rune connect`");
                    Ok(Action::Continue)
                }
                Step::Connect(_) => {
                    let _ = writeln!(sink, "connecting needs a terminal; run `rune connect`");
                    Ok(Action::Continue)
                }
            }
        })?
    };

    host.stop_warming();
    host.absorb_helper_usage();
    host.note_choice(false)?;

    if let Some(to) = moving {
        // The session goes on, so its end hooks do not run.
        session_end.reason = None;
        drop(session_end);
        let live = Live {
            reader,
            source,
            out,
            keyed,
            limits,
            recorder,
            history,
            history_file,
            commands,
            is_first_prompt,
            retry_next,
            looks_for_upgrades,
            config,
            host,
        };
        return Ok(Ended::Moved(Box::new(live), to));
    }

    write_sequence(&out, crate::program_resume::clear().filter(|_| keyed));
    // The region is removed before the session ends, so the shell that started
    // it continues on a screen that is not half a frame.
    let mut cleared = host.clear_region()?;
    let kept = host.had_turn.load(std::sync::atomic::Ordering::Relaxed);
    let unsent = host.leave_unsent(&reader.expanded_line());
    if keyed || config.accessible {
        let label = if config.accessible { "Notice: " } else { "" };
        let end = if keyed { "\r\n" } else { "\n" };
        // They end with this process.
        for task in host.background_tasks() {
            let stopped = saved::named(&task.command);
            cleared.extend_from_slice(format!("{label}stopped: {stopped}{end}").as_bytes());
        }
        for said in unsent.into_iter().chain(kept.then_some(GOES_ON)) {
            cleared.extend_from_slice(format!("{label}{said}{end}").as_bytes());
        }
    }
    if !cleared.is_empty()
        && let Ok(mut sink) = out.lock()
    {
        let _ = sink.write_all(&cleared);
        let _ = sink.flush();
    }

    session_end.reason = Some("exit");
    Ok(Ended::Left(reason.exit_code()))
}

/// Said when a session that had a turn is left.
const GOES_ON: &str = "saved; rune -c goes on here";

/// Said when a model is named while there is no provider to use it on.
const CONNECT_FIRST: &str = "no provider is connected; /connect sets one up";

/// Does what a request to connect led to: says why nothing changed, shows the
/// card again, or hands over the connection to go on with.
fn follow(
    host: &SessionHost,
    sink: &mut LockedSink,
    after: reconnect::After,
) -> Result<Option<Box<reconnect::Destination>>> {
    match after {
        reconnect::After::Stay(lines) => flush_lines(host, sink, &lines)?,
        reconnect::After::Card(problem) => host.open_card(problem),
        reconnect::After::Move(to) => {
            host.chose_model();
            return Ok(Some(to));
        }
    }
    Ok(None)
}

/// Said when `/connect` changed nothing.
const CONNECTION_UNCHANGED: &str = "connection unchanged";

/// Locks a mutex, recovering the value when a holder panicked.
fn lock_value<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Builds an interactive session.
///
/// Split from the loop so the command surface can report a configuration problem
/// before a terminal is taken over.
pub fn prepare(
    settings: &Settings,
    paths: &Paths,
    workspace: &Utf8Path,
    resume: Option<SessionId>,
) -> Result<SessionConfig> {
    let endpoint = crate::other_provider::endpoint(settings, paths)?;
    let mut config = assemble(settings, paths, workspace, endpoint, None)?;
    config.resume = resume;
    Ok(config)
}

/// Builds a session around an endpoint: a new one, or one that `moved` there.
fn assemble(
    settings: &Settings,
    paths: &Paths,
    workspace: &Utf8Path,
    endpoint: Endpoint,
    moved: Option<parts::Start>,
) -> Result<SessionConfig> {
    // A server that fails once the session runs is told of between turns.
    let late = Notices::default();
    let start = moved.unwrap_or_else(|| {
        let late = Arc::clone(&late);
        parts::Start::Fresh(Box::new(move |warning| lock_value(&late).push(warning)))
    });
    let questions = Arc::new(TerminalQuestions::default());
    let answers: Arc<dyn Answerer> = questions.clone();
    let place = Place {
        host: &crate::hosts::TERMINAL,
        paths,
        workspace,
        questions: Some(answers),
        cancellation: questions.cancellation.clone(),
    };
    Ok(SessionConfig {
        parts: parts::ready(&place, settings, endpoint, start)?,
        accessible: false,
        note: None,
        planning: false,
        spend_limit: None,
        first_prompt: None,
        paths: paths.clone(),
        resume: None,
        workspace: workspace.to_owned(),
        questions,
        late,
        connected: true,
        problem: None,
        wanted: None,
        reload: None,
    })
}

/// Returns the names of advertised tools, in order.
fn tool_names(tools: &[ToolSpec]) -> Vec<&str> {
    tools.iter().map(|tool| tool.name.as_str()).collect()
}

/// Returns the settings an interactive session in `workspace` runs with, and the
/// tools it offers before any server is started.
pub fn advertised(
    settings: &Settings,
    paths: &Paths,
    workspace: &Utf8Path,
) -> Result<(Settings, Vec<ToolSpec>)> {
    let place = Place {
        host: &crate::hosts::TERMINAL,
        paths,
        workspace,
        questions: Some(Arc::new(TerminalQuestions::default())),
        cancellation: Cancellation::new(),
    };
    parts::advertised(&place, settings)
}

#[cfg(test)]
mod send_probe {
    use super::SessionHost;
    #[test]
    fn session_host_can_cross_a_thread() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<SessionHost>();
    }
}

#[cfg(test)]
mod tests {
    use rune_core::error::ErrorCode;
    use rune_policy::decision::Outcome;

    use super::*;
    use crate::session::calls::fit_live_row;
    use crate::session::completing::completion_rows;
    use crate::session::mentions::path_completion_rows;
    use crate::session::prompt_search::history_preview;
    use crate::session::saved::render_entries;
    use crate::session::test_support::test_host;
    use crate::session::viewer::full_transcript_rows;

    #[test]
    fn base64_matches_the_standard_encoding() {
        // The clipboard is decoded by the terminal, so the alphabet and padding
        // have to be exactly the standard ones.
        for (input, expected) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64_encode(input.as_bytes()), expected, "{input:?}");
        }
    }

    #[test]
    fn base64_encodes_multibyte_text_by_its_bytes() {
        // The text is UTF-8 on the wire, so an emoji is four bytes and must not
        // be encoded as one character.
        assert_eq!(base64_encode("é".as_bytes()), "w6k=");
    }

    #[test]
    fn preparing_a_session_without_a_provider_fails_before_the_terminal() {
        let settings = Settings::default();
        let paths = Paths::resolve(Some("/tmp"), None, None, None, Some("/tmp/s"));
        let outcome = prepare(&settings, &paths, Utf8Path::new("/tmp"), None);
        let Err(err) = outcome else {
            panic!("a session started with no provider configured");
        };
        assert_eq!(err.code(), ErrorCode::AuthenticationRequired);
        assert!(
            err.hint().is_some(),
            "the failure does not say how to connect a provider"
        );
    }

    #[test]
    fn an_anthropic_session_presents_its_key_the_way_anthropic_reads_it() {
        // Anthropic refuses a bearer token, so the session has to present its
        // key the way the one-shot runner does.
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let paths = Paths::resolve(Some(root.as_str()), None, None, None, None);
        paths.ensure_roots().expect("roots");
        crate::provider_setup::connect(&paths, "anthropic", "sk-ant-test").expect("credential");

        let settings = Settings {
            provider: rune_core::config::Provider::Anthropic,
            base_url: Some("https://example.invalid".to_owned()),
            model: "claude-test".to_owned(),
            // The published list is not this test's to fetch.
            model_catalog: false,
            ..Settings::default()
        };
        let config =
            prepare(&settings, &paths, Utf8Path::new("/tmp"), None).expect("a session prepares");
        assert_eq!(
            config.parts.endpoint.auth,
            rune_net::transport::AuthStyle::ApiKeyHeader
        );
    }

    #[test]
    fn a_session_runs_with_the_rules_that_ship_with_it() {
        // A session built with an empty rule set resolves every action to the
        // mode default, so in automatic mode nothing is ever allowed and each
        // call comes back as an uncollected approval. The rules a session runs
        // with must be the ones a fresh install describes.
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let paths = Paths::resolve(Some(root.as_str()), None, None, None, None);
        paths.ensure_roots().expect("roots");

        let provider = rune_core::config::parse_provider("chat_completions");
        crate::provider_setup::connect(&paths, provider.as_str(), "sk-test").expect("credential");

        let settings = Settings {
            provider,
            base_url: Some("https://example.invalid/v1".to_owned()),
            model: "test-model".to_owned(),
            ..Settings::default()
        };

        let config =
            prepare(&settings, &paths, Utf8Path::new("/tmp"), None).expect("a session prepares");

        assert!(
            !config.parts.rules.rules().is_empty(),
            "the session runs without any rules, so every action falls to the mode default"
        );
        assert_eq!(
            config
                .parts
                .rules
                .evaluate("glob_files", "*.md", Outcome::Ask)
                .outcome,
            Outcome::Allow,
            "a read tool would ask for approval it never gets"
        );
        // A fresh session searches freely and asks before a fetch.
        assert_eq!(
            config
                .parts
                .rules
                .evaluate("web_fetch", "https://example.com", Outcome::Allow)
                .outcome,
            Outcome::Ask,
            "a fetch ran without a question"
        );
        assert_eq!(
            config
                .parts
                .rules
                .evaluate("web_search", "release notes", Outcome::Deny)
                .outcome,
            Outcome::Allow,
            "a search was not offered by default"
        );
        // Turning the web tools off refuses both.
        let off = Settings {
            web_tools: false,
            ..settings.clone()
        };
        let off_config =
            prepare(&off, &paths, Utf8Path::new("/tmp"), None).expect("a session prepares");
        for tool in ["web_fetch", "web_search"] {
            assert_eq!(
                off_config
                    .parts
                    .rules
                    .evaluate(tool, "https://example.com", Outcome::Allow)
                    .outcome,
                Outcome::Deny,
                "{tool} was allowed with the web tools off"
            );
        }
    }

    #[test]
    fn ascii_session_covers_status_menus_streaming_and_transcript() {
        let commands = command_candidates(&[]);
        let mut host = test_host();
        let mut settings = Settings::default();
        let launch =
            crate::cli::parse(vec![std::ffi::OsString::from("--ascii")], false).expect("parse");
        crate::cli::apply_to_settings(&launch, &mut settings);
        host.ascii = settings.ascii;
        host.screen
            .width
            .store(12, std::sync::atomic::Ordering::Relaxed);
        let text = "```rust\n    abcdefghijklmnop\n```";
        host.stream.text.lock().expect("streaming").answer = text.to_owned();
        assert!(host.status_line(100).is_ascii());
        for theme in [Theme::no_color(), Theme::dark(), Theme::high_contrast()] {
            for depth in ColorDepth::ALL {
                host.theme = Mutex::new(theme.clone());
                host.depth = depth;
                assert!(host.status_line(100).is_ascii());
                let look = host.menu_look();
                let rows = completion_rows(&commands, "/", 0, &look, 8);
                assert!(rows.iter().all(|row| row.is_ascii()));
                let paths = crate::path_completion::Paths {
                    // The values are content, while the selection is a decoration.
                    range: 0..0,
                    matches: vec!["one".to_owned(), "two".to_owned()],
                };
                let rows = path_completion_rows(&paths, 0, &look, 8);
                assert!(rows.iter().all(|row| row.is_ascii()));
            }
        }
        host.theme = Mutex::new(Theme::no_color());
        let streaming = host.streaming_rows();
        let entries = [Entry::assistant(text), Entry::tool("read_file\none\ntwo")];
        let settled = render_entries(&entries, &host);
        let live: Vec<String> = render_entries(&entries[..1], &host)
            .into_iter()
            .map(|row| fit_live_row(row, 10, true))
            .collect();
        assert_eq!(streaming, live);
        assert!(streaming.iter().all(|row| row.is_ascii()));
        assert!(streaming.iter().any(|row| row.ends_with('>')));
        assert!(settled.iter().all(|row| row.is_ascii()));
        assert!(settled.iter().any(|row| row == "    abcdefghijklmnop"));
        assert!(
            full_transcript_rows(&entries, 12, host.ascii)
                .iter()
                .all(|row| row.is_ascii())
        );
        assert_eq!(
            history_preview("> first\nsecond\tline", host.ascii),
            "> first / second line"
        );
        assert_eq!(
            history_preview("> 界↵\nsecond", host.ascii),
            "> 界↵ / second"
        );
    }
}

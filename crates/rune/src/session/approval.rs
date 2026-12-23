//! Asking whether a call may run.
//!
//! A call no rule decides goes to the reviewer or to the user. The thread that
//! reads the keyboard draws the question and sends the answer back to the thread
//! that waits with the call.

use std::io::Write as _;
use std::sync::{Arc, Mutex, mpsc};

use camino::Utf8Path;
use rune_agent::turn::Host;
use rune_core::config::PermissionMode;
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_policy::approval::{ApprovalOutcome, Grants, SessionGrant};
use rune_policy::decision::Outcome;
use rune_session::usage::now_ms;
use rune_term::footer::UiState;
use rune_term::input::KeyAction;
use rune_term::theme::{ColorDepth, Slot, Theme};
use rune_term::transcript;
use rune_tools::contract::ToolOutput;

use super::calls::edit_hunks;
use super::permissions::lock_rules;
use super::pickers::draw_field;
use super::screen::{LockedSink, RowKind};
use super::text::{escape_controls, styled};
use super::{SessionHost, hosts, lock_value};
use crate::auto_review::{Left, OpenCall};

/// The approval being asked for, and those given for the session.
#[derive(Default)]
pub(super) struct Approvals {
    /// Set once the session has asked to allow the network after a command
    /// failed without it, so it never asks twice.
    network_asked: std::sync::atomic::AtomicBool,
    /// Attached only while a terminal input loop can collect an answer.
    pub(super) requests: Mutex<Option<mpsc::Sender<ApprovalRequest>>>,
    /// The change an edit awaiting a decision would make, for its prompt.
    pub(super) preview: Mutex<Vec<String>>,
    /// Where a command awaiting a decision would run, for its prompt.
    pub(super) cwd: Mutex<Option<String>>,
    /// The hint row's text while an approval is open.
    pub(super) hint: Mutex<Option<&'static str>>,
    /// Exact actions approved for the rest of this session.
    pub(super) grants: Mutex<Grants>,
    /// Whether the command being decided is one the user typed.
    pub(super) typed_command: std::sync::atomic::AtomicBool,
}

/// One call waiting for the input thread's answer.
pub(super) struct ApprovalRequest {
    pub(super) tool: String,
    pub(super) target: String,
    pub(super) reason: String,
    /// Whether the answer may be remembered for the session. Never true for an
    /// action that destroys data or publishes.
    pub(super) rememberable: bool,
    /// The rule an "always allow in this project" answer saves, when one may be
    /// saved: never for an action that is not rememberable.
    pub(super) project_pattern: Option<String>,
    /// What the call would change, drawn under the scope, for an edit.
    pub(super) preview: Vec<String>,
    /// A question shown above the request, for one the session asks itself.
    pub(super) header: Option<String>,
    /// Where a command would run, for a shell request.
    pub(super) cwd: Option<String>,
    pub(super) answer: mpsc::SyncSender<ApprovalAnswer>,
}

/// Shows a subagent as waiting for approval until dropped.
struct AgentWaiting(Option<(Arc<crate::agent_board::Board>, u64)>);

impl AgentWaiting {
    fn begin(child: Option<(Arc<crate::agent_board::Board>, u64)>) -> Self {
        if let Some((board, seq)) = &child {
            board.set_waiting(*seq, true);
        }
        Self(child)
    }
}

impl Drop for AgentWaiting {
    fn drop(&mut self) {
        if let Some((board, seq)) = &self.0 {
            board.set_waiting(*seq, false);
        }
    }
}

/// What the user answered to an approval.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) struct ApprovalAnswer {
    /// The decision.
    pub(super) outcome: ApprovalOutcome,
    /// What the user said instead, with a denial.
    pub(super) message: Option<String>,
    /// Whether the user asked for a saved rule.
    always: bool,
}

impl From<ApprovalOutcome> for ApprovalAnswer {
    fn from(outcome: ApprovalOutcome) -> Self {
        Self {
            outcome,
            message: None,
            always: outcome == ApprovalOutcome::AlwaysForProject,
        }
    }
}

/// How a user who is asked too often about reviewed actions decides them all.
const ASK_MODE_HINT: &str = "`/permissions ask` asks you about each one instead";

impl SessionHost {
    /// Where the call being decided works, as an approval shows it.
    pub(super) fn shown_workspace(&self) -> String {
        rune_agent::acting::workspace(Utf8Path::new(&self.workspace)).into_string()
    }

    /// Settles a call by plan mode, the rules, the review of `auto` mode and the
    /// user, in that order.
    pub(super) fn settle(
        &self,
        name: &str,
        target: Option<&str>,
        arguments: &serde_json::Value,
    ) -> (Outcome, String) {
        // Plan mode is enforced here, before any rule or mode, so no rule, mode
        // or approval can let a change through while the session is planning.
        if self.refused_by_plan(name) {
            let decision = rune_policy::decision::Decision::matched(
                Outcome::Deny,
                rune_policy::decision::Layer::Session,
                "plan mode",
            );
            return (decision.outcome, decision.explain());
        }
        let mode = self.mode();
        let (outcome, reason) = crate::mcp::decide_call(
            &lock_rules(&self.rules),
            mode,
            name,
            target,
            self.context.workspace(),
        );
        if outcome != Outcome::Ask {
            return (outcome, reason);
        }

        if mode != PermissionMode::Auto {
            return self.request_approval(name, target.unwrap_or(name), reason);
        }

        // In automatic mode an unresolved action gets one narrow review before
        // it costs a person's attention. A clear runs it; anything else is put
        // to the user, who can see more than a reviewer can.
        let rules = lock_rules(&self.rules).clone();
        // As the call would run, with the network the session has by now.
        let copy = rune_agent::acting::context();
        let in_copy = copy.is_some();
        let context = copy.unwrap_or_else(|| self.context());
        let call = OpenCall {
            tool: name,
            target,
            arguments,
            rules: &rules,
            registry: &self.registry,
            context: &context,
            paths: self.usage_paths.as_ref(),
            // A command typed between turns belongs to none that undo could
            // take back without the rest of it.
            keeper: if self
                .approvals
                .typed_command
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                Err("undo covers what the agent does, not a command you type")
            } else if in_copy && self.undo.checkpoints.is_some() {
                Ok(&crate::subagent::InCopy)
            } else {
                Ok(self)
            },
        };
        let action = call.label();
        // An answer the user already gave for the session is not reviewed.
        let granted = self
            .approvals
            .grants
            .lock()
            .is_ok_and(|grants| grants.allows(name, action));
        if granted {
            return self.request_approval(name, action, reason);
        }
        let tell = |text: &str| self.commit_notice(text);
        match self
            .review
            .settle_with_user(&call, reason, ASK_MODE_HINT, &tell)
        {
            Left::Run(why) => (Outcome::Allow, why),
            Left::Ask { why, held } => match self.request_approval(name, action, why.clone()) {
                // Nobody is there to ask, so the hold stands.
                (Outcome::Ask, _) if held => (Outcome::Deny, why),
                answered => answered,
            },
        }
    }

    /// Shows this session as waiting for the user until the guard is dropped.
    pub(super) fn asking(&self, question: &str) -> Option<rune_session::live::Waiting> {
        let activity = lock_value(self.recorder.as_ref()?).activity();
        Some(activity.waiting(question, &self.secrets()))
    }

    /// Waits for a terminal answer while allowing cancellation to wake us.
    pub(super) fn request_approval(
        &self,
        tool: &str,
        target: &str,
        reason: String,
    ) -> (Outcome, String) {
        self.request_approval_with(tool, target, reason, None)
    }

    /// [`Self::request_approval`] with a question shown above the request.
    pub(super) fn request_approval_with(
        &self,
        tool: &str,
        target: &str,
        reason: String,
        header: Option<&str>,
    ) -> (Outcome, String) {
        if self
            .approvals
            .grants
            .lock()
            .is_ok_and(|grants| grants.allows(tool, target))
        {
            return (
                Outcome::Allow,
                format!("{reason}; approved earlier in this session"),
            );
        }
        let Some(requests) = self
            .approvals
            .requests
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
        else {
            return (Outcome::Ask, reason);
        };
        // A subagent decides through this session's policy on its own thread,
        // so the prompt names it and its row reads as waiting meanwhile.
        let child = rune_agent::acting::seq().and_then(|seq| {
            let board = self.agent_board()?;
            Some((Arc::clone(board), seq, board.name(seq)?))
        });
        let child_header = child
            .as_ref()
            .map(|(_, _, name)| format!("agent {name} asks:"));
        let header = match (child_header, header) {
            (Some(child), Some(question)) => Some(format!("{child} {question}")),
            (child, question) => child.or_else(|| question.map(str::to_owned)),
        };
        let _waiting = AgentWaiting::begin(child.map(|(board, seq, _)| (board, seq)));
        // A session of lines shows as waiting once it takes the answer.
        let _asking = (!self.accessible)
            .then(|| self.asking(&rune_session::live::approval_question(tool, target)));
        self.notify("approval_needed", &format!("approve {tool}: {target}"));
        let (answer, response) = mpsc::sync_channel(1);
        let rememberable = rememberable(tool, target);
        let request = ApprovalRequest {
            tool: tool.to_owned(),
            target: target.to_owned(),
            reason: reason.clone(),
            rememberable,
            project_pattern: rememberable
                .then(|| rune_policy::approval::project_pattern(tool, target))
                .flatten()
                // Hosts are listed in the configuration, not in a rule.
                .filter(|_| tool != hosts::TOOL),
            preview: self
                .approvals
                .preview
                .lock()
                .map(|mut preview| std::mem::take(&mut *preview))
                .unwrap_or_default(),
            header,
            cwd: lock_value(&self.approvals.cwd).clone(),
            answer,
        };
        if requests.send(request).is_err() {
            return (
                Outcome::Deny,
                format!("{reason}; approval input is unavailable"),
            );
        }
        loop {
            if self.cancellation.is_cancelled() || rune_agent::acting::stopped() {
                return (Outcome::Deny, format!("{reason}; approval was cancelled"));
            }
            let received = response.recv_timeout(rune_term::shell::POLL_INTERVAL);
            let message = received
                .as_ref()
                .ok()
                .and_then(|answer| answer.message.clone());
            let always = received.as_ref().is_ok_and(|answer| answer.always);
            match received.map(|answer| answer.outcome) {
                Ok(ApprovalOutcome::RunOnce) if !self.cancellation.is_cancelled() => {
                    return (Outcome::Allow, format!("{reason}; approved for this call"));
                }
                Ok(ApprovalOutcome::RememberForSession) if !self.cancellation.is_cancelled() => {
                    if let Ok(mut grants) = self.approvals.grants.lock() {
                        grants.insert(SessionGrant::literal(tool, target));
                    }
                    return (
                        Outcome::Allow,
                        format!("{reason}; approved for the rest of this session"),
                    );
                }
                Ok(ApprovalOutcome::AlwaysForProject)
                    if always && !self.cancellation.is_cancelled() =>
                {
                    // A rule that cannot be saved still approves this call.
                    let line = match self.save_project_rule(tool, target) {
                        Ok(_) => None,
                        Err(err) => Some(err.hint().map_or_else(
                            || err.message().to_owned(),
                            |hint| format!("{}\n{hint}", err.message()),
                        )),
                    };
                    if let Some(line) = line {
                        self.checkpoint_notice(line);
                    }
                    return (
                        Outcome::Allow,
                        format!("{reason}; approved for this project"),
                    );
                }
                // Escape cancels the turn before it answers, so a refusal that
                // arrives after a cancel is the cancel, whichever was seen first.
                Ok(_) if self.cancellation.is_cancelled() => {
                    return (Outcome::Deny, format!("{reason}; approval was cancelled"));
                }
                Ok(_) => {
                    return (
                        Outcome::Deny,
                        denial_reason(&reason, tool, message.as_deref()),
                    );
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return (
                        Outcome::Deny,
                        format!("{reason}; approval input was closed"),
                    );
                }
            }
        }
    }

    /// Asks once per session whether commands may use the network, after a
    /// command failed for lack of it. Returns true when the user allowed it,
    /// with the network now on for the rest of the session.
    pub(super) fn allow_network_after(&self, output: &ToolOutput) -> bool {
        use std::sync::atomic::Ordering;
        let attached = self
            .approvals
            .requests
            .lock()
            .is_ok_and(|slot| slot.is_some());
        if !output.text.contains(rune_tools::shell::NETWORK_NOTICE)
            || self.network.load(Ordering::Relaxed)
            || lock_value(&self.endpoint).offline
            || !attached
            || self.approvals.network_asked.swap(true, Ordering::Relaxed)
        {
            return false;
        }
        let _one = self.subagent.as_ref().map(|bridge| bridge.one_decision());
        let (outcome, _) = self.request_approval_with(
            "network",
            "commands in this session",
            "the command failed without network access".to_owned(),
            Some("allow network access for commands in this session? y/n"),
        );
        if outcome != Outcome::Allow {
            return false;
        }
        self.network.store(true, Ordering::Relaxed);
        self.queue_update("Commands now have network access.".to_owned());
        self.checkpoint_notice("shell network: on for this session".to_owned());
        true
    }

    /// Saves an approval as a rule in the user file that allows the same action
    /// in this workspace from now on, and applies it to this session.
    ///
    /// Returns the rule as shown: `allow shell "cargo test *" in {workspace}`.
    /// The rule is never written into the repository.
    fn save_project_rule(&self, tool: &str, target: &str) -> Result<String> {
        let pattern = rune_policy::approval::project_pattern(tool, target).ok_or_else(|| {
            RuneError::new(
                ErrorCode::InvalidField,
                format!("could not save the rule: no rule may be saved for `{target}`"),
            )
        })?;
        let workspace = self.rule_workspace();
        let path = self.user_config_file().ok_or_else(|| {
            RuneError::new(
                ErrorCode::InvalidConfiguration,
                "could not save the rule: there is no user configuration file",
            )
        })?;
        let rule = rune_core::config::ConfiguredRule {
            tool: tool.to_owned(),
            pattern: pattern.clone(),
            decision: rune_core::config::RuleDecision::Allow,
            workspace: Some(workspace.clone()),
            saved: Some(today()),
        };
        let block = project_rule_block(&rule);
        rune_policy::settings::update(&path, |old| {
            let text = format!("{}{block}", old.unwrap_or_default());
            toml::from_str::<rune_core::config::UserConfig>(&text).map_err(|_| {
                RuneError::new(
                    ErrorCode::InvalidConfiguration,
                    format!(
                        "could not save the rule: {path} cannot be extended automatically; add it by hand"
                    ),
                )
                .with_hint(block.trim().to_owned())
            })?;
            Ok(text)
        })?;
        lock_value(&self.rules).push(rune_policy::rules::Rule::allow(
            tool,
            pattern.clone(),
            rune_policy::decision::Layer::User,
        ));
        lock_value(&self.user_rules).push(rule);
        self.checkpoint_notice(format!(
            "saved: allow {tool} \"{pattern}\" in this project ({path})"
        ));
        Ok(project_rule_text(tool, &pattern, &workspace))
    }
}

/// Asks for a decision, with the window title saying the user is needed.
pub(super) fn collect_approval(
    request: &ApprovalRequest,
    host: &SessionHost,
    reader: &mut rune_term::input::KeyReader,
) -> ApprovalAnswer {
    host.set_title_state("waiting for you");
    host.set_progress(4);
    host.notify_unfocused(
        reader.focus(),
        host.turn_elapsed(),
        &format!("waiting for approval: {}", request.tool),
    );
    let answer = collect_approval_inner(request, host, reader);
    reader.set_context(rune_term::keys::Context::Menu);
    lock_value(&host.approvals.hint).take();
    host.set_title_state("working");
    host.set_progress(3);
    answer
}

/// How long a new approval or question ignores keys, so keys typed for
/// something else cannot answer it.
pub(super) const APPROVAL_QUARANTINE: std::time::Duration = std::time::Duration::from_millis(300);

/// The one-key approval menu: the rows offered and the highlight, which is
/// shown only once an arrow was pressed.
#[derive(Clone, Debug)]
struct ApprovalMenu {
    /// Action id, text and outcome of each row, top first.
    rows: Vec<(&'static str, &'static str, ApprovalOutcome)>,
    /// The highlighted row, once an arrow was pressed.
    highlight: Option<usize>,
    /// Whether running the action needs Enter after `y`: a command that
    /// changes things beyond undoing, such as a deletion or a push.
    confirm: bool,
}

impl ApprovalMenu {
    /// The rows a request offers.
    fn for_request(request: &ApprovalRequest) -> Self {
        let mut rows = vec![("approve_once", "run once", ApprovalOutcome::RunOnce)];
        if request.rememberable {
            rows.push((
                "approve_session",
                "allow for this session",
                ApprovalOutcome::RememberForSession,
            ));
        }
        if request.project_pattern.is_some() {
            rows.push((
                "approve_always",
                "always allow in this project",
                ApprovalOutcome::AlwaysForProject,
            ));
        }
        rows.push(("deny", "deny", ApprovalOutcome::Deny));
        rows.push((
            "deny_with_message",
            "deny and say what to do instead",
            ApprovalOutcome::Deny,
        ));
        Self {
            rows,
            highlight: None,
            confirm: !request.rememberable && names_command(&request.tool),
        }
    }

    /// The row the highlight starts on.
    fn deny_row(&self) -> usize {
        self.rows
            .iter()
            .position(|(id, _, _)| *id == "deny")
            .unwrap_or_default()
    }

    /// The outcome of an action, when its row is offered.
    fn by_id(&self, id: &str) -> Option<ApprovalOutcome> {
        self.rows
            .iter()
            .find(|(shown, _, _)| *shown == id)
            .map(|(_, _, outcome)| *outcome)
    }

    /// The hint row's text.
    fn hint(&self) -> &'static str {
        if self.confirm {
            "y then enter runs it   n deny   tab comment"
        } else if self.by_id("approve_session").is_some() {
            "y once   a session   n deny   tab comment"
        } else {
            "y once   n deny   tab comment"
        }
    }

    /// The menu rows, each led by the first key bound to it, the highlighted
    /// one marked.
    fn lines(
        &self,
        theme: &Theme,
        depth: ColorDepth,
        keymap: &rune_term::keys::Keymap,
    ) -> Vec<String> {
        let accent = theme.sgr(Slot::Accent, depth);
        self.rows
            .iter()
            .enumerate()
            .map(|(index, (id, text, _))| {
                let key = keymap.keys(id).into_iter().next().unwrap_or_default();
                if self.highlight == Some(index) {
                    styled(&accent, &format!("> {key}  {text}"))
                } else {
                    format!("  {key}  {text}")
                }
            })
            .collect()
    }
}

/// What a key does to an approval.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ApprovalStep {
    /// Nothing yet.
    Stay,
    /// The answer.
    Answer(ApprovalOutcome),
    /// A denial that also interrupts the turn.
    Interrupt,
    /// Open the field for what to do instead.
    Comment,
    /// Suspend the session.
    Suspend,
}

/// Maps one key to its effect: the approval actions (`y`, `a`, `p`, `n` or
/// Escape, and Tab by default) answer, Control-C and Control-D deny and
/// interrupt, the arrows move a highlight that Enter confirms, and every
/// other key does nothing.
fn approval_key(key: rune_term::input::ChoiceKey, menu: &mut ApprovalMenu) -> ApprovalStep {
    use rune_term::input::ChoiceKey;
    match key {
        ChoiceKey::Bound("deny_with_message") => ApprovalStep::Comment,
        ChoiceKey::Bound(id) => menu
            .by_id(id)
            .map_or(ApprovalStep::Stay, ApprovalStep::Answer),
        ChoiceKey::Char(_) => ApprovalStep::Stay,
        ChoiceKey::Action(KeyAction::Cancel | KeyAction::Interrupt) => ApprovalStep::Interrupt,
        ChoiceKey::Action(KeyAction::Suspend) => ApprovalStep::Suspend,
        ChoiceKey::Action(arrow @ (KeyAction::Up | KeyAction::Down)) => {
            let last = menu.rows.len().saturating_sub(1);
            menu.highlight = Some(match (menu.highlight, arrow) {
                (None, _) => menu.deny_row(),
                (Some(row), KeyAction::Up) => row.saturating_sub(1),
                (Some(row), _) => row.saturating_add(1).min(last),
            });
            ApprovalStep::Stay
        }
        ChoiceKey::Action(KeyAction::Submit) => menu
            .highlight
            .and_then(|row| menu.rows.get(row))
            .map_or(ApprovalStep::Stay, |(id, _, outcome)| {
                if *id == "deny_with_message" {
                    ApprovalStep::Comment
                } else {
                    ApprovalStep::Answer(*outcome)
                }
            }),
        ChoiceKey::Action(_) => ApprovalStep::Stay,
    }
}

/// The hint row while an action that cannot be remembered waits for Enter.
const CONFIRM_HINT: &str = "enter runs it   n deny";

/// What a key means for an action whose approval cannot be remembered, such
/// as one that destroys data: `y` (or Enter on the highlighted row) arms it,
/// and only a following Enter runs it. A repeated `y` does nothing, so a held
/// key never approves; any other key acts as usual and disarms.
fn confirmed_key(
    armed: &mut bool,
    key: rune_term::input::ChoiceKey,
    menu: &mut ApprovalMenu,
) -> ApprovalStep {
    use rune_term::input::ChoiceKey;
    if *armed {
        match key {
            ChoiceKey::Action(KeyAction::Submit) => {
                return ApprovalStep::Answer(ApprovalOutcome::RunOnce);
            }
            ChoiceKey::Bound("approve_once") => return ApprovalStep::Stay,
            _ => *armed = false,
        }
    }
    match approval_key(key, menu) {
        ApprovalStep::Answer(ApprovalOutcome::RunOnce) => {
            *armed = true;
            ApprovalStep::Stay
        }
        other => other,
    }
}

/// The activity line while a denial's message is typed.
const COMMENT_TITLE: &str = "tell the model what to do instead (enter sends, esc goes back)";

/// The hint row while a denial's message is typed.
pub(super) const COMMENT_HINT: &str = "enter send   esc back";

/// How the message field for a denial ended.
#[derive(Clone, PartialEq, Eq, Debug)]
enum Comment {
    /// The message to send with the denial.
    Sent(String),
    /// Back to the approval menu.
    Back,
    /// Deny and interrupt the turn.
    Interrupt,
}

/// Edits a one-line message for a denial in a composer of its own, so the
/// draft being written for the turn is left as it was.
fn approval_comment(host: &SessionHost, reader: &mut rune_term::input::KeyReader) -> Comment {
    // The field is edited like a draft, so the approval keys do not apply.
    reader.set_context(rune_term::keys::Context::Editor);
    let comment = reader.with_temporary_line(|field| {
        loop {
            if host.cancellation.is_cancelled() {
                return Comment::Interrupt;
            }
            let (rows, caret) = transcript::render_draft_at(
                rune_term::shell::prompt(),
                field.line(),
                field.column(),
                usize::from(host.width()),
            );
            if draw_field(host, COMMENT_TITLE, &rows, caret).is_err() {
                return Comment::Back;
            }
            match field.poll_key(rune_term::shell::POLL_INTERVAL) {
                Some(KeyAction::Submit) => {
                    let text = field.line().trim().to_owned();
                    if !text.is_empty() {
                        return Comment::Sent(text);
                    }
                }
                Some(KeyAction::Escape) => return Comment::Back,
                Some(KeyAction::Cancel | KeyAction::Interrupt) => return Comment::Interrupt,
                Some(KeyAction::Suspend) => rune_term::modes::suspend(),
                Some(_) | None => {}
            }
        }
    });
    reader.set_context(rune_term::keys::Context::Approval);
    comment
}

/// What the model is told an approval denial was about.
fn denied_action(tool: &str) -> &'static str {
    if tool == "shell" {
        "command"
    } else if FILE_TOOLS.contains(&tool) {
        "change"
    } else {
        "call"
    }
}

/// The reason a denial reports to the model, with what the user said.
fn denial_reason(reason: &str, tool: &str, message: Option<&str>) -> String {
    let action = denied_action(tool);
    match message {
        Some(message) => {
            format!("{reason}; the user denied this {action} and said: {message}")
        }
        None => format!("{reason}; the user denied this {action}"),
    }
}

/// The row committed after a denial: what the user said, or that it was denied.
pub(super) fn denial_row(message: Option<&str>) -> String {
    message.map_or_else(
        || "denied".to_owned(),
        |message| format!("denied: {message}"),
    )
}

/// A saved rule as the user is shown it: `allow shell "cargo test *" in /w`.
fn project_rule_text(tool: &str, pattern: &str, workspace: &Utf8Path) -> String {
    format!("allow {tool} \"{pattern}\" in {workspace}")
}

/// The question asked before a rule is saved.
const SAVE_RULE_QUESTION: &str = "save this rule to your user configuration?";

/// The rows under the save question: the rule, then the two answers.
fn save_rule_rows(rule: &str) -> Vec<String> {
    vec![
        format!("  {rule}"),
        String::new(),
        "  y  yes".to_owned(),
        "  n  no".to_owned(),
    ]
}

/// Shows the rule an "always allow" answer would save and asks before saving
/// it. Returns true for yes; no and Escape go back to the approval menu.
fn confirm_rule(host: &SessionHost, reader: &mut rune_term::input::KeyReader, rule: &str) -> bool {
    use rune_term::input::ChoiceKey;
    *lock_value(&host.approvals.hint) = Some("y yes   n no");
    // A yes or no question, so the approval keys do not apply.
    reader.set_context(rune_term::keys::Context::Menu);
    let rows = save_rule_rows(rule);
    let mut paced = false;
    let saved = loop {
        if host.cancellation.is_cancelled()
            || draw_choice(host, SAVE_RULE_QUESTION, &rows, &[], paced).is_err()
        {
            break false;
        }
        paced = true;
        match reader.poll_choice_key(rune_term::shell::POLL_INTERVAL) {
            Some(ChoiceKey::Char('y')) => break true,
            Some(ChoiceKey::Char('n') | ChoiceKey::Action(KeyAction::Escape)) => break false,
            Some(ChoiceKey::Action(KeyAction::Cancel | KeyAction::Interrupt)) => {
                host.interrupt();
                break false;
            }
            _ => {}
        }
    };
    reader.set_context(rune_term::keys::Context::Approval);
    saved
}

/// Shows the complete request in scrollback, then waits for a one-key answer.
///
/// Keys already waiting are dropped and keys in the first moments after the
/// request appears are ignored, so type-ahead never approves anything.
fn collect_approval_inner(
    request: &ApprovalRequest,
    host: &SessionHost,
    reader: &mut rune_term::input::KeyReader,
) -> ApprovalAnswer {
    let mut menu = ApprovalMenu::for_request(request);
    *lock_value(&host.approvals.hint) = Some(menu.hint());
    reader.set_context(rune_term::keys::Context::Approval);
    reader.discard_pending();
    host.refresh_size();
    let mut lines = approval_lines(request, usize::from(host.width()));
    if !request.rememberable {
        let warning = host.theme().sgr(Slot::Warning, host.depth);
        if let Some(first) = lines.iter_mut().find(|line| line.starts_with("warning: ")) {
            *first = styled(&warning, first);
        }
    }
    let lines = host.spaced(RowKind::Notice, &lines);
    let rows = menu.lines(&host.theme(), host.depth, reader.keymap());
    if draw_choice(host, "permission required", &rows, &lines, false).is_err() {
        return ApprovalOutcome::Deny.into();
    }
    let opened = std::time::Instant::now();
    // An action that cannot be remembered runs only after Enter confirms it.
    let mut armed = false;
    loop {
        if host.cancellation.is_cancelled() {
            return ApprovalOutcome::Deny.into();
        }
        let key = reader.poll_choice_key(rune_term::shell::POLL_INTERVAL);
        let idle = key.is_none();
        if let Some(key) = key
            && opened.elapsed() >= APPROVAL_QUARANTINE
        {
            let step = if menu.confirm {
                let step = confirmed_key(&mut armed, key, &mut menu);
                *lock_value(&host.approvals.hint) =
                    Some(if armed { CONFIRM_HINT } else { menu.hint() });
                step
            } else {
                approval_key(key, &mut menu)
            };
            match step {
                ApprovalStep::Stay => {}
                ApprovalStep::Answer(ApprovalOutcome::AlwaysForProject) => {
                    if let Some(pattern) = &request.project_pattern {
                        let rule =
                            project_rule_text(&request.tool, pattern, &host.rule_workspace());
                        if confirm_rule(host, reader, &rule) {
                            return ApprovalOutcome::AlwaysForProject.into();
                        }
                        *lock_value(&host.approvals.hint) = Some(menu.hint());
                        let rows = menu.lines(&host.theme(), host.depth, reader.keymap());
                        if draw_choice(host, "permission required", &rows, &[], false).is_err() {
                            return ApprovalOutcome::Deny.into();
                        }
                    }
                }
                ApprovalStep::Answer(outcome) => return outcome.into(),
                ApprovalStep::Interrupt => {
                    host.interrupt();
                    return ApprovalOutcome::Deny.into();
                }
                ApprovalStep::Suspend => rune_term::modes::suspend(),
                ApprovalStep::Comment => {
                    *lock_value(&host.approvals.hint) = Some(COMMENT_HINT);
                    let typed = approval_comment(host, reader);
                    *lock_value(&host.approvals.hint) = Some(menu.hint());
                    match typed {
                        Comment::Sent(message) => {
                            return ApprovalAnswer {
                                outcome: ApprovalOutcome::Deny,
                                message: Some(message),
                                always: false,
                            };
                        }
                        Comment::Back => {}
                        Comment::Interrupt => {
                            host.interrupt();
                            return ApprovalOutcome::Deny.into();
                        }
                    }
                }
            }
        }
        let rows = menu.lines(&host.theme(), host.depth, reader.keymap());
        // Also refreshes dimensions when no input arrives.
        if draw_choice(host, "permission required", &rows, &[], idle).is_err() {
            return ApprovalOutcome::Deny.into();
        }
    }
}

/// Today's date, `YYYY-MM-DD` in UTC.
fn today() -> String {
    jiff::Timestamp::from_millisecond(now_ms())
        .ok()
        .map(|at| at.strftime("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

/// The `[[permission.rules]]` block appended to the user file for a saved
/// rule, starting with an empty line.
fn project_rule_block(rule: &rune_core::config::ConfiguredRule) -> String {
    let quote = |text: &str| toml::Value::String(text.to_owned()).to_string();
    let mut block = format!(
        "\n[[permission.rules]]\ntool = {}\nmatch = {}\ndecision = {}\n",
        quote(&rule.tool),
        quote(&rule.pattern),
        quote(rule.decision.as_str()),
    );
    if let Some(workspace) = &rule.workspace {
        block.push_str("workspace = ");
        block.push_str(&quote(workspace.as_str()));
        block.push('\n');
    }
    if let Some(saved) = &rule.saved {
        block.push_str("saved = ");
        block.push_str(&quote(saved));
        block.push('\n');
    }
    block
}

/// Returns true when an approval may be remembered for the session.
///
/// A command that destroys data or publishes is approved one run at a time,
/// and so is reaching a private network address or leaving the sandbox.
fn rememberable(tool: &str, target: &str) -> bool {
    if matches!(
        tool,
        "web_fetch_private" | "network" | rune_tools::shell::OUTSIDE_SANDBOX
    ) {
        return false;
    }
    // Every command the line runs is read, a script handed to a shell
    // included, so a destructive command after a harmless one is seen,
    // whichever shell the host runs the line in.
    tool != "shell" || crate::auto_review::needs_a_person(target).is_none()
}

/// Tools whose target is a path they would change.
const FILE_TOOLS: &[&str] = &[
    "write_file",
    "edit_file",
    "apply_patch",
    "rename_file",
    "create_directory",
];

/// The reason a policy gives when nothing more specific applies; it is not
/// repeated under a request.
const PLAIN_APPROVAL_REASON: &str = "requires approval";

/// Whether the target of an approval for `tool` is a command line.
fn names_command(tool: &str) -> bool {
    matches!(tool, "shell" | rune_tools::shell::OUTSIDE_SANDBOX)
}

/// The request as committed above the menu. Control characters are shown
/// escaped, so what is on screen is what would run; the approved scope is the
/// original text.
pub(super) fn approval_lines(request: &ApprovalRequest, width: usize) -> Vec<String> {
    let width = width.max(1);
    let escape = |text: &str| escape_controls(text);
    let label = if request.rememberable {
        ""
    } else {
        "warning: "
    };
    let mut lines: Vec<String> = request
        .header
        .iter()
        .flat_map(|header| rune_term::width::wrap(header, width))
        .collect();
    if names_command(&request.tool) {
        lines.extend(rune_term::width::wrap(
            &format!("{label}shell wants to run:"),
            width,
        ));
        let rows = rune_term::width::wrap(&escape(&request.target), width.saturating_sub(4).max(1));
        for (index, row) in rows.into_iter().enumerate() {
            let indent = if index == 0 { "  " } else { "    " };
            lines.push(format!("{indent}{row}"));
        }
        if let Some(cwd) = &request.cwd {
            lines.extend(rune_term::width::wrap(
                &format!("  in {}", escape(cwd)),
                width,
            ));
        }
    } else {
        let verb = if FILE_TOOLS.contains(&request.tool.as_str()) {
            "change"
        } else {
            "use"
        };
        lines.extend(rune_term::width::wrap(
            &format!(
                "{label}{} wants to {verb} {}:",
                escape(&request.tool),
                escape(&request.target)
            ),
            width,
        ));
    }
    if request.reason.trim() != PLAIN_APPROVAL_REASON {
        lines.extend(rune_term::width::wrap(
            &format!("  why: {}", escape(&request.reason)),
            width,
        ));
    }
    lines.extend(request.preview.iter().cloned());
    lines
}

/// Uses the session renderer and reports if the choice cannot be displayed.
///
/// A `paced` redraw that would change nothing on screen writes nothing.
pub(super) fn draw_choice(
    host: &SessionHost,
    title: &str,
    menu: &[String],
    settled: &[String],
    paced: bool,
) -> Result<()> {
    let _frame = host
        .screen
        .frame
        .lock()
        .map_err(|_| RuneError::new(ErrorCode::Internal, "the frame lock was poisoned"))?;
    let out = host
        .screen
        .live_out
        .lock()
        .ok()
        .and_then(|slot| slot.clone())
        .ok_or_else(|| RuneError::new(ErrorCode::InputRequired, "choice output is unavailable"))?;
    let painted = host.paint_in(
        Some(UiState::Approval),
        settled,
        Some(title),
        &[],
        &[],
        menu,
        (0, 0),
        paced,
    )?;
    if painted.is_empty() {
        return Ok(());
    }
    let mut sink = LockedSink { stream: out };
    sink.write_all(&painted)?;
    sink.flush()?;
    Ok(())
}

/// Rows an approval prompt shows for a change.
const APPROVAL_PREVIEW_LINES: usize = 20;

/// The largest file an approval diffs against what a write would leave.
const APPROVAL_PREVIEW_BYTES: usize = 256 * 1024;

/// What an approval shows a call would change, in plain text: the diff of an
/// edit, a patch or a write over an existing file, or the head of a new
/// file. A command shows nothing here, since its layout already has it all.
pub(super) fn approval_preview(
    name: &str,
    arguments: &serde_json::Value,
    workspace: &Utf8Path,
    width: usize,
    ascii: bool,
) -> Vec<String> {
    let render = |hunks: &[rune_term::diff::Hunk<'_>]| {
        rune_term::diff::render(
            hunks,
            &rune_term::diff::DiffStyle::plain(),
            Some(APPROVAL_PREVIEW_LINES),
            width,
            ascii,
        )
    };
    match name {
        "edit_file" => render(&edit_hunks(
            &rune_tools::preview::edit_pairs(arguments),
            None,
        )),
        "apply_patch" => {
            let input = arguments
                .get("input")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let Ok(patch) = rune_tools::apply_patch::parse(input) else {
                return Vec::new();
            };
            let pairs = rune_tools::preview::patch_pairs(&patch);
            render(&edit_hunks(&pairs, None))
        }
        "write_file" => write_preview(arguments, workspace, width, ascii),
        _ => Vec::new(),
    }
}

/// A `write_file` preview: the diff against the file it replaces, or the head
/// of a new one.
fn write_preview(
    arguments: &serde_json::Value,
    workspace: &Utf8Path,
    width: usize,
    ascii: bool,
) -> Vec<String> {
    let Some(path) = arguments.get("path").and_then(serde_json::Value::as_str) else {
        return Vec::new();
    };
    let content = arguments
        .get("content")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let count = content.lines().count();
    let not_shown = || vec![format!("new content is {count} lines; diff not shown")];
    if content.len() > APPROVAL_PREVIEW_BYTES {
        return not_shown();
    }
    let target = workspace.join(path);
    // Only files in the workspace are read for a preview, so a write aimed
    // elsewhere never puts that file's lines on screen.
    let inside = target.starts_with(workspace)
        && !Utf8Path::new(path)
            .components()
            .any(|part| part == camino::Utf8Component::ParentDir);
    match std::fs::metadata(&target) {
        Ok(meta)
            if !inside
                || meta.len() > u64::try_from(APPROVAL_PREVIEW_BYTES).unwrap_or(u64::MAX) =>
        {
            not_shown()
        }
        Ok(_) => match std::fs::read_to_string(&target) {
            Ok(current) => rune_term::diff::render(
                &rune_term::diff::hunks(&current, content, 1),
                &rune_term::diff::DiffStyle::plain(),
                Some(APPROVAL_PREVIEW_LINES),
                width,
                ascii,
            ),
            Err(_) => not_shown(),
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let noun = if count == 1 { "line" } else { "lines" };
            std::iter::once(format!("new file, {count} {noun}"))
                .chain(
                    content
                        .lines()
                        .take(APPROVAL_PREVIEW_LINES)
                        .map(|line| format!("+ {}", transcript::sanitize(line))),
                )
                .collect()
        }
        Err(_) => not_shown(),
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::sync::Mutex;

    use camino::Utf8PathBuf;
    use rune_agent::turn::{Event, Host};
    use rune_core::budget::BudgetSet;
    use rune_core::id::SessionId;
    use rune_core::paths::Paths;
    use rune_policy::review::{ReviewOutcome, ReviewRequest, Reviewer};
    use rune_tools::contract::ExecutionContext;

    use super::*;
    use crate::auto_review::AutoReview;
    use crate::session::permissions::set_network;
    use crate::session::screen::LiveSink;
    use crate::session::test_support::{SharedSink, test_host};

    /// A reviewer that answers with whatever it was given. A clear names the
    /// action it was sent, as a real one does.
    struct Scripted(ReviewOutcome);

    impl Reviewer for Scripted {
        fn review(&self, request: &ReviewRequest) -> ReviewOutcome {
            match &self.0 {
                ReviewOutcome::Clear { .. } => ReviewOutcome::Clear {
                    reviewed_action: request.action.clone(),
                },
                other => other.clone(),
            }
        }
    }

    /// Builds a host in automatic mode with the given reviewer.
    fn host_with_reviewer(outcome: ReviewOutcome) -> SessionHost {
        let mut host = test_host();
        *host.mode.get_mut().expect("mode") = PermissionMode::Auto;
        host.review = AutoReview::new(Some(Box::new(Scripted(outcome))), &BudgetSet::new());
        host
    }

    #[test]
    fn an_unresolved_action_is_cleared_by_review_in_automatic_mode() {
        // Automatic mode reviews instead of prompting, so an action the rules
        // do not decide is allowed when the reviewer clears it.
        let host = host_with_reviewer(ReviewOutcome::Clear {
            reviewed_action: String::new(),
        });
        let (outcome, reason) = host.decide("shell", Some("touch /tmp/x"));
        assert_eq!(outcome, Outcome::Allow, "{reason}");
        assert!(reason.contains("cleared by review"), "{reason}");
    }

    #[test]
    fn a_cautioning_review_without_a_person_holds_the_action_with_its_reason() {
        let host = host_with_reviewer(ReviewOutcome::Caution {
            reason: "it writes outside the project".to_owned(),
        });
        let (outcome, reason) = host.decide("shell", Some("touch /tmp/x"));
        assert_eq!(outcome, Outcome::Deny, "{reason}");
        assert_eq!(
            reason,
            "held by the safety reviewer: it writes outside the project"
        );
    }

    /// Answers every approval `host` raises with `outcome`, and returns what
    /// was asked once the host lets go of the channel.
    fn answering(
        host: &SessionHost,
        outcome: ApprovalOutcome,
    ) -> std::thread::JoinHandle<Vec<String>> {
        let (sender, requests) = mpsc::channel::<ApprovalRequest>();
        *host.approvals.requests.lock().expect("slot") = Some(sender);
        std::thread::spawn(move || {
            requests
                .iter()
                .map(|request| {
                    let shown = approval_lines(&request, usize::MAX).join("\n");
                    let _ = request.answer.send(outcome.into());
                    shown
                })
                .collect()
        })
    }

    #[test]
    fn a_held_action_is_put_to_the_user_with_the_reviewers_reason() {
        for (answer, expected) in [
            (ApprovalOutcome::RunOnce, Outcome::Allow),
            (ApprovalOutcome::Deny, Outcome::Deny),
        ] {
            let host = host_with_reviewer(ReviewOutcome::Caution {
                reason: "it writes outside the project".to_owned(),
            });
            let user = answering(&host, answer);
            let (outcome, reason) = host.decide("shell", Some("touch /tmp/x"));
            *host.approvals.requests.lock().expect("slot") = None;
            let asked = user.join().expect("answered");
            assert_eq!(outcome, expected, "{reason}");
            assert_eq!(asked.len(), 1);
            assert!(
                asked[0]
                    .contains("why: held by the safety reviewer: it writes outside the project"),
                "{asked:?}"
            );
        }
    }

    #[test]
    fn a_command_that_destroys_or_publishes_is_put_to_the_user_whatever_a_review_says() {
        let host = host_with_reviewer(ReviewOutcome::Clear {
            reviewed_action: String::new(),
        });
        let user = answering(&host, ApprovalOutcome::Deny);
        for line in ["python gen.py && rm a.txt", "git push", "sudo ls"] {
            assert_eq!(host.decide("shell", Some(line)).0, Outcome::Deny, "{line}");
        }
        *host.approvals.requests.lock().expect("slot") = None;
        let asked = user.join().expect("answered");
        assert_eq!(asked.len(), 3, "each was asked about");
        assert!(
            asked[0].contains("why: `rm a.txt` needs a person's approval"),
            "{asked:?}"
        );
    }

    #[test]
    fn a_reviewer_is_told_the_prompt_and_the_corrections_the_turn_took_in() {
        type Told = (Vec<String>, Vec<String>);
        /// Holds every action and keeps what the user is said to have written, in
        /// earlier turns and in this one.
        struct Recording(Arc<Mutex<Vec<Told>>>);
        impl Reviewer for Recording {
            fn review(&self, request: &ReviewRequest) -> ReviewOutcome {
                let heads = |messages: &[rune_policy::review::Shown]| {
                    messages.iter().map(|text| text.head.clone()).collect()
                };
                self.0.lock().expect("lock").push((
                    heads(&request.earlier_messages),
                    heads(&request.user_messages),
                ));
                ReviewOutcome::Invalid
            }
        }
        let seen = Arc::default();
        let mut host = test_host();
        host.review = AutoReview::new(
            Some(Box::new(Recording(Arc::clone(&seen)))),
            &BudgetSet::new(),
        );
        host.review.begin_turn("first");
        host.decide("shell", Some("touch a"));
        for text in ["taken in", "still waiting"] {
            host.lanes
                .steered
                .lock()
                .expect("lock")
                .push(text.to_owned());
        }
        host.emit(Event::SteeringApplied {
            count: 1,
            boundary: rune_agent::Boundary::Finalizing,
            text: String::new(),
        });
        host.decide("shell", Some("touch b"));
        host.review.begin_turn("second");
        host.decide("shell", Some("touch c"));
        // What was written in one conversation says nothing about the next.
        let home = tempfile::tempdir().expect("home");
        let root = Utf8PathBuf::from_path_buf(home.path().to_owned()).expect("UTF-8");
        let paths = Paths::resolve(Some(root.as_str()), None, None, None, None);
        host.follow_session(&paths, &SessionId::generate(), true);
        host.review.begin_turn("third");
        host.decide("shell", Some("touch d"));
        let told = |earlier: &[&str], now: &[&str]| -> Told {
            let owned = |texts: &[&str]| texts.iter().map(|text| (*text).to_owned()).collect();
            (owned(earlier), owned(now))
        };
        assert_eq!(
            *seen.lock().expect("lock"),
            [
                told(&[], &["first"]),
                told(&[], &["first", "taken in"]),
                told(&["first", "taken in"], &["second"]),
                told(&[], &["third"]),
            ]
        );
    }

    #[test]
    fn an_answer_for_the_session_is_not_reviewed_again() {
        let host = host_with_reviewer(ReviewOutcome::Caution {
            reason: "held".to_owned(),
        });
        let user = answering(&host, ApprovalOutcome::RememberForSession);
        for _ in 0..2 {
            let (outcome, reason) = host.decide("shell", Some("touch /tmp/x"));
            assert_eq!(outcome, Outcome::Allow, "{reason}");
        }
        *host.approvals.requests.lock().expect("slot") = None;
        assert_eq!(user.join().expect("answered").len(), 1);
    }

    #[test]
    fn a_failed_review_asks_the_user_with_a_notice() {
        // An unavailable reviewer is not a judgment about the action, so it
        // neither holds nor approves it: the user is asked, and told why.
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let out: LiveSink = Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes))));
        let host = host_with_reviewer(ReviewOutcome::Unavailable {
            reason: "the reviewer could not be reached".to_owned(),
        });
        *host.screen.live_out.lock().expect("lock") = Some(out);
        let (answers, requests) = mpsc::channel::<ApprovalRequest>();
        *host.approvals.requests.lock().expect("approvals") = Some(answers);
        let user = std::thread::spawn(move || {
            let request = requests.recv().expect("an approval prompt");
            assert_eq!(request.target, "touch /tmp/x");
            request
                .answer
                .send(ApprovalOutcome::RunOnce.into())
                .expect("answered");
        });

        let (outcome, reason) = host.decide("shell", Some("touch /tmp/x"));
        user.join().expect("the prompt was answered");
        assert_eq!(outcome, Outcome::Allow, "{reason}");
        assert!(reason.contains("approved for this call"), "{reason}");

        let mut grid = rune_term::Grid::new(80, 24).expect("grid");
        grid.feed(&bytes.lock().expect("bytes")).expect("feed");
        // The notice wraps at the terminal width, so it is read row by row.
        let text = grid.text();
        for part in [
            "the safety reviewer could not answer (the reviewer could not be reached);",
            "asking you instead",
        ] {
            assert!(text.contains(part), "{text}");
        }
    }

    #[test]
    fn a_failed_review_without_a_person_stays_unresolved() {
        // Nobody to ask leaves the action as unresolved as it was, not denied
        // and not approved.
        let host = host_with_reviewer(ReviewOutcome::Unavailable {
            reason: "the reviewer could not be reached".to_owned(),
        });
        let (outcome, reason) = host.decide("shell", Some("touch /tmp/x"));
        assert_eq!(outcome, Outcome::Ask, "{reason}");
    }

    #[test]
    fn an_allowlisted_action_never_reaches_the_reviewer() {
        // A rule that already decided must not cost a review, or the budget
        // would be spent on the commands that were never in question.
        let host = host_with_reviewer(ReviewOutcome::Caution {
            reason: "should not be consulted".to_owned(),
        });
        let (outcome, reason) = host.decide("read_file", Some("src/main.rs"));
        assert_eq!(outcome, Outcome::Allow, "{reason}");
        assert!(!reason.contains("should not be consulted"), "{reason}");
    }

    #[test]
    fn a_reviewer_is_only_consulted_in_automatic_mode() {
        let mut host = host_with_reviewer(ReviewOutcome::Caution {
            reason: "should not be consulted".to_owned(),
        });
        *host.mode.get_mut().expect("mode") = PermissionMode::FullAccess;
        let (outcome, _) = host.decide("shell", Some("touch /tmp/x"));
        assert_eq!(outcome, Outcome::Allow);
    }

    #[test]
    fn an_unresolved_action_is_never_approved_without_a_decision() {
        // Nothing judged it: no rule allowed it and no reviewer saw it. Whether
        // a person is watching is not a decision, so it stays unresolved.
        let mut host = test_host();
        *host.mode.get_mut().expect("mode") = PermissionMode::Auto;
        let (outcome, reason) = host.decide("shell", Some("touch /tmp/x"));
        assert_eq!(outcome, Outcome::Ask, "{reason}");
    }

    #[test]
    fn private_network_access_requires_a_user_answer_in_every_mode() {
        for mode in [
            PermissionMode::Ask,
            PermissionMode::Auto,
            PermissionMode::FullAccess,
        ] {
            let mut host = host_with_reviewer(ReviewOutcome::Clear {
                reviewed_action: "domain:localhost".to_owned(),
            });
            *host.mode.get_mut().expect("mode") = mode;
            host.rules
                .get_mut()
                .expect("rules")
                .push(rune_policy::rules::Rule::allow(
                    "web_fetch",
                    "*",
                    rune_policy::decision::Layer::User,
                ));
            host.rules
                .get_mut()
                .expect("rules")
                .push(rune_policy::rules::Rule::allow(
                    "*",
                    "*",
                    rune_policy::decision::Layer::User,
                ));
            assert_eq!(
                host.decide("web_fetch", Some("domain:localhost")).0,
                Outcome::Allow
            );
            assert_eq!(
                host.decide_private_network(Some("domain:localhost")).0,
                Outcome::Ask
            );
            let (requests, pending) = mpsc::channel();
            *host.approvals.requests.lock().expect("lock") = Some(requests);
            std::thread::scope(|scope| {
                let worker = scope.spawn(|| {
                    let first = host.decide_private_network(Some("domain:localhost"));
                    let second = host.decide_private_network(Some("domain:localhost"));
                    (first, second)
                });
                let request = pending
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .expect("separate private-network approval");
                assert_eq!(request.tool, "web_fetch_private");
                assert_eq!(request.target, "domain:localhost");
                assert!(request.reason.contains("private-network access"));
                assert!(request.reason.contains("redirects"));
                request
                    .answer
                    .send(ApprovalOutcome::RunOnce.into())
                    .expect("approve once");
                let request = pending
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .expect("approval cannot leak to the next call");
                request
                    .answer
                    .send(ApprovalOutcome::Deny.into())
                    .expect("deny");
                let (first, second) = worker.join().expect("worker");
                assert_eq!(first.0, Outcome::Allow);
                assert_eq!(second.0, Outcome::Deny);
            });
        }
    }

    #[test]
    fn leaving_the_sandbox_is_asked_every_time_in_every_mode() {
        for mode in [
            PermissionMode::Ask,
            PermissionMode::Auto,
            PermissionMode::FullAccess,
        ] {
            let mut host = host_with_reviewer(ReviewOutcome::Clear {
                reviewed_action: "touch x".to_owned(),
            });
            *host.mode.get_mut().expect("mode") = mode;
            for tool in ["*", "shell", rune_tools::shell::OUTSIDE_SANDBOX] {
                host.rules
                    .get_mut()
                    .expect("rules")
                    .push(rune_policy::rules::Rule::allow(
                        tool,
                        "*",
                        rune_policy::decision::Layer::User,
                    ));
            }
            let arguments = serde_json::json!({ "cwd": "sub" });
            let ask = || host.decide_outside_sandbox(Some("touch x"), &arguments);
            // Nobody to ask leaves it open, which the loop does not run.
            assert_eq!(ask().0, Outcome::Ask, "{mode}");
            let (requests, pending) = mpsc::channel();
            *host.approvals.requests.lock().expect("lock") = Some(requests);
            std::thread::scope(|scope| {
                let worker = scope.spawn(|| (ask(), ask()));
                for answer in [ApprovalOutcome::RunOnce, ApprovalOutcome::Deny] {
                    let request = pending
                        .recv_timeout(std::time::Duration::from_secs(20))
                        .expect("a question for each command");
                    assert!(!request.rememberable && request.project_pattern.is_none());
                    let shown = approval_lines(&request, 200).join("\n");
                    for part in [
                        "run this command outside the sandbox?",
                        "shell wants to run:",
                        "touch x",
                        "in sub",
                        "delete any file of yours",
                    ] {
                        assert!(shown.contains(part), "{shown}");
                    }
                    request.answer.send(answer.into()).expect("answer");
                }
                let (first, second) = worker.join().expect("worker");
                assert_eq!(first.0, Outcome::Allow);
                assert_eq!(second.0, Outcome::Deny);
            });
        }
    }

    #[test]
    fn a_refused_host_is_the_users_question_in_every_mode() {
        use rune_tools::hosts::HostAnswer;
        for mode in [PermissionMode::Auto, PermissionMode::FullAccess] {
            let mut host = host_with_reviewer(ReviewOutcome::Clear {
                reviewed_action: "a.test:443".to_owned(),
            });
            *host.mode.get_mut().expect("mode") = mode;
            host.permission_settings.project_network_hosts = vec!["a.test".to_owned()];
            // Nobody to ask is no answer, so a later question is still put.
            assert_eq!(host.ask_about_host("a.test:443"), HostAnswer::Unanswered);
            let (requests, pending) = mpsc::channel();
            *host.approvals.requests.lock().expect("lock") = Some(requests);
            for (answer, expected) in [
                (ApprovalOutcome::Deny, HostAnswer::No),
                (ApprovalOutcome::RunOnce, HostAnswer::Once),
                (ApprovalOutcome::RememberForSession, HostAnswer::Session),
            ] {
                std::thread::scope(|scope| {
                    let worker = scope.spawn(|| host.ask_about_host("a.test:443"));
                    let request = pending
                        .recv_timeout(std::time::Duration::from_secs(20))
                        .expect("a question");
                    // Once or for the session: no rule is offered.
                    assert!(request.rememberable && request.project_pattern.is_none());
                    let shown = approval_lines(&request, 300).join("\n");
                    for part in [
                        "let the command reach this host?",
                        "a.test:443",
                        "which this project's .rune.toml names",
                        "it runs again if you allow it",
                    ] {
                        assert!(shown.contains(part), "{shown}");
                    }
                    request.answer.send(answer.into()).expect("answer");
                    assert_eq!(worker.join().expect("worker"), expected, "{mode}");
                });
            }
        }
        let host = test_host();
        assert_eq!(
            crate::sandbox::project_asks_for(&host.permission_settings, "a.test:443"),
            ""
        );
    }

    #[test]
    fn only_an_explicit_user_private_network_rule_can_grant_access() {
        use rune_policy::decision::Layer;
        use rune_policy::rules::Rule;
        for layer in [
            Layer::Default,
            Layer::Project,
            Layer::User,
            Layer::Session,
            Layer::Grant,
        ] {
            let mut host = test_host();
            *host.mode.get_mut().expect("mode") = PermissionMode::FullAccess;
            host.rules.get_mut().expect("rules").push(Rule::allow(
                "web_fetch_private",
                "domain:localhost",
                layer,
            ));
            let outcome = host.decide_private_network(Some("domain:localhost")).0;
            assert_eq!(
                outcome,
                if layer >= Layer::User {
                    Outcome::Allow
                } else {
                    Outcome::Ask
                }
            );
            assert_eq!(
                host.decide_private_network(Some("domain:other")).0,
                Outcome::Ask
            );
        }
        let mut host = test_host();
        *host.mode.get_mut().expect("mode") = PermissionMode::FullAccess;
        host.rules.get_mut().expect("rules").push(Rule::deny(
            "web_fetch_private",
            "*",
            Layer::User,
        ));
        let (requests, pending) = mpsc::channel();
        *host.approvals.requests.lock().expect("lock") = Some(requests);
        assert_eq!(
            host.decide_private_network(Some("domain:localhost")).0,
            Outcome::Deny
        );
        assert!(
            pending.try_recv().is_err(),
            "denial cannot be overridden by a prompt"
        );
    }

    #[test]
    fn a_terminal_answer_resolves_only_the_displayed_call() {
        let mut host = test_host();
        host.rules
            .get_mut()
            .expect("rules")
            .push(rune_policy::rules::Rule::ask(
                "edit_file",
                "*",
                rune_policy::decision::Layer::Session,
            ));
        let (requests, pending) = mpsc::channel();
        *host.approvals.requests.lock().expect("lock") = Some(requests);
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let first = host.decide("shell", Some("touch AUDIT_SHELL_OK"));
                let second = host.decide("shell", Some("touch AUDIT_SHELL_OK"));
                (first, second)
            });
            let first = pending
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("first approval request");
            assert_eq!(first.tool, "shell");
            assert_eq!(first.target, "touch AUDIT_SHELL_OK");
            assert!(
                approval_lines(&first, 80)
                    .join("\n")
                    .contains(&first.target)
            );
            first
                .answer
                .send(ApprovalOutcome::RunOnce.into())
                .expect("approve once");
            let second = pending
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("the same command needs another approval");
            second
                .answer
                .send(ApprovalOutcome::Deny.into())
                .expect("deny");
            let (first, second) = worker.join().expect("worker");
            assert_eq!(first.0, Outcome::Allow, "{}", first.1);
            assert_eq!(second.0, Outcome::Deny, "{}", second.1);
        });
    }

    #[test]
    fn cancellation_wakes_a_worker_waiting_for_approval() {
        let mut host = test_host();
        host.rules
            .get_mut()
            .expect("rules")
            .push(rune_policy::rules::Rule::ask(
                "edit_file",
                "*",
                rune_policy::decision::Layer::Session,
            ));
        let (requests, pending) = mpsc::channel();
        *host.approvals.requests.lock().expect("lock") = Some(requests);
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| host.decide("shell", Some("touch AUDIT_SHELL_OK")));
            let request = pending
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("approval request");
            host.cancellation.cancel();
            let (answer, reason) = worker.join().expect("worker");
            assert_eq!(answer, Outcome::Deny);
            assert!(reason.contains("cancelled"), "{reason}");
            // An answer given after the cancel reaches nothing: each request
            // has its own reply channel, so it can never approve a later call.
            assert!(
                request
                    .answer
                    .send(ApprovalOutcome::RememberForSession.into())
                    .is_err()
            );
            assert!(
                !host
                    .approvals
                    .grants
                    .lock()
                    .expect("grants")
                    .allows("shell", "touch AUDIT_SHELL_OK")
            );
        });
    }

    #[test]
    fn closed_approval_input_never_allows_a_call() {
        let mut host = test_host();
        host.rules
            .get_mut()
            .expect("rules")
            .push(rune_policy::rules::Rule::ask(
                "edit_file",
                "*",
                rune_policy::decision::Layer::Session,
            ));
        let (requests, pending) = mpsc::channel();
        *host.approvals.requests.lock().expect("lock") = Some(requests);
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| host.decide("shell", Some("touch AUDIT_SHELL_OK")));
            let request = pending
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("approval request");
            drop(request);
            let (answer, reason) = worker.join().expect("worker");
            assert_eq!(answer, Outcome::Deny);
            assert!(reason.contains("closed"), "{reason}");
        });
        drop(pending);
        assert_eq!(
            host.decide("shell", Some("touch AUDIT_SHELL_OK")).0,
            Outcome::Deny
        );
    }

    #[test]
    fn terminal_approval_does_not_override_a_rule_or_approve_without_input() {
        let mut host = test_host();
        host.rules
            .get_mut()
            .expect("rules")
            .push(rune_policy::rules::Rule::ask(
                "edit_file",
                "*",
                rune_policy::decision::Layer::Session,
            ));
        host.rules
            .get_mut()
            .expect("rules")
            .push(rune_policy::rules::Rule::deny(
                "read_file",
                ".env",
                rune_policy::decision::Layer::User,
            ));
        assert_eq!(
            host.decide("shell", Some("touch AUDIT_SHELL_OK")).0,
            Outcome::Ask
        );
        let (requests, pending) = mpsc::channel();
        *host.approvals.requests.lock().expect("lock") = Some(requests);
        assert_eq!(
            host.decide("read_file", Some("src/main.rs")).0,
            Outcome::Allow
        );
        assert_eq!(host.decide("read_file", Some(".env")).0, Outcome::Deny);
        assert!(
            pending.try_recv().is_err(),
            "settled rules must never prompt"
        );
    }

    fn project_rule_host(config: &Utf8Path) -> SessionHost {
        let mut host = test_host();
        host.permission_settings.user_config_path = Some(config.to_owned());
        host.permission_settings.workspace = Some(Utf8PathBuf::from("/work/app"));
        host
    }

    #[test]
    fn saving_a_project_rule_appends_to_the_user_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_owned()).expect("utf8");
        let config = root.join("config.toml");
        let before = "# my settings\ntheme = \"dark\" # keep this\n\n[limits]\n";
        rune_core::paths::write_private(&config, before).expect("config");
        let host = project_rule_host(&config);
        assert_eq!(host.decide("shell", Some("docker ps")).0, Outcome::Ask);

        let shown = host
            .save_project_rule("shell", "docker ps -a")
            .expect("saved");
        assert_eq!(shown, "allow shell \"docker ps *\" in /work/app");
        let after = std::fs::read_to_string(&config).expect("read");
        let (kept, appended) = after.split_at(before.len());
        assert_eq!(kept, before);
        let today = today();
        assert_eq!(
            appended,
            format!(
                "\n[[permission.rules]]\ntool = \"shell\"\nmatch = \"docker ps *\"\n\
                 decision = \"allow\"\nworkspace = \"/work/app\"\nsaved = \"{today}\"\n"
            )
        );
        let parsed: rune_core::config::UserConfig = toml::from_str(&after).expect("parse");
        let rules = parsed.permission.expect("table").rules;
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].saved.as_deref(), Some(today.as_str()));
        // The next identical call is decided by the rule, without a prompt.
        let (outcome, _) = host.decide("shell", Some("docker ps"));
        assert_eq!(outcome, Outcome::Allow);

        // A user file that does not exist yet is created, private.
        let fresh = root.join("fresh.toml");
        let host = project_rule_host(&fresh);
        host.save_project_rule("shell", "cargo fmt --check")
            .expect("saved");
        let text = std::fs::read_to_string(&fresh).expect("created");
        assert!(text.contains("match = \"cargo fmt *\""), "{text}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&fresh)
                .expect("meta")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    fn shell_request(target: &str) -> ApprovalRequest {
        let (answer, _response) = mpsc::sync_channel(1);
        let rememberable = rememberable("shell", target);
        ApprovalRequest {
            tool: "shell".to_owned(),
            target: target.to_owned(),
            reason: "requires approval".to_owned(),
            rememberable,
            project_pattern: rememberable
                .then(|| rune_policy::approval::project_pattern("shell", target))
                .flatten(),
            preview: Vec::new(),
            header: None,
            cwd: Some("/w".to_owned()),
            answer,
        }
    }

    #[test]
    fn the_approval_menu_offers_a_project_rule_only_where_one_is_safe() {
        let keys = |target: &str| -> Vec<&str> {
            ApprovalMenu::for_request(&shell_request(target))
                .rows
                .iter()
                .map(|(key, _, _)| *key)
                .collect()
        };
        assert_eq!(
            keys("docker ps -a"),
            [
                "approve_once",
                "approve_session",
                "approve_always",
                "deny",
                "deny_with_message"
            ]
        );
        assert_eq!(
            ApprovalMenu::for_request(&shell_request("docker ps -a")).by_id("approve_always"),
            Some(ApprovalOutcome::AlwaysForProject)
        );
        // A consequential command is approved one run at a time.
        assert_eq!(
            keys("git push"),
            ["approve_once", "deny", "deny_with_message"]
        );
        // No safe pattern: remembered for the session only.
        assert_eq!(
            keys("docker ps; docker images"),
            [
                "approve_once",
                "approve_session",
                "deny",
                "deny_with_message"
            ]
        );
        let rows = ApprovalMenu::for_request(&shell_request("git push")).lines(
            &Theme::no_color(),
            ColorDepth::Ansi256,
            &rune_term::keys::Keymap::defaults(),
        );
        assert_eq!(
            rows,
            [
                "  y  run once",
                "  n  deny",
                "  tab  deny and say what to do instead"
            ]
        );
    }

    #[test]
    fn approval_keys_map_to_outcomes() {
        use rune_term::input::ChoiceKey;
        let mut menu = ApprovalMenu::for_request(&shell_request("docker ps -a"));
        for (id, expected) in [
            ("approve_once", ApprovalOutcome::RunOnce),
            ("approve_session", ApprovalOutcome::RememberForSession),
            ("approve_always", ApprovalOutcome::AlwaysForProject),
            ("deny", ApprovalOutcome::Deny),
        ] {
            assert_eq!(
                approval_key(ChoiceKey::Bound(id), &mut menu),
                ApprovalStep::Answer(expected)
            );
        }
        // An unbound character, such as `y` moved elsewhere by a key file,
        // does nothing.
        for ignored in ['y', 'Y', 'x', ' ', 'q'] {
            assert_eq!(
                approval_key(ChoiceKey::Char(ignored), &mut menu),
                ApprovalStep::Stay
            );
        }
        for interrupt in [KeyAction::Cancel, KeyAction::Interrupt] {
            assert_eq!(
                approval_key(ChoiceKey::Action(interrupt), &mut menu),
                ApprovalStep::Interrupt
            );
        }
        assert_eq!(
            approval_key(ChoiceKey::Action(KeyAction::ExternalEditor), &mut menu),
            ApprovalStep::Stay
        );
    }

    #[test]
    fn write_file_preview_diffs_an_existing_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_owned()).expect("utf8");
        std::fs::write(root.join("notes.txt"), "one\ntwo\nthree\n").expect("write");
        let arguments = serde_json::json!({ "path": "notes.txt", "content": "one\nTWO\nthree\n" });
        let rows = approval_preview("write_file", &arguments, &root, 80, true);
        let text = rows.join("\n");
        assert!(rows.iter().any(|row| row.contains("- two")), "{text}");
        assert!(rows.iter().any(|row| row.contains("+ TWO")), "{text}");
        assert!(!text.contains('\u{1b}'), "{text}");
        let long: String = (0..60).fold(String::new(), |mut text, n| {
            let _ = writeln!(text, "line {n}");
            text
        });
        let arguments = serde_json::json!({ "path": "notes.txt", "content": long });
        let rows = approval_preview("write_file", &arguments, &root, 80, true);
        assert!(rows.len() <= APPROVAL_PREVIEW_LINES + 1, "{rows:?}");
        assert!(
            rows.last()
                .is_some_and(|row| row.contains("more changed lines")),
            "{rows:?}"
        );
        let huge = "x\n".repeat(APPROVAL_PREVIEW_BYTES);
        let arguments = serde_json::json!({ "path": "notes.txt", "content": huge });
        assert_eq!(
            approval_preview("write_file", &arguments, &root, 80, true),
            [format!(
                "new content is {APPROVAL_PREVIEW_BYTES} lines; diff not shown"
            )]
        );
    }

    #[test]
    fn write_file_preview_shows_the_head_of_a_new_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_owned()).expect("utf8");
        let content: String = (1..=25).fold(String::new(), |mut text, n| {
            let _ = writeln!(text, "row {n}");
            text
        });
        let arguments = serde_json::json!({ "path": "new.txt", "content": content });
        let rows = approval_preview("write_file", &arguments, &root, 80, true);
        assert_eq!(rows[0], "new file, 25 lines");
        assert_eq!(rows[1], "+ row 1");
        assert_eq!(rows.len(), APPROVAL_PREVIEW_LINES + 1);
        assert_eq!(rows.last().map(String::as_str), Some("+ row 20"));
        let patch = serde_json::json!({
            "input": "*** Begin Patch\n*** Update File: a.txt\n@@\n-old\n+new\n*** End Patch\n",
        });
        let rows = approval_preview("apply_patch", &patch, &root, 80, true);
        assert!(rows.iter().any(|row| row.contains("- old")), "{rows:?}");
        assert!(rows.iter().any(|row| row.contains("+ new")), "{rows:?}");
        assert!(
            approval_preview(
                "shell",
                &serde_json::json!({"command": "ls"}),
                &root,
                80,
                true
            )
            .is_empty()
        );
        // An existing file outside the workspace is never read for a preview.
        let inner = root.join("inner");
        std::fs::create_dir(&inner).expect("inner");
        std::fs::write(root.join("secret.txt"), "hidden\n").expect("secret");
        let arguments = serde_json::json!({ "path": "../secret.txt", "content": "a\n" });
        assert_eq!(
            approval_preview("write_file", &arguments, &inner, 80, true),
            ["new content is 1 lines; diff not shown"]
        );
        let arguments = serde_json::json!({ "path": "../fresh.txt", "content": "a\n" });
        assert_eq!(
            approval_preview("write_file", &arguments, &inner, 80, true),
            ["new file, 1 line", "+ a"]
        );
    }

    #[test]
    fn the_save_question_shows_the_exact_rule() {
        let rule = project_rule_text("shell", "cargo test*", Utf8Path::new("/w"));
        assert_eq!(rule, "allow shell \"cargo test*\" in /w");
        assert_eq!(
            save_rule_rows(&rule),
            [
                "  allow shell \"cargo test*\" in /w",
                "",
                "  y  yes",
                "  n  no"
            ]
        );
        let answer = ApprovalAnswer::from(ApprovalOutcome::AlwaysForProject);
        assert!(answer.always);
        assert!(!ApprovalAnswer::from(ApprovalOutcome::RunOnce).always);
        // Chaining has no safe pattern, so `p` is not offered for it.
        let menu = ApprovalMenu::for_request(&shell_request("cargo test && rm -rf x"));
        assert_eq!(menu.by_id("approve_always"), None);
    }

    #[test]
    fn denial_text_carries_the_user_message() {
        use rune_term::input::ChoiceKey;
        assert_eq!(
            denial_reason("requires approval", "shell", Some("use make test instead")),
            "requires approval; the user denied this command and said: use make test instead"
        );
        assert_eq!(
            denial_reason("outside the workspace", "write_file", None),
            "outside the workspace; the user denied this change"
        );
        assert_eq!(
            denial_reason("r", "web_fetch", None),
            "r; the user denied this call"
        );
        assert_eq!(denial_row(Some("no")), "denied: no");
        assert_eq!(denial_row(None), "denied");
        let mut menu = ApprovalMenu::for_request(&shell_request("ls"));
        assert_eq!(
            approval_key(ChoiceKey::Bound("deny_with_message"), &mut menu),
            ApprovalStep::Comment
        );
        // The tab row can also be reached with the arrows.
        for _ in 0..6 {
            let _ = approval_key(ChoiceKey::Action(KeyAction::Down), &mut menu);
        }
        assert_eq!(
            approval_key(ChoiceKey::Action(KeyAction::Submit), &mut menu),
            ApprovalStep::Comment
        );
    }

    #[test]
    fn enter_needs_an_arrow_first() {
        use rune_term::input::ChoiceKey;
        let mut menu = ApprovalMenu::for_request(&shell_request("ls"));
        let enter = ChoiceKey::Action(KeyAction::Submit);
        assert_eq!(approval_key(enter, &mut menu), ApprovalStep::Stay);
        assert_eq!(menu.highlight, None);
        // The first arrow shows the highlight on deny without moving it.
        assert_eq!(
            approval_key(ChoiceKey::Action(KeyAction::Down), &mut menu),
            ApprovalStep::Stay
        );
        assert_eq!(menu.highlight, Some(menu.deny_row()));
        let rows = menu.lines(
            &Theme::no_color(),
            ColorDepth::Ansi256,
            &rune_term::keys::Keymap::defaults(),
        );
        assert!(rows.iter().any(|row| row == "> n  deny"), "{rows:?}");
        assert_eq!(
            approval_key(enter, &mut menu),
            ApprovalStep::Answer(ApprovalOutcome::Deny)
        );
        let mut menu = ApprovalMenu::for_request(&shell_request("ls"));
        for _ in 0..4 {
            let _ = approval_key(ChoiceKey::Action(KeyAction::Up), &mut menu);
        }
        assert_eq!(
            approval_key(enter, &mut menu),
            ApprovalStep::Answer(ApprovalOutcome::RunOnce)
        );
    }

    #[test]
    fn a_is_ignored_when_not_rememberable() {
        use rune_term::input::ChoiceKey;
        let mut menu = ApprovalMenu::for_request(&shell_request("git push origin main"));
        assert_eq!(
            approval_key(ChoiceKey::Char('a'), &mut menu),
            ApprovalStep::Stay
        );
        assert_eq!(
            approval_key(ChoiceKey::Char('p'), &mut menu),
            ApprovalStep::Stay
        );
        // No session choice is offered, and running it takes Enter after y.
        assert_eq!(menu.hint(), "y then enter runs it   n deny   tab comment");
        let offered = ApprovalMenu::for_request(&shell_request("ls"));
        assert_eq!(offered.hint(), "y once   a session   n deny   tab comment");
    }

    #[test]
    fn destructive_actions_get_the_warning_label() {
        let lines = approval_lines(&shell_request("git push origin main"), 80);
        assert_eq!(
            lines,
            [
                "warning: shell wants to run:",
                "  git push origin main",
                "  in /w"
            ]
        );
        let lines = approval_lines(&shell_request("ls -la"), 80);
        assert_eq!(lines, ["shell wants to run:", "  ls -la", "  in /w"]);
        let (answer, _response) = mpsc::sync_channel(1);
        let edit = ApprovalRequest {
            tool: "write_file".to_owned(),
            target: "src/main.rs".to_owned(),
            reason: "outside the workspace".to_owned(),
            rememberable: true,
            project_pattern: None,
            preview: Vec::new(),
            header: None,
            cwd: None,
            answer,
        };
        assert_eq!(
            approval_lines(&edit, 80),
            [
                "write_file wants to change src/main.rs:",
                "  why: outside the workspace"
            ]
        );
    }

    #[test]
    fn an_unextendable_file_is_left_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_owned()).expect("utf8");
        let config = root.join("config.toml");
        let before = "permission = { rules = [] }\n";
        rune_core::paths::write_private(&config, before).expect("config");
        let host = project_rule_host(&config);
        let err = host
            .save_project_rule("shell", "docker ps -a")
            .expect_err("refused");
        assert_eq!(
            err.message(),
            format!(
                "could not save the rule: {config} cannot be extended automatically; add it by hand"
            )
        );
        let hint = err.hint().expect("hint");
        assert!(
            hint.starts_with("[[permission.rules]]\ntool = \"shell\""),
            "{hint}"
        );
        assert!(hint.contains("match = \"docker ps *\""), "{hint}");
        assert_eq!(std::fs::read_to_string(&config).expect("read"), before);
        assert_eq!(host.decide("shell", Some("docker ps")).0, Outcome::Ask);
    }

    #[test]
    fn approval_lines_escape_control_characters() {
        let (answer, _response) = mpsc::sync_channel(1);
        let request = ApprovalRequest {
            tool: "shell".to_owned(),
            target: "printf 'a\\b'\n\t\u{1b}[2J\u{202e}TAIL-END".to_owned(),
            reason: "no rule allows it".to_owned(),
            rememberable: true,
            project_pattern: None,
            preview: Vec::new(),
            header: None,
            cwd: None,
            answer,
        };
        let lines = approval_lines(&request, 80).join("\n");
        assert!(
            lines.contains("\\n\\t\\u{1b}[2J\\u{202e}TAIL-END"),
            "{lines}"
        );
        assert!(lines.contains("a\\\\b"), "{lines}");
        assert!(!lines.contains('\u{1b}'));
        assert!(!lines.contains('"'), "{lines}");
        let narrow = approval_lines(&request, 12);
        assert!(
            narrow
                .iter()
                .all(|line| rune_term::width::str_width(line) <= 12)
        );
        // The whole command is shown, never clipped.
        let joined: String = narrow.iter().map(|line| line.trim_start()).collect();
        assert!(joined.contains("TAIL-END"), "{narrow:?}");
    }

    #[test]
    fn an_approval_prompt_that_cannot_be_displayed_denies() {
        let host = test_host();
        let (answer, _response) = mpsc::sync_channel(1);
        let request = ApprovalRequest {
            tool: "shell".to_owned(),
            target: "touch AUDIT_SHELL_OK".to_owned(),
            reason: "no rule allows it".to_owned(),
            rememberable: true,
            project_pattern: None,
            preview: Vec::new(),
            header: None,
            cwd: None,
            answer,
        };
        let mut reader = rune_term::input::KeyReader::new();
        assert_eq!(
            collect_approval(&request, &host, &mut reader).outcome,
            ApprovalOutcome::Deny
        );
    }

    /// A `shell` that fails for lack of network until the context grants it.
    struct NetworkShell;

    impl rune_tools::Tool for NetworkShell {
        fn name(&self) -> &'static str {
            "shell"
        }

        fn description(&self) -> &'static str {
            "Run a fixture command."
        }

        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        fn activity(&self) -> rune_tools::Activity {
            rune_tools::Activity::Execute
        }

        fn call(
            &self,
            _arguments: &serde_json::Value,
            context: &ExecutionContext,
        ) -> Result<ToolOutput> {
            Ok(if context.network {
                ToolOutput::success("ok")
            } else {
                ToolOutput::failure(format!(
                    "curl: (6) Could not resolve host: example.com\n{}",
                    rune_tools::shell::NETWORK_NOTICE
                ))
            })
        }
    }

    /// A host whose `shell` is [`NetworkShell`], with approval input attached.
    fn network_host() -> (SessionHost, mpsc::Receiver<ApprovalRequest>) {
        let mut host = test_host();
        host.registry
            .insert(Box::new(NetworkShell))
            .expect("register");
        let (requests, pending) = mpsc::channel();
        *host.approvals.requests.lock().expect("approvals") = Some(requests);
        (host, pending)
    }

    #[test]
    fn a_network_failure_asks_once_and_reruns() {
        use std::sync::atomic::Ordering;
        let (host, pending) = network_host();
        let arguments = serde_json::json!({"command": "curl https://example.com"});
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| host.execute("shell", &arguments));
            let request = pending
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("the network question");
            assert_eq!(request.tool, "network");
            assert_eq!(request.target, "commands in this session");
            assert_eq!(request.reason, "the command failed without network access");
            assert!(!request.rememberable);
            assert_eq!(request.project_pattern, None);
            assert_eq!(
                request.header.as_deref(),
                Some("allow network access for commands in this session? y/n")
            );
            assert_eq!(
                approval_lines(&request, 80)[0],
                "allow network access for commands in this session? y/n"
            );
            request
                .answer
                .send(ApprovalOutcome::RunOnce.into())
                .expect("allow");
            let output = worker.join().expect("worker").expect("output");
            assert_eq!(output.text, "ok");
            assert!(!output.is_error);
        });
        assert!(host.network.load(Ordering::Relaxed));
        assert_eq!(
            host.take_updates(),
            ["Commands now have network access.".to_owned()]
        );
        // The choice reaches later commands of the session.
        let later = host.execute("shell", &arguments).expect("later");
        assert_eq!(later.text, "ok");
        // A later failure keeps its notice and asks nothing.
        set_network(&host, Some("off"));
        let refused = host.execute("shell", &arguments).expect("refused");
        assert!(
            refused.text.contains(rune_tools::shell::NETWORK_NOTICE),
            "{}",
            refused.text
        );
        assert!(pending.try_recv().is_err(), "asked a second time");
    }

    #[test]
    fn a_refused_network_question_keeps_the_first_output_and_offline_never_asks() {
        use std::sync::atomic::Ordering;
        let (host, pending) = network_host();
        let arguments = serde_json::json!({"command": "curl https://example.com"});
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| host.execute("shell", &arguments));
            let request = pending
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("the network question");
            request
                .answer
                .send(ApprovalOutcome::Deny.into())
                .expect("deny");
            let output = worker.join().expect("worker").expect("output");
            assert!(output.is_error);
            assert!(output.text.contains(rune_tools::shell::NETWORK_NOTICE));
        });
        assert!(!host.network.load(Ordering::Relaxed));
        assert!(host.take_updates().is_empty());
        let again = host.execute("shell", &arguments).expect("again");
        assert!(again.text.contains(rune_tools::shell::NETWORK_NOTICE));
        assert!(pending.try_recv().is_err(), "asked after a no");

        let (offline, pending) = network_host();
        lock_value(&offline.endpoint).offline = true;
        let output = offline.execute("shell", &arguments).expect("offline");
        assert!(output.text.contains(rune_tools::shell::NETWORK_NOTICE));
        assert!(pending.try_recv().is_err(), "asked while offline");

        let (detached, _) = network_host();
        *detached.approvals.requests.lock().expect("approvals") = None;
        let output = detached.execute("shell", &arguments).expect("no input");
        assert!(output.text.contains(rune_tools::shell::NETWORK_NOTICE));
        assert!(!detached.approvals.network_asked.load(Ordering::Relaxed));
    }

    #[test]
    fn an_action_that_cannot_be_remembered_runs_only_after_enter_confirms_it() {
        use rune_term::input::ChoiceKey;
        let request = ApprovalRequest {
            tool: "shell".to_owned(),
            target: "rm -rf build".to_owned(),
            reason: "no rule allows it".to_owned(),
            rememberable: false,
            project_pattern: None,
            preview: Vec::new(),
            header: None,
            cwd: None,
            answer: mpsc::sync_channel(1).0,
        };
        let mut menu = ApprovalMenu::for_request(&request);
        assert!(menu.confirm);
        assert!(menu.hint().starts_with("y then enter runs it"));
        let mut armed = false;
        let yes = ChoiceKey::Bound("approve_once");
        let enter = ChoiceKey::Action(KeyAction::Submit);
        // A held Enter approves nothing, and a held y only arms.
        for key in [enter, enter, yes, yes, yes] {
            assert_eq!(
                confirmed_key(&mut armed, key, &mut menu),
                ApprovalStep::Stay
            );
        }
        assert!(armed);
        assert_eq!(
            confirmed_key(&mut armed, enter, &mut menu),
            ApprovalStep::Answer(ApprovalOutcome::RunOnce)
        );
        // Any other key while armed acts as usual and disarms.
        let mut armed = false;
        let _ = confirmed_key(&mut armed, yes, &mut menu);
        assert_eq!(
            confirmed_key(&mut armed, ChoiceKey::Bound("deny"), &mut menu),
            ApprovalStep::Answer(ApprovalOutcome::Deny)
        );
        assert!(!armed);
    }

    #[test]
    fn only_actions_that_can_be_undone_may_be_remembered() {
        assert!(rememberable("shell", "npm run e2e"));
        assert!(rememberable("write_file", "../outside/notes.txt"));
        assert!(!rememberable("shell", "rm -rf build"));
        assert!(!rememberable("shell", "git push --force"));
        // A destructive command later in the line, or in a script the line
        // hands a shell, is read as well.
        assert!(!rememberable("shell", "ls; rm -rf build"));
        assert!(!rememberable("shell", "cargo test && git push"));
        assert!(!rememberable("shell", "echo ok | sh -c 'rm -rf build'"));
        assert!(rememberable("shell", "cargo build && cargo test"));
        // Writing a file with a redirection can be remembered, so its approval
        // takes one key; the Unix approval test relies on this.
        assert!(rememberable(
            "shell",
            "printf AUDIT_SHELL_OK; printf x >> shell-ran"
        ));
        assert!(!rememberable(
            "shell",
            "Get-ChildItem; Remove-Item -Recurse build"
        ));
        assert!(!rememberable("web_fetch_private", "http://10.0.0.1"));
    }

    #[test]
    fn an_edit_awaiting_approval_shows_the_lines_it_would_change() {
        let mut host = test_host();
        host.rules
            .get_mut()
            .expect("rules")
            .push(rune_policy::rules::Rule::ask(
                "edit_file",
                "*",
                rune_policy::decision::Layer::Session,
            ));
        let (sender, requests) = mpsc::channel::<ApprovalRequest>();
        *host.approvals.requests.lock().expect("slot") = Some(sender);
        let answerer = std::thread::spawn(move || {
            let request = requests
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("the edit asks");
            let lines = approval_lines(&request, 80).join("\n");
            request
                .answer
                .send(ApprovalOutcome::Deny.into())
                .expect("answer");
            lines
        });
        let arguments = serde_json::json!({
            "path": "src/lib.rs",
            "edits": [{"old_string": "a\nold\nb", "new_string": "a\nnew\nb"}],
        });
        let (outcome, _) =
            Host::decide_with_arguments(&host, "edit_file", Some("src/lib.rs"), &arguments);
        assert_eq!(outcome, Outcome::Deny);
        let lines = answerer.join().expect("answered");
        assert!(lines.contains("    - old"), "{lines}");
        assert!(lines.contains("    + new"), "{lines}");
        // Shared lines are context, and the snippet's own numbers are not shown.
        assert!(lines.contains("\n      a\n"), "{lines}");
        assert!(!lines.contains("1 1"), "{lines}");
        assert!(host.approvals.preview.lock().expect("slot").is_empty());
    }

    #[test]
    fn a_remembered_approval_covers_the_same_action_and_nothing_else() {
        let host = test_host();
        let (sender, requests) = mpsc::channel::<ApprovalRequest>();
        *host.approvals.requests.lock().expect("slot") = Some(sender);
        let answerer = std::thread::spawn(move || {
            let request = requests.recv().expect("one request");
            assert!(request.rememberable);
            request
                .answer
                .send(ApprovalOutcome::RememberForSession.into())
                .expect("answer");
        });
        let (outcome, _) = host.request_approval("shell", "npm run e2e", "asked".to_owned());
        assert_eq!(outcome, Outcome::Allow);
        answerer.join().expect("answered");

        // With no way left to ask, only the grant can allow anything.
        *host.approvals.requests.lock().expect("slot") = None;
        let (again, reason) = host.request_approval("shell", "npm run e2e", "asked".to_owned());
        assert_eq!(again, Outcome::Allow);
        assert!(
            reason.contains("approved earlier in this session"),
            "{reason}"
        );
        let (other, _) = host.request_approval("shell", "npm run e2e -- --all", "asked".to_owned());
        assert_eq!(other, Outcome::Ask);
    }
}

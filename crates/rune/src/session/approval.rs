//! Asking whether a call may run.
//!
//! A call no rule decides goes to the reviewer or to the user. The thread that
//! reads the keyboard draws the question and sends the answer back to the thread
//! that waits with the call.

use std::io::Write as _;
use std::sync::{Arc, Mutex};

use camino::Utf8Path;
use rune_agent::turn::Host;
use rune_core::channel;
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
use super::doing::Doing;
use super::permissions::lock_rules;
use super::pickers::draw_field;
use super::screen::{LockedSink, RowKind};
use super::text::{shorten_middle, show_hidden, styled};
use super::{SessionHost, hosts, lock_value};
use crate::auto_review::{Left, OpenCall};

/// The approval being asked for, and those given for the session.
#[derive(Default)]
pub(super) struct Approvals {
    /// Set once the session has asked to allow the network after a command
    /// failed without it, so it never asks twice.
    network_asked: std::sync::atomic::AtomicBool,
    /// Attached only while a terminal input loop can collect an answer.
    pub(super) requests: Mutex<Option<channel::Sender<ApprovalRequest>>>,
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
    pub(super) answer: channel::Sender<ApprovalAnswer>,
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

/// Why undo cannot take back a call, as the policy says it.
pub(super) const NO_CHECKPOINTS: &str = "this session has no checkpoints";

/// What a command does whose subcommand destroys something or publishes it.
fn what_a_subcommand_does(command: &str) -> &'static str {
    let mut words = command.split_whitespace();
    let program = words.next().unwrap_or_default();
    let program = program.rsplit(['/', '\\']).next().unwrap_or(program);
    let has = |wanted: &str| words.clone().any(|word| word == wanted);
    match program.trim_end_matches(".exe") {
        "git" if has("push") => "publishes your commits",
        "git" if has("clean") => "deletes files that git does not keep",
        "git" if has("reset") => "throws away changes that are not committed",
        "git" => "rewrites the history",
        "docker" | "podman" => "publishes an image",
        "kubectl" => "deletes what runs in your cluster",
        _ => "publishes a package",
    }
}

/// Why the rules left a request to the user, in words for them. That no rule
/// covers it is what the mode is for, so it needs no reason, unless it is only
/// a part of the line.
fn rule_for_a_person(target: &str, why: &str) -> String {
    if let Some((part, _)) = why
        .strip_prefix("no rule matched `")
        .and_then(|rest| rest.rsplit_once("`, so "))
    {
        return if part.trim() == target.trim() {
            PLAIN_APPROVAL_REASON.to_owned()
        } else {
            format!("no rule covers `{part}`")
        };
    }
    let rule = why
        .strip_prefix("matched ")
        .and_then(|rest| rest.strip_suffix(" layer")?.rsplit_once(" at the "));
    match rule {
        Some((rule, "user")) => format!("your rule {rule} asks about it"),
        Some((rule, "project")) => format!("this project's rule {rule} asks about it"),
        Some((rule, "default")) => format!("Rune's own rule {rule} asks about it"),
        _ => why.to_owned(),
    }
}

/// How a user who is asked too often about reviewed actions decides them all.
const ASK_MODE_HINT: &str = "`/permissions ask` asks you about each one instead";

impl SessionHost {
    /// Where the command being decided would run, or `None` when that is the
    /// folder of the project.
    pub(super) fn shown_cwd(&self, arguments: &serde_json::Value) -> Option<String> {
        let base = self.shown_workspace();
        let cwd = arguments
            .get("cwd")
            .and_then(serde_json::Value::as_str)
            .map_or_else(|| base.clone(), str::to_owned);
        let project = Utf8Path::new(&base).join(&cwd) == Utf8Path::new(&self.workspace);
        (!project).then_some(cwd)
    }

    /// The reason for a request in words for the person who decides it. What the
    /// model is told stays as the policy wrote it.
    fn reason_for_a_person(&self, target: &str, reason: &str) -> String {
        if let Some(why) = reason.strip_prefix(crate::auto_review::HELD) {
            return format!("a second model looked at it: {why}");
        }
        if let Some(why) = reason.strip_prefix("ask: ") {
            return rule_for_a_person(target, why);
        }
        let Some((part, why)) = reason
            .split_once(rune_policy::review::NEEDS_A_PERSON)
            .and_then(|(part, why)| {
                let part = part.strip_prefix('`')?.strip_suffix('`')?;
                Some((part, why.strip_prefix(": ")?))
            })
        else {
            return reason.to_owned();
        };
        let why = match why {
            NO_CHECKPOINTS if lock_value(&self.undo.preimage_dir).is_some() => {
                "cannot be undone here: this folder is not a git repository"
            }
            NO_CHECKPOINTS => "cannot be undone here: checkpoints are turned off",
            rune_policy::command::REASON_DESTRUCTIVE_PROGRAM => {
                "deletes data or changes this machine"
            }
            rune_policy::command::REASON_DESTRUCTIVE_SUBCOMMAND => what_a_subcommand_does(part),
            other => other,
        };
        if part == target.trim() {
            why.to_owned()
        } else {
            format!("`{part}` {why}")
        }
    }

    /// Where the call being decided works.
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
        let (answer, response) = channel::bounded(1);
        let rememberable = rememberable(tool, target);
        let request = ApprovalRequest {
            tool: tool.to_owned(),
            target: target.to_owned(),
            reason: self.reason_for_a_person(target, &reason),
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
                return (Outcome::Deny, format!("{reason}{CANCELLED}"));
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
                    return (Outcome::Deny, format!("{reason}{CANCELLED}"));
                }
                Ok(_) => {
                    return (
                        Outcome::Deny,
                        denial_reason(&reason, tool, message.as_deref()),
                    );
                }
                Err(channel::RecvTimeoutError::Timeout) => {}
                Err(channel::RecvTimeoutError::Disconnected) => {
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
            rune_core::config::from_text::<rune_core::config::UserConfig>(&text).map_err(|_| {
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
    host.set_doing(Doing::Approval);
    host.notify_unfocused(
        reader.focus(),
        host.turn_elapsed(),
        &format!("waiting for approval: {}", request.tool),
    );
    let answer = collect_approval_inner(request, host, reader);
    reader.set_context(rune_term::keys::Context::Menu);
    lock_value(&host.approvals.hint).take();
    host.set_doing(Doing::Working);
    answer
}

/// How long nobody may have typed before an approval or a question takes an
/// answer, so keys typed for something else cannot answer it.
const QUIET: std::time::Duration = std::time::Duration::from_millis(300);

/// The same while the user is writing, who also stops within a sentence.
const QUIET_AFTER_TYPING: std::time::Duration = std::time::Duration::from_millis(800);

/// How soon before a question a key still means that the user is writing.
const WRITING: std::time::Duration = std::time::Duration::from_secs(2);

/// How soon after a letter that would answer another one makes both of them text.
const NEXT_LETTER: std::time::Duration = std::time::Duration::from_millis(150);

/// The hint row while what is typed goes to the draft.
const TYPING_HINT: &str =
    "you were typing: that stays in your message; stop for a moment to answer";

/// Lets the user finish what they are typing before a question takes a key as
/// its answer: until nothing is typed for a moment, everything goes to the
/// draft, `first` before the rest. Returns false when the turn was interrupted
/// meanwhile.
///
/// `draw` shows the question again.
pub(super) fn wait_for_quiet(
    host: &SessionHost,
    reader: &mut rune_term::input::KeyReader,
    first: Option<char>,
    draw: &mut dyn FnMut(bool) -> Result<()>,
) -> Result<bool> {
    if !reader.is_active() {
        return Ok(true);
    }
    let opened = std::time::Instant::now();
    let was_empty = reader.line().is_empty();
    // The key that sent a message is no part of the next one.
    let before = reader
        .typed_at()
        .filter(|at| !was_empty && opened.saturating_duration_since(*at) < WRITING);
    if let Some(first) = first {
        reader.type_char(first);
    }
    reader.set_context(rune_term::keys::Context::Turn);
    let quiet = loop {
        if host.cancellation.is_cancelled() {
            break false;
        }
        let key = reader.poll_key(rune_term::shell::POLL_INTERVAL);
        if matches!(key, Some(KeyAction::Cancel | KeyAction::Interrupt)) {
            host.interrupt();
            break false;
        }
        let since = reader.typed_at().filter(|at| *at >= opened);
        let writing = before.is_some() || since.is_some();
        if since.is_some() {
            *lock_value(&host.approvals.hint) = Some(TYPING_HINT);
        }
        draw(key.is_none())?;
        let needed = if writing { QUIET_AFTER_TYPING } else { QUIET };
        if since.or(before).unwrap_or(opened).max(opened).elapsed() >= needed {
            break true;
        }
    };
    // One key is an answer that came too soon, not the start of a message.
    if was_empty && reader.line().chars().count() == 1 {
        reader.replace("");
    }
    Ok(quiet)
}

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
        let confirm = !request.rememberable && names_command(&request.tool);
        let once = if confirm {
            "run once (then enter)"
        } else {
            "run once"
        };
        let mut rows = vec![("approve_once", once, ApprovalOutcome::RunOnce)];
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
            confirm,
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
    /// one marked, or while `armed` the one that Enter now runs.
    fn lines(
        &self,
        armed: bool,
        theme: &Theme,
        depth: ColorDepth,
        keymap: &rune_term::keys::Keymap,
    ) -> Vec<String> {
        let accent = theme.sgr(Slot::Accent, depth);
        let marked = if armed { Some(0) } else { self.highlight };
        self.rows
            .iter()
            .enumerate()
            .map(|(index, (id, text, _))| {
                let key = keymap.keys(id).into_iter().next().unwrap_or_default();
                if marked == Some(index) {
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

/// Whether a refusal is the user's own, whether they denied the call or stopped
/// the turn: they know it, and need no second line about it.
pub(super) fn is_users_own(reason: &str) -> bool {
    reason.ends_with(CANCELLED)
        || reason
            .split_once("; the user denied this ")
            .is_some_and(|(_, rest)| {
                matches!(rest, "command" | "change" | "call")
                    || rest
                        .split_once(' ')
                        .is_some_and(|(_, said)| said.starts_with("and said: "))
            })
}

/// The row for a denial the user gave earlier, which names what was asked about
/// since the question itself is gone. `None` when they stopped the turn, which
/// says so itself.
pub(super) fn denial_of(
    reason: &str,
    tool: &str,
    target: Option<&str>,
    ascii: bool,
) -> Option<String> {
    let (_, rest) = reason.split_once("; the user denied this ")?;
    let target = shorten_middle(
        &show_hidden(target.unwrap_or_default()),
        DENIED_WIDTH,
        ascii,
    );
    let asked = match (tool, target.is_empty()) {
        ("shell", false) => target,
        (_, true) => tool.to_owned(),
        _ => format!("{tool} {target}"),
    };
    let said = rest.split_once(" and said: ").map(|(_, said)| said);
    let said = said.map_or_else(String::new, |said| format!(" ({said})"));
    Some(denial_row(Some(&format!("{asked}{said}"))))
}

/// The most columns of a command or a path that a denial of an earlier day names.
const DENIED_WIDTH: usize = 160;

/// Ends the reason of a call that was waiting when the turn was stopped.
const CANCELLED: &str = "; approval was cancelled";

/// The row committed after a denial: what the user said, or that it was denied.
pub(super) fn denial_row(message: Option<&str>) -> String {
    message.map_or_else(
        || "denied".to_owned(),
        |message| format!("denied: {message}"),
    )
}

/// The row committed after an approval, unless saving a rule already said it.
pub(super) const fn approved_row(outcome: ApprovalOutcome) -> Option<&'static str> {
    match outcome {
        ApprovalOutcome::RunOnce => Some("allowed once"),
        ApprovalOutcome::RememberForSession => Some("allowed for this session"),
        ApprovalOutcome::AlwaysForProject | ApprovalOutcome::Deny => None,
    }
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
/// What the user is typing when the request appears goes on into the draft, so
/// it never approves anything.
fn collect_approval_inner(
    request: &ApprovalRequest,
    host: &SessionHost,
    reader: &mut rune_term::input::KeyReader,
) -> ApprovalAnswer {
    use rune_term::input::ChoiceKey;
    let mut menu = ApprovalMenu::for_request(request);
    *lock_value(&host.approvals.hint) = Some(menu.hint());
    host.refresh_size();
    let mut lines = approval_lines(request, usize::from(host.width()));
    if !request.rememberable {
        let warning = host.theme().sgr(Slot::Warning, host.depth);
        if let Some(first) = lines.iter_mut().find(|line| line.starts_with("warning: ")) {
            *first = styled(&warning, first);
        }
    }
    let lines = host.spaced(RowKind::Notice, &lines);
    let rows = menu.lines(false, &host.theme(), host.depth, reader.keymap());
    if draw_choice(host, "permission required", &rows, &lines, false).is_err() {
        return ApprovalOutcome::Deny.into();
    }
    // An action that cannot be remembered runs only after Enter confirms it.
    let mut armed = false;
    let mut settled = false;
    let mut typed = None;
    loop {
        if host.cancellation.is_cancelled() {
            return ApprovalOutcome::Deny.into();
        }
        if !settled {
            let rows = menu.lines(false, &host.theme(), host.depth, reader.keymap());
            let quiet = wait_for_quiet(host, reader, typed.take(), &mut |idle| {
                draw_choice(host, "permission required", &rows, &[], idle)
            });
            if !quiet.unwrap_or(false) {
                return ApprovalOutcome::Deny.into();
            }
            reader.set_context(rune_term::keys::Context::Approval);
            *lock_value(&host.approvals.hint) = Some(menu.hint());
            settled = true;
        }
        let key = reader.poll_choice_key(rune_term::shell::POLL_INTERVAL);
        let idle = key.is_none();
        if let Some(key) = key {
            // A letter that means nothing here begins or goes on with a message.
            if let ChoiceKey::Char(ch) = key {
                typed = Some(ch);
            }
            if typed.is_some()
                || matches!(key, ChoiceKey::Bound(_)) && reader.answer_was_typing(NEXT_LETTER)
            {
                armed = false;
                settled = false;
                continue;
            }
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
                        let rows = menu.lines(false, &host.theme(), host.depth, reader.keymap());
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
        let rows = menu.lines(armed, &host.theme(), host.depth, reader.keymap());
        // Also refreshes dimensions when no input arrives.
        if draw_choice(host, "permission required", &rows, &[], idle).is_err() {
            return ApprovalOutcome::Deny.into();
        }
    }
}

/// Today's date, `YYYY-MM-DD` in UTC.
fn today() -> String {
    let now = u64::try_from(now_ms()).ok();
    now.and_then(rune_core::time::day).unwrap_or_default()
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

/// The request as committed above the menu. Hidden characters are shown by
/// their number, so what is on screen is what would run; the approved scope is the
/// original text.
pub(super) fn approval_lines(request: &ApprovalRequest, width: usize) -> Vec<String> {
    let width = width.max(1);
    let escape = show_hidden;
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
        let target = escape(&request.target);
        // A command of several lines keeps them, each ending in its shown break.
        let rows = target
            .split_inclusive("<0a>")
            .flat_map(|line| rune_term::width::wrap(line, width.saturating_sub(4).max(1)));
        for (index, row) in rows.enumerate() {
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
mod tests;

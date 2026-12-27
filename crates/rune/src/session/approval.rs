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
use rune_term::theme::Slot;
use rune_term::transcript::{self, Entry};
use rune_tools::contract::ToolOutput;

use super::answer::{NEXT_LETTER, QUIET, QUIET_AFTER_TYPING, Reply, WRITING, Yes, wait_for_yes};
use super::asked::{Act, RUN, Why, covered, marked, not_done};
use super::calls::edit_hunks;
use super::card::{Card, Guard, Look, PART, Shown};
use super::doing::Doing;
use super::permissions::lock_rules;
use super::screen::{LockedSink, RowKind};
use super::setup::{KEY_NOT_SENT, is_key};
use super::text::{shorten_middle, show_hidden, styled};
use super::{SessionHost, hosts, lock_value};
use crate::agent_board::called;
use crate::auto_review::{Left, OpenCall};

/// The approval being asked for, and those given for the session.
#[derive(Default)]
pub(super) struct Approvals {
    /// Set once the session has asked to allow the network after a command
    /// failed without it, so it never asks twice.
    network_asked: std::sync::atomic::AtomicBool,
    /// Attached only while a terminal input loop can collect an answer.
    pub(super) requests: Mutex<Option<channel::Sender<ApprovalRequest>>>,
    /// The arguments of the call being decided, for its card.
    pub(super) call: Mutex<serde_json::Value>,
    /// The calls the user said yes to that have no row yet: tool and target.
    pub(super) allowed: Mutex<Vec<(String, String)>>,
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
    /// The question, and what the target is, in words for a person.
    pub(super) act: Act,
    /// Why it is asked, and which parts of a command are dangerous.
    pub(super) why: Why,
    /// Whether the answer may be remembered for the session. Never true for an
    /// action that destroys data or publishes.
    pub(super) rememberable: bool,
    /// The rule an "always allow in this project" answer saves, when one may be
    /// saved: never for an action that is not rememberable.
    pub(super) project_pattern: Option<String>,
    /// What an answer that is remembered covers, as [`covered`] tells it.
    pub(super) covers: String,
    /// What the call would change, drawn under the question, for an edit.
    pub(super) preview: Vec<String>,
    /// The subagent that asks, when it is not the main agent.
    pub(super) who: Option<String>,
    /// Where a command would run, when that is not the folder of the project.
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

impl ApprovalAnswer {
    /// A no with what the user said to it, which goes to the model, into the session
    /// and on the screen, so a key in it is hidden as it is in a message.
    fn no_and(said: &str) -> Self {
        Self {
            message: Some(rune_core::secrets::mask_typed(said).into_owned()),
            ..ApprovalOutcome::Deny.into()
        }
    }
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
        // A subagent has no target of its own, and a rule can tell those that may change
        // files from those that only read.
        let kind = (name == "subagent" && target.is_none()).then(|| covered(name, name, arguments));
        let (outcome, reason) = crate::mcp::decide_call(
            &lock_rules(&self.rules),
            mode,
            name,
            target.or(kind.as_deref()),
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
            .is_ok_and(|grants| grants.allows(name, &covered(name, action, arguments)));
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
        let call = lock_value(&self.approvals.call).clone();
        let covers = covered(tool, target, &call);
        if self
            .approvals
            .grants
            .lock()
            .is_ok_and(|grants| grants.allows(tool, &covers))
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
        let who = child.as_ref().map(|(_, _, name)| name.clone());
        let _waiting = AgentWaiting::begin(child.map(|(board, seq, _)| (board, seq)));
        // A session of lines shows as waiting once it takes the answer.
        let _asking = (!self.accessible)
            .then(|| self.asking(&rune_session::live::approval_question(tool, target)));
        self.notify("approval_needed", &format!("approve {tool}: {target}"));
        let (answer, response) = channel::bounded(1);
        let rememberable = rememberable(tool, target);
        let act = self.act(tool, target, &call);
        let pattern = rememberable
            .then(|| saved_pattern(tool, target, &covers, act.is_told))
            .flatten();
        // Without colours a diff needs no escapes to end them.
        let style = if self.accessible || self.look().ask.is_empty() {
            rune_term::diff::DiffStyle::plain()
        } else {
            self.diff_style()
        };
        let request = ApprovalRequest {
            tool: tool.to_owned(),
            target: target.to_owned(),
            act,
            why: self.why(tool, target, &reason),
            rememberable,
            project_pattern: pattern.clone(),
            covers: covers.clone(),
            preview: approval_preview(
                tool,
                &call,
                &rune_agent::acting::workspace(self.context.workspace()),
                self.ascii,
                &style,
            ),
            who,
            cwd: names_command(tool).then(|| self.shown_cwd(&call)).flatten(),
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
                        grants.insert(SessionGrant::literal(tool, covers));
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
                    let line = match self.save_project_rule(tool, pattern.as_deref()) {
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
        let (outcome, _) = self.request_approval(
            "network",
            "commands in this session",
            "the command failed without network access".to_owned(),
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
    fn save_project_rule(&self, tool: &str, pattern: Option<&str>) -> Result<String> {
        let pattern = pattern.map(str::to_owned).ok_or_else(|| {
            RuneError::new(
                ErrorCode::InvalidField,
                format!("could not save the rule: none may be saved for this call of `{tool}`"),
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
    draw: &mut dyn FnMut(&rune_term::input::KeyReader, bool) -> Result<()>,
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
        draw(reader, key.is_none())?;
        let needed = if writing { QUIET_AFTER_TYPING } else { QUIET };
        if since.or(before).unwrap_or(opened).max(opened).elapsed() >= needed {
            break true;
        }
    };
    // One key is an answer that came too soon, not the start of a message.
    if was_empty && reader.line().chars().count() == 1 {
        reader.replace("");
    }
    host.keep_typed_now(&reader.expanded_line());
    Ok(quiet)
}

/// The one-key approval menu: the rows offered and the highlight, which is
/// shown only once an arrow was pressed.
#[derive(Clone, Debug)]
struct ApprovalMenu {
    /// Action id, text and outcome of each row, top first.
    rows: Vec<(&'static str, String, ApprovalOutcome)>,
    /// The highlighted row, once an arrow was pressed.
    highlight: Option<usize>,
    /// Whether running the action needs Enter after `y`: a command that
    /// changes things beyond undoing, such as a deletion or a push.
    confirm: bool,
}

impl ApprovalMenu {
    /// The rows a request offers.
    fn for_request(request: &ApprovalRequest) -> Self {
        let runs = names_command(&request.tool);
        let confirm = !request.rememberable && runs;
        let once = if runs {
            "run it once"
        } else {
            "yes, this once"
        };
        let mut rows = vec![("approve_once", once.to_owned(), ApprovalOutcome::RunOnce)];
        // What it covers is said, since that is more than what stands on the card.
        let (all, always) = match request.tool.as_str() {
            "subagent" if request.covers.ends_with(":write") => (
                "yes, and every subagent that may change files in this session",
                "subagents that may change files",
            ),
            "subagent" if request.covers.ends_with(":message") => (
                "yes, and every message to a subagent in this session",
                "messages to subagents",
            ),
            "subagent" => (
                "yes, and every subagent that only reads in this session",
                "subagents that only read",
            ),
            "shell" => ("allow this command for this session", ""),
            tool if FILE_TOOLS.contains(&tool) => (
                "yes, and further changes to it in this session",
                "changes to it",
            ),
            _ if request.act.is_told => (
                "yes, whatever it is told, for the rest of this session",
                "it, whatever it is told,",
            ),
            _ => ("yes, and for the rest of this session", "this"),
        };
        if request.rememberable {
            let host = request.target.strip_prefix("domain:");
            let text = host.map_or_else(
                || all.to_owned(),
                |host| {
                    format!(
                        "yes, and every page of {} in this session",
                        show_hidden(host)
                    )
                },
            );
            rows.push(("approve_session", text, ApprovalOutcome::RememberForSession));
        }
        if let Some(pattern) = &request.project_pattern {
            let host = pattern.strip_prefix("domain:");
            let what = match host {
                Some(host) => show_hidden(host),
                None if runs => show_hidden(pattern),
                None => always.to_owned(),
            };
            rows.push((
                "approve_always",
                format!("always allow {what} in this project"),
                ApprovalOutcome::AlwaysForProject,
            ));
        }
        let no = if runs { "do not run it" } else { "no" };
        rows.push(("deny", no.to_owned(), ApprovalOutcome::Deny));
        let no = if runs { "do not" } else { "no" };
        rows.push((
            "deny_with_message",
            format!("{no}, and say what to do instead"),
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

    /// Puts the answers on a card.
    fn stand_on(&self, card: &mut Card, armed: bool, keymap: &rune_term::keys::Keymap) {
        card.answers = self.answers(armed, keymap);
        card.marked = if armed { Some(0) } else { self.highlight };
        if let Some(guards) = &mut card.guards {
            guards.refusals = self.deny_row()..self.rows.len();
        }
    }

    /// The answers of the card, each led by the first key bound to it. While
    /// `armed` only Enter is left to run it.
    fn answers(&self, armed: bool, keymap: &rune_term::keys::Keymap) -> Vec<(String, String)> {
        self.rows
            .iter()
            .map(|(id, text, _)| {
                let key = keymap.keys(id).into_iter().next().unwrap_or_default();
                let key = if *id == "approve_once" && self.confirm {
                    let both = format!("{key} then enter");
                    // As wide as before, so nothing moves under the eye.
                    let width = both.chars().count();
                    if armed {
                        format!("{:<width$}", "enter")
                    } else {
                        both
                    }
                } else {
                    key
                };
                (key, text.clone())
            })
            .collect()
    }
}

impl ApprovalRequest {
    /// The card of the request without its answers.
    pub(super) fn card(&self, look: &Look) -> Card {
        // What it does is said right after. Typing into a program is no running of it.
        let title = match self.act.title.as_str() {
            RUN if !self.why.does.is_empty() => "Run this?",
            title => title,
        };
        let mut notes: Vec<String> = Vec::new();
        notes.extend(
            self.who
                .iter()
                .map(|name| format!("Subagent {} asks", show_hidden(called(name)))),
        );
        notes.extend(self.why.notes.iter().cloned());
        let (mut about, unmarked) = marked(&self.act.about, &self.why.parts, &look.strong);
        // A dangerous part that is not marked in the command is named: without colours,
        // and where its script writes it otherwise.
        let whole = show_hidden(self.target.trim());
        if self.why.parts.iter().all(|part| *part != whole) {
            notes.extend(unmarked.iter().map(|part| format!("{PART}{part}")));
        }
        about.extend(
            self.cwd
                .iter()
                .map(|cwd| styled(&look.dim, &format!("in {}", show_hidden(cwd)))),
        );
        about.extend(self.preview.iter().cloned());
        Card {
            title: format!("{title} {}", self.why.does).trim_end().to_owned(),
            notes,
            about,
            prose: self.tool == "subagent",
            guards: Some(Guard {
                whole: if names_command(&self.tool) {
                    "the whole command"
                } else {
                    "all of it"
                },
                parts: self.why.parts.clone(),
                refusals: 0..0,
            }),
            ..Card::default()
        }
    }

    /// The card with the answers of its menu.
    #[cfg(test)]
    fn menu_card(
        &self,
        look: &Look,
        menu: &ApprovalMenu,
        armed: bool,
        keymap: &rune_term::keys::Keymap,
    ) -> Card {
        let mut card = self.card(look);
        menu.stand_on(&mut card, armed, keymap);
        card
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
fn approval_comment(
    host: &SessionHost,
    reader: &mut rune_term::input::KeyReader,
    shown: &mut Shown<'_>,
    mut card: Card,
) -> Comment {
    card.marked = None;
    card.answers = [
        ("type", "what to do instead"),
        ("enter", "say no, and send it"),
        ("esc", "back"),
    ]
    .map(|(key, text)| (key.to_owned(), text.to_owned()))
    .to_vec();
    // None of them is a yes.
    if let Some(guards) = &mut card.guards {
        guards.refusals = 0..card.answers.len();
    }
    // The field is edited like a draft, so the approval keys do not apply.
    reader.set_context(rune_term::keys::Context::Editor);
    let comment = reader.with_temporary_line(|field| {
        loop {
            if host.cancellation.is_cancelled() {
                return Comment::Interrupt;
            }
            let line = (field.line(), field.column());
            if shown.draw(&card, line, true).is_err() {
                return Comment::Back;
            }
            match field.poll_key(rune_term::shell::POLL_INTERVAL) {
                Some(KeyAction::Submit) => {
                    let text = field.line().trim().to_owned();
                    if is_key(&text) {
                        field.forget();
                        said_of_a_key(&mut card);
                    } else if !text.is_empty() {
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

/// Says on a card that a key was typed where words were expected.
fn said_of_a_key(card: &mut Card) {
    if card.notes.last().is_none_or(|note| note != KEY_NOT_SENT) {
        card.notes.push(KEY_NOT_SENT.to_owned());
    }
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

/// The line for a denial the user gave earlier, as it stood when they gave it.
/// `None` when they stopped the turn, which says so itself.
pub(super) fn denial_of(
    reason: &str,
    tool: &str,
    target: Option<&str>,
    named: (usize, bool),
) -> Option<String> {
    let (_, rest) = reason.split_once("; the user denied this ")?;
    let said = rest.split_once(" and said: ").map(|(_, said)| said);
    Some(denial_row(tool, target, said, named))
}

/// Ends the reason of a call that was waiting when the turn was stopped.
const CANCELLED: &str = "; approval was cancelled";

/// What stays after a denial: what was not done, cut to `room` columns, and
/// what the user said.
pub(super) fn denial_row(
    tool: &str,
    target: Option<&str>,
    message: Option<&str>,
    (room, ascii): (usize, bool),
) -> String {
    let what = shorten_middle(&not_done(tool, target), room, ascii);
    match message {
        Some(message) => format!("{what}. You said: {}", transcript::sanitize(message)),
        None => what,
    }
}

impl SessionHost {
    /// The columns one row has for what an answer was about, and whether a cut
    /// is marked in ASCII.
    pub(super) fn named(&self) -> (usize, bool) {
        let room = if self.accessible {
            160
        } else {
            usize::from(self.width()).clamp(24, 160).saturating_sub(4)
        };
        (room, self.ascii)
    }

    /// The rows that stay after a no: a dim line with its sign.
    pub(super) fn denial_rows(&self, said: &str) -> Vec<String> {
        if self.accessible {
            return self.entry_rows(&[Entry::notice(said)]);
        }
        let room = usize::from(self.width()).saturating_sub(4).max(1);
        let dim = self.theme().sgr(Slot::Dim, self.depth);
        let rows: Vec<String> = rune_term::width::wrap(said, room)
            .iter()
            .enumerate()
            .map(|(at, row)| {
                let mark = if at == 0 { "  - " } else { "    " };
                styled(&dim, &format!("{mark}{row}"))
            })
            .collect();
        self.spaced(RowKind::Tool, &rows)
    }

    /// The one line that stays once a request is answered. After a yes that is
    /// the row of the call itself, which then says who allowed it, except where
    /// no such row follows.
    pub(super) fn after_answer(
        &self,
        request: &ApprovalRequest,
        answer: &ApprovalAnswer,
    ) -> Vec<String> {
        if self.cancellation.is_cancelled() {
            return Vec::new();
        }
        if answer.outcome == ApprovalOutcome::Deny {
            let target = (request.target != request.tool).then_some(request.target.as_str());
            let message = answer.message.as_deref();
            let said = denial_row(&request.tool, target, message, self.named());
            return self.denial_rows(&said);
        }
        let (room, ascii) = self.named();
        let what = shorten_middle(
            &show_hidden(&request.target),
            room.saturating_sub(30),
            ascii,
        );
        let said = match (&request.who, request.tool.as_str()) {
            (Some(name), _) => format!("allowed for subagent {}: {what}", called(name)),
            (None, hosts::TOOL) => format!("commands may reach {what}"),
            // Said by the notice that it is on.
            (None, "network") => return Vec::new(),
            (None, tool) => {
                let tool = match tool {
                    rune_tools::shell::OUTSIDE_SANDBOX => "shell",
                    "web_fetch_private" => "web_fetch",
                    tool => tool,
                };
                let call = (tool.to_owned(), request.target.clone());
                let mut allowed = lock_value(&self.approvals.allowed);
                if !allowed.contains(&call) {
                    allowed.push(call);
                }
                return Vec::new();
            }
        };
        let theme = self.theme();
        let tick = if self.ascii { "+" } else { "\u{2713}" };
        let tick = styled(&theme.sgr(Slot::Success, self.depth), tick);
        let said = styled(&theme.sgr(Slot::Dim, self.depth), &said);
        self.spaced(RowKind::Tool, &[format!("  {tick} {said}")])
    }

    /// Whether the user said yes to this call, which is told once.
    pub(super) fn was_allowed(&self, tool: &str, target: &str) -> bool {
        let mut allowed = lock_value(&self.approvals.allowed);
        let at = allowed
            .iter()
            .position(|(known, on)| known == tool && on == target);
        at.map(|at| allowed.swap_remove(at)).is_some()
    }
}

/// A saved rule as the user is shown it: `allow shell "cargo test *" in /w`.
fn project_rule_text(tool: &str, pattern: &str, workspace: &Utf8Path) -> String {
    format!("allow {tool} \"{pattern}\" in {workspace}")
}

/// Shows the rule an "always allow" answer would save and asks before saving
/// it. Returns true for yes; no and Escape go back to the approval menu.
fn confirm_rule(
    host: &SessionHost,
    reader: &mut rune_term::input::KeyReader,
    shown: &mut Shown<'_>,
    rule: &str,
) -> bool {
    let answers = [("y", "save it, and allow this"), ("n", "back")];
    let card = Card {
        title: "Save this rule to your user configuration?".to_owned(),
        about: vec![show_hidden(rule)],
        guards: Some(Guard {
            whole: "the whole rule",
            parts: Vec::new(),
            refusals: 1..2,
        }),
        answers: answers
            .map(|(key, text)| (key.to_owned(), text.to_owned()))
            .to_vec(),
        ..Card::default()
    };
    let mut draw = |reader: &rune_term::input::KeyReader, _: bool, idle: bool| {
        host.cancellation.check()?;
        shown.draw(&card, (reader.line(), reader.column()), idle)
    };
    let mut suspend = || {
        rune_term::modes::suspend();
        Ok(())
    };
    let reply = wait_for_yes(host, reader, Yes::Letter, &mut draw, &mut suspend);
    reader.set_context(rune_term::keys::Context::Approval);
    if matches!(reply, Ok(Reply::Stopped)) {
        host.interrupt();
    }
    matches!(reply, Ok(Reply::Yes)) && shown.takes_yes
}

/// Shows the request on a card, then waits for a one-key answer.
///
/// What the user is typing when the request appears goes on into the draft, so
/// it never approves anything.
fn collect_approval_inner(
    request: &ApprovalRequest,
    host: &SessionHost,
    reader: &mut rune_term::input::KeyReader,
) -> ApprovalAnswer {
    use rune_term::input::ChoiceKey;
    // What the model said before it asked comes first.
    if request.who.is_none() {
        let said = host.narration_rows();
        if !said.is_empty() {
            host.commit_lines(&said);
        }
    }
    let mut menu = ApprovalMenu::for_request(request);
    let mut shown = Shown::new(host);
    let look = host.look();
    // An action that cannot be remembered runs only after Enter confirms it.
    let mut armed = false;
    let mut settled = false;
    let mut typed = None;
    let mut idle = false;
    let mut card = request.card(&look);
    loop {
        if host.cancellation.is_cancelled() {
            return ApprovalOutcome::Deny.into();
        }
        menu.stand_on(&mut card, armed, reader.keymap());
        // Also refreshes dimensions when no input arrives.
        let line = (reader.line(), reader.column());
        if shown.draw(&card, line, idle).is_err() {
            return ApprovalOutcome::Deny.into();
        }
        if !settled {
            let quiet = wait_for_quiet(host, reader, typed.take(), &mut |reader, idle| {
                shown.draw(&card, (reader.line(), reader.column()), idle)
            });
            if !quiet.unwrap_or(false) {
                return ApprovalOutcome::Deny.into();
            }
            reader.set_context(rune_term::keys::Context::Approval);
            lock_value(&host.approvals.hint).take();
            settled = true;
        }
        let key = reader.poll_choice_key(rune_term::shell::POLL_INTERVAL);
        idle = key.is_none();
        let Some(key) = key else {
            continue;
        };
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
            confirmed_key(&mut armed, key, &mut menu)
        } else {
            approval_key(key, &mut menu)
        };
        // Nobody can say yes to what has no room on the screen.
        if armed && !shown.takes_yes {
            armed = false;
            continue;
        }
        match step {
            ApprovalStep::Stay => {}
            ApprovalStep::Answer(outcome)
                if outcome != ApprovalOutcome::Deny && !shown.takes_yes => {}
            ApprovalStep::Answer(ApprovalOutcome::AlwaysForProject) => {
                if let Some(pattern) = &request.project_pattern {
                    let rule = project_rule_text(&request.tool, pattern, &host.rule_workspace());
                    if confirm_rule(host, reader, &mut shown, &rule) {
                        return ApprovalOutcome::AlwaysForProject.into();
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
                match approval_comment(host, reader, &mut shown, request.card(&look)) {
                    Comment::Sent(message) => return ApprovalAnswer::no_and(&message),
                    Comment::Back => {}
                    Comment::Interrupt => {
                        host.interrupt();
                        return ApprovalOutcome::Deny.into();
                    }
                }
            }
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
pub(super) fn rememberable(tool: &str, target: &str) -> bool {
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

/// The rule that may be saved for a call whose remembered answer `covers` this, when a
/// rule can say it.
fn saved_pattern(tool: &str, target: &str, covers: &str, is_told: bool) -> Option<String> {
    match tool {
        // Hosts are listed in the configuration, not in a rule.
        hosts::TOOL => None,
        "subagent" => Some(covers.to_owned()),
        // A rule names one file, and no folder a command runs in.
        "apply_patch" | "rename_file" if covers != target => None,
        // It has no target, so the rule is about the tool.
        _ if tool == target => is_told.then(|| "*".to_owned()),
        _ => rune_policy::approval::project_pattern(tool, target),
    }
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
pub(super) const PLAIN_APPROVAL_REASON: &str = "requires approval";

/// Whether the target of an approval for `tool` is a command line.
pub(super) fn names_command(tool: &str) -> bool {
    matches!(tool, "shell" | rune_tools::shell::OUTSIDE_SANDBOX)
}

/// The request as plain lines, for a session of lines.
pub(super) fn approval_lines(request: &ApprovalRequest) -> Vec<String> {
    let mut lines = request.card(&Look::default()).lines();
    if request.rememberable && request.act.is_told {
        lines.push("An answer for the session holds whatever it is told".to_owned());
    }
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
        Some(UiState::Card),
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

/// The largest file an approval diffs against what a write would leave.
const APPROVAL_PREVIEW_BYTES: usize = 256 * 1024;

/// What an approval shows a call would change, in plain text: the diff of an
/// edit, a patch or a write over an existing file, or a new file. All of it, to
/// the end of each line, since the card wraps and moves what is too much. A command
/// shows nothing here, since its layout already has it all.
pub(super) fn approval_preview(
    name: &str,
    arguments: &serde_json::Value,
    workspace: &Utf8Path,
    ascii: bool,
    style: &rune_term::diff::DiffStyle,
) -> Vec<String> {
    let render = |hunks: &[rune_term::diff::Hunk<'_>]| {
        rune_term::diff::render(hunks, style, None, usize::MAX, ascii)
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
        "write_file" => write_preview(arguments, workspace, &render),
        _ => Vec::new(),
    }
}

/// A `write_file` preview: the diff against the file it replaces, or the new one.
fn write_preview(
    arguments: &serde_json::Value,
    workspace: &Utf8Path,
    render: &dyn Fn(&[rune_term::diff::Hunk<'_>]) -> Vec<String>,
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
            Ok(current) => render(&rune_term::diff::hunks(&current, content, 1)),
            Err(_) => not_shown(),
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let noun = if count == 1 { "line" } else { "lines" };
            std::iter::once(format!("new file, {count} {noun}"))
                .chain(
                    content.lines().map(|line| {
                        format!("+ {}", show_hidden(&rune_term::width::expand_tabs(line)))
                    }),
                )
                .collect()
        }
        Err(_) => not_shown(),
    }
}

#[cfg(test)]
mod tests;

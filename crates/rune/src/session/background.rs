//! What runs beside the conversation: the board of subagents, and commands left
//! running.

use std::sync::Arc;

use rune_agent::turn::{self, Event, Host};
use rune_core::error::Result;
use rune_policy::decision::Outcome;
use rune_term::input::KeyAction;
use rune_term::theme::Slot;
use rune_term::transcript;
use rune_tools::contract::ToolOutput;

use super::approval::draw_choice;
use super::completing::menu_window;
use super::pickers::{ScreenHold, pick_index, read_line_field};
use super::screen::LiveSink;
use super::text::{shorten, styled};
use super::viewer::view_agent;
use super::{SessionHost, lock_value};
use crate::agent_board::called;

impl SessionHost {
    /// The subagents of the current turn, when the session can start any.
    pub(super) fn agent_board(&self) -> Option<&Arc<crate::agent_board::Board>> {
        self.subagent.as_ref().map(|bridge| bridge.board())
    }

    /// How many subagents are still working.
    fn running_agents(&self) -> usize {
        self.agent_board().map_or(0, |board| board.running())
    }

    /// The subagents the footer chip counts. Accessible output announces each
    /// child as a line instead.
    pub(super) fn footer_agents(&self) -> usize {
        if self.accessible {
            0
        } else {
            self.running_agents()
        }
    }

    /// Forgets the subagents that ended, as a new turn starts.
    pub(super) fn clear_finished_agents(&self) {
        if let Some(board) = self.agent_board() {
            board.clear_finished();
        }
    }

    /// Returns the commands the shell keeps running, oldest first.
    pub(super) fn background_tasks(&self) -> Vec<rune_tools::BackgroundTask> {
        self.registry
            .get("shell")
            .map(rune_tools::Tool::background)
            .unwrap_or_default()
    }

    /// Says what happened beside the prompt since the last look: a command or a
    /// server that ended, one that did not start, another branch.
    pub(super) fn look_around(&self) {
        self.show_checkpoint_notices();
        self.show_hook_notices();
        self.refresh_branch();
        let ended = self
            .registry
            .get("shell")
            .map(|shell| shell.ended(TASK_TAIL_LINES))
            .unwrap_or_default();
        for task in ended {
            self.checkpoint_notice(ended_line(&task));
            let mut kept = lock_value(&self.ended);
            if kept.len() >= ENDED_KEPT {
                kept.remove(0);
            }
            kept.push(task);
        }
        let servers = lock_value(&self.mcp_panel).client();
        for name in servers.iter().flat_map(|client| client.look_for_ended()) {
            self.checkpoint_notice(format!(
                "MCP server {name}: {}",
                rune_context::mcp::client::ENDED
            ));
        }
    }

    /// Stops one background command through the same policy and tool as the
    /// model's calls, and draws the result as a tool row. A rule that denies
    /// the stop still applies.
    fn stop_task(&self, id: &str) {
        let arguments = serde_json::json!({ "action": "stop", "session_id": id });
        let call = turn::PreparedCall {
            id: String::from("user-stop"),
            name: String::from("shell"),
            arguments: arguments.to_string(),
        };
        let target = turn::permission_target_for(&self.registry, "shell", &arguments);
        let (outcome, reason) = self.decide_with_arguments("shell", target.as_deref(), &arguments);
        // Choosing `stop` in the picker is the user's answer to an ask.
        if outcome == Outcome::Deny {
            self.emit(Event::ToolDenied { call, reason });
            return;
        }
        self.emit(Event::ToolStarted {
            call: call.clone(),
            activity: rune_tools::Activity::Execute,
        });
        let started = std::time::Instant::now();
        let output = match self.execute("shell", &arguments) {
            Ok(output) => output,
            Err(err) => ToolOutput::from_error(&err),
        };
        self.emit(Event::ToolFinished {
            call,
            output,
            elapsed: started.elapsed(),
        });
    }
}

/// What the subagent menu says when the turn has started none.
const NO_AGENTS: &str = "no subagents have run in this turn";

/// The subagent menu's title.
const AGENTS_TITLE: &str = "subagents";

/// The subagent menu over a running turn: each child's name, state, time,
/// tokens and task, kept current while it is open. Enter shows the chosen
/// child's transcript, `k` stops it and `s` sends it one line of steering.
///
/// Returns when the user closes it or `give_way` says something else needs
/// the screen, such as an approval or the end of the turn.
pub(super) fn choose_agent(
    host: &SessionHost,
    reader: &mut rune_term::input::KeyReader,
    give_way: &mut dyn FnMut() -> bool,
) {
    use rune_term::input::ChoiceKey;

    let Some(board) = host.agent_board().map(Arc::clone) else {
        host.draw_notice_with(NO_AGENTS, reader.line(), reader.column());
        return;
    };
    if board.is_empty() {
        host.draw_notice_with(NO_AGENTS, reader.line(), reader.column());
        return;
    }
    let hold = ScreenHold::take(host);
    reader.set_context(rune_term::keys::Context::Menu);
    reader.discard_pending();
    let mut cursor = 0_usize;
    let mut said: Option<String> = None;
    let mut paced = false;
    loop {
        if host.cancellation.is_cancelled() || give_way() {
            break;
        }
        let rows = board.rows();
        let Some(last) = rows.len().checked_sub(1) else {
            break;
        };
        cursor = cursor.min(last);
        let Some(chosen) = rows.get(cursor) else {
            break;
        };
        let menu = agent_menu(host, &rows, cursor, said.as_deref());
        if draw_choice(host, AGENTS_TITLE, &menu, &[], paced).is_err() {
            break;
        }
        let key = reader.poll_choice_key(rune_term::shell::POLL_INTERVAL);
        paced = key.is_none();
        let Some(key) = key else {
            continue;
        };
        said = None;
        match key {
            ChoiceKey::Action(KeyAction::Up) => cursor = cursor.saturating_sub(1),
            ChoiceKey::Action(KeyAction::Down) => cursor = cursor.saturating_add(1).min(last),
            ChoiceKey::Action(KeyAction::Submit) => {
                let _ = view_agent(reader, host, &board, chosen.seq);
                hold.retake();
                reader.set_context(rune_term::keys::Context::Menu);
            }
            ChoiceKey::Char('k') => {
                said = Some(if board.stop(chosen.seq) {
                    format!("stopping subagent {}", called(&chosen.name))
                } else {
                    format!("subagent {} has ended", called(&chosen.name))
                });
            }
            ChoiceKey::Char('s') if chosen.state.is_live() => {
                let title = format!(
                    "tell subagent {} something: one line, enter sends, esc goes back",
                    called(&chosen.name)
                );
                said = read_line_field(host, reader, &title).map(|text| {
                    match board.steer(chosen.seq, &text) {
                        Ok(()) => {
                            format!("subagent {} is told at its next step", called(&chosen.name))
                        }
                        Err(err) => err.message().to_owned(),
                    }
                });
                reader.set_context(rune_term::keys::Context::Menu);
            }
            ChoiceKey::Char('s') => {
                said = Some(format!("subagent {} has ended", called(&chosen.name)));
            }
            ChoiceKey::Char('q')
            | ChoiceKey::Action(
                KeyAction::Escape | KeyAction::Cancel | KeyAction::Interrupt | KeyAction::Agents,
            ) => break,
            ChoiceKey::Action(KeyAction::Suspend) => rune_term::modes::suspend(),
            ChoiceKey::Char(_) | ChoiceKey::Bound(_) | ChoiceKey::Action(_) => {}
        }
    }
    drop(hold);
}

/// The subagent menu's rows: one per child, the chosen one marked, and a
/// line saying what the last key did.
fn agent_menu(
    host: &SessionHost,
    rows: &[crate::agent_board::AgentRow],
    cursor: usize,
    said: Option<&str>,
) -> Vec<String> {
    let width = usize::from(host.width()).saturating_sub(2);
    let items: Vec<String> = rows.iter().map(|row| row.text(width)).collect();
    let mut picker =
        rune_term::picker::Picker::new(AGENTS_TITLE, items, rune_term::picker::DEFAULT_WINDOW);
    let room = host.menu_room().saturating_sub(2).max(1);
    picker.set_window(menu_window(
        rows.len(),
        rune_term::picker::DEFAULT_WINDOW,
        room,
    ));
    picker.to(cursor);
    let mut menu = picker.rows(&host.theme(), host.depth);
    menu.truncate(room);
    if let Some(said) = said {
        let dim = host.theme().sgr(Slot::Dim, host.depth);
        menu.push(styled(&dim, &transcript::sanitize(said)));
    }
    let more = ["s tell it something", "k stop"];
    menu.push(host.menu_look().keys("enter read", &more));
    menu
}

/// What `/tasks` says when the shell holds no running command.
const NO_TASKS: &str = "no commands are running";

/// How many output lines `/tasks` shows for one command.
const TASK_TAIL_LINES: usize = 20;

/// Renders how long a command has run, in whole seconds, minutes or hours.
fn task_age(elapsed: std::time::Duration) -> String {
    let secs = elapsed.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3600, (secs / 60) % 60)
    }
}

/// Commands that ended which `/tasks` can still show.
const ENDED_KEPT: usize = 20;

/// Characters of a command in a line about it.
const COMMAND_SHOWN: usize = 40;

/// Text as part of one line.
fn flat(text: &str) -> String {
    transcript::sanitize(text)
        .chars()
        .map(|ch| if ch.is_whitespace() { ' ' } else { ch })
        .collect()
}

/// What is said when a command left running has ended.
fn ended_line(task: &rune_tools::EndedTask) -> String {
    let mut line = format!(
        "`{}` {} after {}",
        shorten(&flat(&task.command), COMMAND_SHOWN, true),
        task.how,
        task_age(task.ran)
    );
    if let Some(last) = task.tail.last() {
        line.push_str(": ");
        line.push_str(flat(last).trim());
    }
    line
}

/// The commands that ended since `/tasks` was last asked, each with what it printed
/// last. They are shown once.
fn ended_rows(host: &SessionHost) -> Vec<String> {
    let dim = host.theme().sgr(Slot::Dim, host.depth);
    std::mem::take(&mut *lock_value(&host.ended))
        .iter()
        .flat_map(|task| {
            /// Columns a command has at least, however narrow the terminal is.
            const LEAST: usize = 12;
            let head = format!("{}  {} after {}  ", task.id, task.how, task_age(task.ran));
            let room = usize::from(host.width()).saturating_sub(rune_term::width::str_width(&head));
            let room = room.clamp(LEAST, COMMAND_SHOWN);
            let head = format!("{head}{}", shorten(&flat(&task.command), room, host.ascii));
            let tail = task.tail.iter().map(|line| {
                let line = format!("  {}", transcript::sanitize(line));
                if host.accessible {
                    line
                } else {
                    styled(&dim, &line)
                }
            });
            std::iter::once(head).chain(tail).collect::<Vec<_>>()
        })
        .collect()
}

/// What `/tasks` says of commands when none runs: those that ended, if any.
fn none_running(host: &SessionHost) -> Vec<String> {
    let mut lines = vec![NO_TASKS.to_owned()];
    let ended = ended_rows(host);
    if !ended.is_empty() {
        lines.push("ended since you last looked:".to_owned());
        lines.extend(ended);
    }
    lines
}

/// Returns one row per running command: its id, age, command and last line.
fn task_rows(tasks: &[rune_tools::BackgroundTask], width: usize, ascii: bool) -> Vec<String> {
    tasks
        .iter()
        .map(|task| {
            let head = format!(
                "{}  {}  {}",
                task.id,
                task_age(task.started.elapsed()),
                shorten(&flat(&task.command), COMMAND_SHOWN, ascii)
            );
            let line = flat(task.last_line.trim());
            let room = width
                .saturating_sub(rune_term::width::str_width(&head))
                .saturating_sub(2);
            if line.is_empty() || room == 0 {
                head
            } else {
                format!("{head}  {}", shorten(&line, room, ascii))
            }
        })
        .collect()
}

/// Returns the `/tasks` rows where no picker can run.
pub(super) fn task_list(host: &SessionHost) -> Vec<String> {
    let tasks = host.background_tasks();
    if tasks.is_empty() {
        return none_running(host);
    }
    let mut lines = vec![String::from("running commands")];
    lines.extend(task_rows(&tasks, usize::from(host.width()), host.ascii));
    lines.extend(ended_rows(host));
    lines
}

/// Lists the running commands in a picker, then shows the chosen one's output
/// or stops it. Returns the lines to commit.
pub(super) fn choose_task(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    out: &LiveSink,
) -> Result<Vec<String>> {
    let tasks = host.background_tasks();
    if tasks.is_empty() {
        return Ok(none_running(host));
    }
    let ended = ended_rows(host);
    if !ended.is_empty() {
        host.commit_lines(&ended);
    }
    let draft = reader.line().to_owned();
    reader.clear();
    let rows = task_rows(&tasks, usize::from(host.width()), host.ascii);
    let chosen = pick_index(reader, host, out, "running commands", "enter open", &rows)?;
    let Some(task) = chosen.and_then(|index| tasks.get(index)) else {
        reader.replace(&draft);
        return Ok(Vec::new());
    };
    reader.clear();
    let actions = [String::from("show output"), String::from("stop")];
    let action = pick_index(
        reader,
        host,
        out,
        &super::saved::named(&task.command),
        "enter do it",
        &actions,
    )?;
    reader.replace(&draft);
    match action {
        Some(0) => {
            let dim = host.theme().sgr(Slot::Dim, host.depth);
            let reset = rune_term::engine::Style::RESET;
            let tail = host
                .registry
                .get("shell")
                .and_then(|tool| tool.background_tail(&task.id, TASK_TAIL_LINES))
                .unwrap_or_default();
            let mut lines = vec![format!("output of {}:", task.id)];
            lines.extend(
                tail.lines()
                    .map(|line| format!("{dim}{}{reset}", transcript::sanitize(line))),
            );
            Ok(lines)
        }
        Some(_) => {
            host.stop_task(&task.id);
            Ok(Vec::new())
        }
        None => Ok(Vec::new()),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use rune_agent::history::History;
    use rune_agent::steering::{Cancellation, SteeringQueue};
    use rune_agent::turn::StopReason;
    use rune_core::budget::BudgetSet;
    use rune_core::channel;
    use rune_core::config::PermissionMode;
    use rune_net::transport::Endpoint;
    use rune_policy::approval::ApprovalOutcome;
    use rune_policy::rules::RuleSet;

    use super::*;
    use crate::agent_board::AgentState;
    use crate::session::approval::{ApprovalRequest, approval_lines};
    use crate::session::permissions::lock_rules;
    use crate::session::test_support::{SharedSink, test_host};

    #[test]
    fn stopping_a_task_from_the_picker_answers_an_ask() {
        let mut host = test_host();
        host.registry
            .insert(Box::new(rune_tools::shell::Shell::new(
                &BudgetSet::default(),
            )))
            .expect("registered");
        *host.mode.get_mut().expect("mode") = PermissionMode::Ask;
        host.stop_task("no-such-session");
        let events = host.events.lock().expect("events");
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::ToolDenied { .. })),
            "{events:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::ToolFinished { .. })),
            "{events:?}"
        );
    }

    #[test]
    fn task_rows_name_the_id_age_command_and_last_line() {
        let task = rune_tools::BackgroundTask {
            id: "s1".to_owned(),
            command: "sleep 30".to_owned(),
            started: std::time::Instant::now(),
            last_line: "waiting".to_owned(),
        };
        assert_eq!(
            task_rows(std::slice::from_ref(&task), 80, false),
            ["s1  0s  sleep 30  waiting"]
        );
        let long = rune_tools::BackgroundTask {
            command: "x".repeat(60),
            last_line: "y".repeat(60),
            ..task
        };
        let row = &task_rows(&[long], 70, false)[0];
        assert!(rune_term::width::str_width(row) <= 70, "{row}");
        assert!(
            row.contains(&format!("{}\u{2026}", "x".repeat(39))),
            "{row}"
        );
        assert_eq!(task_age(std::time::Duration::from_secs(65)), "1m05s");
        assert_eq!(task_age(std::time::Duration::from_secs(3725)), "1h02m");
    }

    /// A host whose `subagent` tool starts real children against `base_url`.
    fn subagent_host(base_url: &str) -> SessionHost {
        let mut host = test_host();
        *lock_value(&host.endpoint) = Endpoint::new(base_url, "k");
        let bridge = crate::subagent::Bridge::new(
            rune_agent::Authority {
                mode: PermissionMode::Auto,
                rules: RuleSet::new(),
                workspace: host.context.workspace.clone(),
                roots: vec![host.context.workspace.clone()],
                tools: vec!["read_file".to_owned(), "subagent".to_owned()],
                mcp_view: None,
                generation: 0,
            },
            None,
        );
        host.registry
            .insert(bridge.registered())
            .expect("subagent tool");
        host.tools = host.registry.all_schemas();
        host.subagent = Some(bridge);
        lock_rules(&host.rules).push(rune_policy::rules::Rule::allow(
            "subagent",
            "*",
            rune_policy::decision::Layer::User,
        ));
        host
    }

    /// Waits until `ready` holds, failing the test after a few seconds.
    fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
        let started = std::time::Instant::now();
        while !ready() {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(20),
                "timed out: {what}"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn two_children_show_on_the_board_and_stopping_one_lets_the_other_finish() {
        use rune_testkit::scripted::{ScriptedCall, ScriptedProvider, Turn};
        let child_turn = |key: &str, text: &str, delay_ms: u64| Turn {
            text: Some(text.to_owned()),
            delay_ms,
            match_text: Some(key.to_owned()),
            ..Turn::default()
        };
        let provider = ScriptedProvider::start(vec![
            Turn {
                tool_calls: vec![
                    ScriptedCall {
                        id: "call_a".to_owned(),
                        name: "subagent".to_owned(),
                        arguments: serde_json::json!({"action": "run", "task": "SLOW-KEY scan"}),
                    },
                    ScriptedCall {
                        id: "call_b".to_owned(),
                        name: "subagent".to_owned(),
                        arguments: serde_json::json!({"action": "run", "task": "QUICK-KEY scan"}),
                    },
                ],
                ..Turn::default()
            },
            child_turn("QUICK-KEY", "quick findings", 0),
            child_turn("SLOW-KEY", "slow findings", 4_000),
            Turn::text("both reported"),
        ]);
        let host = subagent_host(&provider.base_url());
        let board = Arc::clone(host.agent_board().expect("board"));
        let mut history = History::new();
        history.push_user("look around");
        let outcome = std::thread::scope(|scope| {
            let turn = scope.spawn(|| turn::run_turn(&mut history, &host));
            wait_until("both children on the board", || board.rows().len() == 2);
            let rows = board.rows();
            let slow = rows
                .iter()
                .find(|row| row.task == "SLOW-KEY scan")
                .expect("slow child")
                .clone();
            let quick = rows
                .iter()
                .find(|row| row.task == "QUICK-KEY scan")
                .expect("quick child")
                .clone();
            // The slow child waits seconds for its reply, so it is still working.
            assert_eq!(slow.state, AgentState::Running);
            assert!(host.running_agents() >= 1);
            assert!(slow.name.starts_with("child-"), "{}", slow.name);
            assert!(quick.name.starts_with("child-"), "{}", quick.name);
            assert_ne!(slow.name, quick.name);
            wait_until("the quick child finished", || {
                board
                    .rows()
                    .iter()
                    .any(|row| row.seq == quick.seq && row.state == AgentState::Done)
            });
            // An answer nobody fetched would go to the parent, with its delay.
            wait_until("the slow child asked", || provider.request_count() >= 3);
            assert!(board.stop(slow.seq));
            let stopped = std::time::Instant::now();
            let outcome = turn.join().expect("turn thread");
            // The stop reaches a request still waiting for its reply.
            assert!(
                stopped.elapsed() < std::time::Duration::from_secs(3),
                "{:?}",
                stopped.elapsed()
            );
            outcome
        })
        .expect("turn");
        assert_eq!(outcome.stop_reason, StopReason::Completed);
        assert_eq!(host.running_agents(), 0);
        let rows = board.rows();
        let state_of = |key: &str| {
            rows.iter()
                .find(|row| row.task.starts_with(key))
                .map(|row| row.state)
        };
        assert_eq!(state_of("QUICK-KEY"), Some(AgentState::Done));
        assert_eq!(state_of("SLOW-KEY"), Some(AgentState::Stopped));
        let quick = rows
            .iter()
            .find(|row| row.task.starts_with("QUICK"))
            .expect("row");
        let transcript: Vec<String> = board
            .transcript(quick.seq)
            .into_iter()
            .map(|entry| entry.text)
            .collect();
        assert!(
            transcript.iter().any(|text| text == "quick findings"),
            "{transcript:?}"
        );
        // The parent heard one result and one stop, and its own turn went on.
        let results: Vec<String> = history
            .turns()
            .iter()
            .flat_map(|turn| turn.parts.iter())
            .filter_map(|part| match part {
                rune_net::message::ContentPart::ToolResult { content, .. } => Some(content.clone()),
                _ => None,
            })
            .collect();
        assert!(
            results.iter().any(|text| text.contains("quick findings")),
            "{results:?}"
        );
        assert!(
            results
                .iter()
                .any(|text| text.contains("the user stopped child-")),
            "{results:?}"
        );
        // A new turn starts with only the children still working.
        host.clear_finished_agents();
        assert!(board.is_empty());
    }

    #[test]
    fn a_background_child_can_be_stopped_while_the_turn_and_the_others_go_on() {
        use rune_testkit::scripted::{ScriptedCall, ScriptedProvider, Turn};
        let background = |id: &str, task: &str| ScriptedCall {
            id: id.to_owned(),
            name: "subagent".to_owned(),
            arguments: serde_json::json!({"action": "run", "task": task, "background": true}),
        };
        let answer = |key: &str, text: &str, delay_ms: u64| Turn {
            text: Some(text.to_owned()),
            delay_ms,
            // Only the child's own request has its task unescaped.
            match_text: Some(format!(":\"{key}")),
            ..Turn::default()
        };
        let mut turns = vec![
            Turn {
                tool_calls: vec![
                    background("call_a", "SLOW-KEY scan"),
                    background("call_b", "QUICK-KEY scan"),
                ],
                ..Turn::default()
            },
            answer("QUICK-KEY", "quick findings", 0),
            answer("SLOW-KEY", "slow findings", 60_000),
        ];
        turns.extend((0..3).map(|_| Turn::text("nothing else to do")));
        let provider = ScriptedProvider::start(turns);
        let host = subagent_host(&provider.base_url());
        let board = Arc::clone(host.agent_board().expect("board"));
        let mut history = History::new();
        history.push_user("look around");
        let outcome = std::thread::scope(|scope| {
            let turn = scope.spawn(|| host.run_turn(&mut history));
            let slow = || {
                board
                    .rows()
                    .into_iter()
                    .find(|row| row.task.starts_with("SLOW"))
            };
            wait_until("the quick child finished", || {
                board.rows().iter().any(|row| row.state == AgentState::Done)
            });
            wait_until("the slow child is at work", || slow().is_some());
            // The parent has answered and waits for it.
            wait_until("the parent waits", || provider.request_count() >= 4);
            assert!(board.stop(slow().expect("row").seq));
            turn.join().expect("turn thread")
        })
        .expect("turn");
        assert_eq!(outcome.stop_reason, StopReason::Completed);
        assert_eq!(host.running_agents(), 0);
        let told: Vec<String> = history
            .turns()
            .iter()
            .map(rune_agent::history::Turn::text)
            .filter(|text| text.contains("<child_result"))
            .collect();
        assert_eq!(told.len(), 2, "{told:?}");
        assert!(told[0].contains("quick findings"), "{told:?}");
        assert!(told[1].contains("the user stopped child-"), "{told:?}");
        assert_eq!(
            outcome
                .calls
                .iter()
                .filter(|call| call.is_arrival())
                .count(),
            2
        );
    }

    #[test]
    fn a_child_approval_is_labelled_and_shown_as_waiting() {
        let mut host = test_host();
        let bridge = crate::subagent::Bridge::new(
            rune_agent::Authority {
                mode: PermissionMode::Auto,
                rules: RuleSet::new(),
                workspace: host.context.workspace.clone(),
                roots: vec![host.context.workspace.clone()],
                tools: vec!["subagent".to_owned()],
                mcp_view: None,
                generation: 0,
            },
            None,
        );
        let shared = Arc::clone(bridge.board());
        host.subagent = Some(bridge);
        shared.start(
            4,
            "explore-4",
            "look",
            Cancellation::new(),
            Arc::new(SteeringQueue::new(1)),
        );
        let (requests, pending) = channel::unbounded();
        *host.approvals.requests.lock().expect("lock") = Some(requests);
        std::thread::scope(|scope| {
            let asked = scope.spawn(|| {
                rune_agent::acting::as_child(4, || {
                    host.request_approval("read_file", "/etc/hosts", "outside".to_owned())
                })
            });
            let request: ApprovalRequest = pending
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("request");
            assert_eq!(request.who.as_deref(), Some("explore-4"));
            assert_eq!(shared.rows()[0].state, AgentState::Approval);
            assert_eq!(
                approval_lines(&request)[..2],
                ["Read /etc/hosts?", "Subagent explore-4 asks"]
            );
            request
                .answer
                .send(ApprovalOutcome::RunOnce.into())
                .expect("answer");
            let (outcome, _) = asked.join().expect("thread");
            assert_eq!(outcome, Outcome::Allow);
            // What is asked about a host says who asks as well.
            let asked = scope
                .spawn(|| rune_agent::acting::as_child(4, || host.ask_about_host("a.test:443")));
            let request: ApprovalRequest = pending
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("request");
            assert_eq!(
                approval_lines(&request)[..2],
                [
                    "Let commands reach this address?",
                    "Subagent explore-4 asks"
                ]
            );
            request
                .answer
                .send(ApprovalOutcome::RunOnce.into())
                .expect("answer");
            let answer = asked.join().expect("thread");
            assert_eq!(answer, rune_tools::hosts::HostAnswer::Once);
        });
        assert_eq!(shared.rows()[0].state, AgentState::Running);
        // The parent's own approvals carry no label.
        let (requests, pending) = channel::unbounded();
        *host.approvals.requests.lock().expect("lock") = Some(requests);
        std::thread::scope(|scope| {
            let asked =
                scope.spawn(|| host.request_approval("read_file", "/etc/hosts", "x".to_owned()));
            let request: ApprovalRequest = pending
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("request");
            assert_eq!(request.who, None);
            request
                .answer
                .send(ApprovalOutcome::Deny.into())
                .expect("answer");
            let _ = asked.join().expect("thread");
        });
    }

    #[test]
    fn accessible_output_announces_children_instead_of_a_chip() {
        use rune_testkit::scripted::{ScriptedProvider, Turn};
        let provider = ScriptedProvider::start(vec![
            Turn::call(
                "call_a",
                "subagent",
                r#"{"action":"run","task":"find the parser\nthen stop"}"#,
            ),
            Turn {
                text: Some("in lex.rs".to_owned()),
                match_text: Some("find the parser".to_owned()),
                ..Turn::default()
            },
            Turn::text("done"),
        ]);
        let mut host = subagent_host(&provider.base_url());
        host.accessible = true;
        host.agent_board().expect("board").set_announce(true);
        let bytes = Arc::new(Mutex::new(Vec::new()));
        *host.screen.live_out.lock().expect("lock") =
            Some(Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes)))));
        let mut history = History::new();
        history.push_user("look");
        turn::run_turn(&mut history, &host).expect("turn");
        let written = String::from_utf8_lossy(&bytes.lock().expect("lock")).into_owned();
        let lines: Vec<&str> = written.lines().collect();
        assert!(
            lines.contains(&"Notice: subagent 1 started: find the parser"),
            "{written}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("Notice: subagent 1 finished (")
                    && line.ends_with(" tokens)")),
            "{written}"
        );
        // No chip in accessible output, even while a child runs.
        let board = Arc::clone(host.agent_board().expect("board"));
        board.start(
            9,
            "child-9",
            "x",
            Cancellation::new(),
            Arc::new(SteeringQueue::new(1)),
        );
        assert_eq!(host.running_agents(), 1);
        assert_eq!(host.footer_agents(), 0);
        host.accessible = false;
        assert_eq!(host.footer_agents(), 1);
    }
}

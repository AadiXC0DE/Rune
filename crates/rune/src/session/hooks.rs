//! Running the hooks of a session, saying what went wrong with them, and telling
//! a user who is looking elsewhere.

use std::io::Write as _;
use std::sync::Arc;

use camino::Utf8Path;
use rune_agent::steering::Cancellation;
use rune_agent::turn::Host;
use rune_core::error::Result;
use rune_term::notify::Channel;
use rune_term::probe::Tri;
use rune_term::shell::Input;
use rune_term::transcript::{self, Entry};

use super::screen::LiveSink;
use super::text::shorten;
use super::{SessionHost, lock_value, setup};

impl SessionHost {
    /// Returns the identifier of the session now running.
    /// Runs `body` with what tool hooks need from this session.
    pub(super) fn with_tool_hooks<T>(
        &self,
        body: impl FnOnce(&crate::hooks::ToolHooks<'_>) -> T,
    ) -> T {
        let session_id = self.session_id_name();
        let turn = self.turn_number();
        let warn = |message: &str| self.hook_failed(message);
        let check = || self.context.check_cancelled();
        let limits = Host::limits(self);
        let workspace = rune_agent::acting::workspace(self.context.workspace());
        body(&crate::hooks::ToolHooks {
            hooks: &self.hooks,
            envelope: crate::hooks::Envelope {
                session_id: &session_id,
                cwd: &workspace,
                turn,
            },
            cancellation: &self.cancellation,
            check: &check,
            warn: &warn,
            credential: &self.credential(),
            max_result_bytes: usize::try_from(
                limits.get_bytes(rune_core::LimitName::MaxToolResultBytes),
            )
            .unwrap_or(usize::MAX),
        })
    }

    /// Runs `body` with what event hooks need from this session.
    pub(super) fn with_event_hooks<T>(
        &self,
        cancellation: &Cancellation,
        body: impl FnOnce(&crate::hooks::EventHooks<'_>) -> T,
    ) -> T {
        let session_id = self.session_id_name();
        let warn = |message: &str| self.hook_failed(message);
        body(&crate::hooks::EventHooks {
            hooks: &self.hooks,
            envelope: crate::hooks::Envelope {
                session_id: &session_id,
                cwd: self.context.workspace(),
                turn: self.turn_number(),
            },
            cancellation,
            warn: &warn,
            credential: &self.credential(),
        })
    }

    /// Raises a desktop notification with `body` when the user is not looking
    /// at the terminal. Written on its own, outside any frame.
    pub(super) fn notify_unfocused(&self, focus: Tri, ran: std::time::Duration, body: &str) {
        if self.notify_channel == Channel::None || !should_notify(focus, ran) {
            return;
        }
        self.show(&rune_term::notify::sequence(
            self.notify_channel,
            "rune",
            body,
            self.caps.tmux,
        ));
    }

    /// Notifies an unfocused user that the turn ended, `finished` or `failed`.
    pub(super) fn notify_turn_end(&self, focus: Tri, ran: std::time::Duration, how: &str) {
        let directory = Utf8Path::new(&self.workspace)
            .file_name()
            .unwrap_or_default();
        self.notify_unfocused(focus, ran, &format!("{how} in {directory}"));
    }

    /// What hooks on a thread of their own need from this session, and where they
    /// leave what went wrong.
    fn detached(&self) -> (crate::hooks::Detached, impl Fn(&str) + Send + 'static) {
        let notices = Arc::clone(&self.hook_notices);
        let hooks = crate::hooks::Detached {
            hooks: self.hooks.clone(),
            session_id: self.session_id_name(),
            cwd: self.context.workspace().to_owned(),
            turn: self.turn_number(),
            credential: self.credential(),
        };
        (hooks, move |message: &str| {
            lock_value(&notices).push(message.to_owned());
        })
    }

    /// Runs `notification` hooks without waiting for them. A failure is shown
    /// once somebody can read it.
    pub(super) fn notify(&self, kind: &str, message: &str) {
        let (hooks, warn) = self.detached();
        hooks.notify(kind, message, warn);
    }

    /// Runs `session_start` hooks: `beside` a prompt that can be typed at already, or
    /// before anything is read.
    pub(super) fn start_hooks(&self, resumed: bool, beside: bool) {
        let event = rune_core::config::HookEvent::SessionStart;
        if !self.hooks.iter().any(|hook| hook.event == event) {
            return;
        }
        let payload = crate::hooks::payload("resumed", resumed);
        let cancellation = Cancellation::new();
        if !beside {
            self.with_event_hooks(&cancellation, |hooks| hooks.observe(event, &payload));
            return;
        }
        let (hooks, warn) = self.detached();
        let stop = cancellation.clone();
        let work = move || hooks.events(&stop, &warn).observe(event, &payload);
        let spawned = crate::on_thread("rune-start-hook", Box::new(work));
        *lock_value(&self.starting) = spawned.ok().map(|thread| Starting {
            thread,
            cancellation,
        });
    }

    /// Keeps in the conversation that a hook failed: its first failure with the reason,
    /// and later how often, since one that is broken fails with every call.
    fn hook_failed(&self, message: &str) {
        // A subagent draws nothing of its own. It is said when the session looks next.
        if rune_agent::acting::seq().is_some() {
            lock_value(&self.hook_notices).push(message.to_owned());
            return;
        }
        let (hook, why) = message
            .split_once(" failed: ")
            .unwrap_or((message, "it does not work"));
        let times = {
            let mut failures = lock_value(&self.hook_failures);
            let times = failures
                .get(hook)
                .copied()
                .unwrap_or(0_u64)
                .saturating_add(1);
            failures.insert(hook.to_owned(), times);
            times
        };
        let line = match times {
            1 => message.to_owned(),
            10 | 100 | 1_000 | 10_000 => format!("{hook} failed {times} times: {why}"),
            _ => return,
        };
        let entry = Entry::warning(line);
        lock_value(&self.transcript).push(entry.clone());
        let mut rows = self.narration_rows();
        rows.extend(self.entry_rows(&[entry]));
        self.commit_lines(&rows);
    }

    /// Moves failures of detached hooks into the transcript.
    pub(super) fn show_hook_notices(&self) {
        let pending = std::mem::take(
            &mut *self
                .hook_notices
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for message in pending {
            self.hook_failed(&message);
        }
    }

    /// Runs `session_end` hooks, writing failures to standard error, since
    /// the terminal region is gone by then.
    fn end_session(&self, reason: &str) {
        // One that is still at the start is not waited for.
        if let Some(Starting {
            thread,
            cancellation,
        }) = lock_value(&self.starting).take()
        {
            cancellation.cancel();
            let _ = thread.join();
        }
        let session_id = self.session_id_name();
        let warn = |message: &str| {
            let _ = writeln!(std::io::stderr(), "warning: {message}");
        };
        // A fresh token: a session ended by cancelling still runs its hooks.
        let cancellation = Cancellation::new();
        crate::hooks::EventHooks {
            hooks: &self.hooks,
            envelope: crate::hooks::Envelope {
                session_id: &session_id,
                cwd: self.context.workspace(),
                turn: self.turn_number(),
            },
            cancellation: &cancellation,
            warn: &warn,
            credential: &self.credential(),
        }
        .observe(
            rune_core::config::HookEvent::SessionEnd,
            &crate::hooks::payload("reason", reason),
        );
    }
}

/// `session_start` hooks that run beside the prompt.
pub(super) struct Starting {
    thread: std::thread::JoinHandle<()>,
    cancellation: Cancellation,
}

/// Waits for `session_start` hooks before the first `input` that has work done, since
/// they may prepare what it needs. The prompt stays alive meanwhile.
pub(super) fn wait_for_start(
    host: &SessionHost,
    reader: &mut rune_term::input::KeyReader,
    out: &LiveSink,
    input: &Input,
) -> Result<()> {
    let text = match input {
        Input::Prompt(text) => text.lines().next().unwrap_or_default().to_owned(),
        Input::Shell(command) | Input::LocalShell(command) => format!("!{command}"),
        Input::Command { name, .. } if matches!(name.as_str(), "init" | "retry") => {
            format!("/{name}")
        }
        _ => return Ok(()),
    };
    let Some(Starting { thread, .. }) = lock_value(&host.starting).take() else {
        return Ok(());
    };
    if !thread.is_finished() {
        /// Columns of the message that are shown.
        const SHOWN: usize = 60;
        let text = shorten(&transcript::sanitize(&text), SHOWN, host.ascii);
        let doing = [format!("\"{text}\" waits for the session_start hook")];
        setup::wait_beside(host, reader, out, &|| doing.to_vec(), &thread)?;
    }
    host.show_hook_notices();
    Ok(())
}

/// Asks the `user_prompt` hooks about a message, beside a prompt that stays alive where
/// keys are read. `None` when the user stopped them: the message is not to be sent then,
/// since one of them may be there to hold it back.
pub(super) fn ask_about_prompt(
    host: &SessionHost,
    reader: &mut rune_term::input::KeyReader,
    out: &LiveSink,
    text: &str,
) -> Result<Option<crate::hooks::PromptOutcome>> {
    let event = rune_core::config::HookEvent::UserPrompt;
    // A fresh token: the last turn's may still be cancelled.
    let cancellation = Cancellation::new();
    if !reader.is_active() || !host.hooks.iter().any(|hook| hook.event == event) {
        let said = host.with_event_hooks(&cancellation, |hooks| hooks.user_prompt(text));
        return Ok(Some(said));
    }
    let (hooks, warn) = host.detached();
    let (stop, text) = (cancellation.clone(), text.to_owned());
    let doing = ["waits for the user_prompt hook".to_owned()];
    let said = setup::meanwhile(host, reader, out, &doing, move || {
        hooks.events(&stop, &warn).user_prompt(&text)
    })?;
    if said.is_none() {
        cancellation.cancel();
    }
    host.show_hook_notices();
    Ok(said)
}

/// Runs a session's `session_end` hooks when it is dropped.
pub(super) struct SessionEnd<'a> {
    pub(super) host: &'a SessionHost,
    /// `None` when the session goes on after this.
    pub(super) reason: Option<&'static str>,
}

impl Drop for SessionEnd<'_> {
    fn drop(&mut self) {
        if let Some(reason) = self.reason {
            crate::herdr::release();
            self.host.end_session(reason);
        }
    }
}

/// How long a turn runs before an unknown focus counts as looking away.
const NOTIFY_AFTER: std::time::Duration = std::time::Duration::from_secs(20);

/// Returns whether a notification is sent, given the terminal's focus and how
/// long the turn has run. Without focus reports only a long turn notifies.
fn should_notify(focus: Tri, ran: std::time::Duration) -> bool {
    match focus {
        Tri::No => true,
        Tri::Unknown => ran > NOTIFY_AFTER,
        Tri::Yes => false,
    }
}

#[cfg(test)]
mod tests {

    use rune_policy::approval::ApprovalOutcome;

    use super::*;
    use crate::session::approval::collect_approval;
    use crate::session::questions::collect_questions;
    use crate::session::test_support::{capture_output, fixture_question, request, test_host};

    #[test]
    fn should_notify_rules() {
        let seconds = std::time::Duration::from_secs;
        assert!(should_notify(Tri::No, seconds(0)));
        assert!(should_notify(Tri::No, seconds(60)));
        assert!(!should_notify(Tri::Yes, seconds(0)));
        assert!(!should_notify(Tri::Yes, seconds(60)));
        assert!(!should_notify(Tri::Unknown, seconds(5)));
        assert!(!should_notify(Tri::Unknown, seconds(20)));
        assert!(should_notify(Tri::Unknown, seconds(25)));
    }

    #[test]
    fn waits_and_turn_ends_notify_only_when_the_user_is_away() {
        let mut host = test_host();
        host.notify_channel = Channel::Osc9;
        let bytes = capture_output(&host);
        let sent = || {
            String::from_utf8_lossy(&std::mem::take(&mut *bytes.lock().expect("bytes")))
                .into_owned()
        };
        let notices = |text: &str| text.matches("\u{1b}]9;").count();
        // No focus report has arrived, so only a turn past 20 seconds notifies.
        *host.turn_started.lock().expect("started") =
            std::time::Instant::now().checked_sub(std::time::Duration::from_secs(30));
        host.cancellation.cancel();
        let request = request("shell", "printf SECRET_PROMPT", "no rule allows it");
        let mut reader = rune_term::input::KeyReader::line_mode();
        assert_eq!(
            collect_approval(&request, &host, &mut reader).outcome,
            ApprovalOutcome::Deny
        );
        let approval = sent();
        assert!(
            approval.contains("\u{1b}]9;rune: waiting for approval: shell\u{1b}\\"),
            "{approval:?}"
        );
        assert_eq!(notices(&approval), 1);
        assert!(
            !approval[approval.find("\u{1b}]9;").expect("notice")..]
                .split("\u{1b}\\")
                .next()
                .expect("body")
                .contains("SECRET_PROMPT")
        );
        let _ = collect_questions(&[fixture_question()], &host, &mut reader);
        let question = sent();
        assert!(
            question.contains("\u{1b}]9;rune: waiting for your answer\u{1b}\\"),
            "{question:?}"
        );
        let seconds = std::time::Duration::from_secs;
        host.notify_turn_end(Tri::Unknown, seconds(5), "finished");
        host.notify_turn_end(Tri::Yes, seconds(60), "finished");
        assert_eq!(sent(), "");
        host.notify_turn_end(Tri::No, seconds(0), "failed");
        assert_eq!(sent(), "\u{1b}]9;rune: failed in tmp\u{1b}\\");
        host.notify_channel = Channel::None;
        host.notify_turn_end(Tri::No, seconds(60), "finished");
        assert_eq!(sent(), "");
    }
}

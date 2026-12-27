//! What a session says about itself: the status line, `/status`, `/settings` and
//! `/statusline`.

use std::fmt::Write as _;

use camino::Utf8Path;
use rune_core::config::{Effort, PermissionMode};
use rune_net::cost::Cost;
use rune_term::footer::{self, FooterState, StatusField, UiState};
use rune_term::theme::ColorDepth;

use super::costs::Totals;
use super::{SessionHost, lock_value};

impl SessionHost {
    /// Reports the running state for the read-only commands.
    ///
    /// Borrowed from live state rather than collected at the start, so a status
    /// line read after `/model` names the model now in effect.
    pub(super) fn info<'a>(&'a self, provider: &'a str, endpoint: &'a str) -> SessionInfo<'a> {
        let counted = self.counted();
        SessionInfo {
            model: self.model_name(),
            provider,
            endpoint,
            mode: self.mode(),
            unsandboxed: self.unsandboxed,
            effort: self.effective_effort().1,
            session_id: self.session_id_name(),
            workspace: &self.workspace,
            terminal: self.terminal().summary(),
            depth: self.depth,
            context_used: self.meter.used.load(std::sync::atomic::Ordering::Relaxed),
            context_source: *self
                .meter
                .source
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            context_limit: self.meter.limit.load(std::sync::atomic::Ordering::Relaxed),
            totals: self
                .costs
                .totals
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            turns: self
                .recorder
                .as_ref()
                .map_or(0, |recorder| lock_value(recorder).settled_turns()),
            spend_limit: self.costs.limit(),
            counted,
        }
    }

    /// Returns the status line for the current state.
    #[cfg(test)]
    pub(super) fn status_line(&self, width: usize) -> String {
        self.status_line_in(width, None)
    }

    /// Returns the footer rows, with `ui` naming an open menu or picker; absent,
    /// the hints follow whether a turn is running.
    pub(super) fn status_line_in(&self, width: usize, ui: Option<UiState>) -> String {
        let other = lock_value(&self.lanes.other).is_some();
        let running = other
            || self
                .turn_started
                .lock()
                .is_ok_and(|started| started.is_some());
        let (_, effort) = self.effective_effort();
        // Read once: a guard taken inside the literal below would last the
        // whole statement.
        let provider_retry = *lock_value(&self.provider_retry);
        let retry_waiting = provider_retry.is_some_and(|retry| retry.delay.is_some());
        let approval_hint = *lock_value(&self.approvals.hint);
        let offline = lock_value(&self.endpoint).offline;
        let agents = self.footer_agents();
        let state = FooterState {
            ascii: self.ascii,
            provider_retry,
            model: self.shown_model(),
            permission_mode: self.mode(),
            planning: self.planning.load(std::sync::atomic::Ordering::Relaxed),
            unsandboxed: self.unsandboxed,
            workspace: self.workspace.clone(),
            context_used: self.meter.used.load(std::sync::atomic::Ordering::Relaxed),
            context_source: *self
                .meter
                .source
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            context_limit: self.meter.limit.load(std::sync::atomic::Ordering::Relaxed),
            session_id: self
                .session_id
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            // A server nobody publishes prices for would say nothing but
            // "unknown" for as long as it is used; `/cost` says it once.
            cost: crate::chatgpt::short_cost(
                self.spend()
                    .words(rune_net::cost::short_dollars)
                    .filter(|cost| {
                        cost != rune_net::cost::UNKNOWN
                            || rune_net::models_dev::catalog_key(self.provider_name()).is_some()
                    }),
                self.provider_name(),
            ),
            ui: ui.unwrap_or(if running {
                UiState::Running
            } else {
                UiState::Idle
            }),
            // Shown only when each fits whole; the newline key is the lowest priority.
            idle_hints: {
                let mut hints = if self.accessible {
                    vec![self.caps.newline_hint()]
                } else {
                    vec![
                        "@ files",
                        "shift-tab mode",
                        "? keys",
                        self.caps.newline_hint(),
                    ]
                };
                if self
                    .drafts
                    .on_chip
                    .load(std::sync::atomic::Ordering::Relaxed)
                {
                    hints.insert(0, "ctrl-o expands the paste");
                }
                if self.lanes_pending() {
                    hints.insert(0, "alt-up edit queued");
                }
                hints
            },
            running_hints: {
                let mut hints = Vec::new();
                if !other {
                    hints.push("tab send later");
                }
                if agents > 0 {
                    hints.push("ctrl-x subagents");
                }
                if self.lanes_pending() {
                    hints.push("alt-up edit queued");
                }
                hints
            },
            stop_hint: (retry_waiting
                && provider_retry.is_some_and(|retry| retry.kind == footer::LIMIT))
            .then_some("esc stops waiting"),
            enter_hint: other.then_some("enter send after this"),
            gesture_hint: if running && ui.is_none_or(|ui| ui == UiState::Running) {
                self.gesture_hint()
            } else if matches!(ui, Some(UiState::Approval | UiState::Card | UiState::Menu)) {
                approval_hint
            } else {
                None
            },
            // Without a model there is no window to fill.
            fields: Some(
                lock_value(&self.statusline)
                    .iter()
                    .copied()
                    .filter(|field| *field != StatusField::Context || self.setup.is_connected())
                    .collect(),
            ),
            branch: lock_value(&self.branch).clone(),
            effort: (effort != Effort::Auto).then(|| effort.to_string()),
            queued: lock_value(&self.lanes.queued).len(),
            net: self.network.load(std::sync::atomic::Ordering::Relaxed) && !offline,
            mcp: self.mcp.as_ref().map(|client| client.server_count()),
            tasks: self.background_tasks().len(),
            agents,
        };
        let layout = footer::solve(
            (
                u16::try_from(width).unwrap_or(80),
                self.screen
                    .height
                    .load(std::sync::atomic::Ordering::Relaxed),
            ),
            1,
            false,
            footer::DEFAULT_MINIMUM_ROWS,
        );
        footer::render(&state, &layout, &self.theme(), width, self.depth).join("\n")
    }

    /// Returns the footer rows for the current state, then the messages
    /// waiting for a turn, so those sit directly above the prompt.
    pub(super) fn status_rows(&self, ui: Option<UiState>) -> Vec<String> {
        let width = usize::from(self.width());
        let mut rows: Vec<String> = self
            .status_line_in(width, ui)
            .lines()
            .map(str::to_owned)
            .collect();
        if !self.card_is_open() {
            rows.extend(self.pinned_plan(width));
        }
        rows.extend(self.lane_rows(width));
        rows
    }

    /// Reads the workspace's branch again, since a turn may have switched it.
    pub(super) fn refresh_branch(&self) {
        *lock_value(&self.branch) = git_branch(Utf8Path::new(&self.workspace));
    }
}

/// What `no sandbox` in the status row means, and what can be done about it.
const NO_SANDBOX: &str = if cfg!(windows) {
    "none: commands run as you, held back only by the permissions above; \
     `rune config set sandbox windows` changes that on a recent Windows 11"
} else {
    "none: commands run as you, held back only by the permissions above; `rune doctor` says \
     what is missing"
};

/// Renders the session's current state.
///
/// Reads nothing from disk, because the point of the command is to answer
/// questions about the running session rather than about the machine.
#[must_use]
pub(super) fn render_status(info: &SessionInfo<'_>) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "model          {}", info.model);
    let _ = writeln!(out, "provider       {}", info.provider);
    let _ = writeln!(out, "endpoint       {}", info.endpoint);
    let _ = writeln!(out, "permissions    {}", info.mode.label());
    if info.unsandboxed {
        let _ = writeln!(out, "sandbox        {NO_SANDBOX}");
    }
    let _ = writeln!(out, "effort         {}", info.effort);
    let _ = writeln!(out, "session        {}", info.session_id);
    let _ = writeln!(out, "workspace      {}", info.workspace);
    let _ = writeln!(out, "terminal       {}", info.terminal);
    let _ = writeln!(out, "colors         {}", info.depth.name());
    let _ = write!(
        out,
        "context        {}",
        footer::format_tokens(info.context_used)
    );
    if info.context_limit == 0 {
        // A window that is not known is left unnamed rather than shown as a
        // share of a number this program does not have.
        let _ = writeln!(out, " (window unknown)");
    } else {
        let percent = info
            .context_used
            .saturating_mul(100)
            .checked_div(info.context_limit)
            .unwrap_or(0)
            .min(100);
        let _ = writeln!(
            out,
            " of {} ({percent}%)",
            footer::format_tokens(info.context_limit)
        );
    }
    if let Some(source) = info.context_source {
        let _ = writeln!(out, "context source {source} (estimate)");
    } else {
        let _ = writeln!(out, "context source provider-reported");
    }
    out.trim_end().to_owned()
}

/// Lists the status row fields, or turns one on or off for this session.
///
/// A field turned back on returns to its place in the default order.
pub(super) fn set_statusline(host: &SessionHost, requested: Option<&str>) -> String {
    let mut shown = lock_value(&host.statusline);
    let Some(name) = requested else {
        let fields = StatusField::ALL
            .into_iter()
            .chain(shown.iter().copied())
            .fold(Vec::new(), |mut order: Vec<StatusField>, field| {
                if !order.contains(&field) {
                    order.push(field);
                }
                order
            })
            .into_iter()
            .map(|field| (shown.contains(&field), field.name()));
        // Accessible output is one line per event, so the list is one line.
        if host.accessible {
            let fields: Vec<String> = fields
                .map(|(on, name)| format!("{name} {}", if on { "on" } else { "off" }))
                .collect();
            return format!("status line: {}", fields.join(", "));
        }
        let tick = if host.ascii { "+" } else { "\u{2713}" };
        let fields: Vec<String> = fields
            .map(|(on, name)| format!("{} {name}", if on { tick } else { " " }))
            .collect();
        return format!(
            "{}\n/statusline <field> turns one on or off",
            fields.join("\n")
        );
    };
    let Some(field) = StatusField::from_name(name) else {
        let names: Vec<&str> = StatusField::ALL.iter().map(|field| field.name()).collect();
        return format!(
            "unknown status field `{name}`; fields: {}",
            names.join(", ")
        );
    };
    if let Some(at) = shown.iter().position(|&shown| shown == field) {
        shown.remove(at);
        return format!("{} off", field.name());
    }
    let rank = |field: StatusField| StatusField::ALL.iter().position(|&known| known == field);
    let at = shown
        .iter()
        .position(|&other| rank(other) > rank(field))
        .unwrap_or(shown.len());
    shown.insert(at, field);
    format!("{} on", field.name())
}

/// Returns the branch checked out in the repository that holds `workspace`,
/// or the first seven characters of a detached commit.
///
/// Reads `HEAD` directly, a few KiB at most, without starting a process.
pub(super) fn git_branch(workspace: &Utf8Path) -> Option<String> {
    use std::io::Read as _;
    const LIMIT: u64 = 4096;
    let read = |path: &Utf8Path| -> Option<String> {
        let mut text = String::new();
        std::fs::File::open(path)
            .ok()?
            .take(LIMIT)
            .read_to_string(&mut text)
            .ok()?;
        Some(text)
    };
    let dot_git = workspace
        .ancestors()
        .map(|dir| dir.join(".git"))
        .find(|path| path.exists())?;
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else {
        let link = read(&dot_git)?;
        let target = Utf8Path::new(
            link.lines()
                .find_map(|line| line.strip_prefix("gitdir: "))?
                .trim(),
        );
        if target.is_absolute() {
            target.to_path_buf()
        } else {
            dot_git.parent()?.join(target)
        }
    };
    let head = read(&git_dir.join("HEAD"))?;
    let head = head.trim();
    if let Some(name) = head.strip_prefix("ref: refs/heads/") {
        return (!name.is_empty()).then(|| name.to_owned());
    }
    if head.len() >= 7 && head.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return head.get(..7).map(str::to_owned);
    }
    None
}

/// Renders the settings that govern the running session.
#[must_use]
pub(super) fn render_settings(info: &SessionInfo<'_>) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "model          {}", info.model);
    let _ = writeln!(out, "provider       {}", info.provider);
    let _ = writeln!(out, "permissions    {}", info.mode.label());
    let _ = writeln!(out, "effort         {}", info.effort);
    let _ = write!(
        out,
        "context window {}",
        if info.context_limit == 0 {
            "unknown".to_owned()
        } else {
            footer::format_tokens(info.context_limit)
        }
    );
    let _ = writeln!(out);
    out.trim_end().to_owned()
}

/// What the read-only commands report about the running session.
///
/// A struct rather than a list of arguments so adding a field does not change
/// every call site, and so a test can build one without a session.
pub(super) struct SessionInfo<'a> {
    /// Model the session is sending to.
    ///
    /// Owned because it lives behind a lock that can change while the session
    /// runs, so it cannot be handed out as a reference.
    pub(super) model: String,
    /// Provider name as written in configuration.
    pub(super) provider: &'a str,
    /// Endpoint requests are sent to.
    pub(super) endpoint: &'a str,
    /// Permission mode in force.
    pub(super) mode: PermissionMode,
    /// Whether commands run without a sandbox.
    pub(super) unsandboxed: bool,
    /// Reasoning effort in force.
    pub(super) effort: Effort,
    /// Session identifier.
    ///
    /// Owned because `/new` replaces it while the session runs, so it cannot be
    /// handed out as a reference.
    pub(super) session_id: String,
    /// Workspace the session runs in.
    pub(super) workspace: &'a str,
    /// What the terminal reported at startup, as one line.
    pub(super) terminal: String,
    /// Color depth the session draws with.
    pub(super) depth: ColorDepth,
    /// Tokens spent from the context window.
    pub(super) context_used: u64,
    /// Source of an estimate, absent for live provider-reported readings.
    pub(super) context_source: Option<&'static str>,
    /// Size of the context window, zero when none is known.
    pub(super) context_limit: u64,
    /// What this session has spent so far.
    pub(super) totals: Totals,
    /// Turns the session has had, zero when it is not recorded.
    pub(super) turns: u64,
    /// The spend at which requests stop, in millionths of a dollar, when set.
    pub(super) spend_limit: Option<u64>,
    /// What counts against that limit.
    pub(super) counted: Cost,
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use rune_agent::Host;
    use rune_agent::turn::{Event, StopReason};

    use super::*;
    use crate::session::saved::event_entries;
    use crate::session::test_support::{SharedSink, end_frame_interval, test_host, test_info};

    #[test]
    fn retry_frames_replace_one_status_row_and_preserve_the_draft() {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let host = test_host();
        *host.screen.live_out.lock().expect("output") =
            Some(Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes)))));
        host.draw_stream_with("saved draft", 5);
        let mut grid = rune_term::Grid::new(80, 24).expect("grid");
        let replay = |grid: &mut rune_term::Grid| {
            grid.feed(&std::mem::take(&mut *bytes.lock().expect("bytes")))
                .expect("feed");
            let screen = grid.text();
            let hint_rows = screen
                .lines()
                .filter(|row| {
                    [UiState::Idle, UiState::Running]
                        .iter()
                        .any(|&ui| row.trim_end().starts_with(footer::hints(ui)))
                })
                .count();
            assert_eq!(hint_rows, 1, "{screen}");
            assert!(screen.contains("> saved draft"), "{screen}");
            assert_eq!(grid.cursor().col, 7);
            screen
        };
        replay(&mut grid);
        for (attempt, delay) in [(2, 250), (3, 500)] {
            end_frame_interval(&host);
            host.emit(Event::ProviderRetry {
                step: 1,
                next_attempt: attempt,
                max_attempts: 3,
                delay: std::time::Duration::from_millis(delay),
                retry_at: std::time::SystemTime::now(),
                kind: "rate_limited",
            });
            let screen = replay(&mut grid);
            // While it waits, the activity row counts the retry down and the
            // status row leaves it out.
            assert!(!screen.contains("provider retry"), "{screen}");
            assert_eq!(
                screen
                    .matches(&format!(
                        "unconfigured limits requests; again in 0s ({attempt} of 3)"
                    ))
                    .count(),
                1,
                "{screen}"
            );
            end_frame_interval(&host);
            host.emit(Event::StepRestarted { step: 1 });
            let screen = replay(&mut grid);
            assert!(
                screen.contains(&format!("provider retry {attempt}/3 ·")),
                "{screen}"
            );
            assert!(!screen.contains("ms"), "{screen}");
        }
        // A successful request clears the row before tool approval can begin.
        // A new step and finalization also clear it; host error finalization
        // does so before close_turn redraws the failed exchange.
        for event in [
            Event::ProviderRetryFinished { step: 1 },
            Event::TurnStarted { step: 2 },
            Event::Finished {
                reason: StopReason::Cancelled,
                usage: rune_net::stream::Usage::default(),
                last_request: rune_net::stream::Usage::default(),
                steps: 1,
            },
        ] {
            end_frame_interval(&host);
            host.emit(event);
            assert!(!replay(&mut grid).contains("provider retry"));
            end_frame_interval(&host);
            host.emit(Event::ProviderRetry {
                step: 1,
                next_attempt: 2,
                max_attempts: 3,
                delay: std::time::Duration::from_millis(250),
                retry_at: std::time::SystemTime::now(),
                kind: "rate_limited",
            });
            replay(&mut grid);
        }
        host.clear_provider_retry();
        host.draw_stream();
        assert!(!replay(&mut grid).contains("provider retry"));
        assert!(event_entries(&host).is_empty());
    }

    #[test]
    fn the_status_line_is_drawn_above_the_input() {
        // Where a reader looks for it, and where it does not move as an answer
        // arrives.
        let host = test_host();
        let bytes = host
            .paint(&[], None, &["> ".to_owned()], &[], (0, 2))
            .expect("painted");
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let status = text.find("auto").expect("the status line");
        let input = text.find("> ").expect("the input row");
        assert!(
            status < input,
            "the status line was drawn below the input: {text:?}"
        );
    }

    #[test]
    fn the_live_region_carries_the_status_line() {
        let host = test_host();
        let bytes = host.paint(&[], None, &[], &[], (0, 0)).expect("painted");
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert!(
            text.contains("test"),
            "the status line was not drawn: {text:?}"
        );
        assert!(text.contains("auto"), "{text:?}");
    }

    #[test]
    fn the_status_line_names_the_model_and_the_mode() {
        let host = test_host();
        let line = host.status_line(120);
        assert!(line.contains("test"), "{line}");
        assert!(line.contains("auto"), "{line}");
        assert!(line.contains("ctx"), "{line}");
    }

    #[test]
    fn the_status_line_reports_the_context_already_spent() {
        let host = test_host();
        let before = host.status_line(120);
        assert!(before.contains("ctx 0%"), "{before}");
        host.record_context_size(64_000);
        let after = host.status_line(120);
        assert!(
            !after.contains("ctx 0%"),
            "usage was not reflected: {after}"
        );
    }

    #[test]
    fn the_status_command_names_the_model_in_effect() {
        let host = test_host();
        host.set_model("picked/model", None, None);
        let info = host.info("chat_completions", "https://example.invalid/v1");
        let rendered = render_status(&info);
        assert!(rendered.contains("picked/model"), "{rendered}");
        assert!(rendered.contains("chat_completions"), "{rendered}");
        assert!(rendered.contains("sessiontest1"), "{rendered}");
    }

    #[test]
    fn what_no_sandbox_means_is_said_by_the_status_command() {
        let mut host = test_host();
        assert!(!host.status_line(120).contains("sandbox"));
        assert!(!render_status(&host.info("p", "e")).contains("sandbox"));
        host.unsandboxed = true;
        assert!(host.status_line(120).contains("· no sandbox"));
        let rendered = render_status(&host.info("p", "e"));
        assert!(
            rendered.contains("\nsandbox        none: commands run as you, "),
            "{rendered}"
        );
    }

    #[test]
    fn the_status_command_names_the_terminal_after_the_workspace() {
        let mut host = test_host();
        host.caps.name = Some("FakeTerm(1.0)".to_owned());
        host.caps.background = Some((0x1e, 0x1e, 0x1e));
        let rendered = render_status(&host.info("p", "e"));
        let rows: Vec<&str> = rendered.lines().collect();
        let at = rows
            .iter()
            .position(|row| row.starts_with("workspace "))
            .expect("workspace row");
        assert_eq!(
            rows[at + 1],
            "terminal       FakeTerm(1.0); background #1e1e1e (dark); synchronized output \
             unknown; kitty keyboard no; tmux no; ssh no"
        );
    }

    #[test]
    fn the_status_command_names_the_colour_depth() {
        for depth in ColorDepth::ALL {
            let mut info = test_info();
            info.depth = depth;
            let rendered = render_status(&info);
            let workspace = rendered.find("workspace      /w").expect("workspace row");
            let colors = rendered
                .find(&format!("colors         {}\n", depth.name()))
                .expect("colors row");
            assert!(workspace < colors, "{rendered}");
        }
    }

    #[test]
    fn a_status_line_never_prints_the_credential() {
        // The endpoint carries the credential beside its address, so a status
        // row built from the wrong field would leak the key to the screen.
        let host = test_host();
        let info = host.info("chat_completions", "https://example.invalid/v1");
        let rendered = render_status(&info);
        assert!(!rendered.contains("sk-"), "{rendered}");
    }

    #[test]
    fn the_status_command_names_an_unknown_window_rather_than_a_share_of_it() {
        let mut info = test_info();
        info.context_limit = 0;
        info.context_used = 500;
        let rendered = render_status(&info);
        assert!(rendered.contains("window unknown"), "{rendered}");
        assert!(!rendered.contains('%'), "{rendered}");
    }

    #[test]
    fn the_settings_command_reports_what_is_in_force() {
        let rendered = render_settings(&test_info());
        assert!(rendered.contains("permissions    auto"), "{rendered}");
        assert!(rendered.contains("context window 128.0k"), "{rendered}");
    }

    #[test]
    fn git_branch_reads_head_without_a_subprocess() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8Path::from_path(dir.path()).expect("utf-8");
        let repo = root.join("repo");
        let nested = repo.join("src/deep");
        std::fs::create_dir_all(repo.join(".git")).expect("git dir");
        std::fs::create_dir_all(&nested).expect("nested");
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/feat/footer\n").expect("head");
        assert_eq!(git_branch(&nested).as_deref(), Some("feat/footer"));
        std::fs::write(
            repo.join(".git/HEAD"),
            "0123456789abcdef0123456789abcdef01234567\n",
        )
        .expect("detached");
        assert_eq!(git_branch(&repo).as_deref(), Some("0123456"));

        let worktree = root.join("worktree");
        let admin = root.join("admin/worktrees/one");
        std::fs::create_dir_all(&worktree).expect("worktree");
        std::fs::create_dir_all(&admin).expect("admin");
        std::fs::write(admin.join("HEAD"), "ref: refs/heads/side\n").expect("head");
        std::fs::write(worktree.join(".git"), format!("gitdir: {admin}\n")).expect("link");
        assert_eq!(git_branch(&worktree).as_deref(), Some("side"));
        std::fs::write(worktree.join(".git"), "gitdir: ../admin/worktrees/one\n")
            .expect("relative link");
        assert_eq!(git_branch(&worktree).as_deref(), Some("side"));

        let broken = root.join("broken");
        std::fs::create_dir_all(broken.join(".git")).expect("empty git dir");
        assert_eq!(git_branch(&broken), None, "no HEAD");
        std::fs::write(broken.join(".git/HEAD"), "garbage\n").expect("head");
        assert_eq!(git_branch(&broken), None, "unrecognised HEAD");
        let stray = root.join("stray");
        std::fs::create_dir_all(&stray).expect("stray");
        std::fs::write(stray.join(".git"), "not a link\n").expect("file");
        assert_eq!(git_branch(&stray), None, "a .git file without gitdir");
    }

    #[test]
    fn statusline_command_toggles_a_field() {
        let host = test_host();
        let listed = set_statusline(&host, None);
        assert_eq!(
            listed.lines().count(),
            StatusField::ALL.len() + 1,
            "{listed}"
        );
        assert!(
            listed.starts_with("\u{2713} mode\n\u{2713} queued\n"),
            "{listed}"
        );
        assert!(host.status_line(200).contains("auto"));
        assert_eq!(set_statusline(&host, Some("mode")), "mode off");
        assert!(set_statusline(&host, None).starts_with("  mode\n"));
        assert!(!host.status_line(200).contains("auto"), "mode hidden");
        assert_eq!(set_statusline(&host, Some("Mode")), "mode on");
        assert_eq!(
            lock_value(&host.statusline).as_slice(),
            StatusField::ALL.as_slice(),
            "back in its place"
        );
        assert!(host.status_line(200).contains("auto"));
        assert_eq!(
            set_statusline(&host, Some("retry")),
            "unknown status field `retry`; fields: mode, queued, agents, model, effort, branch, \
             context, cost, unsandboxed, net, mcp, tasks, workspace, session"
        );
    }
}

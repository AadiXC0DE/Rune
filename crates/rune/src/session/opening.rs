//! Starting a session: everything that is read, asked and drawn once before the
//! first prompt.

use std::io::{BufRead, IsTerminal as _};
use std::sync::{Arc, Mutex};

use camino::Utf8Path;
use rune_agent::history::History;
use rune_agent::steering::SteeringQueue;
use rune_core::config::AutoUpgrade;
use rune_core::error::Result;
use rune_core::id::SessionId;
use rune_core::paths::Paths;
use rune_term::footer::StatusField;
use rune_term::notify::Channel;
use rune_term::probe::TerminalEnv;
use rune_term::shell::InputSource;
use rune_term::theme::{Slot, detect_depth};
use rune_term::transcript::{self, Entry};

use super::approval::Approvals;
use super::calls::{Calls, hyperlinks_enabled};
use super::composer::{Drafts, prompt_marker};
use super::context_meter::Meter;
use super::costs::Costs;
use super::doing::Doing;
use super::models::resolve_context_window;
use super::past;
use super::plan_block::{PLAN_PIN_MIN_HEIGHT, PlanBlock};
use super::prefix::Prefix;
use super::saved::{attach_results, interrupted_prompt, replayed, unfinished_stop};
use super::screen::{LiveSink, Screen, supports_progress, terminal_height, terminal_width};
use super::status::git_branch;
use super::stream::{ReasoningMode, Stream};
use super::text::{shorten, shorten_middle, styled};
use super::theme::resolve_theme;
use super::turn_report::Recovery;
use super::turns::Lanes;
use super::undo::{Undo, load_preimages, start_checkpoints};
use super::warming::Warming;
use super::{
    Ended, Live, SessionConfig, SessionHost, Standing, converse, lock_value, reconnect, setup,
    tool_names,
};
use crate::live_prompt::{Opening, Place, Writes};
use crate::parts::Parts;
use crate::session_log::{self, Recorder};

/// Runs an interactive session.
///
/// Returns the exit code the process should use.
pub fn run<R: BufRead + Send + 'static, W: std::io::Write + Send + 'static>(
    mut config: SessionConfig,
    input: R,
    output: W,
) -> Result<u8> {
    // Every width measured from here on, the first frame included, has to agree
    // with how the terminal draws ambiguous characters.
    rune_term::width::set_ambiguous_width(config.parts.settings.ambiguous_width);
    // A console that does not take terminal sequences would print them as
    // text, so it gets the line interface.
    #[cfg(windows)]
    let console_notice: Option<&str> = if !config.accessible
        && std::io::IsTerminal::is_terminal(&std::io::stdout())
        && !rune_term::modes::enable_virtual_terminal()
    {
        config.accessible = true;
        Some(CONSOLE_WITHOUT_SEQUENCES)
    } else {
        None
    };
    #[cfg(not(windows))]
    let console_notice: Option<&str> = None;
    let Parts {
        settings,
        endpoint,
        compat,
        prices,
        helper_usage,
        rules,
        registry,
        tools,
        subagent,
        servers,
        direct,
        review,
        context,
        notices,
    } = config.parts;
    let limits = settings.limits.clone();
    let model_limits =
        crate::model_limits::resolve(&settings, &config.paths, &settings.model, None);
    let checkpoint_notices = config.late;
    let refusals = crate::permissions::refusals(&settings);
    let opening = Opening::new(
        Place {
            workspace: &config.workspace,
            limits: &limits,
            experiments: settings.experiments,
            reads_files: settings.context,
        },
        &Writes {
            config_root: &config.paths.config_root,
            refusals: refusals.as_deref(),
            tools: &tool_names(&tools),
            overlay: compat.resolve(&settings.model).1.prompt_overlay,
        },
    );

    // Looked for before this one is there, which would be the newest then.
    let last_here = (config.resume.is_none() && settings.banner && !config.accessible)
        .then(|| session_log::newest_in(&config.paths, &config.workspace))
        .flatten();

    // A resumed session continues its stored conversation; a new one starts
    // empty and writes a fresh log.
    let (recorder, mut history, resumed) = if let Some(id) = &config.resume {
        let (recorder, history, state) = session_log::load(&config.paths, id)?;
        (recorder, history, Some(state))
    } else {
        let id = SessionId::generate();
        let recorder = Recorder::create(&config.paths, &id)?;
        // Recorded before the first turn, so the session is attributable to its
        // workspace even if the run ends immediately.
        recorder.set_workspace(&config.workspace)?;
        (recorder, History::new(), None)
    };
    let moved = resumed.as_ref().and_then(|state| {
        crate::session_folder::Other::than(&config.workspace, state.workspace.as_deref())
    });
    if moved.is_some() {
        // Before the checkpoints are read: those of the other folder are not of this one.
        recorder.set_workspace(&config.workspace)?;
    }
    // Pins added from here on reach the model as updates, not in the prefix.
    history.freeze_pins();
    let results_notice = attach_results(&mut history, &config.paths, &recorder.id());
    let takeover_notice = recorder.takeover_notice();
    recorder.clear_half_written(&config.workspace);

    // Opened once. A history that failed to load is not fatal: recall is a
    // convenience, and losing it must not cost the session.
    let history_file = crate::prompt_history::History::open(&config.paths).ok();

    // Discovered once, because a command file that changes mid-session would
    // otherwise make an invocation mean two different things.
    let commands =
        rune_context::commands::discover(&config.workspace, &Paths::from_process().config_root)
            .unwrap_or_default();

    // Read before raw mode, so a bad file stops the start on a plain terminal.
    let keymap = crate::keys_file::load(&config.paths.keys_file())?;

    // Enable raw input before announcing the session. Otherwise input sent in
    // response to the banner can have its Enter translated by canonical mode
    // before the key reader starts, leaving a complete prompt unsubmitted.
    let mut reader = if config.accessible {
        rune_term::input::KeyReader::line_mode()
    } else {
        rune_term::input::KeyReader::new()
    };
    if let Some(keymap) = keymap {
        reader.set_keymap(keymap);
    }
    let keyed = reader.is_active();
    rune_term::modes::before_exit(end_what_runs);

    let probe = rune_term::probe::run(
        TerminalEnv::from_lookup(|k| std::env::var(k).ok()),
        keyed && !config.accessible && std::env::var("RUNE_NO_PROBE").as_deref() != Ok("1"),
    );
    reader.take_early(&probe.typed, probe.pasted);
    rune_term::modes::push_keyboard(probe.caps.key_protocol());
    // A Windows console reports the focus without being asked.
    if probe.ran && !cfg!(windows) {
        rune_term::modes::enable_focus();
    }

    // Resolved before the host literal because the registry is moved into it,
    // and because the reasoning lane's colour has to be read off the theme
    // before the theme itself moves into the host.
    let (theme, theme_warning) = resolve_theme(
        &settings,
        &config.paths,
        rune_term::theme::ground(&probe.caps),
    );
    let depth = detect_depth(&settings.color, std::io::stdout().is_terminal(), |key| {
        std::env::var(key).ok()
    });
    let reasoning_escape = theme.sgr(Slot::Dim, depth);

    let session_images = crate::attachments::SessionImages::default();

    let (initial_context, context_source) = recorder.resumed_context();
    let left = resumed
        .as_ref()
        .map(|state| crate::left_running::of(&state.events))
        .unwrap_or_default();
    let (past, interrupted, unfinished) = match &resumed {
        Some(state) => (
            replayed(&history, state, &left),
            interrupted_prompt(state),
            unfinished_stop(state, &history),
        ),
        None => (Vec::new(), None, None),
    };
    let session_id = recorder.id();
    let recorder = Arc::new(Mutex::new(recorder));
    let (checkpoints, no_repository) = start_checkpoints(
        &config.paths,
        &config.workspace,
        settings.checkpoints,
        session_id.as_str(),
        &recorder,
        &checkpoint_notices,
    );
    if let Some(checkpoints) = &checkpoints {
        checkpoints.prepare();
    }
    // Without a repository the edit pre-images are kept on disk instead, so
    // `/undo` still works after a restart.
    // A resumed session can undo the turns it ran before, so its timeline is
    // rebuilt from the checkpoints and restores its log holds.
    if let (Some(checkpoints), Some(id)) = (&checkpoints, &config.resume) {
        let said = checkpoints.follow_log(&config.paths, id, false);
        lock_value(&checkpoint_notices).extend(said.map(str::to_owned));
    }
    let (preimage_dir, resumed_undo) = if no_repository {
        let dir = config.paths.session_dir(&session_id).join("preimages");
        let mut loaded = load_preimages(&dir);
        loaded.keep_those_of(&config.paths, &session_id);
        if let Ok(mut notices) = checkpoint_notices.lock() {
            notices.append(&mut loaded.notices);
        }
        (Some(dir), loaded)
    } else {
        (None, super::undo::LoadedPreimages::default())
    };
    let live_tail = Arc::new(Mutex::new(Vec::new()));
    let context = context.with_live_tail(Arc::clone(&live_tail));
    // A resumed session with the same provider and model opens with the
    // instructions and tools it was started with, so the provider's cached
    // prefix still applies; changes on disk since reach it as updates.
    let saved_prefix = config.resume.as_ref().and_then(|id| {
        crate::session_prefix::load(&config.paths, id).filter(|saved| {
            saved.fits(settings.provider.as_str(), &settings.model, |name| {
                tools.iter().any(|tool| tool.name == name) || registry.get(name).is_some()
            })
        })
    });
    let reuse_prefix = saved_prefix.is_some();
    let tools = match saved_prefix {
        Some(saved) => opening.go_on_with(saved),
        None => tools,
    };
    let hyperlinks = hyperlinks_enabled(
        &settings.hyperlinks,
        &probe.caps,
        depth,
        config.accessible,
        |key| std::env::var(key).ok(),
    );
    let notify_channel = if keyed && !config.accessible && std::io::stdout().is_terminal() {
        rune_term::notify::channel(
            rune_term::notify::Notify::from_setting(&settings.notify),
            &probe.caps,
        )
    } else {
        Channel::None
    };
    let told = keyed && !config.accessible && settings.terminal_status;
    if told {
        crate::herdr::start();
    }
    let mut host = SessionHost {
        prefix: Prefix::new(
            opening,
            settings
                .agent
                .as_ref()
                .and_then(crate::agent_profiles::instructions_block),
        ),
        usage_paths: Some(config.paths.clone()),
        hooks: settings.hooks.clone(),
        accessible: config.accessible,
        ascii: settings.ascii,
        recorder: Some(Arc::clone(&recorder)),
        endpoint: Mutex::new(endpoint),
        compat,
        dialect: Box::new(crate::attachments::SharedImages {
            dialect: crate::provider_setup::dialect_for(&settings.provider),
            data: Arc::clone(&session_images),
        }),
        model: Mutex::new(settings.model.clone()),
        user_shell: Mutex::new(Vec::new()),
        tools,
        rules: Mutex::new(rules),
        mode: Mutex::new(settings.permission_mode),
        permission_settings: settings.clone(),
        user_rules: Mutex::new(settings.user_rules.clone()),
        effort: Mutex::new(settings.effort),
        effort_set: std::sync::atomic::AtomicBool::new(
            settings.source_of("effort") != rune_core::config::Layer::Default,
        ),
        mode_set: std::sync::atomic::AtomicBool::new(crate::goes_on::is_chosen(&settings)),
        effort_noticed: Mutex::new(rune_core::SortedSet::new()),
        fast_mode: settings.fast_mode,
        limits: limits.clone(),
        turn_context: Mutex::new(context.fork()),
        context,
        registry,
        mcp: direct,
        mcp_panel: Mutex::new(servers),
        subagent,
        cancellation: config.questions.cancellation.clone(),
        steering: SteeringQueue::from_limits(&limits),
        lanes: Lanes::default(),
        model_ids: Mutex::new(Vec::new()),
        recent_models: Mutex::new(vec![settings.model.clone()]),
        last_failed: Mutex::new(interrupted.map(|text| (text, Recovery::None))),
        continue_offer: Mutex::new(unfinished),
        refusal: Mutex::new(None),
        plan_block: PlanBlock::new(terminal_height() >= PLAN_PIN_MIN_HEIGHT),
        files: crate::file_index::SharedIndex::default(),
        touched: Mutex::new(rune_core::SortedSet::new()),
        drafts: Drafts::default(),
        events: Arc::new(Mutex::new(Vec::new())),
        goal_judge: std::sync::atomic::AtomicBool::new(false),
        provider_retry: Mutex::new(None),
        limit: rune_agent::limit::LimitWait::new(std::time::Duration::ZERO, None, crate::when::now),
        limit_wait_stopped: std::sync::atomic::AtomicBool::new(false),
        meter: Meter::new(
            initial_context,
            context_source,
            model_limits.context_window.unwrap_or_default(),
        ),
        prices,
        vision: std::sync::atomic::AtomicBool::new(false),
        tool_images: crate::attachments::ToolImages::default(),
        network: std::sync::atomic::AtomicBool::new(settings.shell_network),
        approvals: Approvals::default(),
        costs: Costs::new(
            settings
                .limits
                .get(rune_core::budget::LimitName::SessionSpendCents)
                .value()
                .map(|cents| cents.saturating_mul(10_000)),
        ),
        output_limit: std::sync::atomic::AtomicU64::new(
            model_limits.max_output.unwrap_or_default(),
        ),
        theme: Mutex::new(theme),
        theme_name: Mutex::new(settings.theme.clone().unwrap_or_else(|| "auto".to_owned())),
        session_id: Mutex::new(
            recorder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .id()
                .to_string(),
        ),
        workspace: config.workspace.to_string(),
        calls: Calls::new(
            settings.collapse_tool_calls,
            live_tail,
            settings.motion == "reduced",
        ),
        // Seeded from the terminal and refreshed on every frame, so a window
        // resized while the session runs is picked up.
        screen: Screen::new(
            (terminal_width(), terminal_height()),
            told && supports_progress(|key| std::env::var(key).ok()),
            keyed
                && !config.accessible
                && settings.terminal_title
                && probe.caps.env.term.as_deref() != Some("dumb"),
            told && probe.caps.program_status,
        ),
        caps: probe.caps,
        late_background: Mutex::new(None),
        depth,
        transcript: Mutex::new(past::entries(&past)),
        results: Mutex::new(Some(history.result_store().clone())),
        transcript_history_len: std::sync::atomic::AtomicUsize::new(history.len()),
        viewer_cache: transcript::SharedBodies::default(),
        hints: Mutex::new(crate::hints::Hints::load(&config.paths.state_root)),
        hint_shown: std::sync::atomic::AtomicBool::new(false),
        images: Arc::clone(&session_images),
        next_image: std::sync::atomic::AtomicU64::new(1),
        model_vision: Mutex::new(None),
        typed: Mutex::new((String::new(), 0)),
        provider_order: settings.provider_order.clone(),
        provider_strict: settings.provider_strict,
        stream: Stream::new(
            reasoning_escape,
            ReasoningMode::from_setting(&settings.reasoning),
        ),
        hyperlinks,
        notify_channel,
        turn_started: Mutex::new(None),
        review,
        helper_usage,
        undo: Undo::new(checkpoints, checkpoint_notices, preimage_dir, resumed_undo),
        hook_notices: Arc::default(),
        hook_failures: Mutex::default(),
        starting: Mutex::default(),
        ended: Mutex::default(),
        warming: Warming::new(crate::cache_warming::WARM_INTERVAL),
        asides: Arc::default(),
        pending_model: Mutex::new(None),
        earlier: Mutex::new(None),
        ignored_reported: Mutex::new(rune_core::SortedSet::new()),
        agent: Mutex::new(settings.agent.clone()),
        setup: setup::Setup::new(config.connected),
        had_turn: std::sync::atomic::AtomicBool::new(false),
        planning: std::sync::atomic::AtomicBool::new(config.planning),
        left_to_plan: Mutex::new(None),
        unsandboxed: settings.allow_unsandboxed && !rune_exec::detect().support().is_full(),
        branch: Mutex::new(git_branch(&config.workspace)),
        statusline: Mutex::new(
            settings
                .statusline
                .iter()
                .filter_map(|name| StatusField::from_name(name))
                .collect(),
        ),
        questions: config.questions,
    };
    for left in left {
        host.queue_update(left.update());
    }
    if let Some(other) = &moved {
        host.queue_update(other.update(&config.workspace));
    }
    if let Some(limit) = config.spend_limit {
        host.costs.set_limit(limit);
    }
    if let Some(state) = resumed {
        let totals = host.recall_spending(&state);
        *lock_value(&host.costs.totals) = totals;
    }
    if !reuse_prefix {
        host.save_prefix();
    }
    if let Some(board) = host.agent_board() {
        board.set_announce(host.accessible);
    }
    if let Ok(mut inline) = host.screen.inline.lock() {
        inline.set_synchronized(host.caps.env.term.as_deref() != Some("dumb"));
    }
    host.opens_with_choice();
    if context_source.is_none() {
        host.estimate_context(&history)?;
    }

    // The stream is shared: the loop writes to it, and the host writes to it
    // while a turn is running so streamed text appears as it arrives. Sharing
    // one lock rather than nesting two is what keeps those writes ordered.
    let out: LiveSink = Arc::new(Mutex::new(output));
    if let Ok(mut slot) = host.screen.live_out.lock() {
        *slot = Some(Arc::clone(&out));
    }

    // The context window is resolved before anything is drawn. The session used
    // to announce itself first and correct the figure a moment later, which
    // meant the status line showed the compiled default for as long as the
    // lookup took and then changed under the reader. A wrong number that
    // corrects itself is worse than a number that arrives late: it is
    // indistinguishable from a right one while it is on screen.
    if config.connected && !settings.offline {
        resolve_context_window(&host, &settings, &config.paths);
    }

    let unlisted = config
        .resume
        .as_ref()
        .and_then(|_| crate::goes_on::unlisted(&settings, &config.paths, &settings.model));

    // A draft a session in this workspace could not send comes back.
    let restored_notice = if keyed && !config.accessible {
        let (place, left) = crate::draft::open(&config.paths, &config.workspace);
        *lock_value(&host.drafts.autosave) = place;
        left.map(|text| {
            if reader.line().is_empty() {
                reader.replace(&text);
            }
            crate::draft::RESTORED
        })
    } else {
        None
    };

    // Where it runs comes first. Where lines are read the session identifier closes
    // the opening, so a script or a report can name the session without consulting
    // the listing; `/status` has it elsewhere. It goes through the renderer like
    // everything else, so the rows it occupies are known to the component that later
    // redraws over them.
    {
        let banner = format!(
            "session {}",
            recorder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .id()
        );
        let lines = config.accessible || !keyed;
        let about = (settings.banner && lines).then(|| {
            version_row(
                crate::version::VERSION,
                // It stays on the screen, so it does not say what will soon be different.
                &if config.connected {
                    host.shown_model()
                } else {
                    String::new()
                },
                host.mode().label(),
                &config.workspace,
                rune_core::paths::home_directory().as_deref(),
                host.ascii,
            )
        });
        let mut opening = if config.accessible {
            let mut entries: Vec<Entry> = about.map(Entry::notice).into_iter().collect();
            entries.push(Entry::notice(banner));
            entries.push(Entry::notice(
                "accessible mode: enter one line per prompt; /cancel stops a running turn; /exit quits",
            ));
            transcript::accessible_lines(&entries)
        } else if lines {
            about.into_iter().chain([banner]).collect()
        } else if settings.banner {
            let files: Vec<String> = host
                .prefix
                .opening
                .watched()
                .file_records()
                .iter()
                .filter(|file| file.path.starts_with(&config.workspace))
                .map(|file| rune_context::instructions::shown_path(&file.path, &config.workspace))
                .collect();
            start_rows(
                &shown_folder(
                    &config.workspace,
                    rune_core::paths::home_directory().as_deref(),
                ),
                &files,
                last_here.as_ref(),
                (usize::from(host.width()), host.ascii),
                &host.theme().sgr(Slot::Dim, host.depth),
            )
        } else {
            Vec::new()
        };
        let place = (keyed || config.accessible)
            .then(|| {
                whole_place(
                    &config.workspace,
                    rune_core::paths::home_directory().as_deref(),
                )
            })
            .flatten();
        // Somebody without a provider has enough to read; it comes later then.
        let unsandboxed = ((keyed || config.accessible) && config.connected)
            .then(|| crate::sandbox::windows_notice_at_start(&settings, &config.paths.state_root))
            .flatten();
        let limit_note = host.new_limit_note().filter(|note| !notices.contains(note));
        let notices: Vec<Entry> = theme_warning
            .iter()
            .chain(notices.iter())
            .chain(limit_note.iter())
            .map(Entry::warning)
            .chain(place.iter().map(Entry::notice))
            .chain(unsandboxed.iter().map(|text| Entry::notice(*text)))
            .chain(results_notice.iter().map(Entry::notice))
            .chain(config.note.iter().map(Entry::notice))
            .chain(moved.iter().map(|other| Entry::notice(other.moved_line())))
            .chain(unlisted.iter().map(Entry::notice))
            .chain(takeover_notice.iter().map(Entry::notice))
            .chain(restored_notice.iter().map(|text| Entry::notice(*text)))
            .chain(console_notice.iter().map(|text| Entry::notice(*text)))
            .collect();
        opening.extend(host.entry_rows(&notices));
        // Replay only for an interactive resume. These settled rows enter the
        // terminal's scrollback once, before the composer accepts any input.
        if (keyed || config.accessible) && config.resume.is_some() {
            opening.extend(host.past_rows(&past));
        }
        // Text typed while the terminal was queried is the first draft.
        let (prompt_row, caret) = if reader.line().is_empty() {
            host.idle_prompt()
        } else {
            transcript::render_draft_at(
                &prompt_marker(&host),
                reader.line(),
                reader.column(),
                usize::from(host.width()),
            )
        };
        if host.screen.title_enabled {
            lock_value(&host.screen.pending_escapes).extend_from_slice(b"\x1b[22;2t");
            rune_term::modes::mark(|modes| modes.title_pushed = true);
        }
        host.set_doing(Doing::Idle);
        let painted = host.paint(&opening, None, &prompt_row, &[], caret)?;
        if let Ok(mut sink) = out.lock() {
            sink.write_all(&painted)?;
            sink.flush()?;
        }
        // Lets a terminal test check that a crash leaves the terminal usable.
        #[cfg(debug_assertions)]
        assert!(
            std::env::var("RUNE_DEBUG_PANIC_AFTER_FIRST_FRAME").as_deref() != Ok("1"),
            "debug panic after the first frame"
        );
    }
    // Built after the first frame, so the banner never waits on a walk.
    if keyed && !config.accessible {
        host.files = crate::file_index::SharedIndex::start(host.context.workspace().to_owned());
    }

    host.start_hooks(config.resume.is_some(), keyed && !config.accessible);

    // A resumed session keeps the title it was given.
    let is_first_prompt = settings.session_titles
        && config.resume.is_none()
        && recorder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .title_is_unset();

    // An accessible session reads its lines on a thread of their own, so a
    // running turn can notice `/cancel` without waiting for a whole line.
    let source: Box<dyn InputSource> = if config.accessible {
        Box::new(rune_term::shell::LineChannel::spawn(input))
    } else {
        Box::new(rune_term::shell::StdinSource::new(input))
    };
    // The prompt of the command line is sent first, and is only ever text: a
    // script may have put someone else's words there, so a leading `!` or `/`
    // means nothing.
    let first = config.first_prompt.take();
    host.setup.explain(config.problem.take());
    if let Some(wanted) = &config.wanted {
        host.setup.mark(wanted.provider.as_str(), false);
    }
    let mut live = Live {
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
        retry_next: first,
        looks_for_upgrades: true,
        config: Standing {
            accessible: config.accessible,
            connected: config.connected,
            wanted: config.wanted,
            settings,
            paths: config.paths,
            workspace: config.workspace,
            reload: config.reload,
        },
        host,
    };
    loop {
        live = match converse(live)? {
            Ended::Left(code) => return Ok(code),
            Ended::Moved(mut live, to) => {
                reconnect::arrive(&mut live, *to)?;
                *live
            }
        };
    }
}

/// What a signal that ends the process leaves for this program to do.
fn end_what_runs() {
    crate::herdr::release();
    rune_exec::session::end_all();
}

/// Says what a session in the home folder or at the root of a drive takes for
/// its project, or `None` anywhere else.
fn whole_place(workspace: &Utf8Path, home: Option<&Utf8Path>) -> Option<String> {
    let real = |path: &Utf8Path| rune_policy::trust::canonical_workspace(path);
    let here = real(workspace);
    let what = if home.is_some_and(|home| real(home) == here) {
        "your home folder"
    } else if here.parent().is_none() {
        if cfg!(windows) {
            "a whole drive"
        } else {
            "the root of the file system"
        }
    } else {
        return None;
    };
    Some(format!(
        "this is {what}: everything in it counts as the project; start rune in a project folder, or go on"
    ))
}

/// A folder with the home directory as `~`.
fn shown_folder(folder: &Utf8Path, home: Option<&Utf8Path>) -> String {
    // A Windows path keeps its backslashes after the `~`, so the row never
    // mixes the two separators.
    let separator = if folder.as_str().contains('\\') {
        '\\'
    } else {
        '/'
    };
    home.and_then(|home| folder.strip_prefix(home).ok())
        .map_or_else(
            || folder.to_string(),
            |rest| {
                if rest.as_str().is_empty() {
                    "~".to_owned()
                } else {
                    format!("~{separator}{rest}")
                }
            },
        )
}

/// The opening line of a session of lines, which has no status row: version, model,
/// mode and folder.
fn version_row(
    version: &str,
    model: &str,
    mode: &str,
    workspace: &Utf8Path,
    home: Option<&Utf8Path>,
    ascii: bool,
) -> String {
    let place = shown_folder(workspace, home);
    let dot = if ascii { "-" } else { "\u{b7}" };
    let model = if model.is_empty() {
        String::new()
    } else {
        format!("{model} {dot} ")
    };
    format!("rune {version} {dot} {model}{mode} {dot} {place}")
}

/// The rows a session opens with: where it runs, and what there is to know of the
/// place, if anything. The rest stands in the row above the prompt.
fn start_rows(
    folder: &str,
    files: &[String],
    last: Option<&session_log::Summary>,
    (width, ascii): (usize, bool),
    dim: &str,
) -> Vec<String> {
    /// The most columns of the title of the session before.
    const TITLE: usize = 40;
    let version = format!("rune {} in ", crate::version::VERSION);
    let room = width.saturating_sub(rune_term::width::str_width(&version));
    let mut rows = vec![format!(
        "{}{}",
        styled(dim, &version),
        shorten_middle(folder, room, ascii)
    )];
    let read = match files {
        [] => None,
        [one] => Some(format!("{one} is read")),
        [one, two] => Some(format!("{one} and {two} are read")),
        [one, more @ ..] => Some(format!("{one} and {} more files are read", more.len())),
    };
    let last = last.map(|last| {
        let title = shorten(&crate::overview::title_of(last), TITLE, ascii);
        let ago = crate::overview::ago(last, crate::overview::now_ms());
        format!("last here, {ago}: \"{title}\", /resume")
    });
    let known: Vec<String> = read.into_iter().chain(last).collect();
    if !known.is_empty() {
        let known = known.join(if ascii { " - " } else { " \u{b7} " });
        let known = rune_term::width::wrap(&known, width.max(1));
        rows.extend(known.iter().map(|row| styled(dim, row)));
    }
    rows
}

/// What a Windows console without terminal sequences is told at the start.
#[cfg(windows)]
const CONSOLE_WITHOUT_SEQUENCES: &str = "this console does not support terminal sequences; using line mode (Windows Terminal gives the full interface)";

/// A newer release, named once: from the last check, or from the one started
/// now in the background.
#[derive(Default)]
pub(super) struct NewerRelease {
    check: Option<std::thread::JoinHandle<Option<String>>>,
    notice: Option<String>,
    named: bool,
}

impl NewerRelease {
    /// Looks for one, where the session `may` and the settings allow it.
    pub(super) fn look(config: &Standing, may: bool) -> Self {
        if !may || config.settings.auto_upgrade == AutoUpgrade::Off {
            return Self::default();
        }
        Self {
            check: crate::upgrade::start_check(&config.paths),
            notice: crate::upgrade::recorded_latest(&config.paths)
                .and_then(|latest| crate::upgrade::notice(&latest)),
            named: false,
        }
    }

    /// Says so between two turns, the first time it is known.
    pub(super) fn name_once(&mut self, host: &SessionHost) {
        if self.named {
            return;
        }
        if self.notice.is_none()
            && self
                .check
                .as_ref()
                .is_some_and(std::thread::JoinHandle::is_finished)
        {
            self.notice = self
                .check
                .take()
                .and_then(|check| check.join().ok().flatten())
                .and_then(|latest| crate::upgrade::notice(&latest));
        }
        if let Some(text) = self.notice.take() {
            self.named = true;
            let dim = host.theme().sgr(Slot::Dim, host.depth);
            host.commit_lines(&[styled(&dim, &text)]);
        }
    }
}

#[cfg(test)]
mod tests {
    use camino::Utf8PathBuf;

    use super::*;

    #[test]
    fn banner_rows_show_version_model_mode_and_workspace() {
        let row = version_row(
            "1.2.3",
            "gpt-test",
            "auto",
            Utf8Path::new("/home/me/src/app"),
            Some(Utf8Path::new("/home/me")),
            false,
        );
        assert_eq!(
            row,
            "rune 1.2.3 \u{b7} gpt-test \u{b7} auto \u{b7} ~/src/app"
        );
        let elsewhere = version_row(
            "1",
            "m",
            "ask",
            Utf8Path::new("/srv/x"),
            Some(Utf8Path::new("/home/me")),
            true,
        );
        assert_eq!(elsewhere, "rune 1 - m - ask - /srv/x");
    }

    #[test]
    fn a_session_opens_with_its_folder_and_what_is_known_of_it() {
        let rows = |files: &[&str], width| {
            let files: Vec<String> = files.iter().map(|file| (*file).to_owned()).collect();
            start_rows("~/src/app", &files, None, (width, false), "")
        };
        let first = format!("rune {} in ~/src/app", crate::version::VERSION);
        assert_eq!(rows(&[], 80), [first.clone()]);
        assert_eq!(
            rows(&["AGENTS.md"], 80),
            [first.clone(), "AGENTS.md is read".to_owned()]
        );
        assert_eq!(
            rows(&["AGENTS.md", "CLAUDE.md"], 80)[1],
            "AGENTS.md and CLAUDE.md are read"
        );
        assert_eq!(
            rows(&["a.md", "b.md", "c.md"], 80)[1],
            "a.md and 2 more files are read"
        );
        // The end of a long folder says most.
        assert!(rows(&[], 20)[0].ends_with("app"), "{:?}", rows(&[], 20));
    }

    #[cfg(windows)]
    #[test]
    fn a_windows_workspace_under_home_keeps_its_backslashes() {
        let row = version_row(
            "1",
            "m",
            "ask",
            Utf8Path::new(r"C:\Users\me\src\app"),
            Some(Utf8Path::new(r"C:\Users\me")),
            true,
        );
        assert_eq!(row, r"rune 1 - m - ask - ~\src\app");
    }

    #[test]
    fn only_a_home_folder_or_a_root_is_said_to_be_the_whole_project() {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = Utf8Path::from_path(dir.path()).expect("utf8");
        let project = home.join("src");
        std::fs::create_dir(&project).expect("project");
        assert_eq!(whole_place(&project, Some(home)), None);
        assert_eq!(whole_place(home, None), None);
        let said = whole_place(home, Some(home)).expect("a line");
        assert!(
            said.starts_with("this is your home folder: everything in it counts as the project;"),
            "{said}"
        );
        let root = home.ancestors().last().expect("root");
        let said = whole_place(root, Some(home)).expect("a line");
        assert!(!said.contains("home"), "{said}");
        assert!(said.contains(" counts as the project;"), "{said}");
    }
}

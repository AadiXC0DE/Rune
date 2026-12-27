//! `/rewind`: going back to before a message, with the conversation, the files or
//! both.

use rune_core::error::Result;

use super::line::{Conversation, Keys};
use super::pickers::{confirm_choice, pick_index};
use super::saved::{adopt_session, open_saved};
use super::screen::{LiveSink, LockedSink};
use super::text::{error_note, first_line_cut};
use super::undo::no_checkpoint;
use super::{SessionHost, lock_value};
use crate::checkpoint::{OUTSIDE_CHANGES, error_lines, outside_change_lines};
use crate::session_log;

/// What `/rewind` says when the session has no user message yet.
const NOTHING_TO_REWIND: &str = "nothing to rewind yet";

/// The turns after which the double Escape hint is offered.
pub(super) const REWIND_HINT_TURNS: u64 = 2;

/// The title of the rewind picker.
const REWIND_TITLE: &str = "rewind to before which message?";

/// What to do at the message chosen to rewind to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RewindAction {
    /// Put the message back in the draft.
    Edit,
    /// Leave the draft empty.
    Fork,
}

/// The actions offered when only the conversation can go back.
const REWIND_ACTIONS: [&str; 2] = ["edit and resend", "fork here"];

/// The actions offered when the files can go back too.
const REWIND_FILE_ACTIONS: [&str; 5] = [
    "edit and resend (conversation only)",
    "edit and resend (conversation and files)",
    "fork here (conversation only)",
    "fork here (conversation and files)",
    "restore the files only",
];

/// How `/rewind` is asked with arguments.
const REWIND_USAGE: &str = "usage: /rewind [<n> [conversation|files|both]], where 1 is the newest message; add confirm to restore files that changed outside this session too";

/// How the restore of a rewind's files was asked for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RestoreAsked {
    /// From the menu: the changes are shown and agreed to first.
    InMenu,
    /// By name, as `/undo` is, which restores at once.
    Named {
        /// Whether files changed outside the session are replaced as well.
        confirmed: bool,
    },
}

/// What was chosen to rewind to.
struct RewindChoice {
    /// The message's index in log order.
    pub(super) index: usize,
    /// Its text, as sent.
    pub(super) text: String,
    /// What to do with the draft, when the conversation goes back.
    pub(super) conversation: Option<RewindAction>,
    /// The turn to restore the files to before, when they go back.
    files_turn: Option<u64>,
    pub(super) asked: RestoreAsked,
}

/// What `/rewind` was told to do.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct RewindAsk {
    /// The message, counted back from the newest, which is 1.
    back: usize,
    conversation: bool,
    files: bool,
    confirmed: bool,
}

impl Conversation<'_> {
    /// `/rewind`: goes back to before a message, in a copy of this session.
    pub(super) fn rewind(
        &mut self,
        asked: &str,
        sink: &mut LockedSink,
        keys: &mut Keys<'_>,
        note: &mut dyn FnMut(String),
    ) -> Result<()> {
        let (host, config, recorder) = (self.host, self.config, self.recorder);
        // What the last turn did to the files is about to be told.
        host.settle_checkpoints();
        let listed = session_log::user_messages(&lock_value(recorder));
        let chosen = match listed {
            Err(err) => {
                note(format!("could not rewind: {}", error_note(&err)));
                None
            }
            Ok(messages) if messages.is_empty() => {
                note(NOTHING_TO_REWIND.to_owned());
                None
            }
            Ok(messages) => match parse_rewind(asked) {
                Err(usage) => {
                    note(usage);
                    None
                }
                Ok(Some(asked)) => named_rewind(host, &messages, asked),
                Ok(None) if !keys.reader.is_active() => {
                    note(rewind_list(host, &messages).join("\n"));
                    None
                }
                Ok(None) => choose_rewind(keys.reader, host, &sink.stream, &messages)?,
            },
        };
        let fork = |index: usize| {
            lock_value(recorder)
                .fork_before(&config.paths, index)
                .map_err(|err| error_note(&err))
        };
        // Made before any file goes back, so that the files stay
        // when the conversation cannot follow them.
        let mut forked = None;
        if let Some(choice) = &chosen
            && let Some(turn) = choice.files_turn
            && !restore_for_rewind(
                keys.reader,
                host,
                &sink.stream,
                turn,
                choice.asked,
                &mut || {
                    // Out of sight until the files followed: killed meanwhile, Rune goes
                    // on with this conversation, which knows of them.
                    forked = choice.conversation.map(|_| {
                        fork(choice.index).inspect(|id| {
                            let _ = std::fs::rename(
                                config.paths.session_dir(id),
                                hidden(&config.paths, id),
                            );
                        })
                    });
                    !matches!(forked, Some(Err(_)))
                },
            )?
        {
            match forked {
                Some(Err(err)) => {
                    host.commit_lines(&[format!("could not rewind: {err}")]);
                }
                Some(Ok(id)) => {
                    let _ = std::fs::remove_dir_all(hidden(&config.paths, &id));
                }
                None => {}
            }
            return Ok(());
        }
        if let Some(Ok(id)) = &forked {
            let _ = std::fs::rename(hidden(&config.paths, id), config.paths.session_dir(id));
        }
        if chosen.is_some() {
            host.hint_used(crate::hints::Hint::Rewind);
        }
        if let Some(RewindChoice {
            index,
            text,
            conversation: Some(action),
            files_turn,
            ..
        }) = chosen
        {
            let original = host.session_id_name();
            let forked = forked
                .unwrap_or_else(|| fork(index))
                .and_then(|id| open_saved(&config.paths, id.as_str(), &config.workspace));
            match forked {
                Err(err) => note(format!("could not rewind: {err}")),
                Ok((key, loaded, resumed, state)) => {
                    loaded.set_workspace(&config.workspace)?;
                    let (_, results) = adopt_session(
                        host,
                        recorder,
                        self.history,
                        &config.paths,
                        &key,
                        loaded,
                        resumed,
                        &state,
                        true,
                    )?;
                    *self.is_first_prompt = false;
                    if let Some(notice) = results {
                        note(notice);
                    }
                    match action {
                        RewindAction::Edit => keys.reader.replace(&text),
                        RewindAction::Fork => keys.reader.clear(),
                    }
                    let files = if files_turn.is_some() {
                        ", and /redo there brings the files back"
                    } else {
                        ""
                    };
                    note(format!(
                        "forked into session {key} before that message; /resume {original} goes back{files}"
                    ));
                    if !keys.reader.is_active() {
                        note(format!("that message was:\n{text}"));
                    }
                }
            }
        }
        Ok(())
    }
}

/// Where a session is that is not to be seen yet: under no name a session has.
fn hidden(paths: &rune_core::paths::Paths, id: &rune_core::id::SessionId) -> camino::Utf8PathBuf {
    paths.sessions_dir().join(format!(".{id}"))
}

/// Reads the arguments of `/rewind`; `None` when there are none.
fn parse_rewind(arguments: &str) -> std::result::Result<Option<RewindAsk>, String> {
    let mut words: Vec<&str> = arguments.split_whitespace().collect();
    if words.is_empty() {
        return Ok(None);
    }
    let confirmed = words.last() == Some(&"confirm") && words.pop().is_some();
    let (back, (conversation, files)) = match words.as_slice() {
        [back] | [back, "conversation"] => (back, (true, false)),
        [back, "files"] => (back, (false, true)),
        [back, "both"] => (back, (true, true)),
        _ => return Err(REWIND_USAGE.to_owned()),
    };
    match back.parse::<usize>() {
        Ok(back) if back > 0 => Ok(Some(RewindAsk {
            back,
            conversation,
            files,
            confirmed,
        })),
        _ => Err(REWIND_USAGE.to_owned()),
    }
}

/// The turn whose start the files can go back to with `message`, or why not.
pub(super) fn rewind_files(
    host: &SessionHost,
    message: &session_log::UserMessage,
) -> std::result::Result<u64, String> {
    let Some(checkpoints) = &host.undo.checkpoints else {
        return Err("this session keeps no checkpoints (they need a git repository)".to_owned());
    };
    let Some(turn) = message.turn else {
        return Err(
            "it was sent while a turn ran, and only the start of a turn is kept".to_owned(),
        );
    };
    // A turn that found the files as the one before left them recorded none.
    match checkpoints.timeline().before_turn(turn) {
        Some(before) if before.complete => Ok(turn),
        Some(_) => Err(crate::checkpoint::incomplete(turn).message().to_owned()),
        None => Err(no_checkpoint(turn).message().to_owned()),
    }
}

/// One row for each message, newest first, saying which changed files.
fn rewind_rows(host: &SessionHost, messages: &[session_log::UserMessage]) -> Vec<String> {
    let timeline = host
        .undo
        .checkpoints
        .as_ref()
        .map(crate::checkpoint::Checkpoints::timeline)
        .unwrap_or_default();
    messages
        .iter()
        .rev()
        .map(|message| {
            let changed = message
                .turn
                .is_some_and(|turn| timeline.changed_files(turn));
            let mark = if changed { " (changed files)" } else { "" };
            format!("{}{mark}", first_line_cut(&message.text, 60))
        })
        .collect()
}

/// The messages with the numbers `/rewind` takes, for a session without keys.
fn rewind_list(host: &SessionHost, messages: &[session_log::UserMessage]) -> Vec<String> {
    let rows = rewind_rows(host, messages);
    let numbered = rows
        .iter()
        .enumerate()
        .map(|(at, row)| format!("{}. {row}", at.saturating_add(1)));
    numbered.chain([REWIND_USAGE.to_owned()]).collect()
}

/// The rewind asked for by number, or `None` after saying why it cannot be.
fn named_rewind(
    host: &SessionHost,
    messages: &[session_log::UserMessage],
    asked: RewindAsk,
) -> Option<RewindChoice> {
    let Some(message) = messages
        .len()
        .checked_sub(asked.back)
        .and_then(|index| messages.get(index))
    else {
        host.commit_lines(&[format!(
            "there is no message {}: this session has {}",
            asked.back,
            messages.len()
        )]);
        return None;
    };
    let files_turn = match rewind_files(host, message) {
        Ok(turn) => asked.files.then_some(turn),
        Err(_) if !asked.files => None,
        Err(why) => {
            host.commit_lines(&[format!("the files cannot go back to that message: {why}")]);
            return None;
        }
    };
    Some(RewindChoice {
        index: message.index,
        text: message.text.clone(),
        conversation: asked.conversation.then_some(RewindAction::Edit),
        files_turn,
        asked: RestoreAsked::Named {
            confirmed: asked.confirmed,
        },
    })
}

/// What to do with the conversation and whether the files go back, for a row
/// of the actions.
const fn rewind_action(picked: usize) -> (Option<RewindAction>, bool) {
    match picked {
        0 => (Some(RewindAction::Edit), false),
        1 => (Some(RewindAction::Edit), true),
        2 => (Some(RewindAction::Fork), false),
        3 => (Some(RewindAction::Fork), true),
        _ => (None, true),
    }
}

/// Lists the user messages newest first, then what to do at the chosen one.
/// Escape at the actions goes back to the messages; Escape there closes.
fn choose_rewind(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    out: &LiveSink,
    messages: &[session_log::UserMessage],
) -> Result<Option<RewindChoice>> {
    let rows = rewind_rows(host, messages);
    loop {
        reader.clear();
        let chosen = pick_index(reader, host, out, REWIND_TITLE, "enter open", &rows)?;
        reader.clear();
        let Some(message) = chosen.and_then(|chosen| messages.iter().rev().nth(chosen)) else {
            return Ok(None);
        };
        let title = first_line_cut(&message.text, 40);
        let files = rewind_files(host, message);
        let picked = match &files {
            Ok(_) => pick_index(
                reader,
                host,
                out,
                &title,
                "enter do it",
                &REWIND_FILE_ACTIONS.map(str::to_owned),
            )?,
            Err(why) => {
                host.commit_lines(&[format!("the files cannot go back with it: {why}")]);
                // The rows of the conversation alone are every other one.
                pick_index(
                    reader,
                    host,
                    out,
                    &title,
                    "enter do it",
                    &REWIND_ACTIONS.map(str::to_owned),
                )?
                .map(|picked| picked.saturating_mul(2))
            }
        };
        let Some(picked) = picked else {
            continue;
        };
        reader.clear();
        let (conversation, with_files) = rewind_action(picked);
        return Ok(Some(RewindChoice {
            index: message.index,
            text: message.text.clone(),
            conversation,
            files_turn: files.ok().filter(|_| with_files),
            asked: RestoreAsked::InMenu,
        }));
    }
}

/// Restores the files to before `turn`. From the menu it first shows what that
/// would change, files changed outside the session named, and asks. `ready` runs
/// right before a file changes and can still stop it. Returns whether the rewind
/// goes ahead.
fn restore_for_rewind(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    out: &LiveSink,
    turn: u64,
    asked: RestoreAsked,
    ready: &mut dyn FnMut() -> bool,
) -> Result<bool> {
    use crate::checkpoint::{FileChange, RestoreReport};
    let refused = |lines: &[String]| {
        host.commit_lines(lines);
        Ok(false)
    };
    let mut force = asked == RestoreAsked::Named { confirmed: true };
    let would = loop {
        match host.restore_before_turn(turn, true, force) {
            Ok(RestoreReport::Done(would)) => break would,
            Ok(RestoreReport::OutsideChanges(changes)) => {
                let mut lines = vec![OUTSIDE_CHANGES.to_owned()];
                lines.extend(changes.iter().map(FileChange::line));
                if asked != RestoreAsked::InMenu {
                    lines.push("add confirm to restore anyway; /redo brings them back".to_owned());
                    return refused(&lines);
                }
                host.commit_lines(&lines);
                force = true;
            }
            Err(err) => return refused(&error_lines(&err)),
        }
    };
    if would.is_empty() {
        host.commit_lines(&["no files changed since that message".to_owned()]);
        return Ok(true);
    }
    if asked == RestoreAsked::InMenu {
        let mut preview = vec![format!("going back to before turn {turn} would")];
        preview.extend(would.lines(false, false));
        host.commit_lines(&preview);
        if !confirm_choice(
            reader,
            host,
            out,
            "restore these files to before that message?",
        )? {
            return Ok(false);
        }
    }
    if !ready() {
        return Ok(false);
    }
    match host.restore_before_turn(turn, false, force) {
        Ok(RestoreReport::Done(restored)) => {
            let mut lines = vec![restored.heading(&format!("before turn {turn}"))];
            if asked != RestoreAsked::InMenu {
                lines.extend(restored.lines(false, true));
            }
            host.commit_lines(&lines);
            Ok(true)
        }
        Ok(RestoreReport::OutsideChanges(changes)) => {
            refused(&outside_change_lines(&changes, false))
        }
        Err(err) => refused(&error_lines(&err)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewind_actions_pair_conversation_and_files() {
        use RewindAction::{Edit, Fork};
        let actions: Vec<_> = (0..REWIND_FILE_ACTIONS.len()).map(rewind_action).collect();
        assert_eq!(
            actions,
            [
                (Some(Edit), false),
                (Some(Edit), true),
                (Some(Fork), false),
                (Some(Fork), true),
                (None, true),
            ]
        );
    }

    #[test]
    fn rewind_arguments_name_a_message_and_what_goes_back() {
        let ask = |back, conversation, files, confirmed| {
            Ok(Some(RewindAsk {
                back,
                conversation,
                files,
                confirmed,
            }))
        };
        assert_eq!(parse_rewind("  "), Ok(None));
        assert_eq!(parse_rewind("2"), ask(2, true, false, false));
        assert_eq!(parse_rewind("1 conversation"), ask(1, true, false, false));
        assert_eq!(parse_rewind("3 files"), ask(3, false, true, false));
        assert_eq!(parse_rewind("3 both confirm"), ask(3, true, true, true));
        for wrong in [
            "0",
            "-1",
            "two",
            "confirm",
            "1 code",
            "1 files now",
            "files 1",
        ] {
            assert_eq!(parse_rewind(wrong), Err(REWIND_USAGE.to_owned()), "{wrong}");
        }
    }

    #[test]
    fn rewind_rows_keep_the_first_line_and_mark_a_cut() {
        assert_eq!(first_line_cut("short\nsecond", 60), "short");
        let long = "x".repeat(61);
        assert_eq!(first_line_cut(&long, 60), format!("{}…", "x".repeat(60)));
        assert_eq!(first_line_cut(&"y".repeat(60), 60), "y".repeat(60));
    }
}

//! Prompts typed before, and searching them.

use camino::Utf8Path;
use rune_core::error::Result;
use rune_term::input::KeyAction;
use rune_term::theme::{ColorDepth, Slot, Theme};
use rune_term::transcript;

use super::SessionHost;
use super::completing::MenuLook;
use super::composer::{draw_prompt, suspend_session};
use super::pickers::picker_menu;
use super::screen::LiveSink;
use super::text::styled;

/// Flattens history for a menu without changing the selected prompt.
pub(super) fn history_preview(row: &str, ascii: bool) -> String {
    transcript::sanitize(row)
        .replace('\n', if ascii { " / " } else { " ↵ " })
        .replace('\t', " ")
}

/// Searches recorded prompts, restoring a choice without handing it to the
/// session. It opens on this workspace; Ctrl-R switches to every workspace and
/// back, keeping the query.
pub(super) fn search_prompt_history(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    out: &LiveSink,
    recall: &[String],
    all: &[String],
) -> Result<()> {
    let chosen = reader.with_temporary_line(|query| -> Result<Option<String>> {
        let mut everywhere = false;
        let mut picker = history_picker(recall, everywhere);
        loop {
            // Coloured once it is cut to the width.
            let look = MenuLook {
                theme: Theme::no_color(),
                depth: ColorDepth::None,
                ..host.menu_look()
            };
            let rows = picker_menu(&mut picker, "enter take", &look, host.menu_room())
                .into_iter()
                .map(|row| {
                    let preview = history_preview(&row, host.ascii);
                    let slot = if row.starts_with("> ") {
                        Slot::Accent
                    } else {
                        Slot::Dim
                    };
                    styled(&host.theme().sgr(slot, host.depth), &preview)
                })
                .collect::<Vec<_>>();
            draw_prompt(
                query,
                host,
                out,
                &rows,
                &super::composer::open_marker(host),
                None,
            )?;
            match query.read_key() {
                KeyAction::Suspend => suspend_session(host, out)?,
                KeyAction::Submit | KeyAction::Complete => {
                    if let Some(prompt) = picker.selected() {
                        return Ok(Some(prompt.to_owned()));
                    }
                }
                KeyAction::Escape | KeyAction::Cancel | KeyAction::Interrupt => return Ok(None),
                KeyAction::Up => {
                    picker.up();
                }
                KeyAction::Down => {
                    picker.down();
                }
                KeyAction::Ignored
                | KeyAction::CycleReasoning
                | KeyAction::ModeCycle
                | KeyAction::TogglePlan
                | KeyAction::EffortCycle
                | KeyAction::ModelCycle
                | KeyAction::Help
                | KeyAction::PasteImage
                | KeyAction::ExpandChip
                | KeyAction::PullQueued
                | KeyAction::Agents
                | KeyAction::Queue => {
                    picker.set_query(query.line());
                }
                KeyAction::HistorySearch => {
                    everywhere = !everywhere;
                    picker = switch_history_scope(&picker, everywhere, recall, all);
                }
                KeyAction::Transcript | KeyAction::ExternalEditor => {}
            }
        }
    })?;
    if let Some(prompt) = chosen {
        reader.restore_prompt(&prompt);
    }
    Ok(())
}

/// Returns the history search title for this workspace or for every workspace.
const fn history_scope(all: bool) -> &'static str {
    if all {
        "prompt history: all workspaces (ctrl-r for this workspace)"
    } else {
        "prompt history: this workspace (ctrl-r for all)"
    }
}

/// Rebuilds a history search for the other scope, keeping its query.
fn switch_history_scope(
    picker: &rune_term::picker::Picker,
    all: bool,
    recall: &[String],
    everywhere: &[String],
) -> rune_term::picker::Picker {
    let mut next = history_picker(if all { everywhere } else { recall }, all);
    next.set_query(picker.query());
    next
}

/// Newest first, with case-insensitive substring matching supplied by the picker.
fn history_picker(prompts: &[String], all: bool) -> rune_term::picker::Picker {
    rune_term::picker::Picker::new(
        history_scope(all),
        prompts.iter().rev().cloned().collect(),
        rune_term::picker::DEFAULT_WINDOW,
    )
}

/// Returns the prompts recorded for a workspace, oldest first.
///
/// A missing history is not an error: recall is a convenience, and a session
/// without it is still usable.
pub(super) fn recorded_prompts(
    history: Option<&crate::prompt_history::History>,
    workspace: &Utf8Path,
) -> Vec<String> {
    history
        .map(|history| {
            history
                .for_workspace(workspace)
                .iter()
                .map(|entry| entry.text.clone())
                .collect()
        })
        .unwrap_or_default()
}

/// The recorded prompts the idle prompt recalls and searches, oldest first.
#[derive(Clone, Copy)]
pub(super) struct RecordedPrompts<'a> {
    /// Prompts recorded in this workspace.
    pub(super) here: &'a [String],
    /// Prompts recorded in every workspace.
    pub(super) all: &'a [String],
}

/// Returns every recorded prompt, oldest first.
pub(super) fn all_prompts(history: Option<&crate::prompt_history::History>) -> Vec<String> {
    history
        .map(|history| {
            history
                .entries()
                .iter()
                .map(|entry| entry.text.clone())
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use rune_core::paths::Paths;

    use super::*;

    #[test]
    fn history_search_matches_middle_words_in_workspace_prompts_newest_first() {
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let paths = Paths::resolve(
            Some(root.as_str()),
            Some(root.as_str()),
            Some(root.as_str()),
            Some(root.as_str()),
            None,
        );
        paths.ensure_roots().expect("roots");
        let mut history = crate::prompt_history::History::open(&paths).expect("history");
        for (text, workspace, session) in [
            ("older needle prompt\n界", root.to_owned(), "s1"),
            ("unrelated latest prompt", root.to_owned(), "s2"),
            ("newer needle prompt", root.to_owned(), "s2"),
            ("other needle workspace", root.join("other"), "s3"),
        ] {
            history
                .record(crate::prompt_history::Entry::new(text).located(&workspace, session))
                .expect("record");
        }
        let reopened = crate::prompt_history::History::open(&paths).expect("reopen");
        let mut picker = history_picker(&recorded_prompts(Some(&reopened), root), false);
        assert_eq!(picker.len(), 3);
        assert_eq!(picker.selected(), Some("newer needle prompt"));
        picker.set_query("NEEDLE");
        assert_eq!(picker.matches().len(), 2);
        picker.down();
        assert_eq!(picker.selected(), Some("older needle prompt\n界"));
        picker.set_query("absent");
        assert_eq!(picker.selected(), None);
        assert_eq!(history_picker(&[], false).selected(), None);
    }

    #[test]
    fn history_search_toggles_scope_with_ctrl_r() {
        let recall: Vec<String> = ["here needle", "here other"].map(str::to_owned).to_vec();
        let all: Vec<String> = ["there needle", "here needle", "here other"]
            .map(str::to_owned)
            .to_vec();
        let mut picker = history_picker(&recall, false);
        assert_eq!(picker.title(), history_scope(false));
        assert_eq!(
            history_scope(false),
            "prompt history: this workspace (ctrl-r for all)"
        );
        picker.set_query("needle");
        assert_eq!(picker.matches().len(), 1);

        let picker = switch_history_scope(&picker, true, &recall, &all);
        assert_eq!(
            picker.title(),
            "prompt history: all workspaces (ctrl-r for this workspace)"
        );
        assert_eq!(picker.query(), "needle");
        assert_eq!(picker.matches().len(), 2);

        let picker = switch_history_scope(&picker, false, &recall, &all);
        assert_eq!(picker.title(), history_scope(false));
        assert_eq!(picker.query(), "needle");
        assert_eq!(picker.selected(), Some("here needle"));

        // With nothing recorded elsewhere both scopes list the same prompts.
        let only = switch_history_scope(&history_picker(&recall, false), true, &recall, &recall);
        assert_eq!(only.len(), history_picker(&recall, false).len());
    }
}

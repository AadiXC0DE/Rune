//! The folder a saved session belongs to: the one it last worked in. Going on with it
//! in another one gives the model two truths, so that is asked, or refused where nobody
//! can answer. When the folder is gone, as after a rename, the session moves along.

use std::io::{BufRead as _, IsTerminal as _, Write as _};

use camino::{Utf8Path, Utf8PathBuf};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::id::SessionId;
use rune_core::paths::{Paths, display_path};
use rune_policy::trust::{canonical_workspace, is_folder};

use crate::cli::{Command, Launch, ResumeTarget};
use crate::overview;
use crate::session_log::{self, Summary};

/// Another folder than the one Rune was started in.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Other {
    /// As a person writes it.
    pub folder: String,
    pub gone: bool,
}

impl Other {
    /// The folder `recorded` in a session, when it is not `workspace`.
    #[must_use]
    pub fn than(workspace: &Utf8Path, recorded: Option<&str>) -> Option<Self> {
        let recorded = recorded?;
        (!is_folder(recorded, &canonical_workspace(workspace))).then(|| Self {
            folder: display_path(recorded),
            gone: is_gone(Utf8Path::new(recorded)),
        })
    }

    /// The error for a session that is not gone on with here.
    #[must_use]
    pub fn refusal(&self, id: &str) -> RuneError {
        RuneError::new(
            ErrorCode::InvalidState,
            format!("session {id} belongs to {}", self.folder),
        )
        .with_hint("run this in that folder, or add --here to go on with it in this one")
    }

    /// What the user is told once the session goes on in `workspace`.
    #[must_use]
    pub fn moved_line(&self) -> String {
        format!(
            "this session was in {}{}; it belongs to this folder now",
            self.folder,
            if self.gone { ", which is gone" } else { "" }
        )
    }

    /// What the model is told: its instructions still name the folder before.
    #[must_use]
    pub fn update(&self, workspace: &Utf8Path) -> String {
        format!(
            "The session goes on in another folder: the workspace is now {}, and no longer {}. \
             What was read or changed so far was there; look again here before relying on it.",
            display_path(workspace.as_str()),
            self.folder
        )
    }
}

/// Whether a folder is not there any more. One on a drive that is not there may come back.
fn is_gone(folder: &Utf8Path) -> bool {
    folder.ancestors().last().is_some_and(Utf8Path::exists)
        && std::fs::metadata(folder).is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
}

/// The newest session of a folder that is gone and may be this one under its name before:
/// it had the same name in another place, or another name in the same place.
#[must_use]
pub fn of_before(paths: &Paths, workspace: &Utf8Path) -> Option<Summary> {
    let here = canonical_workspace(workspace);
    session_log::list_scoped(paths, None)
        .into_iter()
        .find(|row| {
            row.first_prompt.is_some()
                && !row.is_damaged()
                && row.workspace.as_deref().is_some_and(|folder| {
                    let folder = Utf8Path::new(folder);
                    (folder.file_name() == here.file_name() || folder.parent() == here.parent())
                        && is_gone(folder)
                })
        })
}

/// Names such a session in one line.
fn before_line(row: &Summary) -> String {
    let age = match overview::age_of(row, overview::now_ms()) {
        now if now == "now" => "a moment ago".to_owned(),
        age => format!("{age} ago"),
    };
    format!(
        "\"{}\" (used {age}) was in {}, which is gone",
        overview::title_of(row),
        display_path(row.workspace.as_deref().unwrap_or_default())
    )
}

/// How to go on with such a session, for where nobody can be asked.
#[must_use]
pub fn before_hint(paths: &Paths, workspace: &Utf8Path) -> Option<String> {
    let row = of_before(paths, workspace)?;
    Some(format!(
        "{}; if this folder is that one, --resume {} goes on with it here",
        before_line(&row),
        row.id
    ))
}

/// What came of asking.
pub enum Settled {
    /// Go on in the folder Rune was started in.
    Here,
    /// Go on in this one, which the process works in now.
    There(Utf8PathBuf),
    /// Do nothing.
    Leave,
}

/// Settles in which folder the session a launch names goes on, before anything is read
/// from a folder. May name another session in `launch`: one of before the folder moved.
pub fn settle(launch: &mut Launch, paths: &Paths, workspace: &Utf8Path) -> Result<Settled> {
    if launch.here
        || !matches!(
            launch.command,
            Command::Interactive | Command::Resume | Command::Ask | Command::Run
        )
    {
        return Ok(Settled::Here);
    }
    let asks = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    // Such a run says it itself, as JSON where that was asked for.
    let once = launch.command.answers_once()
        || crate::has_prompt(launch) && !crate::interactive_stdin() && !launch.accessible;
    let named = launch
        .flag("--continue-turn")
        .map(crate::cli::classify_resume);
    let id: SessionId = match named.as_ref().or(launch.resume.as_ref()) {
        Some(ResumeTarget::Exact(raw)) => match raw.parse() {
            Ok(id) => id,
            // Refused where the session is opened.
            Err(_) => return Ok(Settled::Here),
        },
        Some(ResumeTarget::Latest)
            if asks && !once && session_log::latest_in(paths, workspace).is_none() =>
        {
            let Some(row) = of_before(paths, workspace) else {
                return Ok(Settled::Here);
            };
            println!("no session in this folder yet, but {}", before_line(&row));
            let answer = answered("go on with it here? [y/N] ")?;
            if matches!(answer.as_str(), "y" | "yes") {
                launch.resume = Some(ResumeTarget::Exact(row.id));
            }
            return Ok(Settled::Here);
        }
        _ => return Ok(Settled::Here),
    };
    let recorded = session_log::folder_of(paths, &id);
    let Some(other) = Other::than(workspace, recorded.as_deref()).filter(|other| !other.gone)
    else {
        return Ok(Settled::Here);
    };
    if once && !launch.has_flag("--background") {
        return Ok(Settled::Here);
    }
    if once || !asks {
        return Err(other.refusal(id.as_str()));
    }
    println!("session {id} belongs to {}", other.folder);
    let answer = answered("go on [t]here or [h]ere? enter cancels: ")?;
    match answer.as_str() {
        "t" | "there" => {
            std::env::set_current_dir(&other.folder)?;
            Ok(Settled::There(Utf8PathBuf::from(other.folder)))
        }
        "h" | "here" => Ok(Settled::Here),
        _ => Ok(Settled::Leave),
    }
}

/// Asks in a line of the terminal.
fn answered(question: &str) -> Result<String> {
    print!("{question}");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    Ok(answer.trim().to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_that_is_gone_is_told_from_one_that_is_elsewhere() {
        let root = tempfile::tempdir().expect("tempdir");
        let root = Utf8Path::from_path(root.path()).expect("utf8");
        let (here, there) = (root.join("here"), root.join("there"));
        std::fs::create_dir(&here).expect("folder");
        std::fs::create_dir(&there).expect("folder");
        let recorded = canonical_workspace(&here).to_string();
        assert_eq!(Other::than(&here, Some(&recorded)), None);
        assert_eq!(Other::than(&here, None), None);
        let other = Other::than(&there, Some(&recorded)).expect("another");
        assert!(!other.gone);
        std::fs::remove_dir(&here).expect("removed");
        let other = Other::than(&there, Some(&recorded)).expect("another");
        assert!(other.gone);
        assert!(other.moved_line().contains("which is gone"));
        // A drive that is not plugged in is no sign of a folder that moved.
        if cfg!(windows) {
            assert!(!is_gone(Utf8Path::new(r"\\?\B:\project")));
        }
    }
}

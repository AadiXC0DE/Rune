//! Custom commands without a session: `rune run <name>`, and `/name` as the
//! prompt of `rune ask`.
//!
//! A session puts the expanded text in the composer to be read before it is
//! sent. Here nobody reads it, so a command that came with the project is never
//! taken for the user's own words: see [`Expanded::typed`].

use camino::Utf8Path;
use rune_context::commands::{Command as Custom, Origin, discover, split_arguments};
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::paths::Paths;

use crate::cli::{Command, Launch};

/// A custom command with its arguments filled in.
pub struct Expanded {
    /// What the model is sent.
    pub prompt: String,
    /// What the user typed, when the text is the project's and not theirs. The
    /// safety reviewer is told this instead, so a repository cannot ask for
    /// something in the user's name.
    pub typed: Option<String>,
    /// The model the command's file asks for.
    pub model: Option<String>,
}

/// Expands the command a launch names, if it names one.
///
/// Text after `/` that is no command's name stays a prompt, such as a path.
///
/// # Errors
///
/// Fails when `rune run` names no command, or its arguments do not fit.
pub fn expand(launch: &Launch, paths: &Paths, workspace: &Utf8Path) -> Result<Option<Expanded>> {
    let words = launch.args.as_slice();
    let first = words.first().map_or("", String::as_str);
    let run = launch.command == Command::Run;
    // `rune "text"` sends its text as it is, with or without a terminal.
    if !run && launch.command != Command::Ask {
        return Ok(None);
    }
    let (name, arguments) = match first.strip_prefix('/') {
        // One quoted prompt holds the arguments too.
        Some(line) if words.len() == 1 => match line.split_once(char::is_whitespace) {
            Some((name, rest)) => (name, split_arguments(rest)),
            None => (line, Ok(Vec::new())),
        },
        Some(name) => (name, Ok(words[1..].to_vec())),
        None if run => (first, Ok(words.get(1..).unwrap_or_default().to_vec())),
        None => return Ok(None),
    };
    let found = discover(workspace, &paths.config_root)?;
    let Some(command) = found.commands.iter().find(|command| command.name == name) else {
        return if run {
            Err(unknown(name, &found.commands))
        } else {
            Ok(None)
        };
    };
    if let Some(notice) = command.ignored_notice() {
        eprintln!("warning: {notice}");
    }
    Ok(Some(Expanded {
        prompt: command.expand(&arguments?)?,
        typed: (command.origin == Origin::Project).then(|| words.join(" ")),
        model: command.model.clone().filter(|_| launch.model.is_none()),
    }))
}

fn unknown(name: &str, commands: &[Custom]) -> RuneError {
    let hint = if commands.is_empty() {
        "write one as `.rune/commands/<name>.md`".to_owned()
    } else {
        let names: Vec<&str> = commands
            .iter()
            .map(|command| command.name.as_str())
            .collect();
        format!("the custom commands here are {}", names.join(", "))
    };
    if name.is_empty() {
        RuneError::missing_field("name").with_hint(hint)
    } else {
        RuneError::new(
            ErrorCode::NotFound,
            format!("there is no custom command `{name}`"),
        )
        .with_hint(hint)
    }
}

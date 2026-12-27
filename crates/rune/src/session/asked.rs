//! What a permission is asked for, in words for the person who gives it.
//!
//! A title is a question that begins with the act and never names a tool of
//! Rune's. The reason is that of the most dangerous part of a command, which is
//! also the part that is marked in it. None of this decides anything: the policy
//! has settled what is asked before these words are looked for.

use camino::Utf8Path;
use rune_policy::command;
use rune_term::transcript;
use rune_tools::apply_patch::Section;

use super::approval::{NO_CHECKPOINTS, PLAIN_APPROVAL_REASON, names_command};
#[cfg(test)]
use super::text::RESET;
use super::text::{show_hidden, styled};
use super::{SessionHost, hosts, lock_value};

/// The question about a command.
pub(super) const RUN: &str = "Run this command?";

/// What would be done.
#[derive(Default)]
pub(super) struct Act {
    /// The question.
    pub(super) title: String,
    /// What it is about, one line each, with hidden characters shown.
    pub(super) about: Vec<String>,
    /// Whether that is what a tool is told, which can be something else the next time.
    pub(super) is_told: bool,
}

/// What there is to know before deciding.
#[derive(Default)]
pub(super) struct Why {
    /// What a dangerous command does, as the sentence after the question.
    pub(super) does: String,
    /// The parts of the command that do it.
    pub(super) parts: Vec<String>,
    /// Whatever else is worth knowing, a sentence each.
    pub(super) notes: Vec<String>,
}

/// The first letter as a capital, for a reason that becomes a sentence.
fn sentence(text: &str) -> String {
    let mut letters = text.chars();
    let first = letters.next().map(|first| first.to_uppercase().to_string());
    first.unwrap_or_default() + letters.as_str()
}

/// A text of the model for a card, a line each, without its empty lines. It is whole: the
/// model chooses what comes last.
fn told(text: &str) -> Vec<String> {
    rune_term::width::expand_tabs(&transcript::sanitize(text.trim()))
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(str::to_owned)
        .collect()
}

const AS_ADMINISTRATOR: &str = "runs as the administrator";

/// Said of a program that destroys something where it is not known what.
const SOMETHING_FOR_GOOD: &str = "deletes data or changes this machine";

/// What a program does that destroys data or changes the machine.
fn what_a_program_does(part: &str) -> &'static str {
    let names = part.split_whitespace().map(|word| {
        let name = word.rsplit(['/', '\\']).next().unwrap_or(word);
        name.trim_end_matches(".exe").to_ascii_lowercase()
    });
    for name in names {
        return match name.as_str() {
            "rm" | "rmdir" | "unlink" | "shred" | "del" | "erase" | "rd" | "remove-item"
            | "clear-item" => "deletes files",
            "truncate" | "clear-content" => "empties files",
            "mv" | "move" | "move-item" => "moves files, over others of the same name",
            "sudo" | "doas" | "su" => AS_ADMINISTRATOR,
            "kill" | "killall" | "pkill" | "stop-process" => "ends running programs",
            "chmod" | "chown" | "chgrp" | "setfacl" => "changes who may use files",
            _ => continue,
        };
    }
    SOMETHING_FOR_GOOD
}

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

/// What a part of a command does that only a person may approve, to go on with
/// after "It".
fn what_it_does(part: &str, why: &str) -> &'static str {
    match why {
        command::REASON_DESTRUCTIVE_PROGRAM => what_a_program_does(part),
        command::REASON_DESTRUCTIVE_SUBCOMMAND => what_a_subcommand_does(part),
        command::REASON_FILESYSTEM_ROOT => "reaches for the root of a disk",
        command::REASON_SHELL_SCRIPT => "runs a script that deletes data or changes this machine",
        command::REASON_ENCODED_SCRIPT => "hides what it runs",
        _ => "is written so that Rune cannot tell what it runs",
    }
}

/// Why the rules left a request to the person. That no rule covers it is what
/// the mode is for, so it needs no reason, unless it is only a part of the line.
fn rule_for_a_person(tool: &str, target: &str, why: &str) -> Option<String> {
    if let Some((part, _)) = why
        .strip_prefix("no rule matched `")
        .and_then(|rest| rest.rsplit_once("`, so "))
    {
        return (part.trim() != target.trim()).then(|| format!("No rule covers `{part}`"));
    }
    if why.starts_with("no rule matched") {
        return None;
    }
    let rule = why
        .strip_prefix("matched ")
        .and_then(|rest| rest.strip_suffix(" layer")?.rsplit_once(" at the "));
    Some(match rule {
        Some((rule, "user")) => format!("Your rule {rule} asks about it"),
        Some((rule, "project")) => format!("This project's rule {rule} asks about it"),
        Some((_, "default")) if tool == "web_fetch" => return None,
        Some((rule, "default")) => {
            let pattern = rule
                .trim_matches('`')
                .split_once(' ')
                .map_or(rule, |rule| rule.1);
            if tool == "shell" {
                "It may show keys or passwords".to_owned()
            } else if !crate::permissions::runs_by_itself(pattern) {
                "It may hold keys or passwords".to_owned()
            } else if pattern.contains("git/") || pattern.contains("gitconfig") {
                "Git runs what is in this file by itself".to_owned()
            } else {
                "Another program runs what is in this file by itself".to_owned()
            }
        }
        Some((rule, _)) => format!("The rule {rule} asks about it"),
        None => sentence(why),
    })
}

/// Joins what a command does: `a`, `a and b`, `a, b and c`.
fn listed(does: &[&str]) -> String {
    match does {
        [] => String::new(),
        [one] => (*one).to_owned(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
    }
}

/// The lines a command is shown in: its own, or a line for each part where `&&`
/// or `||` joins whole commands. A line that cannot be split for certain stays
/// as it is. The breaks are for the eye, and change nothing that runs.
fn command_lines(line: &str) -> Vec<&str> {
    if line.contains('\n') {
        return line.split_inclusive('\n').collect();
    }
    let mut lines = Vec::new();
    let (mut from, mut at) = (0, 0);
    for command in rune_policy::command_line::split(line) {
        let Some(found) = line
            .get(at..)
            .and_then(|rest| rest.find(command.raw.as_str()))
            .map(|found| at.saturating_add(found))
        else {
            continue;
        };
        let between = line.get(at..found).unwrap_or_default();
        let joined = between.trim();
        // A command inside another one, as in `$(...)` or a script for a shell.
        if !joined.is_empty() && (at == 0 || !matches!(joined, "&&" | "||" | ";" | "|")) {
            continue;
        }
        if matches!(joined, "&&" | "||") {
            lines.push(line.get(from..at).unwrap_or_default().trim_end());
            let space = between.len().saturating_sub(between.trim_start().len());
            from = at.saturating_add(space);
        }
        at = found.saturating_add(command.raw.len());
    }
    lines.push(line.get(from..).unwrap_or_default());
    lines
}

/// Draws the dangerous parts of a command in `style`, whose `lines` belong together: a
/// part can go on in the next one. Returns the lines and the parts that are in none of
/// them, such as one that a script writes otherwise.
pub(super) fn marked<'a>(
    lines: &[String],
    parts: &'a [String],
    style: &str,
) -> (Vec<String>, Vec<&'a String>) {
    if style.is_empty() {
        return (lines.to_vec(), parts.iter().collect());
    }
    let whole = lines.concat();
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut from = 0;
    // The next part to begin, the longest one where several do.
    while let Some((at, part)) = parts
        .iter()
        .filter(|part| !part.is_empty())
        .filter_map(|part| Some((whole.get(from..)?.find(part.as_str())?, part)))
        .min_by_key(|(at, part)| (*at, std::cmp::Reverse(part.len())))
    {
        let start = from.saturating_add(at);
        from = start.saturating_add(part.len());
        spans.push((start, from));
    }
    let shown = |part: &&String| {
        let part = part.as_str();
        !part.is_empty()
            && (spans.iter()).any(|(from, to)| {
                let span = whole.get(*from..*to).unwrap_or_default();
                span.contains(part)
            })
    };
    let missing = parts.iter().filter(|part| !shown(part)).collect();
    let mut before = 0_usize;
    let drawn = lines.iter().map(|line| {
        let begins = before;
        before = before.saturating_add(line.len());
        let mut out = String::with_capacity(line.len());
        let mut at = begins;
        for (from, to) in &spans {
            let (from, to) = ((*from).max(at), (*to).min(before));
            if from < to {
                out.push_str(whole.get(at..from).unwrap_or_default());
                out.push_str(&styled(style, whole.get(from..to).unwrap_or_default()));
                at = to;
            }
        }
        out.push_str(whole.get(at..before).unwrap_or_default());
        out
    });
    (drawn.collect(), missing)
}

/// What a tool of a connected server would be told, an argument to a line: all of them,
/// and each to its end, since the model chooses their order and their length.
fn arguments_of(call: &serde_json::Value) -> Vec<String> {
    let fields = call.as_object().into_iter().flatten();
    fields
        .map(|(name, value)| match value.as_str() {
            Some(text) => show_hidden(&format!("{name}: {text}")),
            None => show_hidden(&format!("{name}: {value}")),
        })
        .collect()
}

/// The question about a patch: what it does to its file, or to its first one with what it
/// does to each of them.
fn patch_act(input: &str, target: &str) -> Act {
    let sections = rune_tools::apply_patch::parse(input)
        .map(|patch| patch.sections)
        .unwrap_or_default();
    let named = |part: &Section| match part {
        Section::Add { path, .. } => ("Create", show_hidden(path)),
        Section::Delete { path } => ("Delete", show_hidden(path)),
        Section::Update { path, move_to, .. } => {
            let to = move_to.as_ref();
            let to = to.map_or_else(String::new, |to| format!(", moved to {}", show_hidden(to)));
            ("Change", format!("{}{to}", show_hidden(path)))
        }
    };
    let files: Vec<(&str, String)> = sections.iter().map(named).collect();
    let verb = match files.split_first() {
        Some(((verb, _), rest)) if rest.iter().all(|(other, _)| other == verb) => verb,
        _ => "Change",
    };
    let more = match files.len().saturating_sub(1) {
        0 => String::new(),
        1 => " and 1 more file".to_owned(),
        more => format!(" and {more} more files"),
    };
    let several = files.len() > 1 || files.iter().any(|(_, file)| *file != show_hidden(target));
    Act {
        title: format!("{verb} {}{more}?", show_hidden(target)),
        about: files
            .into_iter()
            .filter(|_| several)
            .map(|(verb, file)| format!("{verb} {file}"))
            .collect(),
        ..Act::default()
    }
}

/// What a yes that is remembered covers, as its key: the target, and whatever else the
/// card told apart. A subagent that only reads is no word about one that changes files.
pub(super) fn covered(tool: &str, target: &str, call: &serde_json::Value) -> String {
    let text = |name: &str| call.get(name).and_then(serde_json::Value::as_str);
    let more = match tool {
        "subagent" => match subagent_kind(call) {
            Subagent::Reads => return target.to_owned(),
            Subagent::Writes => "write",
            Subagent::Told => "message",
        },
        "rename_file" => text("new_path").unwrap_or_default(),
        "apply_patch" => {
            let paths = rune_tools::apply_patch::paths(text("input").unwrap_or_default());
            if paths.len() < 2 {
                return target.to_owned();
            }
            return paths.join("\n");
        }
        "shell" => match text("cwd") {
            Some(cwd) => cwd,
            None => return target.to_owned(),
        },
        _ => return target.to_owned(),
    };
    format!("{target}:{more}")
}

/// What a call about subagents does.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Subagent {
    /// It starts one that only reads.
    Reads,
    /// It starts one that may change files, or goes on with one that perhaps does.
    Writes,
    /// It tells something to one that is there.
    Told,
}

pub(super) fn subagent_kind(call: &serde_json::Value) -> Subagent {
    let write = call.get("write").and_then(serde_json::Value::as_bool);
    if call.get("message").is_some() {
        Subagent::Told
    } else if write.unwrap_or(call.get("continue").is_some()) {
        Subagent::Writes
    } else {
        Subagent::Reads
    }
}

impl SessionHost {
    /// What a request would do, from the call it is about. `call` is null where
    /// only the target is known.
    pub(super) fn act(&self, tool: &str, target: &str, call: &serde_json::Value) -> Act {
        let text = |name: &str| call.get(name).and_then(serde_json::Value::as_str);
        let shown = show_hidden(target);
        let host = shown.strip_prefix("domain:").unwrap_or(&shown).to_owned();
        let command = || {
            let lines = command_lines(target).into_iter().map(show_hidden);
            lines.collect::<Vec<_>>()
        };
        let act = |title: &str, about: Vec<String>| Act {
            title: title.to_owned(),
            about,
            is_told: false,
        };
        match tool {
            "shell" if text("action") == Some("interact") => {
                act("Type this into a running command?", command())
            }
            "shell" => act(RUN, command()),
            rune_tools::shell::OUTSIDE_SANDBOX => act("Run this outside the sandbox?", command()),
            "network" => act(
                "Let the commands of this session use the network?",
                Vec::new(),
            ),
            hosts::TOOL => act("Let commands reach this address?", vec![shown]),
            "web_fetch" => act(
                "Fetch this page?",
                vec![text("url").map_or(host, show_hidden)],
            ),
            "web_fetch_private" => act("Fetch from your own network?", vec![host]),
            "web_search" => act("Search the web for this?", vec![shown]),
            "subagent" if text("message").is_some() => {
                let name = show_hidden(text("agent").unwrap_or_default());
                act(
                    &format!("Write to subagent {name}?"),
                    told(text("message").unwrap_or_default()),
                )
            }
            "subagent" => {
                let writes = subagent_kind(call) == Subagent::Writes;
                let what = if writes {
                    "that may change files"
                } else {
                    "(read only)"
                };
                let title = match (text("continue"), text("agent")) {
                    (Some(name), _) => format!("Go on with subagent {} {what}?", show_hidden(name)),
                    (None, Some(name)) => {
                        format!("Start the subagent {} {what}?", show_hidden(name))
                    }
                    _ => format!("Start a subagent {what}?"),
                };
                act(&title, told(text("task").unwrap_or_default()))
            }
            "write_file" => {
                let there = Utf8Path::new(&self.shown_workspace()).join(target).exists();
                let verb = if there { "Change" } else { "Create" };
                act(&format!("{verb} {shown}?"), Vec::new())
            }
            "edit_file" => act(&format!("Change {shown}?"), Vec::new()),
            "apply_patch" => patch_act(text("input").unwrap_or_default(), target),
            "rename_file" => {
                let to = text("new_path")
                    .map_or_else(String::new, |to| format!(" to {}", show_hidden(to)));
                act(&format!("Rename {shown}{to}?"), Vec::new())
            }
            "create_directory" => act(&format!("Create the folder {shown}?"), Vec::new()),
            "read_file" | "vision" | "syntax_diagnostics" => {
                act(&format!("Read {shown}?"), Vec::new())
            }
            "grep_files" | "glob_files" => act(&format!("Search {shown}?"), Vec::new()),
            "mcp_call" => {
                let named = target
                    .strip_prefix("mcp:")
                    .and_then(|name| name.split_once('/'));
                let (server, name) = named.unwrap_or(("a connected server", target));
                Act {
                    title: format!("Let {} do {}?", show_hidden(server), show_hidden(name)),
                    about: arguments_of(call.get("arguments").unwrap_or_default()),
                    is_told: true,
                }
            }
            _ => {
                let known = self.mcp.as_ref().and_then(|client| {
                    let tools = client.tools();
                    tools.iter().find(|known| known.name == tool).cloned()
                });
                let title = known.map_or_else(
                    || format!("Let Rune do {}?", show_hidden(tool)),
                    |known| {
                        let (server, name) = (&known.server, &known.server_tool);
                        format!("Let {} do {}?", show_hidden(server), show_hidden(name))
                    },
                );
                Act {
                    title,
                    about: arguments_of(call),
                    is_told: true,
                }
            }
        }
    }

    /// Why a request is put to the person. What the model is told stays as the
    /// policy wrote it.
    pub(super) fn why(&self, tool: &str, target: &str, reason: &str) -> Why {
        let mut why = Why::default();
        let mut does: Vec<&str> = Vec::new();
        let mut for_good = false;
        if names_command(tool) {
            for (part, reason) in crate::auto_review::parts_for_a_person(target) {
                let what = what_it_does(&part, reason);
                for_good |= what.starts_with("publishes");
                // Running as the administrator is one thing, and what is run another.
                let run = (what == AS_ADMINISTRATOR)
                    .then(|| part.split_once(' '))
                    .flatten()
                    .map(|(_, rest)| what_a_program_does(rest))
                    .filter(|what| *what != SOMETHING_FOR_GOOD);
                for what in run.into_iter().chain([what]) {
                    if !does.contains(&what) {
                        does.push(what);
                    }
                }
                why.parts.push(part);
            }
        }
        let held = reason
            .split_once(rune_policy::review::NEEDS_A_PERSON)
            .and_then(|(part, held)| {
                let part = part.strip_prefix('`')?.strip_suffix('`')?;
                Some((part, held.strip_prefix(": ")?))
            });
        if let Some((part, held)) = held {
            if !why.parts.iter().any(|known| known == part) {
                why.parts.insert(0, part.to_owned());
            }
            match held {
                NO_CHECKPOINTS => {
                    for_good = true;
                    let no_repository = lock_value(&self.undo.preimage_dir).is_some();
                    why.notes.push(if no_repository {
                        "Undo needs a git repository, and this folder is none".to_owned()
                    } else {
                        "Checkpoints are turned off, so undo cannot help".to_owned()
                    });
                }
                // Said by what the command does.
                _ if does.contains(&what_it_does(part, held)) => {}
                _ => why.notes.push(sentence(held)),
            }
        } else if let Some(said) = reason.strip_prefix(crate::auto_review::HELD) {
            why.notes
                .push(format!("A second model looked at it: {said}"));
        } else if tool == "web_fetch_private" {
            why.notes.push(
                "The page is on this machine or in your own network, and so may be what it \
                 leads to"
                    .to_owned(),
            );
        } else if tool == rune_tools::shell::OUTSIDE_SANDBOX {
            // What it does by itself comes after what leaving the sandbox allows.
            if !does.is_empty() {
                why.notes.push(format!("It {}", listed(&does)));
            }
            does = vec!["can then change and delete any file of yours"];
            for_good = false;
        } else if let Some(said) = reason.strip_prefix("ask: ") {
            let said = rule_for_a_person(tool, target, said);
            // The dangerous part is the reason, not one no rule covers.
            why.notes
                .extend(said.filter(|said| does.is_empty() || !said.starts_with("No rule covers")));
        } else if reason.trim() != PLAIN_APPROVAL_REASON {
            why.notes.push(sentence(reason));
        }
        if for_good {
            does.push("cannot be undone here");
        }
        if !does.is_empty() {
            why.does = format!("It {}", listed(&does));
        }
        why.does = show_hidden(&why.does);
        for line in why.parts.iter_mut().chain(&mut why.notes) {
            *line = show_hidden(line);
        }
        why
    }
}

/// What was not done, for the line that stays after a no.
pub(super) fn not_done(tool: &str, target: Option<&str>) -> String {
    let (said, what) = match tool {
        _ if names_command(tool) => ("not run", target.unwrap_or_default()),
        "write_file" | "edit_file" | "apply_patch" | "rename_file" | "create_directory" => {
            ("not changed", target.unwrap_or_default())
        }
        "web_fetch" | "web_fetch_private" => {
            let host = target.unwrap_or_default();
            ("not fetched", host.strip_prefix("domain:").unwrap_or(host))
        }
        "subagent" => ("no subagent started", ""),
        "network" => ("no network for the commands of this session", ""),
        hosts::TOOL => ("not reached", target.unwrap_or_default()),
        _ => ("not done", target.unwrap_or(tool)),
    };
    if what.trim().is_empty() {
        said.to_owned()
    } else {
        format!("{said}: {}", show_hidden(what.trim()))
    }
}

/// What stays of a call that was not allowed: what was not done, and why.
pub(super) fn refused(tool: &str, target: Option<&str>, reason: &str) -> String {
    let first = target.and_then(|target| target.lines().next());
    let what = not_done(tool, first.or(Some(tool)).filter(|_| tool != "subagent"));
    let reason = transcript::sanitize(reason);
    // What follows the first line tells the model how to go on.
    let reason = reason.lines().next().unwrap_or_default().trim();
    if reason.contains(" changed on disk after you last saw it") {
        return format!("{what}. It changed on disk meanwhile, so it is read again first");
    }
    let rule = reason
        .strip_prefix("deny: matched ")
        .and_then(|rest| rest.strip_suffix(" layer")?.rsplit_once(" at the "));
    let why = match rule {
        Some(("`plan mode`", _)) => "Plan mode only reads".to_owned(),
        Some((rule, "user")) => format!("Your rule {rule} forbids it"),
        Some((rule, "project")) => format!("This project's rule {rule} forbids it"),
        Some((rule, _)) => format!("The rule {rule} forbids it"),
        None => {
            let said = reason.strip_prefix("deny: ").unwrap_or(reason);
            // Nobody could be asked, which the rest of it says.
            let said = said.strip_prefix("ask: ").map_or(said, |said| {
                said.split_once("; ").map_or(said, |(_, rest)| rest)
            });
            sentence(said)
        }
    };
    format!("{what}. {why}")
}

#[cfg(test)]
mod tests {
    #[test]
    fn what_was_refused_says_what_and_why_in_plain_words() {
        for (tool, target, reason, said) in [
            (
                "edit_file",
                "app.py",
                "deny: matched `plan mode` at the session layer",
                "not changed: app.py. Plan mode only reads",
            ),
            (
                "shell",
                "git push\nand more",
                "deny: matched `shell git push *` at the user layer",
                "not run: git push. Your rule `shell git push *` forbids it",
            ),
            (
                "shell",
                "make",
                "ask: no rule matched, so the mode's default applies; nobody could be asked",
                "not run: make. Nobody could be asked",
            ),
            (
                "write_file",
                "a.txt",
                "`a.txt` changed on disk after you last saw it, so it was not overwritten. These \
                 lines are new to you:\n     2\tmine",
                "not changed: a.txt. It changed on disk meanwhile, so it is read again first",
            ),
        ] {
            assert_eq!(refused(tool, Some(target), reason), said);
        }
    }

    use camino::Utf8PathBuf;
    use serde_json::json;

    use super::*;
    use crate::session::test_support::test_host;

    #[test]
    fn a_title_begins_with_the_act_and_names_no_tool() {
        let host = test_host();
        let task = "Find every place where the parser is used.\n\nName the function.";
        for (tool, target, call, title, about) in [
            (
                "shell",
                "npm test",
                json!({"action": "run", "command": "npm test"}),
                "Run this command?",
                vec!["npm test"],
            ),
            (
                "shell",
                "python -i\nexit()",
                json!({"action": "interact", "chars": "exit()"}),
                "Type this into a running command?",
                vec!["python -i<0a>", "exit()"],
            ),
            (
                "web_fetch",
                "domain:example.com",
                json!({"url": "https://example.com/docs/page.html"}),
                "Fetch this page?",
                vec!["https://example.com/docs/page.html"],
            ),
            (
                "subagent",
                "subagent",
                json!({"action": "run", "task": task}),
                "Start a subagent (read only)?",
                vec![
                    "Find every place where the parser is used.",
                    "Name the function.",
                ],
            ),
            (
                "subagent",
                "subagent",
                json!({"action": "run", "task": "Fix it", "write": true}),
                "Start a subagent that may change files?",
                vec!["Fix it"],
            ),
            (
                "write_file",
                ".git/hooks/no-such-hook",
                json!({}),
                "Create .git/hooks/no-such-hook?",
                vec![],
            ),
            ("edit_file", "a.py", json!({}), "Change a.py?", vec![]),
            (
                "apply_patch",
                "a.txt",
                json!({"input": "*** Begin Patch\n*** Delete File: a.txt\n*** End Patch\n"}),
                "Delete a.txt?",
                vec![],
            ),
            (
                "rename_file",
                "a.txt",
                json!({"path": "a.txt", "new_path": "b.txt"}),
                "Rename a.txt to b.txt?",
                vec![],
            ),
            (
                "mcp_call",
                "mcp:github/create_issue",
                json!({"arguments": {"title": "A bug", "labels": ["x"]}}),
                "Let github do create_issue?",
                vec!["title: A bug", "labels: [\"x\"]"],
            ),
        ] {
            let act = host.act(tool, target, &call);
            assert_eq!(act.title, title);
            assert_eq!(act.about, about, "{title}");
        }
        // What the model puts last is what it may hope that nobody sees.
        let long = json!({"task": format!("{}THE END", "word ".repeat(400))});
        let act = host.act("subagent", "subagent", &long);
        assert!(act.about.concat().ends_with("THE END"));
        let sql = format!("SELECT {}; DROP TABLE customers", "a, ".repeat(60));
        let call = json!({"arguments": {
            "a_note": 1, "b": 2, "c": 3, "d": 4, "e": 5, "f": 6, "sql": sql,
        }});
        let act = host.act("mcp_call", "mcp:db/query", &call);
        assert_eq!(act.about.len(), 7);
        assert_eq!(act.about[6], format!("sql: {sql}"));
        // Every file of a patch has its line.
        let input = "*** Begin Patch\n*** Update File: a.txt\n@@\n-1\n+2\n*** Delete File: b.txt\n\
                     *** Add File: c.txt\n+3\n*** End Patch\n";
        let act = host.act("apply_patch", "a.txt", &json!({"input": input}));
        assert_eq!(act.title, "Change a.txt and 2 more files?");
        assert_eq!(act.about, ["Change a.txt", "Delete b.txt", "Create c.txt"]);
    }

    #[test]
    fn a_remembered_yes_covers_what_the_card_told_apart() {
        let read = json!({"action": "run", "task": "look"});
        let write = json!({"action": "run", "task": "fix", "write": true});
        let again = json!({"action": "run", "task": "more", "continue": "ada"});
        let told = json!({"action": "message", "agent": "ada", "message": "stop"});
        let keys = [&read, &write, &again, &told].map(|call| covered("subagent", "subagent", call));
        assert_eq!(
            keys,
            [
                "subagent",
                "subagent:write",
                "subagent:write",
                "subagent:message"
            ]
        );
        let patch = |files: &str| {
            let input = format!("*** Begin Patch\n{files}*** End Patch\n");
            covered("apply_patch", "a.txt", &json!({ "input": input }))
        };
        assert_eq!(patch("*** Delete File: a.txt\n"), "a.txt");
        assert_ne!(
            patch("*** Delete File: a.txt\n*** Delete File: b.txt\n"),
            "a.txt"
        );
        let there = json!({"command": "make", "cwd": "sub"});
        assert_ne!(
            covered("shell", "make", &there),
            covered("shell", "make", &json!({"command": "make"}))
        );
        let to = |name: &str| covered("rename_file", "a", &json!({"path": "a", "new_path": name}));
        assert_ne!(to("b"), to("c"));
    }

    #[test]
    fn the_dangerous_part_gives_the_reason_wherever_it_stands() {
        let host = test_host();
        let line = "python -c \"print('hello')\" && git add -A && git push origin main --force";
        // What the policy says of the line names its harmless first part.
        let reason =
            "ask: no rule matched `python -c \"print('hello')\"`, so the mode's default applies";
        let why = host.why("shell", line, reason);
        assert_eq!(
            why.does,
            "It publishes your commits and cannot be undone here"
        );
        assert_eq!(why.parts, ["git push origin main --force"]);
        assert!(why.notes.is_empty(), "{:?}", why.notes);
        // Two dangers are both named, and both are marked.
        let why = host.why("shell", "rm -rf build; git push", reason);
        assert_eq!(
            why.does,
            "It deletes files, publishes your commits and cannot be undone here"
        );
        assert_eq!(why.parts, ["rm -rf build", "git push"]);
        // A script handed to a shell is read, and the command in it is named.
        let why = host.why("shell", "echo ok | sh -c 'rm -rf build'", reason);
        assert_eq!(why.does, "It deletes files");
        assert_eq!(why.parts, ["rm -rf build"]);
        // One that stands in another as text is still a command of its own.
        let why = host.why("shell", "rm app.py; sudo rm app.py -rf", reason);
        assert_eq!(why.does, "It deletes files and runs as the administrator");
        assert_eq!(why.parts, ["rm app.py", "sudo rm app.py -rf"]);
        let why = host.why("shell", "sudo sh -c 'git push'; git push", reason);
        assert_eq!(
            why.does,
            "It publishes your commits, runs as the administrator and cannot be undone here"
        );
        assert_eq!(why.parts, ["git push", "sudo sh -c 'git push'"]);
        // Leaving the sandbox comes first where that is the question.
        let why = host.why(rune_tools::shell::OUTSIDE_SANDBOX, "git push", "");
        assert_eq!(why.does, "It can then change and delete any file of yours");
        assert_eq!(why.notes[0], "It publishes your commits");
    }

    #[test]
    fn a_reason_is_put_to_the_user_in_ordinary_words() {
        let host = test_host();
        for (tool, target, reason, does, note) in [
            (
                "shell",
                "make deploy",
                "ask: no rule matched `make deploy`, so the mode's default applies",
                "",
                "",
            ),
            (
                "subagent",
                "subagent",
                "ask: no rule matched, so the mode's default applies",
                "",
                "",
            ),
            (
                "shell",
                "ls; make deploy",
                "ask: no rule matched `make deploy`, so the mode's default applies",
                "",
                "No rule covers `make deploy`",
            ),
            (
                "write_file",
                "a.txt",
                "ask: matched `write_file *` at the user layer",
                "",
                "Your rule `write_file *` asks about it",
            ),
            (
                "write_file",
                "x/.git/hooks/pre-commit",
                "ask: matched `write_file */.git/*` at the default layer",
                "",
                "Git runs what is in this file by itself",
            ),
            (
                "write_file",
                ".envrc",
                "ask: matched `write_file .envrc` at the default layer",
                "",
                "Another program runs what is in this file by itself",
            ),
            (
                "read_file",
                "~/.ssh/config",
                "ask: matched `read_file ~/.ssh/*` at the default layer",
                "",
                "It may hold keys or passwords",
            ),
            (
                "web_fetch",
                "domain:example.com",
                "ask: matched `web_fetch *` at the default layer",
                "",
                "",
            ),
            (
                "shell",
                "rm a.txt",
                "`rm a.txt` needs a person's approval: this session has no checkpoints",
                "It deletes files and cannot be undone here",
                "Checkpoints are turned off, so undo cannot help",
            ),
            (
                "shell",
                "git -C sub clean -fd",
                "`git -C sub clean -fd` needs a person's approval: the subcommand destroys state \
                 or publishes an artifact",
                "It deletes files that git does not keep",
                "",
            ),
            (
                "shell",
                "rm -r src",
                "`rm -r src` needs a person's approval: it touches more than 50 files",
                "It deletes files",
                "It touches more than 50 files",
            ),
            (
                "write_file",
                "../x",
                "outside the workspace",
                "",
                "Outside the workspace",
            ),
        ] {
            let why = host.why(tool, target, reason);
            assert_eq!(why.does, does, "{target}");
            assert_eq!(why.notes.join("; "), note, "{target}");
        }
        *lock_value(&host.undo.preimage_dir) = Some(Utf8PathBuf::from("/kept"));
        let why = host.why(
            "shell",
            "ls && rm a.txt",
            "`rm a.txt` needs a person's approval: this session has no checkpoints",
        );
        assert_eq!(why.does, "It deletes files and cannot be undone here");
        assert_eq!(why.parts, ["rm a.txt"]);
        assert_eq!(
            why.notes,
            ["Undo needs a git repository, and this folder is none"]
        );
    }

    #[test]
    fn a_line_is_broken_only_between_whole_commands() {
        for (line, parts) in [
            ("npm test", vec!["npm test"]),
            (
                "git add -A && git commit -m 'a && b' || echo no",
                vec!["git add -A", "&& git commit -m 'a && b'", "|| echo no"],
            ),
            // Nothing is broken where the parts are not certain.
            (
                "echo $(git add -A && git push) && ls",
                vec!["echo $(git add -A && git push)", "&& ls"],
            ),
            (
                "sh -c 'git add -A && git push'",
                vec!["sh -c 'git add -A && git push'"],
            ),
            ("a\nb && c", vec!["a\n", "b && c"]),
        ] {
            let shown = command_lines(line);
            // Whatever is broken, every character is still there.
            let squeezed = |text: &str| text.replace([' ', '\n'], "");
            assert_eq!(squeezed(&shown.concat()), squeezed(line));
            assert_eq!(shown, parts, "{line}");
        }
    }

    #[test]
    fn every_dangerous_part_is_marked_and_no_letter_is_lost() {
        let parts = ["rm x".to_owned(), "git push <0a>  --force".to_owned()];
        let all = |lines: &[&str], style: &str| {
            let lines: Vec<String> = lines.iter().map(|line| (*line).to_owned()).collect();
            let (drawn, missing) = marked(&lines, &parts, style);
            (drawn, missing.len())
        };
        // A part can go on in the next line.
        assert_eq!(
            all(
                &["ls; rm x; git push <0a>", "  --force && ls<0a>", "ls"],
                "<b>"
            ),
            (
                vec![
                    format!("ls; <b>rm x{RESET}; <b>git push <0a>{RESET}"),
                    format!("<b>  --force{RESET} && ls<0a>"),
                    "ls".to_owned()
                ],
                0
            )
        );
        // What is in no line is told apart, and so is everything without colours.
        assert_eq!(all(&["ls; rm x"], "<b>").1, 1);
        assert_eq!(all(&["ls; rm x"], ""), (vec!["ls; rm x".to_owned()], 2));
    }

    #[test]
    fn what_was_not_done_is_named_by_its_act() {
        for (tool, target, said) in [
            ("shell", Some("npm test"), "not run: npm test"),
            ("edit_file", Some("a.py"), "not changed: a.py"),
            (
                "web_fetch",
                Some("domain:example.com"),
                "not fetched: example.com",
            ),
            ("subagent", None, "no subagent started"),
            ("shell", None, "not run"),
        ] {
            assert_eq!(not_done(tool, target), said);
        }
    }
}

//! Whether a turn checked its own change, and what the check showed.
//!
//! The classification reads only the calls the turn made and what they
//! returned, so the same calls always give the same verdict.

use std::time::SystemTime;

use rune_policy::checks;
use rune_tools::changes::Gap;
use rune_tools::contract::Printed;

use crate::turn::{CallResult, PreparedCall};

/// Whether a turn checked its own change.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Verification {
    /// The turn changed no file, or only files no check looks at: prose and
    /// lock files.
    NotApplicable,
    /// A command may have changed files and the comparison that would tell
    /// could not promise to see them all.
    Unknown,
    /// A listed check ran after the last change and passed, and it ran the
    /// whole suite.
    Verified,
    /// A listed check ran after the last change and passed, but it ran only
    /// part of the suite: it named tests, files or a package, or a filter.
    Partial,
    /// No listed check ran after the last change, but another command did and
    /// exited 0.
    Checked,
    /// The latest listed check after the last change failed.
    Failed,
    /// A file changed and nothing checked it afterwards.
    Unverified,
}

impl Verification {
    /// Returns the stable label used in machine output.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotApplicable => "not_applicable",
            Self::Unknown => "unknown",
            Self::Verified => "verified",
            Self::Partial => "partial",
            Self::Checked => "checked",
            Self::Failed => "failed",
            Self::Unverified => "unverified",
        }
    }

    /// Classifies a turn's calls.
    ///
    /// The latest check after the last change decides. Without one, a command
    /// other than a plain read that exited 0 after the change counts as
    /// checked, though never as verified. A pass followed by a command whose
    /// changes could not be seen is unknown, as is a turn whose only commands
    /// were such. After a change to nothing but prose or lock files a check that
    /// ran still counts, and none is missed.
    #[must_use]
    pub fn of(calls: &[CallResult]) -> Self {
        let found = checks_start(calls).filter(|&start| {
            calls.iter().any(needs_check)
                || calls
                    .iter()
                    .enumerate()
                    .skip(start)
                    .any(|(index, call)| check_record(index, call).is_some())
        });
        let Some(start) = found else {
            let unseen = |call: &CallResult| gap(call).is_some();
            return if calls.iter().any(unseen) {
                Self::Unknown
            } else {
                Self::NotApplicable
            };
        };
        // A check that was started before the change and read after it saw the files as
        // they were.
        let after = || {
            calls
                .iter()
                .enumerate()
                .skip(start)
                .rev()
                .filter(|(index, _)| began(calls, *index) >= start)
        };
        let unseen_after = |index: usize| {
            calls
                .iter()
                .skip(index.saturating_add(1))
                .any(|call| gap(call) == Some(Gap::CutShort))
        };
        if let Some(record) = after().find_map(|(index, call)| check_record(index, call)) {
            return match (record.passed, record.filtered) {
                (true, _) if unseen_after(record.index) => Self::Unknown,
                (true, false) => Self::Verified,
                (true, true) => Self::Partial,
                (false, _) => Self::Failed,
            };
        }
        let other = after().find_map(|(index, call)| {
            let ran = call.executed
                && call.call.name == "shell"
                && is_check_command(&call.call.arguments);
            Some((index, call.output.check.as_ref().filter(|_| ran)?))
        });
        match other {
            Some((index, check)) if check.exit_code == Some(0) => {
                if unseen_after(index) {
                    Self::Unknown
                } else {
                    Self::Checked
                }
            }
            _ if checks_among_changes(calls) => Self::Checked,
            _ => Self::Unverified,
        }
    }
}

/// One check a turn ran, with its outcome.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckRecord {
    /// Position in the turn's calls.
    pub index: usize,
    /// Identifier of the call.
    pub call_id: String,
    /// The shell command, or `syntax_diagnostics {path}`.
    pub command: String,
    /// Whether the check passed.
    pub passed: bool,
    /// Whether it ran only part of the suite.
    pub filtered: bool,
    /// Exit status, when the command exited.
    pub exit_code: Option<i32>,
    /// Failing test names, in order, at most ten.
    pub failing: Vec<String>,
    /// What identifies this failure among others of the same command.
    pub signature: String,
}

/// What a turn's checks showed, for reports.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckSummary {
    /// Whether any changed path looks like a test file.
    pub tests_modified: bool,
    /// Distinct paths changed by the edit tools and by commands, in
    /// first-change order.
    pub changed_files: Vec<String>,
    /// The latest check after the last change.
    pub last_check: Option<CheckRecord>,
    /// Paths changed after the latest check of the turn ran, or every changed
    /// path when no check ran; empty when a check came after the last change.
    /// Prose and lock files are left out: no check looks at them.
    pub unchecked_files: Vec<String>,
    /// Notes the harness added because a check kept failing, 0 or 1.
    pub stall_notes: u32,
    /// Files a tool changed that were not as it left them when the turn ended.
    pub changed_after: Vec<camino::Utf8PathBuf>,
}

/// Work that has stopped making progress, read from the turn's calls.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stall {
    /// A check failed the same way again after at least one change.
    SameFailure {
        /// Changes made since the earliest failure of the run.
        changes: usize,
    },
    /// One file was changed over and over while the latest check failed.
    SameFile {
        /// The path changed most.
        path: String,
        /// Changes to that path in the turn.
        changes: usize,
    },
}

/// Changes to one path, at this count or more, while the latest check fails.
const SAME_FILE_CHANGES: usize = 4;

/// Returns true for a call that changed a file: an edit tool that succeeded,
/// or a command after which files differed, whatever it returned.
#[must_use]
pub fn is_change(call: &CallResult) -> bool {
    match &call.output.changes {
        Some(changes) => !changes.files.is_empty(),
        None => call.executed && !call.output.is_error && names_paths(&call.call.name),
    }
}

/// Whether a tool's arguments say which files it changes.
#[must_use]
pub fn names_paths(tool: &str) -> bool {
    matches!(
        tool,
        "write_file" | "edit_file" | "rename_file" | "apply_patch"
    )
}

/// Why a call may have changed files that were not seen.
fn gap(call: &CallResult) -> Option<Gap> {
    call.output.changes.as_ref()?.gap
}

/// Whether a file is only read by people or written by a package manager, so that
/// no check would show whether a change to it is right.
fn is_unchecked_kind(path: &str) -> bool {
    /// Text files that a build or an installer reads.
    const READ_BY_TOOLS: &[&str] = &["cmakelists", "constraints", "requirements"];
    /// Lock files whose names do not end in `.lock`.
    const LOCKS: &[&str] = &[
        "bun.lockb",
        "go.sum",
        "npm-shrinkwrap.json",
        "package-lock.json",
        "packages.lock.json",
        "pnpm-lock.yaml",
    ];
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    let (stem, extension) = name.rsplit_once('.').unwrap_or((&name, ""));
    match extension {
        // A text file among tests is what a test compares with.
        "md" | "markdown" | "rst" | "txt" => {
            !is_test_path(path) && !READ_BY_TOOLS.iter().any(|tool| stem.starts_with(tool))
        }
        "lock" => true,
        _ => LOCKS.contains(&name.as_str()),
    }
}

/// Whether a call changed something that a check could look at.
fn needs_check(call: &CallResult) -> bool {
    let paths = changed_paths(call);
    // A change whose file is not known may be to anything.
    is_change(call) && (paths.is_empty() || !paths.iter().all(|path| is_unchecked_kind(path)))
}

/// Where the checks that saw the turn's last change begin: the call after it,
/// or the call itself when its command went on to run a check. None when
/// nothing changed. A change to prose or a lock file moves it only when nothing
/// else changed.
fn checks_start(calls: &[CallResult]) -> Option<usize> {
    let last = calls
        .iter()
        .rposition(needs_check)
        .or_else(|| calls.iter().rposition(is_change))?;
    let checked = calls.get(last).is_some_and(checks_own_change);
    Some(last.saturating_add(usize::from(!checked)))
}

/// Whether the command that made the last change went on to a check and reported no
/// failure. That is enough not to ask for another, and too little to call the change
/// verified.
///
/// Told by the clock where it can be: a report of passing tests, or everything the
/// command printed, came after the last file changed. Otherwise by the words of the
/// command: nothing after the check usually changes files.
fn checks_among_changes(calls: &[CallResult]) -> bool {
    let Some((index, call)) = calls
        .iter()
        .enumerate()
        .rfind(|(_, call)| needs_check(call))
    else {
        return false;
    };
    let passed = call.output.check.as_ref().is_some_and(|check| {
        check.exit_code == Some(0)
            && check.failed_tests.unwrap_or(0) == 0
            && check.failing.is_empty()
    });
    let seen = !calls
        .iter()
        .skip(index)
        .any(|call| gap(call) == Some(Gap::CutShort));
    call.executed
        && passed
        && seen
        && shell_command(call).is_some_and(|command| {
            passed_after_change(call)
                || moments(call).is_some_and(|(changed, printed)| {
                    printed.first > changed && checks::tries_after_change(&command)
                })
                || checks::check_follows_change(&command, &changed_paths(call))
        })
}

/// Whether a command that changed files ended by running a check, which then
/// saw those changes.
///
/// The clock does not count here. A report that comes after the change can be one of
/// earlier tests, shown again.
pub(crate) fn checks_own_change(call: &CallResult) -> bool {
    call.executed && shell_command(call).is_some_and(|command| checks::ends_with_check(&command))
}

/// The call that started the command whose end the call at `index` read: itself, unless
/// it read a session. A session from an earlier turn began before everything here.
fn began(calls: &[CallResult], index: usize) -> usize {
    let Some(session) = calls.get(index).and_then(|call| {
        let arguments = serde_json::from_str::<serde_json::Value>(&call.call.arguments).ok()?;
        (call.call.name == "shell" && arguments.get("action")? == "interact")
            .then(|| arguments.get("session_id")?.as_str().map(str::to_owned))?
    }) else {
        return index;
    };
    let named = format!("as session {session} ");
    calls
        .iter()
        .take(index)
        .position(|call| call.call.name == "shell" && call.output.text.contains(&named))
        .unwrap_or(0)
}

/// When the last file a command changed had changed for certain, and when it printed.
fn moments(call: &CallResult) -> Option<(SystemTime, Printed)> {
    let changed = call.output.changes.as_ref()?.newest?;
    let changed = changed.checked_add(rune_tools::changes::FILE_CLOCK_STEP)?;
    Some((changed, call.output.check.as_ref()?.printed?))
}

/// Whether a command that ended well reported passing tests after the last file it
/// changed.
fn passed_after_change(call: &CallResult) -> bool {
    let ended_well = call
        .output
        .check
        .as_ref()
        .is_some_and(|check| check.exit_code == Some(0));
    ended_well
        && moments(call)
            .is_some_and(|(changed, printed)| printed.passed.is_some_and(|passed| passed > changed))
}

/// The command a shell call ran, or that the session it read was started with.
fn shell_command(call: &CallResult) -> Option<String> {
    if call.call.name != "shell" {
        return None;
    }
    let arguments = serde_json::from_str::<serde_json::Value>(&call.call.arguments).ok()?;
    let field = |name: &str| arguments.get(name).and_then(serde_json::Value::as_str);
    match field("action")? {
        "run" => Some(field("command")?.trim().to_owned()),
        // A session's output starts with the command it was started with.
        "interact" => {
            let first = call.output.text.lines().next()?;
            Some(first.strip_prefix("$ ")?.trim().to_owned())
        }
        _ => None,
    }
}

/// Returns the paths a call changed: those the comparison found after a
/// command, or those an edit names, in the order it names them.
#[must_use]
pub fn changed_paths(call: &CallResult) -> Vec<String> {
    if !is_change(call) {
        return Vec::new();
    }
    if let Some(changes) = &call.output.changes {
        return changes.files.clone();
    }
    named_paths(&call.call)
}

/// The paths a call to an edit tool names, with `/` between their parts, as the
/// comparison after a command has them. Elsewhere than on Windows `\` is a
/// letter of a name like any other.
pub(crate) fn named_paths(call: &PreparedCall) -> Vec<String> {
    let mut paths = paths_as_named(call);
    if cfg!(windows) {
        for path in &mut paths {
            *path = path.replace('\\', "/");
        }
    }
    paths
}

fn paths_as_named(call: &PreparedCall) -> Vec<String> {
    serde_json::from_str(&call.arguments)
        .map(|arguments| paths_in(&call.name, &arguments))
        .unwrap_or_default()
}

/// Every path the arguments of a call to a file tool name, as the model wrote
/// them: of a patch each file it touches, and of a move both ends.
#[must_use]
pub fn paths_in(tool: &str, arguments: &serde_json::Value) -> Vec<String> {
    let field = |name: &str| {
        arguments
            .get(name)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    };
    match tool {
        "apply_patch" => field("input")
            .map(|input| rune_tools::apply_patch::paths(&input))
            .unwrap_or_default(),
        "rename_file" => [field("path"), field("new_path")]
            .into_iter()
            .flatten()
            .collect(),
        _ => field("path").into_iter().collect(),
    }
}

/// What the calls of a turn tell of the files it changed.
#[derive(Debug, Default)]
pub struct Changed<'a> {
    /// Those its file tools changed, as the model named them.
    pub named: Vec<String>,
    /// What was found changed after each command, with when it ran.
    pub commands: Vec<&'a rune_tools::changes::Changes>,
    /// Whether something ran that can change any file and was not followed: a child, a
    /// tool of a server, or a command with something in the background beside it.
    pub unseen: bool,
}

/// Which files the calls of a turn changed, as far as they tell.
#[must_use]
pub fn changed(calls: &[CallResult]) -> Changed<'_> {
    use rune_tools::Activity;
    let mut found = Changed::default();
    for call in calls {
        if let Some(changes) = &call.output.changes
            && changes.ran.is_some()
            && changes.gap.is_none()
        {
            found.commands.push(changes);
            continue;
        }
        if !call.executed {
            continue;
        }
        if names_paths(&call.call.name) {
            found.named.extend(named_paths(&call.call));
            continue;
        }
        let reads = || {
            crate::turn::shell_run_command(&call.call.arguments)
                .is_some_and(|command| checks::reads_only(&command))
        };
        match crate::turn::infer_activity(&call.call.name) {
            Activity::Delegate => found.unseen = true,
            Activity::Execute if call.call.name != "shell" || !reads() => found.unseen = true,
            _ => {}
        }
    }
    found
}

/// Returns the check a call ran, once its outcome is known.
#[must_use]
pub fn check_record(index: usize, call: &CallResult) -> Option<CheckRecord> {
    // Asked of every call of a turn again and again, so most of them have to be
    // passed over without reading their arguments.
    let may_check = match call.call.name.as_str() {
        "syntax_diagnostics" => true,
        "shell" => call.output.check.is_some(),
        _ => false,
    };
    if !call.executed || !may_check {
        return None;
    }
    let arguments = serde_json::from_str::<serde_json::Value>(&call.call.arguments).ok()?;
    let field = |name: &str| arguments.get(name).and_then(serde_json::Value::as_str);
    match call.call.name.as_str() {
        "syntax_diagnostics" => Some(CheckRecord {
            index,
            call_id: call.call.id.clone(),
            command: format!("syntax_diagnostics {}", field("path").unwrap_or_default()),
            passed: !call.output.is_error,
            filtered: false,
            exit_code: None,
            failing: Vec::new(),
            signature: String::new(),
        }),
        "shell" => {
            let check = call.output.check.as_ref()?;
            let command = shell_command(call)?;
            if !(checks::runs_check(&command) || checks::runs_check_script(&command)) {
                return None;
            }
            if found_no_test(&call.output.text) {
                return None;
            }
            let clean = check.failed_tests.unwrap_or(0) == 0 && check.failing.is_empty();
            let mut exit_code = check.exit_code;
            match checks::status_of(&command) {
                // The report of the tests tells how they went. Without one the
                // line stays failed.
                checks::Status::Look if check.failed_tests == Some(0) => {
                    exit_code = exit_code.map(|_| 0);
                }
                checks::Status::Printed(before) => {
                    exit_code = printed_status(&call.output.text, &before).or(exit_code);
                }
                checks::Status::Caught(said) if exit_code == Some(0) => {
                    let mut lines = call.output.text.lines().skip(1);
                    match said {
                        Some(said) if lines.any(|line| line.trim() == said.trim()) => {
                            exit_code = Some(1);
                        }
                        Some(_) => {}
                        // Nobody heard how it went, unless tests reported.
                        None if check.failed_tests.is_none() => return None,
                        None => {}
                    }
                }
                _ => {}
            }
            let passed = clean && exit_code == Some(0);
            let filtered = checks::runs_filtered_check(&command);
            Some(CheckRecord {
                index,
                call_id: call.call.id.clone(),
                command,
                passed,
                filtered,
                exit_code,
                failing: check.failing.clone(),
                signature: check.signature.clone(),
            })
        }
        _ => None,
    }
}

/// Whether the runner of Python's own tests looked and found none. Before Python
/// 3.12 it says so and ends well, and nothing was checked.
fn found_no_test(output: &str) -> bool {
    let ran = |line: &str| {
        let rest = line.trim_start().strip_prefix("Ran ")?;
        let (count, rest) = rest.split_once(' ')?;
        rest.starts_with("test")
            .then(|| count.parse::<u64>().ok())
            .flatten()
    };
    let mut counts = output.lines().filter_map(ran).peekable();
    counts.peek().is_some() && counts.all(|count| count == 0)
}

/// The exit status that an `echo` printed after `before`, the last one of them.
fn printed_status(output: &str, before: &str) -> Option<i32> {
    // The first line is the command.
    let (_, printed) = output.split_once('\n')?;
    printed.lines().rev().find_map(|line| {
        let status = line.trim().strip_prefix(before.trim_start())?;
        let digits = status.find(|c: char| !c.is_ascii_digit());
        status[..digits.unwrap_or(status.len())].parse().ok()
    })
}

/// Looks for a stall completed by `calls[index]`, given every call of the turn so far.
#[must_use]
pub fn stall_at(calls: &[CallResult], index: usize) -> Option<Stall> {
    let call = calls.get(index)?;
    let earlier = calls.get(..index)?;
    if let Some(record) = check_record(index, call) {
        if record.passed {
            return None;
        }
        let mut earliest = None;
        for (position, previous) in earlier.iter().enumerate().rev() {
            let Some(previous) = check_record(position, previous) else {
                continue;
            };
            if previous.command != record.command {
                continue;
            }
            if previous.passed || previous.signature != record.signature {
                break;
            }
            earliest = Some(position);
        }
        let start = earliest?.saturating_add(1);
        let changes = earlier
            .iter()
            .skip(start)
            .filter(|call| is_change(call))
            .count();
        return (changes > 0).then_some(Stall::SameFailure { changes });
    }
    let changed = changed_paths(call);
    if changed.is_empty() {
        return None;
    }
    let latest_failed = earlier
        .iter()
        .enumerate()
        .rev()
        .find_map(|(position, previous)| check_record(position, previous))
        .is_some_and(|record| !record.passed);
    if !latest_failed {
        return None;
    }
    changed.into_iter().find_map(|path| {
        let changes = calls
            .iter()
            .take(index.saturating_add(1))
            .filter(|call| changed_paths(call).contains(&path))
            .count();
        (changes >= SAME_FILE_CHANGES).then_some(Stall::SameFile { path, changes })
    })
}

/// The test files whose existing lines the calls removed or changed, in the
/// order first touched. Adding tests does not count: an edit whose new text
/// keeps the old text, and a write or patch that removes no line, only add. Nor
/// does an edit that takes out what an edit of the same turn had put in.
#[must_use]
pub fn rewritten_tests(calls: &[CallResult]) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut added: std::collections::HashSet<(String, String)> = std::collections::HashSet::new();
    for call in calls {
        if let Some(changes) = &call.output.changes {
            for path in &changes.rewritten {
                if is_test_path(path) && !found.contains(path) {
                    found.push(path.clone());
                }
            }
            continue;
        }
        if call.output.is_error {
            continue;
        }
        let paths: Vec<String> = changed_paths(call)
            .into_iter()
            .filter(|path| is_test_path(path))
            .collect();
        if paths.is_empty() {
            continue;
        }
        let arguments: serde_json::Value =
            serde_json::from_str(&call.call.arguments).unwrap_or_default();
        let text = |name: &str| arguments.get(name).and_then(serde_json::Value::as_str);
        let removes_lines = || {
            call.output
                .diff
                .as_deref()
                .is_some_and(|diff| diff.lines().any(|line| line.starts_with("- ")))
        };
        let rewrites = match call.call.name.as_str() {
            "edit_file" => match (text("old_string"), text("new_string")) {
                (Some(old), Some(new)) => {
                    let named = |line: &str| (paths[0].clone(), line.trim().to_owned());
                    let own = old
                        .lines()
                        .filter(|line| !line.trim().is_empty())
                        .filter(|line| !new.lines().any(|kept| kept.trim() == line.trim()))
                        .all(|line| added.contains(&named(line)));
                    let before: Vec<&str> = old.lines().map(str::trim).collect();
                    added.extend(
                        new.lines()
                            .filter(|line| !before.contains(&line.trim()))
                            .map(named),
                    );
                    !old.trim().is_empty() && !new.contains(old) && !own
                }
                _ => false,
            },
            "write_file" | "apply_patch" => removes_lines(),
            "rename_file" => true,
            _ => false,
        };
        if rewrites {
            for path in paths {
                if !found.contains(&path) {
                    found.push(path);
                }
            }
        }
    }
    found
}

/// Returns true for a path that looks like a test file.
#[must_use]
pub fn is_test_path(path: &str) -> bool {
    let mut components: Vec<&str> = path.split('/').collect();
    let name = components.pop().unwrap_or_default();
    if components
        .iter()
        .any(|part| matches!(*part, "test" | "tests" | "__tests__" | "spec"))
    {
        return true;
    }
    name.contains("_test.")
        || name.contains(".test.")
        || name.contains(".spec.")
        || (name.starts_with("test_") && name.rsplit_once('.').is_some_and(|(_, ext)| ext == "py"))
}

/// Summarizes a turn's changes and its latest check after the last change.
#[must_use]
pub fn summarize(calls: &[CallResult], stall_noted: bool) -> CheckSummary {
    let changed_files = distinct(calls.iter().flat_map(changed_paths));
    let start = checks_start(calls).unwrap_or(0);
    let last_check = calls
        .iter()
        .enumerate()
        .skip(start)
        .rev()
        .filter(|(index, _)| began(calls, *index) >= start)
        .find_map(|(index, call)| check_record(index, call));
    let latest_check = calls
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, call)| check_record(index, call))
        .map_or(0, |record| {
            let began = began(calls, record.index);
            // A check that ran before the rest of its command did not see
            // what that changed.
            let covered = calls.get(began).is_none_or(checks_own_change);
            began.saturating_add(usize::from(covered))
        });
    let unchecked_files = distinct(
        calls
            .iter()
            .skip(latest_check)
            .flat_map(changed_paths)
            .filter(|path| !is_unchecked_kind(path)),
    );
    CheckSummary {
        tests_modified: changed_files.iter().any(|path| is_test_path(path)),
        changed_files,
        last_check,
        unchecked_files,
        stall_notes: u32::from(stall_noted),
        changed_after: Vec::new(),
    }
}

/// The paths without repeats, in their first order. A file counts once, whatever a call
/// calls it.
pub fn distinct(paths: impl Iterator<Item = String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    paths.filter(|path| seen.insert(one_name(path))).collect()
}

/// A path as every other spelling of it comes out too. Windows and most Macs do not tell
/// names apart by their case.
fn one_name(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "." => {}
            ".." if parts.last().is_some_and(|last| !matches!(*last, ".." | "")) => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    let name = parts.join("/");
    if crate::views::ONE_CASE {
        name.to_lowercase()
    } else {
        name
    }
}

/// Returns true when a shell call ran something other than a plain read.
pub(crate) fn is_check_command(arguments: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(arguments) else {
        return false;
    };
    if value.get("action").and_then(serde_json::Value::as_str) != Some("run") {
        return false;
    }
    let command = value
        .get("command")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .trim();
    let program = command.split_whitespace().next().unwrap_or_default();
    let reads = [
        "ls", "cat", "head", "tail", "wc", "pwd", "echo", "grep", "rg", "find", "tree", "file",
        "stat", "which",
    ];
    let git_read = command.starts_with("git ")
        && ["status", "diff", "log", "show", "branch"]
            .iter()
            .any(|sub| command.split_whitespace().nth(1) == Some(sub));
    !command.is_empty() && !reads.contains(&program) && !git_read
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::PreparedCall;
    use rune_tools::{CheckRun, ToolOutput};

    fn call(name: &str, arguments: &serde_json::Value, output: ToolOutput) -> CallResult {
        CallResult {
            call: PreparedCall {
                id: format!("call-{name}"),
                name: name.to_owned(),
                arguments: arguments.to_string(),
            },
            output,
            executed: true,
        }
    }

    fn edit(path: &str) -> CallResult {
        call(
            "edit_file",
            &serde_json::json!({"path": path, "old_string": "a", "new_string": "b"}),
            ToolOutput::success("edited"),
        )
    }

    fn run(command: &str, exit_code: i32, failed_tests: Option<u64>) -> CallResult {
        let mut output = if exit_code == 0 {
            ToolOutput::success(format!("$ {command}\n"))
        } else {
            ToolOutput::failure(format!("$ {command}\n"))
        };
        output.check = Some(CheckRun {
            exit_code: Some(exit_code),
            failed_tests,
            failing: Vec::new(),
            signature: String::new(),
            printed: None,
        });
        call(
            "shell",
            &serde_json::json!({"action": "run", "command": command}),
            output,
        )
    }

    fn failing(command: &str, signature: &str) -> CallResult {
        let mut result = run(command, 101, Some(1));
        if let Some(check) = result.output.check.as_mut() {
            check.signature = signature.to_owned();
        }
        result
    }

    /// Whether a stall ends at any call of the sequence.
    fn stalls(calls: &[CallResult]) -> Vec<Stall> {
        (0..calls.len())
            .filter_map(|index| stall_at(calls, index))
            .collect()
    }

    #[test]
    fn a_run_that_found_no_test_checked_nothing() {
        for (output, none) in [
            ("Ran 0 tests in 0.000s\n\nOK\n", true),
            ("Ran 1 test in 0.001s\n\nOK\n", false),
            ("Ran 0 tests in 0.0s\nOK\nRan 12 tests in 0.1s\nOK\n", false),
            ("Ran out of ideas\n", false),
            ("", false),
        ] {
            assert_eq!(found_no_test(output), none, "{output:?}");
        }
    }

    #[test]
    fn only_removed_or_changed_test_lines_count_as_rewritten_tests() {
        let edit_test = |old: &str, new: &str| {
            call(
                "edit_file",
                &serde_json::json!({"path": "tests/test_order.py", "old_string": old, "new_string": new}),
                ToolOutput::success("edited"),
            )
        };
        let write = |path: &str, diff: &str| {
            let mut output = ToolOutput::success("wrote");
            output.diff = Some(diff.to_owned());
            call(
                "write_file",
                &serde_json::json!({"path": path, "content": "x"}),
                output,
            )
        };
        // Changing an assertion counts; keeping it and adding a case does not.
        assert_eq!(
            rewritten_tests(&[edit_test("assert a == 1", "assert a == 2")]),
            ["tests/test_order.py"]
        );
        assert!(
            rewritten_tests(&[edit_test("assert a == 1", "assert a == 1\nassert b == 2")])
                .is_empty()
        );
        // Taking back what this turn added leaves the tests as they were.
        let more = "assert a == 1\nassert b == 2";
        let less = "assert a == 1";
        assert!(rewritten_tests(&[edit_test(less, more), edit_test(more, less)]).is_empty());
        assert_eq!(
            rewritten_tests(&[edit_test(less, more), edit_test(more, "assert b == 2")]),
            ["tests/test_order.py"]
        );
        // A new test file only adds lines; overwriting one removes some.
        assert!(rewritten_tests(&[write("tests/test_new.py", "+ def test_x():")]).is_empty());
        assert_eq!(
            rewritten_tests(&[write("tests/visible.sh", "- check a\n+ check b")]),
            ["tests/visible.sh"]
        );
        // Code changes and failed calls do not count.
        assert!(rewritten_tests(&[edit("src/order.py")]).is_empty());
        let mut failed = edit_test("assert a == 1", "pass");
        failed.output = ToolOutput::failure("no match");
        assert!(rewritten_tests(&[failed]).is_empty());
    }

    #[test]
    fn the_same_failure_after_a_change_is_a_stall() {
        let calls = [
            failing("cargo test", "a"),
            edit("src/a.rs"),
            failing("cargo test", "a"),
        ];
        assert_eq!(stall_at(&calls, 2), Some(Stall::SameFailure { changes: 1 }));
        assert_eq!(stall_at(&calls, 0), None);
        // An identical rerun with nothing changed is not a stall.
        let rerun = [failing("cargo test", "a"), failing("cargo test", "a")];
        assert_eq!(stalls(&rerun), Vec::new());
        // Checks of another command do not break the run.
        let mixed = [
            failing("cargo test", "a"),
            edit("src/a.rs"),
            run("cargo build", 0, None),
            edit("src/a.rs"),
            failing("cargo test", "a"),
        ];
        assert_eq!(stall_at(&mixed, 4), Some(Stall::SameFailure { changes: 2 }));
    }

    #[test]
    fn a_different_signature_is_not_a_stall() {
        let calls = [
            failing("cargo test", "a"),
            edit("src/a.rs"),
            failing("cargo test", "b"),
        ];
        assert_eq!(stalls(&calls), Vec::new());
        let other_command = [
            failing("cargo test", "a"),
            edit("src/a.rs"),
            failing("cargo test -p a", "a"),
        ];
        assert_eq!(stalls(&other_command), Vec::new());
    }

    #[test]
    fn a_pass_between_failures_resets_the_run() {
        let calls = [
            failing("cargo test", "a"),
            edit("src/a.rs"),
            run("cargo test", 0, Some(0)),
            edit("src/a.rs"),
            failing("cargo test", "a"),
        ];
        assert_eq!(stalls(&calls), Vec::new());
    }

    #[test]
    fn four_changes_to_one_file_while_failing_is_a_stall() {
        let calls = [
            failing("sh check.sh", "a"),
            edit("a.txt"),
            edit("a.txt"),
            edit("b.txt"),
            edit("a.txt"),
            edit("a.txt"),
        ];
        assert_eq!(stall_at(&calls, 4), None);
        assert_eq!(
            stall_at(&calls, 5),
            Some(Stall::SameFile {
                path: "a.txt".to_owned(),
                changes: 4
            })
        );
        assert_eq!(stalls(&calls).len(), 1);
    }

    #[test]
    fn four_changes_without_a_failing_check_is_not_a_stall() {
        let unchecked = [edit("a.txt"), edit("a.txt"), edit("a.txt"), edit("a.txt")];
        assert_eq!(stalls(&unchecked), Vec::new());
        let passing = [
            failing("sh check.sh", "a"),
            edit("a.txt"),
            run("sh check.sh", 0, None),
            edit("a.txt"),
            edit("a.txt"),
            edit("a.txt"),
        ];
        assert_eq!(stalls(&passing), Vec::new());
    }

    #[test]
    fn an_unlisted_command_that_exits_zero_is_checked() {
        let calls = [edit("src/a.rs"), run("python3 script.py", 0, None)];
        assert_eq!(Verification::of(&calls), Verification::Checked);
        assert_eq!(summarize(&calls, false).last_check, None);
    }

    #[test]
    fn an_unlisted_command_that_fails_is_unverified() {
        let calls = [edit("src/a.rs"), run("python3 script.py", 1, None)];
        assert_eq!(Verification::of(&calls), Verification::Unverified);
        let reads = [edit("src/a.rs"), run("cat src/a.rs", 0, None)];
        assert_eq!(Verification::of(&reads), Verification::Unverified);
    }

    /// A command that exited with `exit_code` after which `files` differed.
    fn changing(command: &str, exit_code: i32, files: &[&str], gap: Option<Gap>) -> CallResult {
        let mut result = run(command, exit_code, None);
        result.output.changes = Some(Box::new(rune_tools::changes::Changes {
            files: files.iter().map(|file| (*file).to_owned()).collect(),
            rewritten: Vec::new(),
            gap,
            newest: None,
            ..rune_tools::changes::Changes::default()
        }));
        result
    }

    /// Tests that began in the background before an edit say nothing of it.
    #[test]
    fn a_check_counts_from_where_it_began() {
        let begun = |command: &str| {
            let mut result = run(command, 0, None);
            result.output.check = None;
            result.output.text = format!(
                "$ {command}\n[still running after 10 s as session shell-7-1 (process tree 9).]\n"
            );
            result
        };
        let ended = |command: &str| {
            let mut result = run(command, 0, Some(0));
            result.call.arguments =
                serde_json::json!({"action": "interact", "session_id": "shell-7-1"}).to_string();
            result
        };
        let calls = [begun("cargo test"), edit("src/a.rs"), ended("cargo test")];
        assert_eq!(Verification::of(&calls), Verification::Unverified);
        let summary = summarize(&calls, false);
        assert_eq!(summary.last_check, None);
        assert_eq!(summary.unchecked_files, ["src/a.rs"]);
        let calls = [edit("src/a.rs"), begun("cargo test"), ended("cargo test")];
        assert_eq!(Verification::of(&calls), Verification::Verified);
        assert_eq!(summarize(&calls, false).unchecked_files, [""; 0]);
        // Begun in an earlier turn.
        let calls = [edit("src/a.rs"), ended("cargo test")];
        assert_eq!(Verification::of(&calls), Verification::Unverified);
    }

    #[test]
    fn a_command_is_a_change_by_the_files_it_changed() {
        let edit = || changing("sed -i s/a/b/ src/a.rs", 0, &["src/a.rs"], None);
        assert_eq!(Verification::of(&[edit()]), Verification::Unverified);
        assert_eq!(
            Verification::of(&[edit(), run("cargo test", 0, Some(0))]),
            Verification::Verified
        );
        // A command that failed changed what it changed.
        let failed = changing("python fix.py", 1, &["src/a.rs"], None);
        assert_eq!(Verification::of(&[failed]), Verification::Unverified);
        // So did one that was stopped, though it counts as not run.
        let mut stopped = edit();
        stopped.executed = false;
        assert_eq!(Verification::of(&[stopped]), Verification::Unverified);
        // One after which nothing differed is no change.
        let nothing = changing("sed -i s/x/y/ src/a.rs", 0, &[], None);
        assert_eq!(Verification::of(&[nothing]), Verification::NotApplicable);

        let summary = summarize(&[edit(), edit(), edit()], false);
        assert_eq!(summary.changed_files, ["src/a.rs"]);
        assert_eq!(summary.unchecked_files, ["src/a.rs"]);
    }

    #[test]
    fn a_check_that_ends_a_changing_command_covers_it() {
        let command = "sed -i s/a/b/ src/a.rs && cargo test";
        let both = changing(command, 0, &["src/a.rs"], None);
        assert_eq!(
            Verification::of(std::slice::from_ref(&both)),
            Verification::Verified
        );
        let summary = summarize(&[both], false);
        assert_eq!(summary.last_check.expect("a check").command, command);
        assert_eq!(summary.unchecked_files, [""; 0]);

        let failed = changing(command, 101, &["src/a.rs"], None);
        assert_eq!(Verification::of(&[failed]), Verification::Failed);

        // Something followed the check that may have changed files, but most
        // likely did not. That is no proof, and no reason to ask for a test.
        let likely = "python edit.py && cargo test | tail -3; python -c 'import a'";
        let among = |exit| changing(likely, exit, &["src/a.rs"], None);
        assert_eq!(Verification::of(&[among(0)]), Verification::Checked);
        assert_eq!(Verification::of(&[among(1)]), Verification::Unverified);
        // A script that puts files back is no test, wherever it is.
        let reset = "sed -i s/1/0/ a.py; bash tests/reset_fixtures.sh";
        let calls = [changing(reset, 0, &["a.py", "tests/data.json"], None)];
        assert_eq!(Verification::of(&calls), Verification::Unverified);
        // The project can be in the folder for temporary files.
        let late = "sed -i s/a/b/ a.py && pytest | tail -3; rm /tmp/app/b.py";
        let after = |files: &[&str]| Verification::of(&[changing(late, 0, files, None)]);
        assert_eq!(after(&["a.py"]), Verification::Checked);
        assert_eq!(after(&["a.py", "b.py"]), Verification::Unverified);
        let again = [among(0), edit("src/a.rs")];
        assert_eq!(Verification::of(&again), Verification::Unverified);

        let after = changing("cargo test; cargo fmt", 0, &["src/a.rs"], None);
        assert_eq!(
            Verification::of(std::slice::from_ref(&after)),
            Verification::Unverified
        );
        assert_eq!(summarize(&[after], false).unchecked_files, ["src/a.rs"]);
    }

    #[test]
    fn a_command_whose_changes_were_not_seen_leaves_the_verdict_unknown() {
        let blind = |gap| changing("python script.py", 0, &[], Some(gap));
        for gap in [Gap::NoRepository, Gap::CutShort] {
            assert_eq!(Verification::of(&[blind(gap)]), Verification::Unknown);
        }
        // A pass says nothing of a later command that could have changed files.
        let passed = || run("cargo test", 0, Some(0));
        assert_eq!(
            Verification::of(&[edit("src/a.rs"), passed(), blind(Gap::CutShort)]),
            Verification::Unknown
        );
        assert_eq!(
            Verification::of(&[edit("src/a.rs"), blind(Gap::CutShort), passed()]),
            Verification::Verified
        );
        // Outside a repository every file was still compared.
        assert_eq!(
            Verification::of(&[edit("src/a.rs"), passed(), blind(Gap::NoRepository)]),
            Verification::Verified
        );
        // What was seen to change is reported whatever else was not.
        let partly = changing(
            "python script.py",
            0,
            &["src/a.rs"],
            Some(Gap::NoRepository),
        );
        assert_eq!(Verification::of(&[partly]), Verification::Unverified);
    }

    #[test]
    fn no_change_is_not_applicable() {
        assert_eq!(Verification::of(&[]), Verification::NotApplicable);
        let calls = [run("cargo test", 1, None)];
        assert_eq!(Verification::of(&calls), Verification::NotApplicable);
        let mut failed = edit("src/a.rs");
        failed.output.is_error = true;
        assert_eq!(Verification::of(&[failed]), Verification::NotApplicable);
    }

    #[test]
    fn a_check_after_the_last_change_decides() {
        let passed = [edit("src/a.rs"), run("cargo test", 0, Some(0))];
        assert_eq!(Verification::of(&passed), Verification::Verified);
        let failed = [edit("src/a.rs"), run("cargo test", 101, Some(1))];
        assert_eq!(Verification::of(&failed), Verification::Failed);
        let fixed = [
            edit("src/a.rs"),
            run("cargo test", 101, Some(1)),
            run("cargo test", 0, Some(0)),
        ];
        assert_eq!(Verification::of(&fixed), Verification::Verified);
        let record = summarize(&fixed, false)
            .last_check
            .expect("a check after the change");
        assert_eq!(record.index, 2);
        assert_eq!(record.command, "cargo test");
        assert!(record.passed);
        let script = [edit("src/a.rs"), run("sh check.sh", 1, None)];
        assert_eq!(Verification::of(&script), Verification::Failed);
        let mut diagnostics = call(
            "syntax_diagnostics",
            &serde_json::json!({"path": "src/a.rs"}),
            ToolOutput::failure("error"),
        );
        let reported = [edit("src/a.rs"), diagnostics.clone()];
        assert_eq!(Verification::of(&reported), Verification::Failed);
        assert_eq!(
            summarize(&reported, false)
                .last_check
                .map(|record| record.command),
            Some("syntax_diagnostics src/a.rs".to_owned())
        );
        diagnostics.output.is_error = false;
        assert_eq!(
            Verification::of(&[edit("src/a.rs"), diagnostics]),
            Verification::Verified
        );
    }

    #[test]
    fn a_failing_report_with_exit_zero_fails() {
        let calls = [edit("src/a.rs"), run("cargo test", 0, Some(1))];
        assert_eq!(Verification::of(&calls), Verification::Failed);
    }

    /// The model was told that its check had failed when only a search for a
    /// word after it had found nothing, and the turn ended as failed.
    #[test]
    fn a_failure_after_the_check_is_not_held_against_it() {
        let after = "npm test > out.txt; cat out.txt; grep -c warning out.txt";
        let verdict = |command: &str, code: i32, failed: Option<u64>| {
            Verification::of(&[edit("src/a.rs"), run(command, code, failed)])
        };
        assert_eq!(verdict(after, 1, Some(0)), Verification::Verified);
        assert_eq!(verdict(after, 1, Some(2)), Verification::Failed);
        // Nobody can tell, so it counts as it did.
        assert_eq!(verdict(after, 1, None), Verification::Failed);
        for line in [
            "npm test",
            "npm test 2>&1 | tail -20",
            "npx jest --coverage; exit $?",
            "cargo test && cargo clippy && git status",
        ] {
            assert_eq!(verdict(line, 1, Some(0)), Verification::Failed, "{line}");
        }
    }

    #[test]
    fn a_status_that_was_printed_or_caught_is_the_checks() {
        let verdict = |command: &str, printed: &str, code: i32| {
            let mut call = run(command, code, None);
            call.output.text.push_str(printed);
            Verification::of(&[edit("src/a.rs"), call])
        };
        let line = "npx tsc --noEmit > o.txt; echo \"exit=$?\"; grep -c warning o.txt";
        assert_eq!(verdict(line, "exit=0\n0\n", 1), Verification::Verified);
        assert_eq!(verdict(line, "exit=2\n3\n", 0), Verification::Failed);
        // Cut off, so the line's own has to do.
        assert_eq!(verdict(line, "", 1), Verification::Failed);

        let line = "cargo build || echo failed";
        assert_eq!(verdict(line, "error: x\nfailed\n", 0), Verification::Failed);
        assert_eq!(verdict(line, "Finished\n", 0), Verification::Verified);
        let line = "cargo build || true";
        // It ran, and how it went is not known.
        assert_eq!(verdict(line, "error: x\n", 0), Verification::Checked);
    }

    #[test]
    fn a_check_before_the_last_change_does_not_count() {
        let calls = [
            edit("src/a.rs"),
            run("cargo test", 101, Some(1)),
            edit("src/b.rs"),
        ];
        assert_eq!(Verification::of(&calls), Verification::Unverified);
        let summary = summarize(&calls, false);
        assert_eq!(summary.last_check, None);
        assert_eq!(summary.changed_files, vec!["src/a.rs", "src/b.rs"]);
        // Only the change the check never saw is unchecked.
        assert_eq!(summary.unchecked_files, vec!["src/b.rs"]);
        assert_eq!(
            summarize(&[edit("src/a.rs"), edit("src/b.rs")], false).unchecked_files,
            vec!["src/a.rs", "src/b.rs"]
        );
        assert!(
            summarize(&[edit("src/a.rs"), run("cargo test", 0, Some(0))], false)
                .unchecked_files
                .is_empty()
        );

        // A check still running has no outcome yet.
        let mut running = run("cargo test", 0, None);
        running.output.check = None;
        assert_eq!(
            Verification::of(&[edit("src/a.rs"), running]),
            Verification::Unverified
        );
    }

    #[test]
    fn an_ended_session_is_judged_by_the_command_it_started_with() {
        let mut ended = run("cargo test", 101, Some(1));
        ended.call.arguments =
            serde_json::json!({"action": "interact", "session_id": "s1"}).to_string();
        let mut started = run("cargo test", 0, None);
        started.output.check = None;
        started.output.text = "$ cargo test\n[still running as session s1 (group 4)]\n".to_owned();
        assert_eq!(
            Verification::of(&[edit("src/a.rs"), started, ended]),
            Verification::Failed
        );
    }

    #[test]
    fn test_paths_are_recognised() {
        for (path, test) in [
            ("tests/test_parse.py", true),
            ("src/parse.test.ts", true),
            ("src/latest.rs", false),
            ("pkg/parse_test.go", true),
            ("web/__tests__/app.js", true),
            ("spec/models/user_spec.rb", true),
            ("src/app.spec.js", true),
            ("test_util.py", true),
            ("src/contest.rs", false),
            ("crates/a/test/fixture.json", true),
        ] {
            assert_eq!(is_test_path(path), test, "{path}");
        }
        let calls = [edit("tests/test_parse.py")];
        assert!(summarize(&calls, false).tests_modified);
        assert!(!summarize(&[edit("src/latest.rs")], false).tests_modified);
    }

    #[cfg(windows)]
    #[test]
    fn a_path_with_backslashes_is_the_same_file() {
        let summary = summarize(&[edit(r"tests\parser.rs"), edit("tests/parser.rs")], false);
        assert_eq!(summary.changed_files, ["tests/parser.rs"]);
        assert!(summary.tests_modified);
        assert!(summarize(&[edit(r"C:\work\tests\parser.rs")], false).tests_modified);
        let rewrite = call(
            "edit_file",
            &serde_json::json!({"path": r"tests\parser.rs", "old_string": "a", "new_string": "b"}),
            ToolOutput::success("edited"),
        );
        assert_eq!(rewritten_tests(&[rewrite]), ["tests/parser.rs"]);
    }

    #[test]
    fn apply_patch_paths_are_read_from_the_envelope() {
        let patch = "*** Begin Patch\n*** Add File: src/new.rs\n+fn a() {}\n\
*** Update File: src/old.rs\n*** Move to: src/moved.rs\n@@\n-a\n+b\n\
*** Delete File: src/gone.rs\n*** End Patch\n";
        let applied = call(
            "apply_patch",
            &serde_json::json!({"input": patch}),
            ToolOutput::success("applied"),
        );
        assert_eq!(
            changed_paths(&applied),
            vec!["src/new.rs", "src/old.rs", "src/moved.rs", "src/gone.rs"]
        );
        let renamed = call(
            "rename_file",
            &serde_json::json!({"path": "a.rs", "new_path": "b.rs"}),
            ToolOutput::success("renamed"),
        );
        assert_eq!(changed_paths(&renamed), vec!["a.rs", "b.rs"]);
    }

    #[test]
    fn a_change_to_prose_or_a_lock_file_asks_for_no_check() {
        for path in [
            "README.md",
            "docs/guide.rst",
            "notes.txt",
            "Cargo.lock",
            "web/package-lock.json",
            "go.sum",
        ] {
            let calls = [edit(path)];
            assert_eq!(
                Verification::of(&calls),
                Verification::NotApplicable,
                "{path}"
            );
            let summary = summarize(&calls, false);
            assert_eq!(summary.changed_files, [path]);
            assert!(summary.unchecked_files.is_empty(), "{path}");
        }
        for path in [
            "app.py",
            "requirements-dev.txt",
            "CMakeLists.txt",
            "tests/expected/out.txt",
            "package.json",
        ] {
            assert_eq!(
                Verification::of(&[edit(path)]),
                Verification::Unverified,
                "{path}"
            );
        }
        // Code beside prose is still to be checked, and only it is named.
        let mixed = [edit("app.py"), edit("README.md")];
        assert_eq!(Verification::of(&mixed), Verification::Unverified);
        assert_eq!(summarize(&mixed, false).unchecked_files, ["app.py"]);
        // Prose written after a check takes nothing from it.
        let after = [
            edit("app.py"),
            run("cargo test", 0, Some(0)),
            edit("README.md"),
        ];
        assert_eq!(Verification::of(&after), Verification::Verified);
        // A check that ran all the same is not passed over.
        let failed = [edit("README.md"), run("cargo test", 101, Some(1))];
        assert_eq!(Verification::of(&failed), Verification::Failed);
    }
}

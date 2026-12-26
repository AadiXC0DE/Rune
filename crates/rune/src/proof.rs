//! What a finished turn can show for its result: which check passed after the
//! last change, or what nothing has checked. `rune ask`, the terminal and
//! editors say it in the same words.

use std::fmt::Write as _;

use camino::Utf8Path;
use rune_agent::turn::{GoalState, JudgeReport, TurnOutcome};
use rune_agent::verify::{CheckSummary, Verification};
use serde::Serialize;

/// Unchecked files named before the rest are counted.
const SHOWN_FILES: usize = 3;

/// Characters of a command shown.
const SHOWN_COMMAND: usize = 60;

/// What a run's verification verdict rests on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct VerificationFacts {
    /// The latest check after the last change, when one ran.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check: Option<CheckFact>,
    /// Files changed after the latest check ran, relative to the workspace, or
    /// every changed file when no check ran. Absent when empty.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unchecked_files: Vec<String>,
}

/// One check as the verification verdict saw it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CheckFact {
    /// The command that ran.
    pub command: String,
    /// Exit status, when the command exited.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Whether the check passed.
    pub passed: bool,
    /// `full` when it ran the whole suite, `filtered` when it named tests,
    /// files, a package or a filter.
    pub scope: &'static str,
}

impl VerificationFacts {
    /// The facts of a turn in `workspace`.
    pub fn of(checks: &CheckSummary, workspace: &Utf8Path) -> Self {
        Self {
            check: checks.last_check.as_ref().map(|record| CheckFact {
                command: record.command.clone(),
                exit_code: record.exit_code,
                passed: record.passed,
                scope: if record.filtered { "filtered" } else { "full" },
            }),
            unchecked_files: checks
                .unchecked_files
                .iter()
                .map(|path| workspace_relative(workspace, path))
                .collect(),
        }
    }
}

/// A path as it is named within `workspace`.
pub fn workspace_relative(workspace: &Utf8Path, path: &str) -> String {
    let path = Utf8Path::new(path);
    let relative = path.strip_prefix(workspace).unwrap_or(path).as_str();
    relative.trim_start_matches("./").to_owned()
}

/// The line for a finished turn, or `None` when it changed nothing.
pub fn of_turn(outcome: &TurnOutcome, workspace: &Utf8Path) -> Option<String> {
    line(
        outcome.verification,
        &VerificationFacts::of(&outcome.checks, workspace),
    )
}

/// One line saying what a verdict rests on, or `None` when nothing changed.
pub fn line(verdict: Verification, facts: &VerificationFacts) -> Option<String> {
    let command = |check: &CheckFact| {
        // A command of several lines still makes one line here.
        let text = check
            .command
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let mut shown: String = text.chars().take(SHOWN_COMMAND).collect();
        if text.chars().count() > SHOWN_COMMAND {
            shown.push_str("...");
        }
        shown
    };
    let line = match (verdict, &facts.check) {
        (Verification::NotApplicable, _) => return None,
        (Verification::Verified, Some(check)) => {
            format!(
                "verified: `{}` passed after the last change",
                command(check)
            )
        }
        (Verification::Partial, Some(check)) => format!(
            "partly verified: `{}` passed but ran only part of the suite",
            command(check)
        ),
        (Verification::Failed, Some(check)) => {
            let exit = check
                .exit_code
                .map_or_else(String::new, |code| format!(" with exit {code}"));
            // Files no check looks at, such as notes, may have changed since.
            format!(
                "not verified: the last check, `{}`, failed{exit}",
                command(check)
            )
        }
        (Verification::Unknown, Some(check)) => format!(
            "not verified: `{}` passed, but a later command may have changed files that were \
             not seen",
            command(check)
        ),
        (Verification::Unknown, None) => {
            "changes unknown: a command may have changed files that were not seen".to_owned()
        }
        (Verification::Checked, _) => {
            "not verified: no separate test run after the last change, though what ran exited 0"
                .to_owned()
        }
        _ if facts.unchecked_files.is_empty() => {
            "not verified: nothing checked the last change".to_owned()
        }
        _ => {
            let shown = facts.unchecked_files.iter().take(SHOWN_FILES);
            let mut files = shown.map(String::as_str).collect::<Vec<_>>().join(", ");
            let rest = facts.unchecked_files.len().saturating_sub(SHOWN_FILES);
            if rest > 0 {
                let _ = write!(files, " and {rest} more");
            }
            format!("not verified: nothing checked {files} after it changed")
        }
    };
    Some(line)
}

/// What is said of a judged turn that ended by itself short of its goal, or
/// `None` when the goal is met.
pub fn goal_missed(judge: Option<&JudgeReport>) -> Option<String> {
    let what = match judge.map_or(GoalState::Unknown, JudgeReport::goal) {
        GoalState::Met => return None,
        GoalState::NotMet => "the goal is not met",
        GoalState::Blocked => "the goal cannot be reached",
        GoalState::Unknown => "it is not known whether the goal is met",
    };
    let why = match judge.map(|judge| judge.last_reason.trim()) {
        Some("") => String::new(),
        Some(reason) => format!(": {reason}"),
        None => ": the run ended before it was checked".to_owned(),
    };
    Some(format!("{what}{why}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(command: &str, passed: bool, exit_code: i32) -> Option<CheckFact> {
        Some(CheckFact {
            command: command.to_owned(),
            exit_code: Some(exit_code),
            passed,
            scope: "full",
        })
    }

    #[test]
    fn the_line_says_what_the_verdict_rests_on() {
        let shown = |verdict, check, unchecked: &[&str]| {
            let facts = VerificationFacts {
                check,
                unchecked_files: unchecked.iter().map(|path| (*path).to_owned()).collect(),
            };
            line(verdict, &facts).unwrap_or_default()
        };
        assert_eq!(
            shown(Verification::Verified, check("cargo test", true, 0), &[]),
            "verified: `cargo test` passed after the last change"
        );
        assert_eq!(
            shown(
                Verification::Partial,
                check("pytest -k parse", true, 0),
                &[]
            ),
            "partly verified: `pytest -k parse` passed but ran only part of the suite"
        );
        assert_eq!(
            shown(Verification::Failed, check("npm test", false, 1), &[]),
            "not verified: the last check, `npm test`, failed with exit 1"
        );
        assert_eq!(
            shown(Verification::Checked, None, &["a.py"]),
            "not verified: no separate test run after the last change, though what ran exited 0"
        );
        assert_eq!(
            shown(
                Verification::Unverified,
                None,
                &["a.py", "b.py", "c.py", "d.py", "e.py"]
            ),
            "not verified: nothing checked a.py, b.py, c.py and 2 more after it changed"
        );
        assert_eq!(
            shown(Verification::Verified, check(&"x".repeat(80), true, 0), &[]),
            format!(
                "verified: `{}...` passed after the last change",
                "x".repeat(60)
            )
        );
        assert_eq!(
            shown(
                Verification::Verified,
                check("cd app\n  npm test", true, 0),
                &[]
            ),
            "verified: `cd app npm test` passed after the last change"
        );
        assert_eq!(
            shown(Verification::Unknown, None, &[]),
            "changes unknown: a command may have changed files that were not seen"
        );
        assert_eq!(
            shown(Verification::Unknown, check("cargo test", true, 0), &[]),
            "not verified: `cargo test` passed, but a later command may have changed files that \
             were not seen"
        );
        assert_eq!(shown(Verification::NotApplicable, None, &[]), "");
    }
}

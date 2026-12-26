//! What went wrong in a call, for the rows under it: the reason first, without the
//! names the tools have for things, and never the path that the row above has. What
//! a subagent said stands in the same place.

use rune_term::transcript;
use rune_tools::contract::ToolOutput;

use super::calls::printed_lines;
use super::text::{error_line, plural, shorten};

/// Lines of a failed command that are shown.
const PRINTED_SHOWN: usize = 3;

/// The most columns of a reason, which some servers write a page of.
const REASON_SHOWN: usize = 300;

/// Why a call failed.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub(super) struct Told {
    /// A reason, or what a command printed, a line each.
    lines: Vec<String>,
    /// Which of the lines says most, for a place that has room for one.
    first: usize,
    /// How many more lines the command printed; `None` for a reason.
    more: Option<usize>,
}

impl Told {
    /// One line somebody said, cut where the row ends.
    pub(super) fn said(line: &str) -> Self {
        Self {
            lines: vec![transcript::sanitize(line)],
            first: 0,
            more: Some(0),
        }
    }

    /// The one line that says most.
    pub(super) fn reason(&self) -> &str {
        self.lines.get(self.first).map_or("", |line| line.trim())
    }

    /// The rows it takes. A reason wraps; what a command printed is cut, and says
    /// how much more there is.
    pub(super) fn rows(&self, width: usize, ascii: bool) -> Vec<String> {
        let Some(more) = self.more else {
            return self
                .lines
                .iter()
                .flat_map(|line| rune_term::width::wrap(line, width))
                .collect();
        };
        let mut rows: Vec<String> = self
            .lines
            .iter()
            .map(|line| shorten(line, width, ascii))
            .collect();
        if more > 0 {
            let dots = if ascii { "..." } else { "\u{2026}" };
            rows.push(format!("{dots} {}, ctrl-o", plural(more, "more line")));
        }
        rows
    }
}

/// Why this call on `target` failed.
pub(super) fn told(name: &str, target: &str, output: &ToolOutput) -> Told {
    if name == "shell" {
        let whole = output.full_text.as_deref().unwrap_or(&output.text);
        let printed: Vec<&str> = printed_lines(whole)
            .into_iter()
            .filter(|line| !line.trim().is_empty())
            .collect();
        if !printed.is_empty() {
            return of_a_command(&printed);
        }
        if !printed_nothing(whole) {
            return reason(error_line(&output.text));
        }
        return Told::default();
    }
    let said = words(target, &output.text);
    // The number is what the person knows it by.
    reason(if name == "subagent" {
        said.replace("child-", "subagent ")
    } else {
        said
    })
}

/// Whether this is the result of a command, which then printed nothing.
fn printed_nothing(text: &str) -> bool {
    text.starts_with("$ ")
}

fn reason(words: String) -> Told {
    Told {
        lines: vec![shorten(&words, REASON_SHOWN, true)],
        ..Told::default()
    }
}

/// The lines of a failed command that say most: the last ones, where the outcome
/// is, and before them the first that names an error, which often stands far above.
fn of_a_command(printed: &[&str]) -> Told {
    let tail = printed.len().saturating_sub(PRINTED_SHOWN);
    let error = printed.iter().position(|line| names_an_error(line));
    let above = error.filter(|at| *at < tail);
    let from = if above.is_some() {
        tail.saturating_add(1)
    } else {
        tail
    };
    let shown: Vec<&str> = above
        .and_then(|at| printed.get(at).copied())
        .into_iter()
        .chain(printed.get(from..).unwrap_or_default().iter().copied())
        .collect();
    let first = match (above, error) {
        (Some(_), _) => 0,
        (None, Some(at)) => at.saturating_sub(from),
        (None, None) => shown.len().saturating_sub(1),
    };
    let more = printed.len().saturating_sub(shown.len());
    Told {
        lines: shown
            .into_iter()
            .map(|line| {
                let line = rune_term::width::expand_tabs(&transcript::sanitize(line));
                line.trim_end().to_owned()
            })
            .collect(),
        first,
        more: Some(more),
    }
}

/// Whether a line of output says that something failed.
fn names_an_error(line: &str) -> bool {
    const SIGNS: [&str; 8] = [
        "error",
        "exception",
        "panicked",
        "fatal",
        "failed",
        "denied",
        "not found",
        "traceback",
    ];
    let line = line.trim().to_ascii_lowercase();
    // The heading of a Python trace; what failed is at its end.
    !line.ends_with("(most recent call last):")
        && !["0 error", "0 failed", "no error"]
            .iter()
            .any(|none| line.contains(none))
        && SIGNS.iter().any(|sign| line.contains(sign))
}

/// The error of a tool in words for somebody who does not know how it is called.
fn words(target: &str, text: &str) -> String {
    let error: serde_json::Value = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .and_then(|line| serde_json::from_str(line).ok())
        .unwrap_or_default();
    let message = error_line(text);
    match error["code"].as_str().unwrap_or_default() {
        "path_outside_workspace" => {
            let what = if message.contains(" leads through a link to ") {
                "a link leads outside this project"
            } else {
                "outside this project"
            };
            format!("{what}; start Rune with --add-dir <folder> to allow it")
        }
        "not_found" if message.starts_with("`old_string` was not found") => {
            if message.contains(" is already there ") {
                "the change is in the file already".to_owned()
            } else {
                "the text to replace is not in the file".to_owned()
            }
        }
        "ambiguous_match" => error["detail"]["observed"]
            .as_str()
            .map_or(message, |count| {
                format!("the text to replace is in the file {count} times")
            }),
        "invalid_field" => format!("the model asked for it in a wrong way: {message}"),
        _ => match message.split_once("the expected lines were not found in ") {
            Some((_, file)) => {
                let file = file.split('`').nth(1).unwrap_or(file);
                format!("the lines to change are not in {file}")
            }
            None => without_target(target, &message),
        },
    }
}

/// The message without the path it begins with, where the row above has that.
fn without_target(target: &str, message: &str) -> String {
    let slashes = |path: &str| path.replace('\\', "/");
    let named = message
        .strip_prefix('`')
        .and_then(|rest| rest.split_once('`'))
        .filter(|(path, _)| {
            let (path, target) = (slashes(path), slashes(target));
            !target.is_empty() && (path.ends_with(&target) || target.ends_with(&path))
        });
    match named {
        Some((_, rest)) => rest
            .strip_prefix(": ")
            .map_or_else(|| format!("it{rest}"), |rest| rest.trim_start().to_owned()),
        None => message.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use rune_core::error::{ErrorCode, RuneError};

    use super::*;

    fn rows(printed: &[&str]) -> Vec<String> {
        let text = format!("$ make\n{}\n[exited with status 2]\n", printed.join("\n"));
        told("shell", "make", &ToolOutput::failure(text)).rows(60, false)
    }

    #[test]
    fn a_failed_command_shows_the_error_and_its_end() {
        // The error came first, and then much that says nothing.
        let mut printed = vec!["Traceback (most recent call last): boom"];
        let filler: Vec<String> = (0..60).map(|row| format!("row {row}")).collect();
        printed.extend(filler.iter().map(String::as_str));
        assert_eq!(
            rows(&printed),
            [
                "Traceback (most recent call last): boom",
                "row 58",
                "row 59",
                "\u{2026} 58 more lines, ctrl-o"
            ]
        );
        // One that is at the end already is not told twice.
        assert_eq!(
            rows(&["a", "b", "c", "ValueError: boom"]),
            ["b", "c", "ValueError: boom", "\u{2026} 1 more line, ctrl-o"]
        );
        // Without one the end stands alone, and nothing is said of nothing more.
        assert_eq!(rows(&["a", "", "b", "c"]), ["a", "b", "c"]);
        assert_eq!(rows(&["1", "0 errors", "3", "4", "5"])[0], "3");
        assert!(rows(&[]).is_empty());
    }

    #[test]
    fn a_reason_names_no_tool_and_no_path_that_stands_above() {
        let error = |code, message: &str| {
            let output = ToolOutput::from_error(&RuneError::new(code, message).with_observed("3"));
            told("edit_file", "src/app.py", &output)
                .rows(200, false)
                .concat()
        };
        for (code, message, said) in [
            (
                ErrorCode::PathOutsideWorkspace,
                "`C:\\far\\away\\app.py` resolves to `C:\\far\\away\\app.py`, outside every permitted root",
                "outside this project; start Rune with --add-dir <folder> to allow it",
            ),
            (
                ErrorCode::NotFound,
                "`old_string` was not found in `C:\\w\\src\\app.py`. The closest text is line 3:",
                "the text to replace is not in the file",
            ),
            (
                ErrorCode::AmbiguousMatch,
                "the requested text occurs 3 times in `src/app.py`: line 1, line 2, line 3",
                "the text to replace is in the file 3 times",
            ),
            (
                ErrorCode::NotFound,
                "section 1, chunk 1: the expected lines were not found in `src/b.py`",
                "the lines to change are not in src/b.py",
            ),
            (
                ErrorCode::NotFound,
                "`C:\\w\\src\\app.py` does not exist",
                "it does not exist",
            ),
            (
                ErrorCode::InvalidField,
                "`mode` must be a string",
                "the model asked for it in a wrong way: `mode` must be a string",
            ),
            (
                ErrorCode::NotFound,
                "`other.py` does not exist",
                "`other.py` does not exist",
            ),
        ] {
            assert_eq!(error(code, message), said);
        }
    }

    #[test]
    fn a_long_reason_wraps_and_is_never_cut() {
        let reason = "the server is not there any more and nothing can be asked of it now";
        let shown = told("mcp_notes_find", "", &ToolOutput::failure(reason)).rows(20, false);
        assert!(shown.len() > 2, "{shown:?}");
        assert_eq!(shown.join(" "), reason);
    }
}

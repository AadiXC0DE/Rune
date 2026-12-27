//! What a call does or did, in words for somebody who does not know the names of
//! the tools: a verb, and what it was done to.

use rune_tools::Activity;
use serde_json::Value;

/// A call in words.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) struct Did {
    /// What was done, or is being done while the call runs.
    pub(super) verb: String,
    /// What it was done to, one line.
    pub(super) object: String,
}

/// Whether the words are for a call that has ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Tense {
    Past,
    Present,
}

/// The first line of a child's result, `child child-1: its answer`, as the number
/// or the name it goes by and what follows.
pub(super) fn child(text: &str) -> Option<(&str, &str)> {
    let line = text.lines().find(|line| !line.trim().is_empty())?;
    let (name, said) = line.trim().strip_prefix("child ")?.split_once(": ")?;
    (!name.is_empty()).then(|| (name.strip_prefix("child-").unwrap_or(name), said))
}

/// The files a patch changed, as its result lists them: `M`, `A` or `D` and the
/// rest of the line.
pub(super) fn patched(text: &str) -> Vec<(char, &str)> {
    text.lines()
        .filter_map(|line| {
            let (kind, file) = line.split_once(' ')?;
            let kind = kind.chars().next().filter(|_| kind.len() == 1)?;
            matches!(kind, 'M' | 'A' | 'D').then_some((kind, file))
        })
        .collect()
}

/// The words for a call of `name` on `target`. `result` is what came of it, empty
/// while it runs.
pub(super) fn words(
    name: &str,
    activity: Option<Activity>,
    arguments: &Value,
    target: &str,
    result: &str,
    tense: Tense,
) -> Did {
    let text = |field: &str| {
        arguments
            .get(field)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
    };
    let first = target.lines().next().unwrap_or_default();
    let mut object = first.to_owned();
    let (past, present) = match name {
        "shell" => match text("action") {
            Some("interact") if text("chars").is_some() => ("typed into", "typing into"),
            Some("interact") => ("waited for", "waiting for"),
            Some("stop") => {
                // What came of it begins with the command.
                let command = result.lines().next();
                command
                    .and_then(|line| line.strip_prefix("$ "))
                    .unwrap_or("a running command")
                    .clone_into(&mut object);
                ("stopped", "stopping")
            }
            _ => ("ran", "running"),
        },
        "read_file" => ("read", "reading"),
        "read_tool_result" => {
            "an earlier result".clone_into(&mut object);
            ("read", "reading")
        }
        "skill" => {
            object = format!("the skill {}", text("name").unwrap_or(first));
            ("read", "reading")
        }
        "vision" => ("looked at", "looking at"),
        "glob_files" | "grep_files" => {
            if let Some(pattern) = text("pattern") {
                let pattern = pattern.lines().next().unwrap_or_default();
                object = match first {
                    "" | "." | "./" => pattern.to_owned(),
                    folder => format!("{pattern} in {folder}"),
                };
            }
            if name == "glob_files" {
                ("listed", "listing")
            } else {
                ("searched", "searching")
            }
        }
        "write_file" if result.contains("(new file, ") => ("created", "writing"),
        "write_file" => ("wrote", "writing"),
        "apply_patch" => match patched(result).as_slice() {
            [('A', _)] => ("created", "editing"),
            [('D', _)] => ("deleted", "editing"),
            _ => ("edited", "editing"),
        },
        "edit_file" => ("edited", "editing"),
        "rename_file" => {
            if let Some(to) = text("new_path") {
                object = format!("{first} to {to}");
            }
            ("renamed", "renaming")
        }
        "create_directory" => ("created", "creating"),
        "git_diff" => {
            "the changes".clone_into(&mut object);
            ("compared", "comparing")
        }
        "syntax_diagnostics" => ("checked", "checking"),
        "web_fetch" => {
            if let Some(url) = text("url") {
                url.clone_into(&mut object);
            }
            ("fetched", "fetching")
        }
        "web_search" => {
            object = format!("the web for {}", text("query").unwrap_or(first));
            ("searched", "searching")
        }
        "update_plan" => {
            "the steps".clone_into(&mut object);
            ("planned", "planning")
        }
        "ask_user_question" => {
            "a question".clone_into(&mut object);
            ("asked", "asking")
        }
        "capability_search" => {
            text("query")
                .unwrap_or("more tools")
                .clone_into(&mut object);
            ("looked for", "looking for")
        }
        "install_skill" => ("installed", "installing"),
        "mcp_call" => {
            let named = first.strip_prefix("mcp:").unwrap_or(first);
            object = named.replacen('/', ": ", 1);
            ("used", "using")
        }
        // The number is given by its result; a call that runs has none yet.
        "subagent" => {
            let known = child(result);
            if object.is_empty()
                && let Some((_, said)) = known
            {
                said.clone_into(&mut object);
            }
            let verb = known.map_or_else(
                || "subagent".to_owned(),
                |(name, _)| {
                    let number = name.split(" (").next().unwrap_or(name);
                    format!("subagent {number}")
                },
            );
            return Did { verb, object };
        }
        // Nobody chose a verb for a tool of a server or of the user's own.
        _ => {
            let tool = name.strip_prefix("mcp_").unwrap_or(name);
            format!("{tool} {first}").trim_end().clone_into(&mut object);
            match activity {
                Some(Activity::Read) => ("read", "reading"),
                Some(Activity::List) => ("listed", "listing"),
                Some(Activity::Search) => ("searched", "searching"),
                Some(Activity::Write) => ("wrote", "writing"),
                Some(Activity::Edit) => ("edited", "editing"),
                Some(Activity::Execute) => ("ran", "running"),
                _ => ("used", "using"),
            }
        }
    };
    Did {
        verb: match tense {
            Tense::Past => past,
            Tense::Present => present,
        }
        .to_owned(),
        object,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_call_is_told_by_what_it_did() {
        let said = |name: &str, arguments: Value, target: &str, result: &str| {
            let did = words(name, None, &arguments, target, result, Tense::Past);
            format!("{} {}", did.verb, did.object)
        };
        for (name, arguments, target, result, expected) in [
            (
                "shell",
                json!({"command": "make"}),
                "make\nx",
                "",
                "ran make",
            ),
            (
                "shell",
                json!({"action": "interact", "chars": "y\n"}),
                "serve\ny",
                "",
                "typed into serve",
            ),
            (
                "shell",
                json!({"action": "stop"}),
                "stop",
                "",
                "stopped a running command",
            ),
            (
                "shell",
                json!({"action": "stop"}),
                "stop",
                "$ npm run dev
up
[session 1 ended: exit 1]
",
                "stopped npm run dev",
            ),
            ("read_file", json!({}), "a.rs", "", "read a.rs"),
            (
                "grep_files",
                json!({"pattern": "todo"}),
                "src",
                "",
                "searched todo in src",
            ),
            (
                "glob_files",
                json!({"pattern": "*.rs"}),
                ".",
                "",
                "listed *.rs",
            ),
            (
                "write_file",
                json!({}),
                "b.rs",
                "Wrote `b.rs` (new file, 2 lines)",
                "created b.rs",
            ),
            (
                "write_file",
                json!({}),
                "b.rs",
                "Wrote `b.rs`",
                "wrote b.rs",
            ),
            (
                "apply_patch",
                json!({}),
                "b.rs",
                "Updated 1 file:\nD b.rs",
                "deleted b.rs",
            ),
            (
                "rename_file",
                json!({"new_path": "c.rs"}),
                "b.rs",
                "",
                "renamed b.rs to c.rs",
            ),
            (
                "web_fetch",
                json!({"url": "https://a.example/b"}),
                "domain:a.example",
                "",
                "fetched https://a.example/b",
            ),
            (
                "web_search",
                json!({"query": "tables"}),
                "tables",
                "",
                "searched the web for tables",
            ),
            (
                "mcp_call",
                json!({}),
                "mcp:notes/find",
                "",
                "used notes: find",
            ),
            (
                "subagent",
                json!({"task": "Look"}),
                "Look",
                "child child-2: Found.",
                "subagent 2 Look",
            ),
            (
                "subagent",
                json!({"task": "Look"}),
                "Look",
                "child child-3 (small on second): Found.",
                "subagent 3 Look",
            ),
            (
                "subagent",
                json!({}),
                "",
                "child reviewer-1: Found.",
                "subagent reviewer-1 Found.",
            ),
            ("notes_find", json!({}), "", "", "used notes_find"),
        ] {
            assert_eq!(said(name, arguments, target, result), expected);
        }
        let running = words(
            "shell",
            None,
            &json!({"command": "make"}),
            "make",
            "",
            Tense::Present,
        );
        assert_eq!(running.verb, "running");
    }
}

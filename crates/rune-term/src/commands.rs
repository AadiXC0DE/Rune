//! The commands a session understands, with the line that describes each.
//!
//! One table, so the help text, the dropdown shown while a command is typed,
//! and the dispatcher cannot disagree about what exists. A command that is
//! handled but unlisted is one nobody finds, and a listed command that is not
//! handled is worse.

/// One command the session handles itself.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Builtin {
    /// Name without the leading slash.
    pub name: &'static str,
    /// Argument hint, shown after the name. Empty when it takes none.
    pub arguments: &'static str,
    /// One line describing what it does.
    pub summary: &'static str,
}

/// Every command the session handles, in the order they are listed.
///
/// The dispatcher matches on these names, so an entry here is a command that
/// works. `/models` is listed because it is accepted as a spelling of `/model`,
/// and a spelling nobody can see is one nobody uses.
pub const BUILTINS: &[Builtin] = &[
    Builtin {
        name: "model",
        arguments: "[id]",
        summary: "choose a model, or switch to one named here",
    },
    Builtin {
        name: "models",
        arguments: "",
        summary: "same as /model",
    },
    Builtin {
        name: "budget",
        arguments: "[dollars|off]",
        summary: "show or set the session's spend limit",
    },
    Builtin {
        name: "network",
        arguments: "[on|off]",
        summary: "show or set network access for shell commands",
    },
    Builtin {
        name: "mcp",
        arguments: "[reconnect|login|disable <server>]",
        summary: "show MCP servers, or reconnect, log in to, or disable one",
    },
    Builtin {
        name: "plan",
        arguments: "[task|off]",
        summary: "plan read-only before acting, or leave plan mode",
    },
    Builtin {
        name: "fork",
        arguments: "",
        summary: "branch this conversation and continue in the branch",
    },
    Builtin {
        name: "rewind",
        arguments: "[<n> [conversation|files|both]]",
        summary: "take the conversation, the files or both back to before a message",
    },
    Builtin {
        name: "permissions",
        arguments: "[mode|delete <n>]",
        summary: "show the mode and saved rules, switch mode, or delete a saved rule",
    },
    Builtin {
        name: "agent",
        arguments: "[name]",
        summary: "list agent profiles, or switch the session to one",
    },
    Builtin {
        name: "effort",
        arguments: "[level]",
        summary: "show the reasoning effort, or set it for the next requests",
    },
    Builtin {
        name: "status",
        arguments: "",
        summary: "show the model, provider, context, and session",
    },
    Builtin {
        name: "statusline",
        arguments: "[field]",
        summary: "show the status fields, or turn one on or off for this session",
    },
    Builtin {
        name: "cost",
        arguments: "",
        summary: "show what this session has spent",
    },
    Builtin {
        name: "tasks",
        arguments: "",
        summary: "list running commands, show their output or stop them",
    },
    Builtin {
        name: "compact",
        arguments: "[preview]",
        summary: "summarize older turns, or preview record counts without changes",
    },
    Builtin {
        name: "context",
        arguments: "",
        summary: "show what fills the context window",
    },
    Builtin {
        name: "theme",
        arguments: "[name]",
        summary: "choose a colour theme, or switch to one named here",
    },
    Builtin {
        name: "reload",
        arguments: "",
        summary: "re-read instructions, skills and the repository map now",
    },
    Builtin {
        name: "pin",
        arguments: "[constraint]",
        summary: "pin a user constraint across compaction, or list current pins",
    },
    Builtin {
        name: "btw",
        arguments: "<question>",
        summary: "ask about the conversation on the side, leaving nothing in it",
    },
    Builtin {
        name: "undo",
        arguments: "[preview|confirm]",
        summary: "restore the files of the last turn that changed them, or preview it",
    },
    Builtin {
        name: "redo",
        arguments: "[confirm]",
        summary: "put back what the last /undo restored",
    },
    Builtin {
        name: "tree",
        arguments: "",
        summary: "show the turns recorded in this session",
    },
    Builtin {
        name: "copy",
        arguments: "[code [n]|all]",
        summary: "put the last reply, a code block or the conversation on the clipboard",
    },
    Builtin {
        name: "image",
        arguments: "<path>",
        summary: "attach an image file to the next message",
    },
    Builtin {
        name: "diff",
        arguments: "[path]",
        summary: "read what this session changed and comment on it",
    },
    Builtin {
        name: "export",
        arguments: "[html] [path] [--json | --html]",
        summary: "write this conversation to a file",
    },
    Builtin {
        name: "new",
        arguments: "",
        summary: "start a fresh conversation",
    },
    Builtin {
        name: "rename",
        arguments: "<title>",
        summary: "name this session",
    },
    Builtin {
        name: "resume",
        arguments: "[id]",
        summary: "switch to a saved session",
    },
    Builtin {
        name: "goal",
        arguments: "[--judge] [--budget <tokens>] [objective]",
        summary: "set or show the objective; --judge keeps working until it is met",
    },
    Builtin {
        name: "history",
        arguments: "[here|session-id|clear]",
        summary: "show recorded prompts",
    },
    Builtin {
        name: "help",
        arguments: "",
        summary: "list commands and active keyboard bindings",
    },
    Builtin {
        name: "init",
        arguments: "",
        summary: "ask the model to write AGENTS.md for this repository",
    },
    Builtin {
        name: "retry",
        arguments: "",
        summary: "send the last failed or interrupted message again",
    },
    Builtin {
        name: "connect",
        arguments: "[provider]",
        summary: "connect, change or remove a provider",
    },
    Builtin {
        name: "terminal-setup",
        arguments: "",
        summary: "configure this terminal so Shift-Enter inserts a newline",
    },
    Builtin {
        name: "quit",
        arguments: "",
        summary: "leave the session",
    },
];

/// Names people look for that no command has here, and what does it instead.
const KNOWN_ELSEWHERE: &[(&[&str], &str)] = &[
    (&["clear", "reset"], "/new starts a fresh conversation"),
    (
        &["config", "preferences"],
        "/settings shows the settings in use, and `rune config set` in a shell changes them",
    ),
    (
        &["usage", "stats"],
        "/cost shows what this session has spent",
    ),
    (&["review"], "`rune review` in a shell reviews your changes"),
    (&["doctor"], "`rune doctor` in a shell checks this setup"),
    (
        &["upgrade", "update"],
        "`rune upgrade` in a shell installs a newer version",
    ),
    (
        &["logout", "signout", "disconnect"],
        "/connect shows what is connected, and removes it",
    ),
    (
        &["auth", "key", "keys", "provider", "providers"],
        "/connect connects a provider or replaces its key",
    ),
    (&["memory", "remember"], "# <note> adds a note to AGENTS.md"),
    (&["agents", "subagents"], "/agent lists the agent profiles"),
    (
        &["skills"],
        "`rune skills list` in a shell lists the skills found here",
    ),
    (
        &["mode", "approvals", "allowed-tools", "sandbox"],
        "/permissions shows the mode and the saved rules",
    ),
    (
        &["sessions", "continue"],
        "/resume switches to a saved session",
    ),
    (
        &["compress", "summarize"],
        "/compact summarizes older turns",
    ),
    (&["checkpoint", "restore"], "/rewind goes back to a message"),
    (&["branch"], "/fork branches this conversation"),
    (&["title"], "/rename names this session"),
    (
        &["bashes", "jobs", "ps"],
        "/tasks lists the running commands",
    ),
    (&["think", "thinking"], "/effort sets the reasoning effort"),
    (
        &["add", "attach", "file"],
        "@ mentions a file, and /image attaches a picture",
    ),
    (&["commands"], "/help lists the commands"),
    (&["q", "bye"], "/quit leaves the session"),
];

/// Names that work and are not listed: each is another name of a command that is.
const UNLISTED: [&str; 4] = ["exit", "settings", "login", "models"];

/// Whether a command of this program has the name, listed or not.
#[must_use]
pub fn is_command(name: &str) -> bool {
    find(name).is_some() || UNLISTED.contains(&name)
}

/// Says what to type instead of a command there is not: what does the same
/// here, or the commands whose names are nearest. `custom` are the names of the
/// commands the user added.
#[must_use]
pub fn unknown<'a>(name: &str, custom: impl Iterator<Item = &'a str>) -> String {
    nearly(name, custom)
        .or_else(|| setting(&format!("/{name}")))
        .unwrap_or_else(|| format!("unknown command `/{name}`; try /help"))
}

/// The same, or `None` for a name that is like none: it may be no command at all.
#[must_use]
pub fn nearly<'a>(name: &str, custom: impl Iterator<Item = &'a str>) -> Option<String> {
    let wanted = name.to_ascii_lowercase();
    if let Some((_, instead)) = KNOWN_ELSEWHERE
        .iter()
        .find(|(names, _)| names.contains(&wanted.as_str()))
    {
        return Some(format!("there is no `/{name}` here; {instead}"));
    }
    let mut near: Vec<(usize, &str)> = BUILTINS
        .iter()
        .map(|entry| entry.name)
        // `/models` is as near as `/model`, which does the same.
        .chain(UNLISTED.into_iter().filter(|name| *name != "models"))
        .chain(custom)
        .filter_map(|known| {
            // Two edits turn a short name into any other, so two thirds of it
            // have to be left.
            let distance = rune_core::config::typo_distance(&wanted, known)?;
            (distance.saturating_mul(3) <= known.len()).then_some((distance, known))
        })
        .collect();
    rune_core::sort::by_key(&mut near, |(distance, _)| *distance);
    let nearest = near.first().map_or(0, |(distance, _)| *distance);
    let names: Vec<String> = near
        .iter()
        .take_while(|(distance, _)| *distance == nearest)
        .take(3)
        .map(|(_, known)| format!("/{known}"))
        .collect();
    (!names.is_empty()).then(|| {
        format!(
            "unknown command `/{name}`; did you mean {}?",
            names.join(" or ")
        )
    })
}

/// How to change the setting a line names with a slash and nothing else, such as
/// `/plan_model`, or `None` for any other line and for a name that is a command.
#[must_use]
pub fn setting(line: &str) -> Option<String> {
    use rune_core::config::{SCALAR_KEYS, USER_KEYS};
    let name = line.trim().strip_prefix('/')?.replace('-', "_");
    // `/models` is taken for `/model`.
    if !USER_KEYS.contains(&name.as_str()) || find(&name).is_some() || name == "models" {
        return None;
    }
    let how = if SCALAR_KEYS.contains(&name.as_str()) {
        format!("rune config set {name} <value>")
    } else {
        "rune config edit".to_owned()
    };
    Some(format!(
        "{name} is a setting, not a command; `{how}` in a shell sets it for new sessions"
    ))
}

/// Returns the command with this name, when there is one.
#[must_use]
pub fn find(name: &str) -> Option<&'static Builtin> {
    BUILTINS.iter().find(|entry| entry.name == name)
}

/// The column the descriptions start at in the help text.
const HELP_COLUMN: usize = 24;

/// One row of the help text: what to type, then what it does. A long left part
/// has its description on the next row, at the same column.
pub(crate) fn help_row(left: &str, summary: &str) -> String {
    if left.len().saturating_add(2) > HELP_COLUMN {
        format!("{left}\n{:HELP_COLUMN$}{summary}", "")
    } else {
        format!("{left:<HELP_COLUMN$}{summary}")
    }
}

/// Renders what somebody new needs, in six rows. `keys` says that keys are read
/// one at a time, and `mode_key` how the key that changes the mode is written.
#[must_use]
pub fn render_first_steps(keys: bool, mode_key: &str) -> String {
    let (stop, mode) = if keys {
        ("esc", mode_key)
    } else {
        ("/cancel", "/permissions")
    };
    [
        ("any text", "ask a question, or say what to change"),
        (stop, "stop what is running now"),
        ("/undo", "take back what the last turn did to your files"),
        ("/model", "use another model, or another provider"),
        (
            mode,
            "ask you before each command, work alone, or only plan",
        ),
        (
            "/quit",
            "leave; the conversation is kept, and `rune -c` goes on",
        ),
    ]
    .map(|(left, summary)| help_row(left, summary))
    .join("\n")
}

/// Renders the table as the help text, every description at the same column.
#[must_use]
pub fn render_help() -> String {
    BUILTINS
        .iter()
        .map(|entry| {
            let left = format!("/{} {}", entry.name, entry.arguments);
            help_row(left.trim_end(), entry.summary)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Returns the indexes of `names` that match `word`, best first.
///
/// Names that start with the word come first, in table order, so the name
/// being typed stays above a longer one that merely contains it; names that
/// hold its characters in order follow, best scored first. See
/// [`crate::fuzzy::rank`].
#[must_use]
pub fn fuzzy_rank(word: &str, names: &[&str]) -> Vec<usize> {
    crate::fuzzy::rank(word, names)
}

/// Returns the candidates matching a word being typed after a slash, in the
/// order of [`fuzzy_rank`]. An empty word matches everything, which is what
/// makes a bare `/` show the whole list.
#[must_use]
pub fn matching(word: &str) -> Vec<&'static Builtin> {
    let names: Vec<&str> = BUILTINS.iter().map(|entry| entry.name).collect();
    fuzzy_rank(word, &names)
        .into_iter()
        .filter_map(|index| BUILTINS.get(index))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_listed_command_has_a_description() {
        for entry in BUILTINS {
            assert!(
                !entry.summary.trim().is_empty(),
                "`/{}` has no description",
                entry.name
            );
        }
    }

    #[test]
    fn the_names_are_unique_and_carry_no_slash() {
        // A duplicated name would be listed twice and one copy would never
        // match; a leading slash would never match what is typed after it.
        let mut seen = rune_core::SortedSet::new();
        for entry in BUILTINS {
            assert!(
                seen.insert(entry.name),
                "`/{}` is listed more than once",
                entry.name
            );
            assert!(
                !entry.name.starts_with('/'),
                "`{}` should not carry the slash",
                entry.name
            );
            assert!(
                entry
                    .name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-'),
                "`{}` is not a command name",
                entry.name
            );
        }
    }

    #[test]
    fn an_unknown_command_names_what_does_it_here() {
        for (typed, said) in [
            ("undoo", "unknown command `/undoo`; did you mean /undo?"),
            ("modle", "unknown command `/modle`; did you mean /model?"),
            ("exti", "unknown command `/exti`; did you mean /exit?"),
            ("deplyo", "unknown command `/deplyo`; did you mean /deploy?"),
            ("nope", "unknown command `/nope`; try /help"),
            (
                "clear",
                "there is no `/clear` here; /new starts a fresh conversation",
            ),
            (
                "usage",
                "there is no `/usage` here; /cost shows what this session has spent",
            ),
            (
                "review",
                "there is no `/review` here; `rune review` in a shell reviews your changes",
            ),
        ] {
            assert_eq!(unknown(typed, ["deploy"].into_iter()), said);
        }
    }

    #[test]
    fn what_is_named_instead_is_there_and_the_name_is_not() {
        let mut seen = rune_core::SortedSet::new();
        for (names, instead) in KNOWN_ELSEWHERE {
            for name in *names {
                assert_eq!(find(name), None, "`/{name}` is a command");
                assert!(seen.insert(name), "`/{name}` is named twice");
            }
            for word in instead.split([' ', ',', ';']) {
                if let Some(command) = word.strip_prefix('/') {
                    // Handled, and not listed because it is for looking only.
                    assert!(
                        command == "settings" || find(command).is_some(),
                        "`/{command}` does not exist"
                    );
                }
            }
        }
    }

    #[test]
    fn a_bare_slash_offers_every_command() {
        assert_eq!(matching("").len(), BUILTINS.len());
    }

    #[test]
    fn a_prefix_narrows_the_list_in_table_order() {
        let got: Vec<&str> = matching("mo").iter().map(|e| e.name).collect();
        assert_eq!(got[..2], ["model", "models"]);
        let got: Vec<&str> = matching("mode").iter().map(|e| e.name).collect();
        assert_eq!(got, vec!["model", "models"]);
        // `/mod` is the case that must offer both, so a user typing it can pick.
        assert_eq!(matching("mod").len(), 2);
    }

    #[test]
    fn fuzzy_rank_puts_prefix_matches_first() {
        let names = ["settings", "status", "stats", "cost"];
        assert_eq!(fuzzy_rank("st", &names), [1, 2, 0, 3]);
        assert_eq!(fuzzy_rank("", &names), [0, 1, 2, 3]);
        assert_eq!(fuzzy_rank("STAT", &names), [1, 2]);
    }

    #[test]
    fn fuzzy_rank_matches_subsequences() {
        let names = ["status", "settings", "copy"];
        assert_eq!(fuzzy_rank("sts", &names), [0, 1]);
        assert!(fuzzy_rank("tss", &names).is_empty());
        assert!(fuzzy_rank("zzz", &names).is_empty());
        let got: Vec<&str> = matching("sts").iter().map(|e| e.name).collect();
        assert!(got.contains(&"status"), "{got:?}");
    }

    #[test]
    fn an_exact_name_is_still_offered() {
        // Typing the whole name must not make the list vanish, or the row a
        // user is looking at disappears as they finish typing it.
        let got: Vec<&str> = matching("help").iter().map(|e| e.name).collect();
        assert_eq!(got, vec!["help"]);
    }

    #[test]
    fn something_that_is_not_a_command_offers_nothing() {
        assert!(matching("zzz").is_empty());
        assert!(matching("usage").is_empty());
    }

    #[test]
    fn a_name_resolves_to_its_entry() {
        assert_eq!(find("model").map(|e| e.name), Some("model"));
        assert_eq!(find("models").map(|e| e.name), Some("models"));
        assert_eq!(find("nope"), None);
    }

    #[test]
    fn the_help_text_lists_every_command_with_its_description() {
        let help = render_help();
        for entry in BUILTINS {
            assert!(help.contains(entry.name), "{} is missing", entry.name);
            assert!(help.contains(entry.summary), "{} has no line", entry.name);
        }
    }

    #[test]
    fn the_help_text_lines_up_its_columns() {
        // Every description starts at the same column, so the list reads as a
        // table rather than a ragged block.
        let help = render_help();
        for entry in BUILTINS {
            let line = help
                .lines()
                .find(|line| line.ends_with(entry.summary))
                .unwrap_or_else(|| panic!("{} has no line", entry.name));
            assert_eq!(line.find(entry.summary), Some(HELP_COLUMN), "{line:?}");
        }
        let widest = help.lines().map(str::len).max().unwrap_or_default();
        assert!(widest <= 100, "a row of {widest}");
    }

    #[test]
    fn the_first_steps_are_six_rows_that_name_real_commands() {
        for keys in [true, false] {
            let steps = render_first_steps(keys, "shift-tab");
            assert_eq!(steps.lines().count(), 6, "{steps}");
            for line in steps.lines() {
                let typed = line.split("  ").next().unwrap_or_default();
                if let Some(name) = typed.strip_prefix('/') {
                    // `/cancel` is read by a session of lines while a turn runs.
                    assert!(name == "cancel" || find(name).is_some(), "{line}");
                }
            }
        }
    }

    #[test]
    fn a_setting_typed_like_a_command_is_told_how_to_be_set() {
        let one = setting("/plan_model").expect("a setting");
        assert!(
            one.contains("`rune config set plan_model <value>`"),
            "{one}"
        );
        assert_eq!(setting(" /plan-model "), Some(one));
        let list = setting("/mcp_servers").expect("a setting");
        assert!(list.contains("`rune config edit`"), "{list}");
        for other in [
            "plan_model",
            "/plan_model is not read",
            "/theme",
            "/models",
            "/usr/bin",
            "/",
        ] {
            assert_eq!(setting(other), None, "{other}");
        }
        assert!(unknown("temperature", std::iter::empty()).contains("is a setting"));
    }
}

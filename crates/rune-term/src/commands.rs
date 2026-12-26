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
    /// What it is about, which is where help lists it.
    pub group: Group,
    /// One line describing what it does.
    pub summary: &'static str,
}

/// What a command is about.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Group {
    /// The conversation itself.
    Conversation,
    /// The files of the project.
    Files,
    /// The model, who serves it and what it costs.
    Model,
    /// What may run.
    Permissions,
    /// The program around all that.
    Rune,
}

/// Every command the session handles, what people reach for most first: a bare
/// `/` shows them in this order.
///
/// The dispatcher matches on these names, so an entry here is a command that
/// works.
pub const BUILTINS: &[Builtin] = &[
    Builtin {
        name: "model",
        arguments: "[id]",
        group: Group::Model,
        summary: "choose a model",
    },
    Builtin {
        name: "undo",
        arguments: "[preview|confirm]",
        group: Group::Files,
        summary: "take back the file changes of the last turn",
    },
    Builtin {
        name: "diff",
        arguments: "[path]",
        group: Group::Files,
        summary: "read what this session changed, and comment on it",
    },
    Builtin {
        name: "resume",
        arguments: "[id|words]",
        group: Group::Conversation,
        summary: "go on with an earlier conversation",
    },
    Builtin {
        name: "plan",
        arguments: "[task|off]",
        group: Group::Conversation,
        summary: "make a plan first, with nothing changed",
    },
    Builtin {
        name: "compact",
        arguments: "[preview]",
        group: Group::Conversation,
        summary: "summarize older turns to make room",
    },
    Builtin {
        name: "cost",
        arguments: "",
        group: Group::Model,
        summary: "what this session has spent",
    },
    Builtin {
        name: "help",
        arguments: "",
        group: Group::Rune,
        summary: "every command and key",
    },
    Builtin {
        name: "new",
        arguments: "",
        group: Group::Conversation,
        summary: "start a new conversation",
    },
    Builtin {
        name: "permissions",
        arguments: "[mode|delete <n>]",
        group: Group::Permissions,
        summary: "what runs without asking, and the saved rules",
    },
    Builtin {
        name: "effort",
        arguments: "[level]",
        group: Group::Model,
        summary: "how long the model thinks before it answers",
    },
    Builtin {
        name: "context",
        arguments: "",
        group: Group::Conversation,
        summary: "what fills the context window",
    },
    Builtin {
        name: "rewind",
        arguments: "[<n> [conversation|files|both]]",
        group: Group::Files,
        summary: "go back to before one of your messages",
    },
    Builtin {
        name: "copy",
        arguments: "[code [n]|all]",
        group: Group::Conversation,
        summary: "copy the last answer, a code block or everything",
    },
    Builtin {
        name: "status",
        arguments: "",
        group: Group::Rune,
        summary: "the model, the folder, the permissions and the session",
    },
    Builtin {
        name: "tasks",
        arguments: "",
        group: Group::Rune,
        summary: "commands that still run; show or stop them",
    },
    Builtin {
        name: "btw",
        arguments: "<question>",
        group: Group::Conversation,
        summary: "ask on the side, leaving nothing in the conversation",
    },
    Builtin {
        name: "retry",
        arguments: "",
        group: Group::Conversation,
        summary: "send the last failed message again",
    },
    Builtin {
        name: "connect",
        arguments: "[provider]",
        group: Group::Model,
        summary: "connect a provider, or give it another key",
    },
    Builtin {
        name: "goal",
        arguments: "[--judge] [--budget <tokens>] [text]",
        group: Group::Conversation,
        summary: "set or show a goal; --judge works until it is met",
    },
    Builtin {
        name: "redo",
        arguments: "[confirm]",
        group: Group::Files,
        summary: "bring back what /undo took back",
    },
    Builtin {
        name: "fork",
        arguments: "",
        group: Group::Conversation,
        summary: "go on in a copy of this conversation",
    },
    Builtin {
        name: "rename",
        arguments: "<title>",
        group: Group::Conversation,
        summary: "name this conversation",
    },
    Builtin {
        name: "history",
        arguments: "[here|session-id|clear]",
        group: Group::Conversation,
        summary: "messages you sent before",
    },
    Builtin {
        name: "export",
        arguments: "[html] [path] [--json | --html]",
        group: Group::Conversation,
        summary: "write this conversation to a file",
    },
    Builtin {
        name: "image",
        arguments: "<path>",
        group: Group::Files,
        summary: "attach a picture to the next message",
    },
    Builtin {
        name: "init",
        arguments: "",
        group: Group::Files,
        summary: "have the model write AGENTS.md for this project",
    },
    Builtin {
        name: "pin",
        arguments: "[constraint]",
        group: Group::Conversation,
        summary: "keep a rule word for word when older turns are summarized",
    },
    Builtin {
        name: "budget",
        arguments: "[dollars|off]",
        group: Group::Model,
        summary: "limit what this session may spend",
    },
    Builtin {
        name: "network",
        arguments: "[on|off]",
        group: Group::Permissions,
        summary: "let commands use the network, or not",
    },
    Builtin {
        name: "agent",
        arguments: "[name]",
        group: Group::Model,
        summary: "list agent profiles, or use one",
    },
    Builtin {
        name: "mcp",
        arguments: "[reconnect|login|disable <server>]",
        group: Group::Rune,
        summary: "tool servers: list, reconnect, log in or disable",
    },
    Builtin {
        name: "settings",
        arguments: "",
        group: Group::Rune,
        summary: "what this session is set to, and change it",
    },
    Builtin {
        name: "skills",
        arguments: "",
        group: Group::Rune,
        summary: "the skills the model can use here",
    },
    Builtin {
        name: "theme",
        arguments: "[name]",
        group: Group::Rune,
        summary: "choose the colours",
    },
    Builtin {
        name: "statusline",
        arguments: "[field]",
        group: Group::Rune,
        summary: "what the row above the prompt shows",
    },
    Builtin {
        name: "reload",
        arguments: "",
        group: Group::Rune,
        summary: "read instructions, skills and the repository map again",
    },
    Builtin {
        name: "tree",
        arguments: "",
        group: Group::Conversation,
        summary: "the turns of this session",
    },
    Builtin {
        name: "terminal-setup",
        arguments: "",
        group: Group::Rune,
        summary: "make Shift-Enter start a new line in this terminal",
    },
    Builtin {
        name: "quit",
        arguments: "",
        group: Group::Rune,
        summary: "leave; the conversation is kept",
    },
];

/// Names people look for that no command has here, and what does it instead.
const KNOWN_ELSEWHERE: &[(&[&str], &str)] = &[
    (&["clear", "reset"], "/new starts a fresh conversation"),
    (
        &["preferences"],
        "/settings shows the settings in use, and `rune config set` in a shell changes them",
    ),
    (&["stats"], "/cost shows what this session has spent"),
    (&["review"], "`rune review` in a shell reviews your changes"),
    (&["doctor"], "`rune doctor` in a shell checks this setup"),
    (
        &["upgrade", "update"],
        "`rune upgrade` in a shell installs a newer version",
    ),
    (
        &["logout", "signout"],
        "`rune auth logout <provider>` in a shell removes a stored key",
    ),
    (
        &["auth", "key", "keys", "provider", "providers"],
        "/connect connects a provider or replaces its key",
    ),
    (&["memory", "remember"], "# <note> adds a note to AGENTS.md"),
    (&["agents", "subagents"], "/agent lists the agent profiles"),
    (
        &["mode", "approvals", "allowed-tools", "sandbox"],
        "/permissions shows the mode and the saved rules",
    ),
    (&["continue"], "/resume switches to a saved session"),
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

/// Other names of commands. They work, and are offered once they are typed.
pub const ALIASES: &[(&str, &str)] = &[
    ("models", "model"),
    ("exit", "quit"),
    ("login", "connect"),
    ("usage", "cost"),
    ("config", "settings"),
    ("sessions", "resume"),
];

/// The name a command is known by, for another name of it.
#[must_use]
pub fn canonical(name: &str) -> &str {
    ALIASES
        .iter()
        .find(|(alias, _)| *alias == name)
        .map_or(name, |(_, target)| target)
}

/// Whether a command of this program has the name, listed or not.
#[must_use]
pub fn is_command(name: &str) -> bool {
    find(canonical(name)).is_some()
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
        .chain(
            ALIASES
                .iter()
                .map(|(alias, _)| *alias)
                .filter(|name| *name != "models"),
        )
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
    if !USER_KEYS.contains(&name.as_str()) || is_command(&name) {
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
    .map(|(left, summary)| help_row(&format!("  {left}"), summary))
    .join("\n")
}

/// The groups help lists the commands in, each under its heading.
const GROUPS: [(Group, &str); 5] = [
    (Group::Conversation, "This conversation"),
    (Group::Files, "Files"),
    (Group::Model, "Model and cost"),
    (Group::Permissions, "Permissions"),
    (Group::Rune, "Rune"),
];

/// Renders the table as the help text: a heading for each group, and every
/// description at the same column.
#[must_use]
pub fn render_help() -> String {
    GROUPS
        .iter()
        .map(|(group, heading)| {
            let rows = BUILTINS.iter().filter(|entry| entry.group == *group);
            let rows = rows.map(|entry| {
                let left = format!("  /{} {}", entry.name, entry.arguments);
                help_row(left.trim_end(), entry.summary)
            });
            std::iter::once((*heading).to_owned())
                .chain(rows)
                .collect::<Vec<_>>()
                .join("\n")
        })
        .collect::<Vec<_>>()
        .join("\n\n")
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
                "stats",
                "there is no `/stats` here; /cost shows what this session has spent",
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
                    assert!(find(command).is_some(), "`/{command}` does not exist");
                }
            }
        }
    }

    #[test]
    fn a_bare_slash_offers_every_command() {
        assert_eq!(matching("").len(), BUILTINS.len());
        // What people do most is on the first screen of the list.
        let first: Vec<&str> = BUILTINS.iter().take(8).map(|entry| entry.name).collect();
        assert_eq!(
            first,
            [
                "model", "undo", "diff", "resume", "plan", "compact", "cost", "help"
            ]
        );
    }

    #[test]
    fn another_name_leads_to_a_command_and_is_none_itself() {
        for (alias, target) in ALIASES {
            assert!(find(target).is_some(), "/{alias} leads to /{target}");
            assert_eq!(find(alias), None, "/{alias} is listed");
        }
    }

    #[test]
    fn a_prefix_narrows_the_list_in_table_order() {
        let got: Vec<&str> = matching("re").iter().map(|e| e.name).collect();
        assert_eq!(got[..3], ["resume", "rewind", "retry"]);
        let got: Vec<&str> = matching("mode").iter().map(|e| e.name).collect();
        assert_eq!(got, vec!["model"]);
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
        // It works all the same.
        assert_eq!(canonical("usage"), "cost");
    }

    #[test]
    fn a_name_resolves_to_its_entry() {
        assert_eq!(find("model").map(|e| e.name), Some("model"));
        assert_eq!(find("models"), None);
        assert_eq!(canonical("models"), "model");
        assert_eq!(canonical("model"), "model");
        assert!(is_command("models") && !is_command("nope"));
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
                let typed = line.trim_start().split("  ").next().unwrap_or_default();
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

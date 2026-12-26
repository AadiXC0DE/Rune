//! Command specification table.
//!
//! One table drives parsing, help rendering, and completion, so the three
//! cannot drift apart. Every command states whether it needs the network stack
//! or the renderer, which is what lets the binary skip initializing them.

use crate::cli::Command;

/// What a command requires from the runtime.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Requirements {
    /// Command may read configuration and state.
    pub config: bool,
    /// Command may reach the network.
    pub network: bool,
    /// Command may render an interactive session.
    pub terminal: bool,
}

impl Requirements {
    /// Nothing beyond argument parsing.
    pub const NONE: Self = Self {
        config: false,
        network: false,
        terminal: false,
    };

    /// Configuration only.
    pub const CONFIG: Self = Self {
        config: true,
        network: false,
        terminal: false,
    };

    /// Configuration and network.
    pub const NETWORK: Self = Self {
        config: true,
        network: true,
        terminal: false,
    };

    /// Everything.
    pub const FULL: Self = Self {
        config: true,
        network: true,
        terminal: true,
    };
}

/// One command in the table.
#[derive(Clone, Copy, Debug)]
pub struct CommandSpec {
    /// Canonical name.
    pub name: &'static str,
    /// Alternative names.
    pub aliases: &'static [AliasSpec],
    /// One-line summary shown in the command list.
    pub summary: &'static str,
    /// Usage line shown by `rune <command> --help`.
    pub usage: &'static str,
    /// Flags accepted by this command, for parsing, help, and completion.
    pub flags: &'static [FlagSpec],
    /// What the command needs from the runtime.
    pub requirements: Requirements,
    /// Whether the command produces JSON with `--json`.
    pub supports_json: bool,
}

/// One accepted alternative command name and its behavior.
#[derive(Clone, Copy, Debug)]
pub struct AliasSpec {
    /// Alternative name.
    pub name: &'static str,
    /// Behavior shown in help and the generated reference.
    pub description: &'static str,
}

/// Alias helper.
const fn alias(name: &'static str, description: &'static str) -> AliasSpec {
    AliasSpec { name, description }
}

/// One flag in a command's help.
#[derive(Clone, Copy, Debug)]
pub struct FlagSpec {
    /// Flag spelling including leading dashes.
    pub name: &'static str,
    /// Value placeholder, absent for a boolean flag.
    pub value: Option<&'static str>,
    /// Description.
    pub description: &'static str,
}

/// Boolean flag helper.
const fn flag(name: &'static str, description: &'static str) -> FlagSpec {
    FlagSpec {
        name,
        value: None,
        description,
    }
}

/// Value flag helper.
const fn option(name: &'static str, value: &'static str, description: &'static str) -> FlagSpec {
    FlagSpec {
        name,
        value: Some(value),
        description,
    }
}

/// Global flags, accepted before or after the command.
pub const GLOBAL_FLAGS: &[FlagSpec] = &[
    option("--model", "id", "Override the model for this process."),
    option(
        "--provider",
        "name",
        "Override the provider for this process. Run `rune connect` to list them.",
    ),
    option(
        "--effort",
        "level",
        "Override the reasoning effort: auto, none, minimal, low, medium, high, xhigh, max.",
    ),
    option(
        "--child-model",
        "id",
        "Run subagents on this model for this process; provider::id names one of another provider.",
    ),
    option(
        "--child-effort",
        "level",
        "Reasoning effort of subagents for this process.",
    ),
    flag(
        "--fast",
        "Request fast mode where the provider supports it.",
    ),
    flag("--no-fast", "Disable fast mode for this process."),
    option(
        "--permission-mode",
        "mode",
        "Override the permission mode: ask, auto, full-access.",
    ),
    option(
        "--agent",
        "name",
        "Start with an agent profile from .rune/agents or the user agents directory.",
    ),
    option(
        "--limit",
        "name=value",
        "Override one limit. Repeatable. Use off to disable a limit.",
    ),
    option(
        "--add-dir",
        "path",
        "Add a workspace directory for this process. Repeatable.",
    ),
    flag(
        "--no-additional-dirs",
        "Ignore saved additional directories for this process.",
    ),
    flag(
        "--offline",
        "Refuse provider requests except to a model server on this machine, disable web tools, skip remote MCP checks and restrict sandboxed shell networking. Local MCP and unsandboxed commands can still use the network.",
    ),
    flag(
        "--allow-unsandboxed",
        "Run commands where the host has no sandbox backend. Without this, such a host refuses them. Also RUNE_ALLOW_UNSANDBOXED=1.",
    ),
    flag(
        "--network",
        "Let sandboxed shell commands use the network. --offline still wins.",
    ),
    flag("--json", "Emit machine-readable output where supported."),
    flag(
        "--accessible",
        "Use append-only labelled session output and line input for screen readers.",
    ),
    flag(
        "--ascii",
        "Use ASCII terminal decorations, preserving message text.",
    ),
    flag(
        "--here",
        "Go on with a saved session of another folder in this one.",
    ),
    option("--theme", "name", "Override the theme for this process."),
    option(
        "--provider-order",
        "a,b",
        "Prefer these upstream providers in order.",
    ),
    flag(
        "--provider-strict",
        "Restrict requests to the listed providers.",
    ),
    option(
        "--trace",
        "dir",
        "Write each provider request and response, redacted, to this directory.",
    ),
    flag(
        "-p, --print",
        "Run the prompt once and print the answer, like `rune ask`.",
    ),
    flag("-h, --help", "Print help."),
    flag("-v, --version", "Print the version."),
];

// Flags every headless run takes.
const OUTPUT_SCHEMA: FlagSpec = option(
    "--output-schema",
    "file",
    "Make the final answer JSON that matches this JSON Schema. The provider enforces it where it can and Rune checks it either way, asking once more if it does not match. An answer that still does not match exits 4.",
);

const OUTPUT_FILE: FlagSpec = option(
    "--output-file",
    "path",
    "Also write the final answer to this file.",
);

const MAX_STEPS: FlagSpec = option(
    "--max-steps",
    "n",
    "Stop after this many model steps; the last one answers without tools. 0 means no limit.",
);

const TIMEOUT: FlagSpec = option(
    "--timeout",
    "seconds",
    "Stop the run after this many seconds and report what it did.",
);

const WAIT_FOR_LIMIT: FlagSpec = option(
    "--wait-for-limit",
    "duration",
    "When a plan or usage limit is reached and the provider says when it resets, wait and go on then, for at most this long in all, such as 90m or 8h. Off by default.",
);

const MAX_COST: FlagSpec = option(
    "--max-cost",
    "usd",
    "Stop the run once its estimated cost reaches this many dollars.",
);

/// Flags of the commands that print one answer to a prompt.
const ANSWER_FLAGS: &[FlagSpec] = &[
    flag("--json", "Print one JSON object instead of Markdown."),
    flag(
        "--jsonl",
        "Stream bounded JSONL events (takes precedence over --json); the records are listed in REFERENCE.md under Headless runs.",
    ),
    OUTPUT_SCHEMA,
    OUTPUT_FILE,
    flag(
        "--background",
        "Start the run as a process of its own and return at once. `rune sessions` shows how it goes; closing the terminal does not end it.",
    ),
    flag("--no-save", "Do not create a session."),
    option(
        "--resume",
        "id",
        "Send the prompt to this saved session as its next message. `last` is the latest session in this workspace; a session open elsewhere is refused.",
    ),
    flag("--continue", "Same as `--resume last`. Also -c."),
    option(
        "--continue-turn",
        "id",
        "Continue the last turn of this saved session, which stopped before it finished, instead of sending a prompt. Calls that finished are not run again. `last` is the latest session in this workspace.",
    ),
    flag(
        "--checkpoints",
        "Snapshot the workspace before and after the turn so it can be restored with rune session restore.",
    ),
    option(
        "--image",
        "path",
        "Attach a PNG, JPEG, GIF, or WebP file. Repeatable; 8 MiB total, at most 16 images.",
    ),
    MAX_STEPS,
    TIMEOUT,
    WAIT_FOR_LIMIT,
    MAX_COST,
    option(
        "--goal",
        "objective",
        "Work toward this objective; it is added to the instructions.",
    ),
    flag(
        "--judge",
        "With --goal, check the result against the objective before finishing, and keep working until it is met, at most 20 times.",
    ),
    flag(
        "--context-report",
        "Add a context object to the JSON result: the last request's estimated tokens by part.",
    ),
];

/// Commands that start an interactive session rather than performing one action.
pub const RUN: &[CommandSpec] = &[
    CommandSpec {
        name: "resume",
        aliases: &[],
        summary: "Resume a saved session, defaulting to the latest in this workspace",
        usage: "rune resume [last|id]",
        flags: &[],
        requirements: Requirements::FULL,
        supports_json: false,
    },
    CommandSpec {
        name: "ask",
        aliases: &[],
        summary: "Run one bounded turn without an interactive session",
        usage: "rune ask [flags] <prompt>",
        flags: ANSWER_FLAGS,
        requirements: Requirements::FULL,
        supports_json: true,
    },
    CommandSpec {
        name: "run",
        aliases: &[],
        summary: "Run a custom command without an interactive session",
        usage: "rune run [flags] <name> [arguments]",
        flags: ANSWER_FLAGS,
        requirements: Requirements::FULL,
        supports_json: true,
    },
    CommandSpec {
        name: "acp",
        aliases: &[alias(
            "rpc",
            "Same as `rune acp`; the protocol an embedding program drives a session with.",
        )],
        summary: "Serve the Agent Client Protocol over standard input and output",
        usage: "rune acp [--log-file <path>] [--login]",
        flags: &[
            option("--log-file", "path", "Write diagnostics to this file."),
            flag(
                "--login",
                "Choose a model provider and save its key, then exit; the login an editor runs in a terminal.",
            ),
        ],
        requirements: Requirements::NETWORK,
        supports_json: false,
    },
    CommandSpec {
        name: "review",
        aliases: &[
            alias(
                "pr",
                "Same as `rune review`; reviews pending workspace changes with optional context.",
            ),
            alias(
                "issue",
                "Same as `rune review`; reviews pending workspace changes with optional context.",
            ),
        ],
        summary: "Review pending changes, a branch, a commit or a pull request, changing nothing",
        usage: "rune review [flags] [context]",
        flags: &[
            option(
                "--base",
                "ref",
                "Review what this branch added since it left this branch or commit.",
            ),
            option(
                "--branch",
                "name",
                "Review what this branch added since it left --base, or the default branch without one. HEAD is the current branch.",
            ),
            option("--commit", "rev", "Review one commit."),
            flag("--staged", "Review what is staged."),
            option(
                "--pr",
                "number",
                "Review a pull request on GitHub, read with the gh command.",
            ),
            flag("--json", "Print one JSON object instead of Markdown."),
            OUTPUT_SCHEMA,
            OUTPUT_FILE,
            MAX_STEPS,
            TIMEOUT,
            WAIT_FOR_LIMIT,
            MAX_COST,
        ],
        requirements: Requirements::FULL,
        supports_json: true,
    },
    CommandSpec {
        name: "bench",
        aliases: &[],
        summary: "Measure the configured model and harness on coding tasks",
        usage: "rune bench <tasks-dir> [--only <ids>] [--trials <n>] [--split <name>] [--jobs <n>] [--logs <dir>] [--json]",
        flags: &[
            option(
                "--only",
                "ids",
                "Run only these comma-separated task identifiers.",
            ),
            option("--trials", "n", "Run each task this many times, 1 to 20."),
            option(
                "--split",
                "name",
                "Run only tasks of this split: dev, heldout or all.",
            ),
            option("--jobs", "n", "Run this many tasks at once, 1 to 16."),
            option(
                "--logs",
                "dir",
                "Keep each run's stderr and JSON report in this directory.",
            ),
            flag(
                "--json",
                "Print one JSON object with every run and the summary.",
            ),
        ],
        requirements: Requirements::CONFIG,
        supports_json: true,
    },
    CommandSpec {
        name: "connect",
        aliases: &[
            alias(
                "login",
                "Same as `rune connect`; connects a provider, choosing from a list when no name is given.",
            ),
            alias(
                "setup",
                "Same as `rune connect`; connects a provider, choosing from a list when no name is given.",
            ),
            alias(
                "provider",
                "Same as `rune connect`; connects a provider, choosing from a list when no name is given.",
            ),
        ],
        summary: "Connect a model provider, choosing from a list",
        usage: "rune connect [<name> | brave | tavily] [--as <account>] [--url <url>] [--model <id>] [--key-env <name>] [--plain-http] [--new-account] [--json]",
        flags: &[
            option(
                "--as",
                "account",
                "Your name for a second account at that provider, with a key of its own, as in work.",
            ),
            option(
                "--url",
                "url",
                "Address of the server, with its version path, as in http://127.0.0.1:8000/v1.",
            ),
            option(
                "--key-env",
                "name",
                "Variable the key is read from, now and later. Says that the key in it is for this address.",
            ),
            flag(
                "--plain-http",
                "Accept an http:// address on your own network. Your key and your code are then sent unencrypted.",
            ),
            flag(
                "--new-account",
                "With chatgpt: sign in to another account in place of the one used before.",
            ),
            flag("--json", "Emit JSON."),
        ],
        requirements: Requirements::CONFIG,
        supports_json: true,
    },
];

/// Commands operating on sessions and local records.
pub const SESSIONS: &[CommandSpec] = &[
    CommandSpec {
        name: "sessions",
        aliases: &[],
        summary: "List sessions and what each is doing",
        usage: "rune sessions [--all] [--search <text>] [--limit <n>] [--cursor <c>] | rune sessions stop <id> | rune sessions prune --older-than <days> [--keep <n>] [--dry-run] [--json]",
        flags: &[
            flag("--all", "Include sessions from every workspace."),
            option(
                "--older-than",
                "days",
                "With prune: remove sessions last updated more than this many days ago.",
            ),
            option(
                "--keep",
                "n",
                "With prune: never remove the n most recently updated sessions.",
            ),
            flag(
                "--dry-run",
                "With prune: list what would be removed and remove nothing.",
            ),
            option(
                "--search",
                "text",
                "Match a case-insensitive literal fragment in titles or user messages.",
            ),
            option("--limit", "n", "Page size, 1 to 100."),
            option("--cursor", "c", "Continue from a previous page."),
            flag("--json", "Emit JSON."),
        ],
        requirements: Requirements::CONFIG,
        supports_json: true,
    },
    CommandSpec {
        name: "session",
        aliases: &[],
        summary: "Inspect, search, export, fork, migrate, recover, or delete one session",
        usage: "rune session <last|id> [--search <text> | --record <id|all>] [--json] | rune session output <last|id> [--json] | rune session --id <id> [--search <text> | --record <id|all>] [--json] | rune session export <last|id> [--html [path]] | rune session export --id <id> [--html [path]] | rune session fork <last|id> --at <seq> [--json] | rune session fork --id <id> --at <seq> [--json] | rune session migrate <id> | rune session recover <id> | rune session restore <last|id> (--turn <n> | --checkpoint <id>) [--dry-run] [--force] [--json] | rune session delete <id> [--dry-run] [--json]",
        flags: &[
            option(
                "--id",
                "id",
                "Inspect, search, export, or fork this exact session identifier, taking precedence over a positional selector.",
            ),
            option(
                "--at",
                "seq",
                "Fork through this inclusive saved event sequence. All tool calls must have results.",
            ),
            option(
                "--search",
                "text",
                "Search saved message, tool, and summary records, including compacted context, by a case-insensitive literal fragment. Return original records and sequence positions.",
            ),
            flag("--allow-large", "Permit migrating an oversized session."),
            option(
                "--turn",
                "n",
                "Restore the workspace to its state before this turn.",
            ),
            option(
                "--checkpoint",
                "id",
                "Restore the workspace to this checkpoint, by the id a run printed when it took it.",
            ),
            flag(
                "--dry-run",
                "List the files a restore would change, or the session a delete would remove, and change nothing.",
            ),
            flag(
                "--force",
                "Restore also the files that changed outside the session as well as in it.",
            ),
            option(
                "--record",
                "id|all",
                "Retrieve exact original messages archived by manual compaction. IDs are stable within the session; all lists every archived record.",
            ),
            flag(
                "--html",
                "Export as one self-contained HTML page with secrets redacted, written to the path after the selector or to stdout.",
            ),
            flag(
                "--json",
                "Emit JSON. Export always emits ordered JSONL event records.",
            ),
        ],
        requirements: Requirements::CONFIG,
        supports_json: true,
    },
    CommandSpec {
        name: "tree",
        aliases: &[],
        summary: "Show the branch structure of a session",
        usage: "rune tree [last|id] [--json] | rune tree --id <id> [--json]",
        flags: &[
            option(
                "--id",
                "id",
                "Show the tree of this exact session identifier, taking precedence over a positional selector.",
            ),
            flag("--json", "Emit JSON."),
        ],
        requirements: Requirements::CONFIG,
        supports_json: true,
    },
    CommandSpec {
        name: "usage",
        aliases: &[alias(
            "cost",
            "Same as `rune usage`; reports token usage recorded on this machine.",
        )],
        summary: "Report or export token usage recorded on this machine",
        usage: "rune usage [--period <24h|7d|30d>] [--by <day|folder|session>] [--json] | rune usage export [--period <24h|7d|30d>]",
        flags: &[
            option(
                "--period",
                "span",
                "One of 24h, 7d, or 30d. Export defaults to all retained records.",
            ),
            option(
                "--by",
                "what",
                "Split the report by day, folder or session, 30 days back unless --period says otherwise.",
            ),
            flag(
                "--json",
                "Emit JSON. Export always emits ordered JSONL usage records.",
            ),
        ],
        requirements: Requirements::CONFIG,
        supports_json: true,
    },
];

/// Account and configuration commands.
pub const ACCOUNT: &[CommandSpec] = &[
    CommandSpec {
        name: "auth",
        aliases: &[alias(
            "logout",
            "Same as `rune auth`; without an action, shows connection status. Use `rune auth logout` to remove the stored credential of the provider in use, or name another connection.",
        )],
        summary: "Show or manage stored credentials",
        usage: "rune auth [status | logout [name]] [--json]",
        flags: &[flag("--json", "Emit JSON.")],
        requirements: Requirements::CONFIG,
        supports_json: true,
    },
    CommandSpec {
        name: "capabilities",
        aliases: &[],
        summary: "Check provider capabilities and context provenance before a turn",
        usage: "rune capabilities [--require-images] [--require-tool-streaming] [--json]",
        flags: &[
            flag(
                "--require-images",
                "Require image content support in the dialect.",
            ),
            flag(
                "--require-tool-streaming",
                "Require incremental tool argument streaming.",
            ),
            flag("--json", "Emit JSON."),
        ],
        requirements: Requirements::NETWORK,
        supports_json: true,
    },
    CommandSpec {
        name: "models",
        aliases: &[],
        summary: "List the models of the connected provider",
        usage: "rune models [--refresh] [--explain [<model>]] [--json]",
        flags: &[
            flag("--refresh", "Download the published model catalog now."),
            flag(
                "--explain",
                "Show how requests to this model are shaped, and why.",
            ),
            flag("--json", "Emit JSON."),
        ],
        requirements: Requirements::NETWORK,
        supports_json: true,
    },
    CommandSpec {
        name: "mcp",
        aliases: &[],
        summary: "Manage MCP servers: mcp add, mcp remove, mcp list, mcp check, mcp call, mcp login, mcp logout, mcp import",
        usage: "rune mcp list | check [server] | call <server> <tool> [arguments-json] | login <server> | logout <server> | import claude-desktop <file> | add <name> <url> | add <name> -- <command> [args...] | remove <name>",
        flags: &[
            option(
                "--env",
                "name=value",
                "Set a variable for the server `mcp add` declares. A name alone refers to your variable of that name instead of storing its value. Repeatable.",
            ),
            option(
                "--header",
                "name:value",
                "Send this header to the server `mcp add` declares by address. `${VAR}` in the value is read from your environment. Repeatable.",
            ),
            flag(
                "--json",
                "Emit JSON diagnostics without secrets. Call emits the tool result as {content, isError}. Import always emits full configuration JSON; save it as `.mcp.json` at the workspace root.",
            ),
        ],
        requirements: Requirements::NETWORK,
        supports_json: true,
    },
    CommandSpec {
        name: "skills",
        aliases: &[],
        summary: "List skills, add them from a git repository, or remove added ones",
        usage: "rune skills list | add <git-url-or-path> [--ref <branch-or-tag>] [--project] [--force] | remove <name> [--project]",
        flags: &[
            option(
                "--ref",
                "ref",
                "Add from this branch or tag instead of the default branch.",
            ),
            flag(
                "--project",
                "Use the workspace's skills folder, shared through the repository, instead of yours.",
            ),
            flag("--force", "Replace a skill of the same name."),
            flag("--json", "Emit JSON."),
        ],
        requirements: Requirements::CONFIG,
        supports_json: true,
    },
    CommandSpec {
        name: "permissions",
        aliases: &[],
        summary: "Show the permission mode and rules",
        usage: "rune permissions [--all | --explain <target> | --simulate <file>] [--json]",
        flags: &[
            flag(
                "--all",
                "List the built-in rules too. JSON always has them.",
            ),
            option(
                "--explain",
                "target",
                "Explain one tool:target action, such as shell:pwd. JSON includes the outcome, deciding rule and layer.",
            ),
            option(
                "--simulate",
                "file",
                "Dry-run a JSON array of {tool, target} calls in order, without execution or approval writes.",
            ),
            flag("--json", "Emit JSON."),
        ],
        requirements: Requirements::CONFIG,
        supports_json: true,
    },
    CommandSpec {
        name: "sandbox",
        aliases: &[],
        summary: "Explain command policy: sandbox [explain] [-- <command>]",
        usage: "rune sandbox [explain] [--external-access] [--json] [-- <command>]",
        flags: &[
            flag(
                "--external-access",
                "Preview an explicit external-access grant to the shell context.",
            ),
            flag("--json", "Emit JSON."),
        ],
        requirements: Requirements::CONFIG,
        supports_json: true,
    },
    CommandSpec {
        name: "projects",
        aliases: &[],
        summary: "Inspect or change workspace trust",
        usage: "rune projects [status|approve|reject|reset]",
        flags: &[
            flag("--json", "Emit JSON."),
            flag("--yes", "Approve project hooks and rules without asking."),
        ],
        requirements: Requirements::NONE,
        supports_json: true,
    },
    CommandSpec {
        name: "config",
        aliases: &[alias(
            "settings",
            "Same as `rune config`; shows resolved configuration and value sources.",
        )],
        summary: "List, read or change the configuration and where each value came from",
        usage: "rune config [--explain] [--json] | rune config get <key> [--json] | rune config set <key> <value> | rune config unset <key> | rune config path [--json] | rune config edit",
        flags: &[
            flag("--explain", "Show the source layer of every key."),
            flag("--json", "Emit JSON."),
        ],
        requirements: Requirements::CONFIG,
        supports_json: true,
    },
    CommandSpec {
        name: "keys",
        aliases: &[],
        summary: "List the key actions, their keys, and the file that rebinds them",
        usage: "rune keys [--json]",
        flags: &[flag("--json", "Emit JSON.")],
        requirements: Requirements::NONE,
        supports_json: true,
    },
    CommandSpec {
        name: "agents",
        aliases: &[],
        summary: "List agent profiles and subagent roles with the file each comes from",
        usage: "rune agents [--json]",
        flags: &[flag("--json", "Emit JSON.")],
        requirements: Requirements::NONE,
        supports_json: true,
    },
    CommandSpec {
        name: "limits",
        aliases: &[],
        summary: "List every limit with its effective value and source",
        usage: "rune limits [--json]",
        flags: &[flag("--json", "Emit JSON.")],
        requirements: Requirements::CONFIG,
        supports_json: true,
    },
    CommandSpec {
        name: "workspace",
        aliases: &[],
        summary: "Manage additional workspace directories",
        usage: "rune workspace <list|add <path>|remove <path>|clear>",
        flags: &[flag("--json", "Emit JSON.")],
        requirements: Requirements::CONFIG,
        supports_json: true,
    },
    CommandSpec {
        name: "prompt",
        aliases: &[],
        summary: "Show the assembled system prompt",
        usage: "rune prompt [--show | --tools]",
        flags: &[
            flag("--show", "Print the assembled prompt."),
            flag(
                "--tools",
                "Print each advertised tool schema as one JSON line.",
            ),
        ],
        requirements: Requirements::CONFIG,
        supports_json: false,
    },
];

/// Diagnostic and maintenance commands.
pub const MAINTENANCE: &[CommandSpec] = &[
    CommandSpec {
        name: "status",
        aliases: &[],
        summary: "Show the resolved configuration and runtime state",
        usage: "rune status [--json]",
        flags: &[flag("--json", "Emit JSON.")],
        requirements: Requirements::CONFIG,
        supports_json: true,
    },
    CommandSpec {
        name: "doctor",
        aliases: &[],
        summary: "Check the local setup, or one provider with a short round trip",
        usage: "rune doctor [--provider <name>] [--json]",
        flags: &[
            option(
                "--provider",
                "name",
                "Send one short tool round trip to this provider and report what works.",
            ),
            flag("--json", "Emit JSON."),
        ],
        requirements: Requirements::CONFIG,
        supports_json: true,
    },
    CommandSpec {
        name: "upgrade",
        aliases: &[alias(
            "update",
            "Same as `rune upgrade`; installs the newest release.",
        )],
        summary: "Replace the installed binary with a verified artifact",
        usage: "rune upgrade [--check] [--json] | rune upgrade --from <path> --checksum <hex> [--target <path>] [--json]",
        flags: &[
            flag(
                "--check",
                "Report whether a newer release exists and change nothing.",
            ),
            option("--from", "path", "Artifact to install."),
            option("--checksum", "hex", "Published checksum of that artifact."),
            option(
                "--target",
                "path",
                "Binary to replace. Defaults to the running one.",
            ),
            flag("--json", "Emit JSON."),
        ],
        requirements: Requirements::NONE,
        supports_json: true,
    },
    CommandSpec {
        name: "uninstall",
        aliases: &[],
        summary: "Remove the installed binary and, on request, local state",
        usage: "rune uninstall [--target <path>] [--keep-state] [--yes] [--json]",
        flags: &[
            option(
                "--target",
                "path",
                "Binary to remove. Defaults to the running one.",
            ),
            flag("--keep-state", "Leave the state directory in place."),
            flag("--yes", "Confirm removal of the state directory."),
            flag("--json", "Emit JSON."),
        ],
        requirements: Requirements::CONFIG,
        supports_json: true,
    },
    CommandSpec {
        name: "completion",
        aliases: &[],
        summary: "Generate shell completion from the command table",
        usage: "rune completion <bash|zsh|fish|powershell>",
        flags: &[],
        requirements: Requirements::NONE,
        supports_json: false,
    },
    CommandSpec {
        name: "reference",
        aliases: &[],
        summary: "Print the generated command reference",
        usage: "rune reference [--json] [--write <path>]",
        flags: &[
            flag(
                "--json",
                "Print every command, setting, limit, key, preset and doctor check as JSON.",
            ),
            option("--write", "path", "Write the reference to a file."),
        ],
        requirements: Requirements::NONE,
        supports_json: true,
    },
    CommandSpec {
        name: "help",
        aliases: &[
            alias("-h", "Same as `rune help`."),
            alias("--help", "Same as `rune help`."),
        ],
        summary: "Print help",
        usage: "rune help [command]",
        flags: &[],
        requirements: Requirements::NONE,
        supports_json: false,
    },
    CommandSpec {
        name: "version",
        aliases: &[
            alias("-v", "Same as `rune version`."),
            alias("--version", "Same as `rune version`."),
        ],
        summary: "Print the version",
        usage: "rune version",
        flags: &[],
        requirements: Requirements::NONE,
        supports_json: false,
    },
];

/// Every command group, in help order.
pub const GROUPS: &[(&str, &[CommandSpec])] = &[
    ("Run", RUN),
    ("Sessions and local records", SESSIONS),
    ("Account and configuration", ACCOUNT),
    ("Diagnostics and maintenance", MAINTENANCE),
];

/// Every command, flattened.
pub fn all_commands() -> impl Iterator<Item = &'static CommandSpec> {
    GROUPS.iter().flat_map(|(_, specs)| specs.iter())
}

/// Extra notes printed after a command's flags in its help and reference,
/// or `""` for a command with none.
#[must_use]
pub fn notes(name: &str) -> &'static str {
    match name {
        "ask" => "\
Exit status:
  0    the model finished (stop_reason end_turn)
  1    the run failed: provider_error, refused, content_filter, stalled, or an error before the first request
  2    a user_prompt hook blocked the prompt
  3    a limit ended the run and its output is usable: max_model_turns, max_output_tokens, time_limit, spend_limit, objective_token_budget
  4    the answer does not match --output-schema
  5    with --judge: the run ended by itself, but its goal is not met, cannot be reached, or could not be checked
  130  interrupted by SIGINT
  143  stopped by SIGTERM or SIGHUP
",
        "mcp" => "\
Exit status of mcp call:
  0    the tool ran and did not report an error
  1    the tool reported an error (isError), or the server could not be reached, approved or found
  2    the arguments are wrong: a missing server or tool name, or arguments that are not one JSON object
",
        _ => "",
    }
}

/// Looks up a command by name or alias.
#[must_use]
pub fn find(name: &str) -> Option<&'static CommandSpec> {
    all_commands()
        .find(|spec| spec.name == name || spec.aliases.iter().any(|alias| alias.name == name))
}

/// Resolves a parsed command to its specification.
#[must_use]
pub fn spec_for(command: Command) -> Option<&'static CommandSpec> {
    find(command.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_names_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for spec in all_commands() {
            assert!(seen.insert(spec.name), "duplicate command {}", spec.name);
        }
    }

    #[test]
    fn aliases_do_not_collide_with_names() {
        let names: std::collections::HashSet<_> = all_commands().map(|spec| spec.name).collect();
        let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for spec in all_commands() {
            for alias in spec.aliases {
                let name = alias.name;
                assert!(!names.contains(name), "alias `{name}` shadows a command");
                assert!(seen.insert(name), "alias `{name}` is declared twice");
                assert!(
                    !alias.description.is_empty(),
                    "alias `{name}` has no description"
                );
            }
        }
    }

    #[test]
    fn every_command_has_a_summary_and_usage() {
        for spec in all_commands() {
            assert!(!spec.summary.is_empty(), "{} has no summary", spec.name);
            assert!(
                spec.usage.starts_with("rune "),
                "{} usage does not start with the program name",
                spec.name
            );
            assert!(
                !spec.summary.ends_with('.'),
                "{} summary ends with a period",
                spec.name
            );
        }
    }

    #[test]
    fn flags_are_kebab_case() {
        for spec in all_commands() {
            for flag in spec.flags {
                let name = flag.name.trim_start_matches('-');
                assert!(
                    !name.contains('_'),
                    "{} flag `{}` is not kebab-case",
                    spec.name,
                    flag.name
                );
            }
        }
    }

    #[test]
    fn find_resolves_names_and_aliases() {
        assert_eq!(find("ask").map(|s| s.name), Some("ask"));
        assert_eq!(find("--help").map(|s| s.name), Some("help"));
        assert_eq!(find("-v").map(|s| s.name), Some("version"));
        assert!(find("nonexistent").is_none());
    }

    #[test]
    fn resume_declares_its_interactive_runtime_requirements() {
        let spec = spec_for(Command::Resume).expect("resume specification");
        assert_eq!(spec.name, "resume");
        assert_eq!(spec.requirements, Requirements::FULL);
        assert!(!spec.supports_json);
    }

    #[test]
    fn json_support_is_declared_consistently() {
        for spec in all_commands() {
            let declares_json = spec.flags.iter().any(|f| f.name == "--json");
            assert_eq!(
                declares_json, spec.supports_json,
                "{} declares --json={} but supports_json={}",
                spec.name, declares_json, spec.supports_json
            );
        }
    }

    #[test]
    fn help_and_version_need_nothing_from_the_runtime() {
        for name in ["help", "version"] {
            let spec = find(name).expect("present");
            assert!(!spec.requirements.network, "{name} needs no network");
            assert!(!spec.requirements.terminal, "{name} needs no terminal");
        }
    }

    #[test]
    fn only_interactive_commands_require_the_terminal() {
        for spec in all_commands() {
            if matches!(spec.name, "ask" | "review") {
                assert!(spec.requirements.terminal, "{} needs a terminal", spec.name);
            }
        }
    }
}

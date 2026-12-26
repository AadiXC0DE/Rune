//! The documentation pages, generated from the binary's own reference.
//!
//! `rune reference --json` describes every command, setting, limit, key,
//! provider preset and doctor check from the tables the binary runs on. The
//! pages here are rendered from that document and nothing else, so a page
//! cannot describe something the binary does not do, and a change to the
//! binary that the pages do not reflect fails `cargo xtask verify-web`.
//!
//! Each page is a list of blocks rendered twice: as HTML for the site and as
//! plain text for `llms-full.txt`, so the two cannot say different things.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

/// Where the site is served.
pub const SITE_URL: &str = "https://rune.heyaadi.com";

/// Where the source is.
const REPOSITORY: &str = "https://github.com/AadiXC0DE/Rune";

/// What a page says while it is about a version nobody can install yet.
const NEXT_VERSION: &str =
    "This page describes the next version. For the one the installer gives you, read the";

/// The heading `llms.txt` lists the generated pages under. Everything before
/// it is kept as written.
const LLMS_SECTION: &str = "## Reference pages";

/// The scripts the site serves as byte copies of their source.
pub const SITE_COPIES: &[(&str, &str)] = &[
    ("scripts/install.sh", "site/install.sh"),
    ("scripts/install.ps1", "site/install.ps1"),
];

/// The stylesheet of the documentation pages.
const DOCS_CSS: &str = include_str!("docs.css");

/// The mark: a stave, a thorn and a cursor.
const MARK: &str = "<svg viewBox=\"0 0 32 32\" aria-hidden=\"true\" fill=\"none\" \
     stroke=\"currentColor\" stroke-width=\"3.2\"><path d=\"M8 5V27M8 10L19 16L8 22M21 25.5H27\"/>\
     </svg>";

/// One generated file: where it goes under the repository root, and its bytes.
#[derive(Debug, PartialEq, Eq)]
pub struct Generated {
    /// Path relative to the repository root, with `/` separators.
    pub path: String,
    /// The file's contents.
    pub bytes: Vec<u8>,
}

/// One piece of a page.
#[derive(Debug, PartialEq, Eq)]
enum Block {
    /// A heading of level 1 to 3.
    Heading(u8, String),
    /// A paragraph; backtick spans become code.
    Para(String),
    /// Preformatted text, shown as written.
    Code(String),
    /// A bulleted list; backtick spans become code.
    List(Vec<String>),
    /// A table with a header row; backtick spans become code.
    Table(Vec<String>, Vec<Vec<String>>),
}

/// A table's header row.
fn heads(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

/// One page of the documentation.
struct Page {
    /// File name under `site/docs/`.
    file: &'static str,
    /// Title, also the link text.
    title: &'static str,
    /// One line on what the page holds.
    summary: &'static str,
    /// The content.
    blocks: Vec<Block>,
}

/// Escapes text for HTML.
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

/// Renders inline text as HTML: escaped, with each backtick span as code.
///
/// An unpaired backtick is kept as a character rather than opening a span
/// that never closes.
pub fn inline(text: &str) -> String {
    let parts: Vec<&str> = text.split('`').collect();
    if parts.len().is_multiple_of(2) {
        return linked(text);
    }
    let mut out = String::new();
    for (index, part) in parts.iter().enumerate() {
        if index % 2 == 1 {
            let _ = write!(out, "<code>{}</code>", escape(part));
        } else {
            out.push_str(&linked(part));
        }
    }
    out
}

/// Renders text without code, each `[title](file)` in it as a link.
fn linked(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some((before, title, target, after)) = next_link(rest) {
        out.push_str(&escape(before));
        let _ = write!(out, "<a href=\"{}\">{}</a>", escape(target), escape(title));
        rest = after;
    }
    out.push_str(&escape(rest));
    out
}

/// The first link of a text, with what stands before and after it. Only a page of this
/// site or a whole address is one, so that no other brackets are taken for a link.
fn next_link(text: &str) -> Option<(&str, &str, &str, &str)> {
    let (left, right) = text.split_once("](")?;
    let (before, title) = left.rsplit_once('[')?;
    let (target, after) = right.split_once(')')?;
    let page = target.split('#').next().unwrap_or(target);
    let is_page = Path::new(page)
        .extension()
        .is_some_and(|kind| kind == "html");
    (is_page || target.starts_with("https://")).then_some((before, title, target, after))
}

/// Returns a string field, or an error naming what was missing.
fn text<'a>(value: &'a Value, field: &str) -> Result<&'a str, String> {
    value
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("the reference has no `{field}` text in {value}"))
}

/// Returns an array field, or an error naming what was missing.
fn items<'a>(value: &'a Value, field: &str) -> Result<&'a [Value], String> {
    value
        .get(field)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| format!("the reference has no `{field}` list"))
}

/// Shows an optional value, or `none`.
fn shown(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => "none".to_owned(),
        Some(Value::String(text)) if text.is_empty() => "none".to_owned(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    }
}

/// Spells a flag with its value, as typed.
fn flag_usage(flag: &Value) -> Result<String, String> {
    let name = text(flag, "name")?;
    Ok(match flag.get("value").and_then(Value::as_str) {
        Some(value) => format!("`{name} <{value}>`"),
        None => format!("`{name}`"),
    })
}

/// The command reference.
fn commands_page(reference: &Value) -> Result<Page, String> {
    let mut blocks = vec![
        Block::Heading(1, "Commands".to_owned()),
        Block::Para(
            "Generated from the command table the parser reads, so every entry here is a \
             command the binary accepts."
                .to_owned(),
        ),
        Block::Heading(2, "Global flags".to_owned()),
        Block::Para("Accepted anywhere on the command line.".to_owned()),
    ];
    let mut rows = Vec::new();
    for flag in items(reference, "global_flags")? {
        rows.push(vec![
            flag_usage(flag)?,
            text(flag, "description")?.to_owned(),
        ]);
    }
    blocks.push(Block::Table(heads(&["Flag", "Description"]), rows));
    let mut group = String::new();
    for command in items(reference, "commands")? {
        let this = text(command, "group")?;
        if this != group {
            this.clone_into(&mut group);
            blocks.push(Block::Heading(2, group.clone()));
        }
        blocks.push(Block::Heading(3, format!("`{}`", text(command, "usage")?)));
        blocks.push(Block::Para(text(command, "summary")?.to_owned()));
        let aliases = items(command, "aliases")?;
        if !aliases.is_empty() {
            let mut list = Vec::new();
            for alias in aliases {
                list.push(format!(
                    "`{}`: {}",
                    text(alias, "name")?,
                    text(alias, "description")?
                ));
            }
            blocks.push(Block::List(list));
        }
        let flags = items(command, "flags")?;
        if !flags.is_empty() {
            let mut rows = Vec::new();
            for flag in flags {
                rows.push(vec![
                    flag_usage(flag)?,
                    text(flag, "description")?.to_owned(),
                ]);
            }
            blocks.push(Block::Table(heads(&["Flag", "Description"]), rows));
        }
        let notes = text(command, "notes")?;
        if !notes.is_empty() {
            blocks.push(Block::Code(notes.to_owned()));
        }
    }
    Ok(Page {
        file: "commands.html",
        title: "Commands",
        summary: "Every command and flag the binary accepts.",
        blocks,
    })
}

/// The settings and limits.
fn configuration_page(reference: &Value) -> Result<Page, String> {
    let mut rows = Vec::new();
    for setting in items(reference, "settings")? {
        let key = text(setting, "key")?;
        let help = text(setting, "help")?;
        if help.trim().is_empty() {
            return Err(format!("the setting `{key}` has no help line"));
        }
        rows.push(vec![
            format!("`{key}`"),
            text(setting, "type")?.to_owned(),
            shown(setting.get("default")),
            match setting.get("env").and_then(Value::as_str) {
                Some(variable) => format!("`{variable}`"),
                None => "none".to_owned(),
            },
            help.to_owned(),
        ]);
    }
    let mut limits = Vec::new();
    for limit in items(reference, "limits")? {
        let range = limit
            .get("range")
            .ok_or_else(|| "a limit has no range".to_owned())?;
        let upper = match range.get("max") {
            Some(Value::Null) | None => "unbounded".to_owned(),
            Some(max) => max.to_string(),
        };
        limits.push(vec![
            format!("`{}`", text(limit, "name")?),
            shown(limit.get("default")),
            text(limit, "unit")?.to_owned(),
            format!("{} to {upper}", shown(range.get("min"))),
            text(limit, "description")?.to_owned(),
        ]);
    }
    Ok(Page {
        file: "configuration.html",
        title: "Configuration",
        summary: "Every setting with its type, default and variable, and every limit.",
        blocks: vec![
            Block::Heading(1, "Configuration".to_owned()),
            Block::Para(
                "Settings are read from the user configuration file, the project's file, \
                 the environment and the command line. `rune config --explain` shows the \
                 value in force and where it came from, and `rune config set <key> <value>` \
                 writes one."
                    .to_owned(),
            ),
            Block::Heading(2, "Settings".to_owned()),
            Block::Table(
                heads(&["Setting", "Type", "Default", "Variable", "Description"]),
                rows,
            ),
            Block::Heading(2, "Limits".to_owned()),
            Block::Para(
                "Every limit takes a count, or `off` to remove it. A hard ceiling still \
                 applies to a limit set to `off`."
                    .to_owned(),
            ),
            Block::Table(
                heads(&["Limit", "Default", "Unit", "Range", "Description"]),
                limits,
            ),
        ],
    })
}

/// One section per provider preset.
fn providers_page(reference: &Value) -> Result<Page, String> {
    let mut blocks = vec![
        Block::Heading(1, "Providers".to_owned()),
        Block::Para(
            "Each preset names an endpoint and the variable its key is read from. \
             `rune connect <name>` connects one; `rune connect` alone chooses from a list. \
             The configuration shown is the smallest file that selects the preset."
                .to_owned(),
        ),
        Block::Heading(2, "Several accounts".to_owned()),
        Block::Para(
            "`--as <name>` keeps a second key at a provider under a name of its own, such as \
             the one from work. It is used like the first: the same protocol, prices and models. \
             `chatgpt` can be signed in to more than once in the same way. An exported key is \
             that of the account without a name."
                .to_owned(),
        ),
        Block::Code("rune connect anthropic --as work\nrune --provider anthropic@work".to_owned()),
        Block::Para(
            "`/model` lists the accounts beside each other, and `rune usage` says what each cost. \
             A project can ask for one in its `.rune.toml`; you are asked once whether it may, \
             and it can bring neither a key nor an address."
                .to_owned(),
        ),
        Block::Code("account = \"anthropic@work\"".to_owned()),
    ];
    for preset in items(reference, "presets")? {
        let name = text(preset, "name")?;
        blocks.push(Block::Heading(2, name.to_owned()));
        blocks.push(Block::Para(format!(
            "You need {}. Dialect: `{}`. {}.",
            text(preset, "label")?,
            text(preset, "dialect")?,
            text(preset, "notes")?
        )));
        blocks.push(Block::Code(format!("rune connect {name}")));
        let mut facts = Vec::new();
        match preset.get("base_url").and_then(Value::as_str) {
            Some(url) => facts.push(format!("Endpoint: `{url}`.")),
            None => facts.push("Endpoint: none built in; set `base_url`.".to_owned()),
        }
        if let Some(variable) = preset.get("key_variable").and_then(Value::as_str) {
            facts.push(format!("Key variable: `{variable}`."));
        }
        if let Some(model) = preset.get("default_model").and_then(Value::as_str) {
            facts.push(format!("Starts on: `{model}`, until you choose a model."));
        }
        if preset.get("anonymous").and_then(Value::as_bool) == Some(true) {
            facts.push("No key: the server is reached on this machine only.".to_owned());
        }
        blocks.push(Block::List(facts));
        blocks.push(Block::Code(text(preset, "config")?.to_owned()));
    }
    Ok(Page {
        file: "providers.html",
        title: "Providers",
        summary: "How to connect each provider preset.",
        blocks,
    })
}

/// The default key bindings.
fn keys_page(reference: &Value) -> Result<Page, String> {
    let mut rows = Vec::new();
    for key in items(reference, "keys")? {
        let defaults: Vec<String> = items(key, "default")?
            .iter()
            .filter_map(Value::as_str)
            .map(|key| format!("`{key}`"))
            .collect();
        rows.push(vec![
            format!("`{}`", text(key, "action")?),
            text(key, "context")?.to_owned(),
            if defaults.is_empty() {
                "none".to_owned()
            } else {
                defaults.join(", ")
            },
            text(key, "summary")?.to_owned(),
        ]);
    }
    Ok(Page {
        file: "keys.html",
        title: "Key bindings",
        summary: "Every action and the keys it has by default.",
        blocks: vec![
            Block::Heading(1, "Key bindings".to_owned()),
            Block::Para(
                "The keys each action has when the key file does not name it. `rune keys` \
                 lists the bindings in force."
                    .to_owned(),
            ),
            Block::Table(heads(&["Action", "Where", "Keys", "Does"]), rows),
        ],
    })
}

/// What somebody types into a search field when something does not work, and the answer.
const COMPLAINTS: [(&str, &str); 7] = [
    (
        "`rune`: command not found, or not recognized",
        "Open a new terminal: the installer changed `PATH` for new ones. If it is still not \
         found, run the installer again and read its last lines, which name the folder.",
    ),
    (
        "401, or the provider refused the key",
        "`/connect NAME` in a session, or `rune connect NAME` in a shell, takes another key. \
         The line names the variable when the key came from one.",
    ),
    (
        "429, a limit or no credit",
        "`/model` goes on with the same conversation at another provider you have connected. \
         A short limit is waited out.",
    ),
    (
        "It forgot my model",
        "A flag or a `RUNE_*` variable comes before what was chosen. `rune config --explain` \
         says where each value is from.",
    ),
    (
        "My conversation is gone",
        "`rune -c` looks in this folder only. `rune sessions --all` lists those of every folder.",
    ),
    (
        "It asks about a command each time, or never",
        "`rune permissions --explain shell:'git push'` names the rule that decided. \
         `/permissions` shows the mode and your rules.",
    ),
    (
        "It does not start, or ends at once",
        "`rune doctor` checks this machine. After a crash `last-crash.txt` in the state folder \
         says what happened.",
    ),
];

/// Every doctor check.
fn troubleshooting_page(reference: &Value) -> Result<Page, String> {
    let mut rows = Vec::new();
    for check in items(reference, "doctor")? {
        rows.push(vec![
            text(check, "check")?.to_owned(),
            text(check, "looks_at")?.to_owned(),
            text(check, "fix")?.to_owned(),
        ]);
    }
    Ok(Page {
        file: "troubleshooting.html",
        title: "Troubleshooting",
        summary: "What `rune doctor` checks and how to fix each problem.",
        blocks: vec![
            Block::Heading(1, "Troubleshooting".to_owned()),
            Block::Para("What people come here with, and what to do about it.".to_owned()),
            Block::Table(
                heads(&["What you see", "What to do"]),
                COMPLAINTS
                    .iter()
                    .map(|(seen, does)| vec![(*seen).to_owned(), (*does).to_owned()])
                    .collect(),
            ),
            Block::Heading(2, "What rune doctor checks".to_owned()),
            Block::Para(
                "`rune doctor` runs these checks in this order and prints `ok`, `warning`, \
                 `problem` or `skipped` for each, with a fix for anything wrong."
                    .to_owned(),
            ),
            Block::Table(heads(&["Check", "Looks at", "Fix"]), rows),
        ],
    })
}

/// Formats a share as a percentage, or `n/a`.
fn percent(value: Option<&Value>) -> String {
    value.and_then(Value::as_f64).map_or_else(
        || "n/a".to_owned(),
        |share| format!("{:.1}%", share * 100.0),
    )
}

/// Formats a number with two decimals, or `n/a`.
fn decimal(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_f64)
        .map_or_else(|| "n/a".to_owned(), |number| format!("{number:.2}"))
}

/// The published benchmark reports, one table per run, or none while no report
/// is published.
fn benchmarks_page(root: &Path) -> Result<Option<Page>, String> {
    let published = root.join("bench").join("published");
    let mut runs: Vec<PathBuf> = match std::fs::read_dir(&published) {
        Ok(entries) => entries
            .filter_map(Result::ok)
            .map(|entry| entry.path().join("report.json"))
            .filter(|path| path.is_file())
            .collect(),
        Err(_) => Vec::new(),
    };
    runs.sort();
    if runs.is_empty() {
        return Ok(None);
    }
    let mut blocks = vec![Block::Heading(1, "Benchmarks".to_owned())];
    for path in runs {
        let shown_path = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let report: Value = std::fs::read_to_string(&path)
            .map_err(|err| format!("could not read {shown_path}: {err}"))
            .and_then(|body| {
                serde_json::from_str(&body)
                    .map_err(|err| format!("{shown_path} is not valid JSON: {err}"))
            })?;
        let run = path
            .parent()
            .and_then(Path::file_name)
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        blocks.push(Block::Heading(2, run));
        if let Some(models) = report
            .get("header")
            .and_then(|header| header.get("models"))
            .and_then(Value::as_array)
        {
            let models: Vec<&str> = models.iter().filter_map(Value::as_str).collect();
            blocks.push(Block::Para(format!("Models: {}.", models.join(", "))));
        }
        let mut rows = Vec::new();
        for harness in items(&report, "harnesses").map_err(|err| format!("{shown_path}: {err}"))? {
            rows.push(vec![
                text(harness, "harness")?.to_owned(),
                shown(harness.get("runs")),
                percent(harness.get("pass_at_1")),
                percent(harness.get("verify_rate")),
                decimal(harness.get("cost_per_solved")),
                decimal(harness.get("median_wall_s")),
            ]);
        }
        blocks.push(Block::Table(
            heads(&[
                "Harness",
                "Runs",
                "Pass@1",
                "Verify passed",
                "Cost per solved (USD)",
                "Median wall (s)",
            ]),
            rows,
        ));
        blocks.push(Block::Para(format!("Source: `{shown_path}`.")));
    }
    Ok(Some(Page {
        file: "benchmarks.html",
        title: "Benchmarks",
        summary: "Published benchmark results.",
        blocks,
    }))
}

/// Pages written by hand in `site/pages/`, after the generated ones.
const WRITTEN: &[(&str, &str, &str, &str)] = &[
    (
        "embedding.html",
        "Embedding",
        "Running Rune inside other programs: commands, the protocol, Python, Node, Rust and C.",
        "embedding.md",
    ),
    (
        "apps.html",
        "Apps and editors",
        "Rune inside T3 Code, Paseo and Zed: setting it up, and what each of them shows.",
        "apps.md",
    ),
    (
        "use-cases.html",
        "Use cases",
        "What Rune is used for, each with a working example.",
        "use-cases.md",
    ),
    (
        "trust.html",
        "Trust",
        "What runs, what is sent and what is kept before you are asked, and how to turn it off.",
        "trust.md",
    ),
    (
        "network.html",
        "Network",
        "Every host Rune can contact, when, what it sends, and how to turn it off.",
        "network.md",
    ),
];

/// Reads one hand-written page.
fn written_page(
    root: &Path,
    (file, title, summary, source): (&'static str, &'static str, &'static str, &str),
) -> Result<Page, String> {
    let path = root.join("site").join("pages").join(source);
    let text = std::fs::read_to_string(&path)
        .map_err(|err| format!("could not read site/pages/{source}: {err}"))?
        .replace("\r\n", "\n");
    Ok(Page {
        file,
        title,
        summary,
        blocks: markdown_blocks(&text),
    })
}

/// Reads the small part of Markdown the hand-written pages use: `#` to `###`
/// headings, fenced code, `- ` lists, tables with a header and a rule, and
/// paragraphs of consecutive lines.
fn markdown_blocks(text: &str) -> Vec<Block> {
    fn cells(line: &str) -> Vec<String> {
        line.trim()
            .trim_matches('|')
            .split('|')
            .map(|cell| cell.trim().to_owned())
            .collect()
    }
    let mut blocks = Vec::new();
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        if line.trim().is_empty() {
            continue;
        }
        if line.starts_with("```") {
            let mut code = Vec::new();
            for next in lines.by_ref() {
                if next.starts_with("```") {
                    break;
                }
                code.push(next);
            }
            blocks.push(Block::Code(code.join("\n")));
            continue;
        }
        let level = line.chars().take_while(|ch| *ch == '#').count();
        if (1..=3).contains(&level) && line[level..].starts_with(' ') {
            let level = u8::try_from(level).unwrap_or(3);
            blocks.push(Block::Heading(
                level,
                line[usize::from(level)..].trim().to_owned(),
            ));
            continue;
        }
        if line.starts_with('|') {
            let header = cells(line);
            // The rule under the header.
            lines.next();
            let mut rows = Vec::new();
            while let Some(row) = lines.next_if(|next| next.starts_with('|')) {
                rows.push(cells(row));
            }
            blocks.push(Block::Table(header, rows));
            continue;
        }
        if let Some(first) = line.strip_prefix("- ") {
            let mut items = vec![first.to_owned()];
            while let Some(next) =
                lines.next_if(|next| !next.trim().is_empty() && !next.starts_with("```"))
            {
                match next.strip_prefix("- ") {
                    Some(item) => items.push(item.to_owned()),
                    None => {
                        if let Some(last) = items.last_mut() {
                            last.push(' ');
                            last.push_str(next.trim());
                        }
                    }
                }
            }
            blocks.push(Block::List(items));
            continue;
        }
        let mut paragraph = line.trim().to_owned();
        while let Some(next) = lines.next_if(|next| {
            !next.trim().is_empty()
                && !next.starts_with('#')
                && !next.starts_with("```")
                && !next.starts_with('|')
                && !next.starts_with("- ")
        }) {
            paragraph.push(' ');
            paragraph.push_str(next.trim());
        }
        blocks.push(Block::Para(paragraph));
    }
    blocks
}

/// The release the README sends its readers to while it describes the next
/// version, or none once it describes the released one.
///
/// `scripts/front_page.py` writes the line and takes it out, so the README, the
/// landing page and these pages say the same.
fn released_before(root: &Path) -> Result<Option<String>, String> {
    let readme = std::fs::read_to_string(root.join("README.md"))
        .map_err(|err| format!("could not read README.md: {err}"))?;
    Ok(readme
        .split_once("<!-- next version -->")
        .and_then(|(_, rest)| rest.split_once("/blob/v"))
        .and_then(|(_, rest)| rest.split_once('/'))
        .map(|(version, _)| version.to_owned()))
}

/// The page that lists the others.
fn index_page(pages: &[Page], version: &str) -> Page {
    let list = pages
        .iter()
        .map(|page| format!("[{}]({}): {}", page.title, page.file, page.summary))
        .collect();
    Page {
        file: "index.html",
        title: "Documentation",
        summary: "Reference pages generated from the binary, and guides.",
        blocks: vec![
            Block::Heading(1, "Documentation".to_owned()),
            Block::Para(format!(
                "The reference pages are generated from `rune reference --json` of {version}, \
                 so they describe what the binary does. The guides are written by hand in \
                 `site/pages`."
            )),
            Block::List(list),
        ],
    }
}

/// Renders a list item, turning a leading `[title](file)` into a link.
fn list_item_html(item: &str) -> String {
    if let Some(rest) = item.strip_prefix('[')
        && let Some((title, rest)) = rest.split_once("](")
        && let Some((target, rest)) = rest.split_once(')')
    {
        return format!(
            "<a href=\"{}\">{}</a>{}",
            escape(target),
            escape(title),
            inline(rest)
        );
    }
    inline(item)
}

/// How the other pages link to a page: the overview is the folder itself.
fn link_to(file: &str) -> &str {
    if file == "index.html" { "./" } else { file }
}

/// The address of a page, the same in its canonical link and in the sitemap.
fn address(file: &str) -> String {
    format!("{SITE_URL}/docs/{}", link_to(file).trim_start_matches("./"))
}

/// Gives each heading of a page an id of its own.
#[derive(Default)]
struct Anchors(Vec<String>);

impl Anchors {
    fn of(&mut self, heading: &str) -> String {
        let mut id = String::new();
        for character in heading.to_lowercase().chars() {
            if character.is_alphanumeric() {
                id.push(character);
            } else if !id.is_empty() && !id.ends_with('-') {
                id.push('-');
            }
        }
        let id = id.trim_end_matches('-').to_owned();
        let same = self.0.iter().filter(|other| **other == id).count();
        self.0.push(id.clone());
        if same == 0 {
            id
        } else {
            format!("{id}-{}", same.saturating_add(1))
        }
    }
}

/// The head of a page: what a search engine and a shared link show of it.
fn head_html(page: &Page) -> String {
    let title = if page.file == "index.html" {
        "Rune documentation".to_owned()
    } else {
        format!("{} - Rune docs", page.title)
    };
    let title = escape(&title);
    let summary = escape(&page.summary.replace('`', ""));
    let url = address(page.file);
    let crumb = serde_json::json!({
        "@context": "https://schema.org",
        "@type": "BreadcrumbList",
        "itemListElement": [
            {"@type": "ListItem", "position": 1, "name": "Rune", "item": format!("{SITE_URL}/")},
            {"@type": "ListItem", "position": 2, "name": "Docs", "item": address("index.html")},
            {"@type": "ListItem", "position": 3, "name": page.title, "item": url},
        ],
    });
    format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <title>{title}</title>\n\
         <meta name=\"description\" content=\"{summary}\">\n\
         <link rel=\"canonical\" href=\"{url}\">\n\
         <meta property=\"og:type\" content=\"article\">\n\
         <meta property=\"og:site_name\" content=\"Rune\">\n\
         <meta property=\"og:title\" content=\"{title}\">\n\
         <meta property=\"og:description\" content=\"{summary}\">\n\
         <meta property=\"og:url\" content=\"{url}\">\n\
         <meta property=\"og:image\" content=\"{SITE_URL}/og.png\">\n\
         <meta name=\"twitter:card\" content=\"summary_large_image\">\n\
         <link rel=\"icon\" href=\"../favicon.svg\" type=\"image/svg+xml\">\n\
         <link rel=\"preload\" href=\"../fonts/geologica.woff2\" as=\"font\" type=\"font/woff2\" crossorigin>\n\
         <link rel=\"stylesheet\" href=\"docs.css\">\n\
         <script type=\"application/ld+json\">{}</script>\n</head>\n",
        crumb.to_string().replace("</", "<\\/")
    )
}

/// Renders a page as HTML with the site's header.
///
/// `released` is the release to name when the page is about a later version.
fn page_html(page: &Page, pages: &[(&str, &str)], released: Option<&str>) -> String {
    let mut out = String::new();
    out.push_str(&head_html(page));
    out.push_str("<body>\n\n<header class=\"top\">\n  <div class=\"wrap\">\n");
    let _ = writeln!(
        out,
        "    <a class=\"brand\" href=\"/\" aria-label=\"Rune home\">{MARK} Rune</a>"
    );
    let _ = writeln!(
        out,
        "    <nav aria-label=\"Main\">\n      <a class=\"far\" href=\"/#demo\">Demo</a>\n      \
         <a class=\"far\" href=\"/#features\">Features</a>\n      \
         <a href=\"../benchmarks.html\">Benchmarks</a>\n      \
         <a href=\"./\" aria-current=\"true\">Docs</a>\n      \
         <a href=\"{REPOSITORY}\">GitHub</a>\n    </nav>\n  </div>\n</header>\n"
    );
    out.push_str(
        "<div class=\"wrap docs\">\n<nav class=\"pages\" aria-label=\"Documentation\">\n<ul>\n",
    );
    for (file, title) in pages {
        if *file != page.file {
            let _ = writeln!(
                out,
                "  <li><a href=\"{}\">{}</a></li>",
                link_to(file),
                escape(title)
            );
            continue;
        }
        let _ = writeln!(
            out,
            "  <li><a href=\"{}\" aria-current=\"page\">{}</a>",
            link_to(file),
            escape(title)
        );
        let mut anchors = Anchors::default();
        let parts: Vec<String> = page
            .blocks
            .iter()
            .filter_map(|block| match block {
                Block::Heading(level, text) => {
                    let id = anchors.of(text);
                    (*level == 2)
                        .then(|| format!("    <li><a href=\"#{id}\">{}</a></li>\n", inline(text)))
                }
                _ => None,
            })
            .collect();
        if !parts.is_empty() {
            let _ = write!(out, "  <ul>\n{}  </ul>", parts.concat());
        }
        out.push_str("</li>\n");
    }
    out.push_str("</ul>\n</nav>\n\n<main>\n");
    let mut anchors = Anchors::default();
    if let Some(version) = released {
        let _ = writeln!(
            out,
            "<p>{NEXT_VERSION} <a href=\"{REPOSITORY}/blob/v{version}/REFERENCE.md\">reference of \
             v{version}</a>.</p>"
        );
    }
    for block in &page.blocks {
        match block {
            Block::Heading(1, text) => {
                anchors.of(text);
                let _ = writeln!(out, "<h1>{}</h1>", inline(text));
            }
            Block::Heading(level, text) => {
                let id = anchors.of(text);
                let _ = writeln!(
                    out,
                    "<h{level} id=\"{id}\"><a href=\"#{id}\">{}</a></h{level}>",
                    inline(text)
                );
            }
            Block::Para(text) => {
                let _ = writeln!(out, "<p>{}</p>", inline(text));
            }
            Block::Code(text) => {
                let _ = writeln!(out, "<pre>{}</pre>", escape(text.trim_end()));
            }
            Block::List(items) => {
                out.push_str("<ul>\n");
                for item in items {
                    let _ = writeln!(out, "  <li>{}</li>", list_item_html(item));
                }
                out.push_str("</ul>\n");
            }
            Block::Table(header, rows) => {
                out.push_str("<div class=\"table\"><table>\n<thead><tr>");
                for cell in header {
                    let _ = write!(out, "<th>{}</th>", escape(cell));
                }
                out.push_str("</tr></thead>\n<tbody>\n");
                for row in rows {
                    out.push_str("<tr>");
                    for cell in row {
                        let _ = write!(out, "<td>{}</td>", inline(cell));
                    }
                    out.push_str("</tr>\n");
                }
                out.push_str("</tbody>\n</table></div>\n");
            }
        }
    }
    out.push_str("</main>\n</div>\n\n</body>\n</html>\n");
    out
}

/// Renders a page as plain text, for `llms-full.txt`.
fn page_text(page: &Page) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "<!-- {SITE_URL}/docs/{} -->\n", page.file);
    for block in &page.blocks {
        match block {
            Block::Heading(level, text) => {
                let _ = writeln!(out, "{} {text}\n", "#".repeat(usize::from(*level)));
            }
            Block::Para(text) => {
                let _ = writeln!(out, "{text}\n");
            }
            Block::Code(text) => {
                let _ = writeln!(out, "```text\n{}\n```\n", text.trim_end());
            }
            Block::List(items) => {
                for item in items {
                    let _ = writeln!(out, "- {item}");
                }
                out.push('\n');
            }
            Block::Table(header, rows) => {
                let _ = writeln!(out, "| {} |", header.join(" | "));
                let _ = writeln!(out, "|{}", "---|".repeat(header.len()));
                for row in rows {
                    let cells: Vec<String> =
                        row.iter().map(|cell| cell.replace('|', "\\|")).collect();
                    let _ = writeln!(out, "| {} |", cells.join(" | "));
                }
                out.push('\n');
            }
        }
    }
    out
}

/// Rewrites `llms.txt`: the text before the generated section as written, then
/// one link per page.
fn llms_index(current: &str, pages: &[Page]) -> String {
    let kept = current
        .split_once(&format!("\n{LLMS_SECTION}\n"))
        .map_or(current, |(before, _)| before)
        .trim_end();
    let mut out = format!("{kept}\n\n{LLMS_SECTION}\n\n");
    for page in pages {
        let _ = writeln!(
            out,
            "- [{}]({}): {}",
            page.title,
            address(page.file),
            page.summary.replace('`', "")
        );
    }
    let _ = writeln!(
        out,
        "- [Everything in one file]({SITE_URL}/llms-full.txt): The plain text of every page above."
    );
    out
}

/// Lists the home page and every documentation page.
fn sitemap(pages: &[Page]) -> String {
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n",
    );
    // Written by hand, beside the generated ones.
    for page in ["", "benchmarks.html"] {
        let _ = writeln!(out, "  <url>\n    <loc>{SITE_URL}/{page}</loc>\n  </url>");
    }
    for page in pages {
        let _ = writeln!(
            out,
            "  <url>\n    <loc>{}</loc>\n  </url>",
            address(page.file)
        );
    }
    out.push_str("</urlset>\n");
    out
}

/// Generates every site file from the reference and the repository at `root`.
///
/// Nothing is written; the caller decides whether to write or compare. The
/// output depends only on its inputs, in a fixed order, and carries no date.
pub fn generate(root: &Path, reference: &Value) -> Result<Vec<Generated>, String> {
    let released = released_before(root)?;
    // Until it is released a build carries the number of the release before it.
    let version = match released {
        Some(_) => "the development version".to_owned(),
        None => format!("rune {}", text(reference, "version")?),
    };
    let mut pages = vec![
        commands_page(reference)?,
        configuration_page(reference)?,
        providers_page(reference)?,
        keys_page(reference)?,
        troubleshooting_page(reference)?,
    ];
    pages.extend(benchmarks_page(root)?);
    for written in WRITTEN {
        pages.push(written_page(root, *written)?);
    }
    pages.insert(0, index_page(&pages, &version));
    let nav: Vec<(&str, &str)> = pages.iter().map(|page| (page.file, page.title)).collect();

    let mut files = Vec::new();
    for page in &pages {
        files.push(Generated {
            path: format!("site/docs/{}", page.file),
            bytes: page_html(page, &nav, released.as_deref()).into_bytes(),
        });
    }
    files.push(Generated {
        path: "site/docs/docs.css".to_owned(),
        bytes: DOCS_CSS.as_bytes().to_vec(),
    });
    let current = std::fs::read_to_string(root.join("site").join("llms.txt"))
        .map_err(|err| format!("could not read site/llms.txt: {err}"))?
        .replace("\r\n", "\n");
    files.push(Generated {
        path: "site/llms.txt".to_owned(),
        bytes: llms_index(&current, &pages).into_bytes(),
    });
    let mut full = String::new();
    if let Some(version) = &released {
        let _ = writeln!(
            full,
            "{NEXT_VERSION} reference of v{version}: {REPOSITORY}/blob/v{version}/REFERENCE.md\n"
        );
    }
    full.extend(pages.iter().map(page_text));
    files.push(Generated {
        path: "site/llms-full.txt".to_owned(),
        bytes: full.into_bytes(),
    });
    files.push(Generated {
        path: "site/sitemap.xml".to_owned(),
        bytes: sitemap(&pages).into_bytes(),
    });
    for (source, copy) in SITE_COPIES {
        let bytes = std::fs::read(root.join(source))
            .map_err(|err| format!("could not read {source}: {err}"))?;
        files.push(Generated {
            path: (*copy).to_owned(),
            bytes,
        });
    }
    Ok(files)
}

/// Builds the binary and returns its `rune reference --json`.
///
/// The binary runs with an empty home and no configuration, so the defaults it
/// reports are the defaults, not this machine's settings.
pub fn reference_json(root: &Path, target: &Path) -> Result<Value, String> {
    let status = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned()))
        .args(["build", "--quiet", "-p", "rune"])
        .current_dir(root)
        .status()
        .map_err(|err| format!("could not run cargo build: {err}"))?;
    if !status.success() {
        return Err("cargo build -p rune failed".to_owned());
    }
    let binary = target
        .join("debug")
        .join(if cfg!(windows) { "rune.exe" } else { "rune" });
    let home = std::env::temp_dir().join(format!("rune-site-{}", std::process::id()));
    std::fs::create_dir_all(&home)
        .map_err(|err| format!("could not create {}: {err}", home.display()))?;
    let mut command = Command::new(&binary);
    command
        .args(["reference", "--json"])
        .env_clear()
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("RUNE_HOME", &home)
        .env("XDG_CONFIG_HOME", &home)
        .env("XDG_STATE_HOME", &home)
        .env("XDG_DATA_HOME", &home)
        .env("APPDATA", &home)
        .env("LOCALAPPDATA", &home);
    for name in ["SystemRoot", "windir"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    let output = command
        .output()
        .map_err(|err| format!("could not run {}: {err}", binary.display()));
    let _ = std::fs::remove_dir_all(&home);
    let output = output?;
    if !output.status.success() {
        return Err(format!(
            "rune reference --json failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|err| format!("rune reference --json printed something other than JSON: {err}"))
}

/// Writes the generated files, and removes any page under `site/docs/` that is
/// no longer generated.
pub fn write(root: &Path, files: &[Generated]) -> Result<(), String> {
    let docs = root.join("site").join("docs");
    std::fs::create_dir_all(&docs)
        .map_err(|err| format!("could not create {}: {err}", docs.display()))?;
    for stale in stale_pages(root, files) {
        std::fs::remove_file(root.join(&stale))
            .map_err(|err| format!("could not remove {stale}: {err}"))?;
    }
    for file in files {
        let path = root.join(&file.path);
        if std::fs::read(&path).ok().as_deref() == Some(file.bytes.as_slice()) {
            continue;
        }
        std::fs::write(&path, &file.bytes)
            .map_err(|err| format!("could not write {}: {err}", file.path))?;
    }
    Ok(())
}

/// Returns text with CRLF turned into line feeds, and other bytes unchanged.
///
/// A checkout that converts line endings holds the same text, so it is not a
/// stale page.
fn line_feeds(bytes: Vec<u8>) -> Vec<u8> {
    match String::from_utf8(bytes) {
        Ok(text) => text.replace("\r\n", "\n").into_bytes(),
        Err(err) => err.into_bytes(),
    }
}

/// Returns files under `site/docs/` that the generator does not produce.
fn stale_pages(root: &Path, files: &[Generated]) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(root.join("site").join("docs")) else {
        return Vec::new();
    };
    let mut stale: Vec<String> = entries
        .filter_map(Result::ok)
        .map(|entry| format!("site/docs/{}", entry.file_name().to_string_lossy()))
        .filter(|path| !files.iter().any(|file| &file.path == path))
        .collect();
    stale.sort();
    stale
}

/// Fails, naming the first, when a committed file differs from what the
/// generator produces, or when a page is committed that it no longer makes.
pub fn verify(root: &Path, files: &[Generated]) -> Result<(), String> {
    let regenerate = "run cargo xtask site and commit the result";
    for file in files {
        let committed = std::fs::read(root.join(&file.path)).ok().map(line_feeds);
        if committed != Some(line_feeds(file.bytes.clone())) {
            return Err(format!("{} is stale; {regenerate}", file.path));
        }
    }
    if let Some(stale) = stale_pages(root, files).first() {
        return Err(format!("{stale} is no longer generated; {regenerate}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::panic)]

    use super::*;

    /// A reference with one entry in every section.
    fn reference() -> Value {
        serde_json::json!({
            "version": "9.9.9",
            "commands": [{
                "name": "copy",
                "group": "Run",
                "usage": "rune copy <path>",
                "summary": "Copy <path> & keep `it`",
                "aliases": [{"name": "cp", "description": "Same as `rune copy`."}],
                "flags": [{"name": "--to", "value": "dir", "description": "Where to copy."}],
                "notes": "",
            }],
            "global_flags": [{"name": "--json", "value": null, "description": "Emit JSON."}],
            "settings": [{
                "key": "model",
                "type": "string",
                "default": "",
                "help": "Model used for the active provider.",
                "env": "RUNE_MODEL",
            }],
            "limits": [{
                "name": "max_steps",
                "default": 100,
                "unit": "steps",
                "range": {"min": 1, "max": null},
                "description": "Steps in one turn.",
            }],
            "keys": [{
                "action": "submit",
                "default": ["enter"],
                "context": "editor",
                "summary": "send the draft",
            }],
            "presets": [{
                "name": "example",
                "label": "Example API",
                "dialect": "chat_completions",
                "base_url": null,
                "key_variable": "EXAMPLE_API_KEY",
                "anonymous": false,
                "notes": "Gateways; API key",
                "config": "provider = \"example\"\nbase_url = \"<endpoint>\"\n\n[models]\nexample = \"<model id>\"\n",
            }],
            "doctor": [{"check": "git", "looks_at": "git", "fix": "install git"}],
        })
    }

    /// A repository root holding the files the generator reads.
    fn root() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        for (path, body) in [
            (
                "site/llms.txt",
                "# Rune\n\n> One line.\n\n## Website\n\n- [Home](/): Home.\n",
            ),
            ("scripts/install.sh", "#!/bin/sh\necho install\n"),
            (
                "site/pages/embedding.md",
                "# Embedding\n\nRun it `inside` programs.\n",
            ),
            (
                "site/pages/apps.md",
                "# Apps

In an app.
",
            ),
            ("README.md", "# Rune\n"),
            ("site/pages/trust.md", "# Trust\n\nIt asks.\n"),
            ("site/pages/use-cases.md", "# Use cases\n\n- one\n- two\n"),
            ("site/pages/network.md", "# Network\n\nNo telemetry.\n"),
            ("scripts/install.ps1", "Write-Output install\n"),
        ] {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            std::fs::write(path, body).expect("write");
        }
        dir
    }

    /// Returns one generated file's text.
    fn file<'a>(files: &'a [Generated], path: &str) -> &'a str {
        let found = files
            .iter()
            .find(|file| file.path == path)
            .unwrap_or_else(|| panic!("{path} was not generated"));
        std::str::from_utf8(&found.bytes).expect("utf8")
    }

    #[test]
    fn html_is_escaped() {
        assert_eq!(
            inline("a <b> & `c<d>` 'e' \"f\""),
            "a &lt;b&gt; &amp; <code>c&lt;d&gt;</code> &#39;e&#39; &quot;f&quot;"
        );
        // An unpaired backtick is a character, not a span that never closes.
        assert_eq!(inline("a ` b"), "a ` b");
        let root = root();
        let files = generate(root.path(), &reference()).expect("generate");
        let commands = file(&files, "site/docs/commands.html");
        assert!(
            commands.contains("Copy &lt;path&gt; &amp; keep <code>it</code>"),
            "{commands}"
        );
        assert!(!commands.contains("<path>"), "{commands}");
    }

    #[test]
    fn a_link_in_a_sentence_is_one() {
        assert_eq!(
            inline("see [Apps](apps.html#zed), `a[0](x.html)` and [b](https://b.example)"),
            "see <a href=\"apps.html#zed\">Apps</a>, <code>a[0](x.html)</code> and \
             <a href=\"https://b.example\">b</a>"
        );
        // Other brackets are text.
        assert_eq!(inline("f[0](1) and [x](y)"), "f[0](1) and [x](y)");
    }

    #[test]
    fn hand_written_markdown_becomes_page_blocks() {
        let blocks = markdown_blocks(
            "# Title\n\nOne line\nand its continuation.\n\n## Part\n\n\
             | A | B |\n|---|---|\n| `x` | y |\n\n- first\n  wrapped\n- second\n\n\
             ```\ncode line\n  indented\n```\n",
        );
        assert_eq!(
            blocks,
            vec![
                Block::Heading(1, "Title".to_owned()),
                Block::Para("One line and its continuation.".to_owned()),
                Block::Heading(2, "Part".to_owned()),
                Block::Table(
                    heads(&["A", "B"]),
                    vec![vec!["`x`".to_owned(), "y".to_owned()]]
                ),
                Block::List(vec!["first wrapped".to_owned(), "second".to_owned()]),
                Block::Code("code line\n  indented".to_owned()),
            ]
        );
    }

    #[test]
    fn hand_written_pages_are_listed_and_rendered() {
        let root = root();
        let files = generate(root.path(), &reference()).expect("generate");
        let index = file(&files, "site/docs/index.html");
        assert!(index.contains("embedding.html"), "{index}");
        assert!(index.contains("use-cases.html"), "{index}");
        assert!(index.contains("network.html"), "{index}");
        let page = file(&files, "site/docs/embedding.html");
        assert!(page.contains("<code>inside</code>"), "{page}");
        assert!(file(&files, "site/sitemap.xml").contains("/docs/use-cases.html"));
    }

    #[test]
    fn every_heading_can_be_linked_to() {
        let mut anchors = Anchors::default();
        assert_eq!(anchors.of("`rune ask`, once"), "rune-ask-once");
        assert_eq!(anchors.of("Rune ask once"), "rune-ask-once-2");
        let root = root();
        let files = generate(root.path(), &reference()).expect("generate");
        let page = file(&files, "site/docs/providers.html");
        assert!(
            page.contains("<h2 id=\"example\"><a href=\"#example\">"),
            "{page}"
        );
        assert!(page.contains("<li><a href=\"#example\">"), "{page}");
    }

    #[test]
    fn pages_are_deterministic() {
        let first = root();
        let second = root();
        let a = generate(first.path(), &reference()).expect("generate");
        let b = generate(second.path(), &reference()).expect("generate");
        assert_eq!(a, b);
        write(first.path(), &a).expect("write");
        write(second.path(), &b).expect("write");
        for file in &a {
            let left = std::fs::read(first.path().join(&file.path)).expect("first");
            let right = std::fs::read(second.path().join(&file.path)).expect("second");
            assert_eq!(left, right, "{}", file.path);
        }
        // Generating again from what was written changes nothing, llms.txt
        // included: its generated section replaces the previous one.
        let again = generate(first.path(), &reference()).expect("generate");
        assert_eq!(again, a);
        let llms = file(&again, "site/llms.txt");
        assert_eq!(llms.matches(LLMS_SECTION).count(), 1, "{llms}");
        assert!(llms.starts_with("# Rune\n\n> One line."), "{llms}");
    }

    #[test]
    fn every_page_has_the_header_and_a_link_home() {
        let root = root();
        let files = generate(root.path(), &reference()).expect("generate");
        let pages: Vec<&Generated> = files
            .iter()
            .filter(|file| file.path.to_ascii_lowercase().ends_with(".html"))
            .collect();
        assert_eq!(pages.len(), 11);
        for page in pages {
            let html = std::str::from_utf8(&page.bytes).expect("utf8");
            assert!(html.contains("<header class=\"top\">"), "{}", page.path);
            assert!(html.contains("href=\"/\""), "{}", page.path);
            // Data for search engines is no code: a page runs nothing.
            let run = html.replace("<script type=\"application/ld+json\">", "");
            assert!(!run.contains("<script"), "{}", page.path);
            let data = html
                .split_once("ld+json\">")
                .and_then(|(_, rest)| rest.split_once("</script>"))
                .map(|(data, _)| data)
                .expect("data");
            let data: Value = serde_json::from_str(data).expect("JSON");
            let last = &data["itemListElement"][2]["item"];
            assert!(
                html.contains(&format!("rel=\"canonical\" href={last}")),
                "{}",
                page.path
            );
        }
        let sitemap = file(&files, "site/sitemap.xml");
        assert!(sitemap.contains("/docs/providers.html"), "{sitemap}");
        let full = file(&files, "site/llms-full.txt");
        assert!(full.contains("rune connect example"), "{full}");
        // A page that has nothing to show is not offered.
        assert!(
            !files
                .iter()
                .any(|file| file.path == "site/docs/benchmarks.html"),
        );
        assert!(!full.contains("Benchmarks"), "{full}");
    }

    #[test]
    fn pages_of_a_later_version_name_the_release_people_have() {
        let root = root();
        let files = generate(root.path(), &reference()).expect("generate");
        let index = file(&files, "site/docs/index.html");
        assert!(
            index.contains("<code>rune reference --json</code> of rune 9.9.9,"),
            "{index}"
        );
        assert!(!index.contains("next version"), "{index}");

        // The line as `scripts/front_page.py` writes it.
        std::fs::write(
            root.path().join("README.md"),
            "# Rune\n\n<!-- next version -->\n> This page describes the next version. For the \
             one the installer gives you, read the [README of v9.9.8](https://github.com/AadiXC0DE/\
             Rune/blob/v9.9.8/README.md).\n<!-- /next version -->\n",
        )
        .expect("write");
        let files = generate(root.path(), &reference()).expect("generate");
        let index = file(&files, "site/docs/index.html");
        assert!(
            index.contains("<code>rune reference --json</code> of the development version,"),
            "{index}"
        );
        assert!(!index.contains("9.9.9"), "{index}");
        for page in files
            .iter()
            .filter(|file| file.path.starts_with("site/docs/") && file.path.contains(".html"))
        {
            let html = std::str::from_utf8(&page.bytes).expect("utf8");
            assert!(html.contains("blob/v9.9.8/REFERENCE.md"), "{}", page.path);
        }
        assert!(file(&files, "site/llms-full.txt").starts_with("This page describes the next"));
    }

    #[test]
    fn verify_reports_the_stale_file() {
        let root = root();
        let files = generate(root.path(), &reference()).expect("generate");
        write(root.path(), &files).expect("write");
        assert_eq!(verify(root.path(), &files), Ok(()));

        // A checkout with CRLF line endings holds the same pages.
        let keys = root.path().join("site/docs/keys.html");
        let text = std::fs::read_to_string(&keys).expect("read");
        std::fs::write(&keys, text.replace('\n', "\r\n")).expect("write");
        assert_eq!(verify(root.path(), &files), Ok(()));

        std::fs::write(&keys, "edited by hand\n").expect("write");
        assert_eq!(
            verify(root.path(), &files),
            Err(
                "site/docs/keys.html is stale; run cargo xtask site and commit the result"
                    .to_owned()
            )
        );
        write(root.path(), &files).expect("write");
        std::fs::write(root.path().join("site/docs/old.html"), "gone\n").expect("write");
        assert_eq!(
            verify(root.path(), &files),
            Err(
                "site/docs/old.html is no longer generated; run cargo xtask site and commit the result"
                    .to_owned()
            )
        );
        // Writing removes the page that is no longer generated.
        write(root.path(), &files).expect("write");
        assert!(!root.path().join("site/docs/old.html").exists());
        assert_eq!(verify(root.path(), &files), Ok(()));
    }

    #[test]
    fn a_setting_without_help_fails() {
        let mut reference = reference();
        reference["settings"][0]["help"] = Value::from(" ");
        let root = root();
        assert_eq!(
            generate(root.path(), &reference),
            Err("the setting `model` has no help line".to_owned())
        );
    }

    #[test]
    fn a_published_report_that_is_not_json_is_named() {
        let root = root();
        let run = root.path().join("bench/published/2026-11-30-suite");
        std::fs::create_dir_all(&run).expect("dir");
        std::fs::write(run.join("report.json"), "{ not json").expect("write");
        let error = generate(root.path(), &reference()).expect_err("invalid report");
        assert!(
            error.starts_with("bench/published/2026-11-30-suite/report.json is not valid JSON"),
            "{error}"
        );
    }

    #[test]
    fn a_published_report_becomes_a_table() {
        let root = root();
        let run = root.path().join("bench/published/2026-11-30-suite");
        std::fs::create_dir_all(&run).expect("dir");
        let report = serde_json::json!({
            "header": {"models": ["model-a"]},
            "harnesses": [{
                "harness": "rune",
                "runs": 10,
                "pass_at_1": 0.5,
                "verify_rate": 0.6,
                "cost_per_solved": 0.126,
                "median_wall_s": 42.0,
            }],
        });
        std::fs::write(run.join("report.json"), report.to_string()).expect("write");
        let files = generate(root.path(), &reference()).expect("generate");
        let page = file(&files, "site/docs/benchmarks.html");
        assert!(page.contains(">2026-11-30-suite</a></h2>"), "{page}");
        assert!(
            page.contains("<td>50.0%</td><td>60.0%</td><td>0.13</td>"),
            "{page}"
        );
        assert!(!page.contains("No results are published yet."), "{page}");
    }
}

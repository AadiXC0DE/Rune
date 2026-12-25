//! User-defined slash commands.
//!
//! A repository can ship a workflow as a markdown file with a frontmatter block.
//! Running the command expands its body with the arguments the user typed and
//! hands the result to the composer for review: nothing here submits a turn.
//!
//! A project command never shadows a built-in. A conflict is reported rather
//! than resolved, because silently preferring one of two commands with the same
//! name is how a workflow stops being the one that runs.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use camino::{Utf8Path, Utf8PathBuf};
use rune_core::budget::LimitName;
use rune_core::error::{ErrorCode, Result, RuneError};
use serde::{Deserialize, Serialize};

/// Directories searched for commands, relative to a workspace.
pub const WORKSPACE_ROOTS: &[&str] = &[".rune/commands", ".claude/commands"];

/// Directory searched for commands, relative to the config root.
pub const CONFIG_ROOT: &str = "commands";

/// Largest command file accepted.
pub const MAX_COMMAND_BYTES: usize = 64 * 1024;

/// Largest expansion produced from one command.
pub const MAX_EXPANSION_BYTES: usize = 256 * 1024;

/// Built-in command names a user command may not take.
///
/// A conflict is reported rather than resolved: a command that silently replaced
/// a built-in would make the built-in unreachable with no way to notice.
pub const RESERVED: &[&str] = &["help", "quit", "exit", "clear", "compact", "goal", "pin"];

/// Where a command came from.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// Shipped with the harness.
    Builtin,
    /// Declared by the configuration directory.
    User,
    /// Declared inside the workspace.
    Project,
}

impl Origin {
    /// Returns the wire representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::User => "user",
            Self::Project => "project",
        }
    }
}

/// One command.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Command {
    /// Name, without the leading slash.
    pub name: String,
    /// One-line description shown in a listing.
    pub description: String,
    /// Hint for the arguments, shown where completions are offered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub argument_hint: Option<String>,
    /// Body, with the frontmatter removed.
    pub body: String,
    /// Model the turn started by this command runs on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Directives the file declares that are not honoured, each named once.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ignored: Vec<String>,
    /// Where it came from.
    pub origin: Origin,
    /// File it was read from, absent for a built-in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<Utf8PathBuf>,
}

impl Command {
    /// Returns true when this command came from a repository.
    #[must_use]
    pub const fn is_project(&self) -> bool {
        matches!(self.origin, Origin::Project)
    }

    /// Returns the line naming what this command's file declares but is not
    /// honoured, or `None` when nothing was ignored.
    #[must_use]
    pub fn ignored_notice(&self) -> Option<String> {
        (!self.ignored.is_empty())
            .then(|| format!("/{}: ignored {}", self.name, self.ignored.join(", ")))
    }

    /// Expands the body with the arguments the user typed.
    ///
    /// `$ARGUMENTS` becomes every argument joined by a space. `$1` through `$9`
    /// become the positional arguments, and a trailing `:default` in the
    /// placeholder supplies a value when that position is absent. An amount such
    /// as `$20` or `$5.50` is no placeholder, and `\$` is a dollar sign whatever
    /// follows it. `{{name}}`
    /// becomes the value of a `name=value` argument, or the default in
    /// `{{name:default}}`; such arguments are not positional and are left out
    /// of `$ARGUMENTS`. The body is read once, so a value is never expanded
    /// again.
    pub fn expand(&self, arguments: &[String]) -> Result<String> {
        let names = named_placeholders(&self.body);
        let mut named = BTreeMap::new();
        let mut positional: Vec<String> = Vec::with_capacity(arguments.len());
        for argument in arguments {
            match argument.split_once('=') {
                Some((key, value)) if names.contains(key) => {
                    named.insert(key.to_owned(), value.to_owned());
                }
                _ => positional.push(argument.clone()),
            }
        }
        let arguments = positional.as_slice();
        let joined = arguments.join(" ");
        let mut out = String::with_capacity(self.body.len().saturating_add(joined.len()));

        let mut rest = self.body.as_str();
        while let Some(index) = rest.find(['$', '{', '\\']) {
            out.push_str(&rest[..index]);
            rest = &rest[index..];

            if let Some(after) = rest.strip_prefix('\\') {
                let dollar = after.strip_prefix('$');
                out.push(if dollar.is_some() { '$' } else { '\\' });
                rest = dollar.unwrap_or(after);
                continue;
            }

            if rest.starts_with('{') {
                if let Some((name, default, length)) = parse_named(rest) {
                    let value = named
                        .get(name)
                        .map(String::as_str)
                        .filter(|value| !value.is_empty())
                        .or(default);
                    let Some(value) = value else {
                        return Err(RuneError::new(
                            ErrorCode::MissingField,
                            format!("command `/{}` needs argument `{name}`", self.name),
                        )
                        .with_hint(format!(
                            "pass it as `{name}=<value>`, as in `/{} {name}=<value>`",
                            self.name
                        )));
                    };
                    out.push_str(value);
                    rest = &rest[length..];
                } else {
                    out.push('{');
                    rest = &rest[1..];
                }
                continue;
            }

            if let Some(after) = rest.strip_prefix("$ARGUMENTS") {
                out.push_str(&joined);
                rest = after;
                continue;
            }

            // A positional placeholder is `$` then one digit, optionally
            // followed by a default introduced by a colon.
            let mut chars = rest.chars();
            chars.next();
            match chars.next() {
                Some(digit)
                    if digit.is_ascii_digit() && digit != '0' && !goes_on(chars.as_str()) =>
                {
                    let position = usize::try_from(digit.to_digit(10).unwrap_or(0))
                        .unwrap_or(1)
                        .saturating_sub(1);
                    if arguments
                        .get(position)
                        .is_some_and(|value| !value.is_empty())
                    {
                        out.push_str(arguments.get(position).map_or("", String::as_str));
                        // A supplied argument replaces the placeholder and its
                        // default alike, so the suffix is consumed here too.
                        rest = skip_default(&rest[2..]);
                        continue;
                    }
                    match take_default(&rest[2..]) {
                        Some(default) => out.push_str(&default),
                        None => {
                            return Err(RuneError::new(
                                ErrorCode::MissingField,
                                format!(
                                    "command `/{name}` needs argument ${}",
                                    digit,
                                    name = self.name
                                ),
                            )
                            .with_hint(format!(
                                "pass the argument, as in `/{name} <value>`",
                                name = self.name
                            )));
                        }
                    }
                    rest = skip_default(&rest[2..]);
                }
                // A lone dollar sign is not a placeholder, and neither is one
                // followed by something that is not a digit.
                _ => {
                    out.push('$');
                    rest = &rest[1..];
                }
            }
        }
        out.push_str(rest);

        if out.len() > MAX_EXPANSION_BYTES {
            return Err(RuneError::too_large(
                "expansion",
                out.len(),
                MAX_EXPANSION_BYTES,
            ));
        }
        Ok(out)
    }
}

/// Whether `rest`, what follows a digit, goes on with the number: `$20`, `$5.50`
/// and `$1,000` are amounts and not the second, fifth and first argument.
fn goes_on(rest: &str) -> bool {
    rest.strip_prefix(['.', ','])
        .unwrap_or(rest)
        .starts_with(|next: char| next.is_ascii_digit())
}

/// Reads a `{{name}}` or `{{name:default}}` placeholder at the start of
/// `text`: the name, the default, and the placeholder's length in bytes. A
/// name is a letter or `_` followed by letters, digits, `_` or `-`.
fn parse_named(text: &str) -> Option<(&str, Option<&str>, usize)> {
    let inner = text.strip_prefix("{{")?;
    let end = inner.find("}}")?;
    let body = &inner[..end];
    let (name, default) = match body.split_once(':') {
        Some((name, default)) => (name, Some(default)),
        None => (body, None),
    };
    let mut chars = name.chars();
    let valid = chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-');
    if !valid || default.is_some_and(|default| default.contains(['{', '}'])) {
        return None;
    }
    Some((name, default, end.saturating_add(4)))
}

/// A hint built from a body's named placeholders, in the order they first
/// appear: `issue=<value>` for a required one and `[branch=<value>]` for one
/// with a default. `None` when the body names none.
fn named_hint(body: &str) -> Option<String> {
    let mut seen = std::collections::BTreeSet::new();
    let mut parts = Vec::new();
    let mut rest = body;
    while let Some(index) = rest.find("{{") {
        rest = &rest[index..];
        match parse_named(rest) {
            Some((name, default, length)) => {
                if seen.insert(name) {
                    parts.push(if default.is_some() {
                        format!("[{name}=<value>]")
                    } else {
                        format!("{name}=<value>")
                    });
                }
                rest = &rest[length..];
            }
            None => rest = &rest[2..],
        }
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// The names of every `{{name}}` placeholder in a body.
fn named_placeholders(body: &str) -> std::collections::BTreeSet<String> {
    let mut names = std::collections::BTreeSet::new();
    let mut rest = body;
    while let Some(index) = rest.find("{{") {
        rest = &rest[index..];
        match parse_named(rest) {
            Some((name, _, length)) => {
                names.insert(name.to_owned());
                rest = &rest[length..];
            }
            None => rest = &rest[2..],
        }
    }
    names
}

/// Reads a `:default` suffix from the text following a positional placeholder.
///
/// The default runs to the first whitespace, so `$1:main` supplies `main` and
/// `$1:a b` supplies `a` and leaves ` b` in the body.
fn take_default(text: &str) -> Option<String> {
    let rest = text.strip_prefix(':')?;
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let value = &rest[..end];
    if value.is_empty() {
        return None;
    }
    Some(value.to_owned())
}

/// Advances past a `:default` suffix.
fn skip_default(text: &str) -> &str {
    let Some(rest) = text.strip_prefix(':') else {
        return text;
    };
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    &rest[end..]
}

/// A candidate that could not be loaded.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Warning {
    /// File that was refused.
    pub path: Utf8PathBuf,
    /// Why it was refused.
    pub reason: String,
}

/// Outcome of one discovery pass.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Discovery {
    /// Commands that loaded, ordered by name.
    pub commands: Vec<Command>,
    /// Candidates that were refused.
    pub warnings: Vec<Warning>,
}

/// Discovers the commands visible from a workspace.
pub fn discover(workspace: &Utf8Path, config_root: &Utf8Path) -> Result<Discovery> {
    let mut out = Discovery::default();
    let mut seen: BTreeMap<String, Origin> = BTreeMap::new();

    for root in WORKSPACE_ROOTS {
        scan_root(&workspace.join(root), Origin::Project, &mut seen, &mut out);
    }
    scan_root(
        &config_root.join(CONFIG_ROOT),
        Origin::User,
        &mut seen,
        &mut out,
    );

    rune_core::sort::by(&mut out.commands, |left, right| left.name.cmp(&right.name));
    Ok(out)
}

/// Loads every command file under one root.
fn scan_root(
    root: &Utf8Path,
    origin: Origin,
    seen: &mut BTreeMap<String, Origin>,
    out: &mut Discovery,
) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let cap = crate::resolve_limit(LimitName::ListEntries).max(1);

    for entry in entries.flatten().take(cap) {
        let Ok(path) = Utf8PathBuf::from_path_buf(entry.path()) else {
            continue;
        };
        if path.extension().is_none_or(|extension| extension != "md") {
            continue;
        }
        let Some(name) = path.file_stem().map(str::to_owned) else {
            continue;
        };
        load_one(&path, &name, origin, seen, out);
    }
}

/// Loads one command file, recording a warning instead of failing.
///
/// One malformed file must not hide the others, so a refusal is recorded and the
/// scan continues.
fn load_one(
    path: &Utf8Path,
    name: &str,
    origin: Origin,
    seen: &mut BTreeMap<String, Origin>,
    out: &mut Discovery,
) {
    let warn = |reason: String, out: &mut Discovery| {
        out.warnings.push(Warning {
            path: path.to_owned(),
            reason,
        });
    };

    if RESERVED.contains(&name) {
        warn(
            format!("`/{name}` is a built-in command, so this file was skipped"),
            out,
        );
        return;
    }

    let text = match read_command(path) {
        Ok(text) => text,
        Err(reason) => {
            warn(reason, out);
            return;
        }
    };

    let (frontmatter, body) = match split_frontmatter(&text) {
        Ok(parts) => parts,
        Err(reason) => {
            warn(reason, out);
            return;
        }
    };

    // A project command never replaces one already loaded: which of two files
    // with the same name wins would depend on directory order.
    if let Some(existing) = seen.get(name) {
        warn(
            format!(
                "`/{name}` is already declared at the {} level, so this file was skipped",
                existing.as_str()
            ),
            out,
        );
        return;
    }

    let description = frontmatter
        .description
        .filter(|text| !text.trim().is_empty())
        .unwrap_or_else(|| first_line(&body));
    if description.trim().is_empty() {
        warn(String::from("the command has no description"), out);
        return;
    }

    let mut ignored = frontmatter.ignored;
    ignored.extend(body_directives(&body));

    seen.insert(name.to_owned(), origin);
    out.commands.push(Command {
        name: name.to_owned(),
        description: description.trim().to_owned(),
        argument_hint: frontmatter.argument_hint.or_else(|| named_hint(&body)),
        body,
        model: frontmatter.model,
        ignored,
        origin,
        source: Some(path.to_owned()),
    });
}

/// Reads a command file, refusing anything but a regular file within the cap.
///
/// The type is checked before the file is opened, because a device or a pipe
/// has no end: a repository linking a command to `/dev/zero` would fill memory,
/// and one linking to `/dev/stdin` would stall startup. At most one byte past
/// the cap is read, which is what makes an oversized file detectable.
fn read_command(path: &Utf8Path) -> std::result::Result<String, String> {
    use std::io::Read as _;

    let unreadable = |_| String::from("the file could not be read");
    let meta = std::fs::metadata(path).map_err(unreadable)?;
    if !meta.is_file() {
        return Err(String::from("the file is not a regular file"));
    }
    let file = std::fs::File::open(path).map_err(unreadable)?;
    let bound = u64::try_from(MAX_COMMAND_BYTES)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    let mut bytes = Vec::new();
    file.take(bound)
        .read_to_end(&mut bytes)
        .map_err(unreadable)?;
    if bytes.len() > MAX_COMMAND_BYTES {
        return Err(format!("the file is larger than {MAX_COMMAND_BYTES} bytes"));
    }
    rune_core::encoding::text(&bytes, false).ok_or_else(|| String::from(crate::NOT_TEXT))
}

/// Frontmatter fields a command file may declare.
#[derive(Debug, Default)]
struct Frontmatter {
    description: Option<String>,
    argument_hint: Option<String>,
    model: Option<String>,
    ignored: Vec<String>,
}

/// Splits a file into its frontmatter and its body.
///
/// A file with no frontmatter block is accepted whole, so a bare markdown file
/// works as a command.
fn split_frontmatter(text: &str) -> std::result::Result<(Frontmatter, String), String> {
    let (pairs, body) = rune_core::frontmatter::split(text)?;
    Ok((read_frontmatter(pairs), body))
}

/// Reads the frontmatter fields this module understands.
///
/// Only a small set of keys is read. An unknown key is recorded as ignored
/// rather than rejected, so a file written for another tool still loads.
fn read_frontmatter(pairs: Vec<(String, String)>) -> Frontmatter {
    let mut out = Frontmatter::default();
    for (key, value) in pairs {
        match key.as_str() {
            "description" => out.description = Some(value),
            "argument-hint" | "argument_hint" => out.argument_hint = Some(value),
            "model" => {
                let value = value.trim();
                out.model = (!value.is_empty()).then(|| value.to_owned());
            }
            other => {
                let entry = format!("frontmatter key {other}");
                if !out.ignored.contains(&entry) {
                    out.ignored.push(entry);
                }
            }
        }
    }
    out
}

/// Lists the directives in a body that are kept as literal text.
///
/// A `` !`command` `` line and an `@file` reference are never executed or read;
/// they are counted so the listing can say they were ignored.
fn body_directives(body: &str) -> Vec<String> {
    let commands = body.matches("!`").count();
    let mut files = 0usize;
    let mut previous: Option<char> = None;
    let mut chars = body.chars().peekable();
    while let Some(current) = chars.next() {
        if current == '@'
            && previous.is_none_or(char::is_whitespace)
            && chars
                .peek()
                .is_some_and(|next| !next.is_whitespace() && *next != '@')
        {
            files = files.saturating_add(1);
        }
        previous = Some(current);
    }

    let mut out = Vec::new();
    if commands > 0 {
        out.push(format!("!`command` lines ({commands})"));
    }
    if files > 0 {
        out.push(format!("@file references ({files})"));
    }
    out
}

/// Splits typed arguments into words with shell-style quoting.
///
/// Whitespace separates words. Single quotes keep their contents literally;
/// double quotes allow `\"` and `\\` escapes; a backslash outside quotes escapes
/// the next character.
pub fn split_arguments(text: &str) -> Result<Vec<String>> {
    let unterminated = || {
        RuneError::invalid_field("arguments", "unterminated quote")
            .with_hint("close the quote, or escape it with a backslash")
    };
    let mut out = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut chars = text.chars();
    while let Some(current) = chars.next() {
        match current {
            '\'' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(inner) => word.push(inner),
                        None => return Err(unterminated()),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(escaped @ ('"' | '\\')) => word.push(escaped),
                            Some(other) => {
                                word.push('\\');
                                word.push(other);
                            }
                            None => return Err(unterminated()),
                        },
                        Some(inner) => word.push(inner),
                        None => return Err(unterminated()),
                    }
                }
            }
            '\\' => {
                in_word = true;
                if let Some(escaped) = chars.next() {
                    word.push(escaped);
                }
            }
            blank if blank.is_whitespace() => {
                if in_word {
                    out.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            other => {
                in_word = true;
                word.push(other);
            }
        }
    }
    if in_word {
        out.push(word);
    }
    Ok(out)
}

/// Returns the first non-blank line of a body.
fn first_line(body: &str) -> String {
    body.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
        .trim_start_matches('#')
        .trim()
        .to_owned()
}

/// Renders a listing for a terminal.
///
/// A project command is marked, so it is not mistaken for a built-in.
#[must_use]
pub fn render_listing(commands: &[Command]) -> String {
    if commands.is_empty() {
        return "no commands are defined".to_owned();
    }
    let mut out = String::new();
    let width = commands
        .iter()
        .map(|command| command.name.len())
        .max()
        .unwrap_or(0);
    for command in commands {
        let marker = match command.origin {
            Origin::Project => " (project)",
            Origin::User => "",
            Origin::Builtin => " (built-in)",
        };
        // A hint that already carries its own brackets is shown as written.
        let hint = command
            .argument_hint
            .as_ref()
            .map_or(String::new(), |hint| {
                let trimmed = hint.trim();
                if trimmed.starts_with('<') && trimmed.ends_with('>') {
                    format!(" {trimmed}")
                } else {
                    format!(" <{trimmed}>")
                }
            });
        let _ = writeln!(
            out,
            "/{:<width$}{hint}{marker}  {description}",
            command.name,
            description = command.description,
        );
    }
    out.trim_end().to_owned()
}

/// Renders a listing as JSON.
#[must_use]
pub fn to_json(commands: &[Command]) -> serde_json::Value {
    serde_json::Value::Array(
        commands
            .iter()
            .map(|command| {
                serde_json::json!({
                    "name": command.name,
                    "description": command.description,
                    "argument_hint": command.argument_hint,
                    "origin": command.origin.as_str(),
                    "source": command.source,
                })
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

    use super::*;

    fn command(name: &str, body: &str) -> Command {
        Command {
            name: name.to_owned(),
            description: "does a thing".to_owned(),
            argument_hint: None,
            body: body.to_owned(),
            model: None,
            ignored: Vec::new(),
            origin: Origin::Project,
            source: None,
        }
    }

    fn write(root: &Utf8Path, relative: &str, contents: &str) {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, contents).expect("write");
    }

    #[test]
    fn named_placeholders_take_name_value_arguments_and_defaults() {
        let fix = command(
            "fix",
            "Fix {{issue}} on {{branch:main}} in {{file}}; notes: $ARGUMENTS",
        );
        let expanded = fix
            .expand(&[
                "issue=#42".to_owned(),
                "file=src/lib.rs".to_owned(),
                "be".to_owned(),
                "quick".to_owned(),
            ])
            .expect("expanded");
        assert_eq!(expanded, "Fix #42 on main in src/lib.rs; notes: be quick");
        let overridden = fix
            .expand(&[
                "issue=1".to_owned(),
                "branch=dev".to_owned(),
                "file=a".to_owned(),
            ])
            .expect("expanded");
        assert_eq!(overridden, "Fix 1 on dev in a; notes: ");
    }

    #[test]
    fn a_hint_is_built_from_named_placeholders_when_none_is_given() {
        assert_eq!(
            named_hint("Fix {{issue}} on {{branch:main}}, then {{issue}} again"),
            Some("issue=<value> [branch=<value>]".to_owned())
        );
        assert_eq!(named_hint("Fix $1"), None);
    }

    #[test]
    fn a_missing_named_argument_is_refused_with_how_to_pass_it() {
        let err = command("fix", "Fix {{issue}}")
            .expand(&[])
            .expect_err("needs issue");
        assert_eq!(err.code(), ErrorCode::MissingField);
        assert!(err.message().contains("needs argument `issue`"), "{err}");
        assert!(
            err.hint()
                .is_some_and(|hint| hint.contains("issue=<value>")),
            "{err}"
        );
    }

    #[test]
    fn values_and_unknown_braces_are_left_as_written() {
        // A value that looks like a placeholder is not expanded again, an
        // argument whose key is not a placeholder stays positional, and braces
        // that are not a placeholder are kept.
        let expanded = command("say", "{{word}} $1 {not} {{ spaced }} {{a:b{c}}")
            .expand(&["word=$2 {{word}}".to_owned(), "x=y".to_owned()])
            .expect("expanded");
        assert_eq!(expanded, "$2 {{word}} x=y {not} {{ spaced }} {{a:b{c}}");
    }

    #[test]
    fn arguments_are_substituted() {
        let expanded = command("fix", "Fix $ARGUMENTS please.").expand(&["the parser".to_owned()]);
        assert_eq!(expanded.expect("expanded"), "Fix the parser please.");
    }

    #[test]
    fn several_arguments_join_with_a_space() {
        let expanded = command("fix", "$ARGUMENTS")
            .expand(&["one".to_owned(), "two".to_owned()])
            .expect("expanded");
        assert_eq!(expanded, "one two");
    }

    #[test]
    fn a_positional_placeholder_takes_the_matching_argument() {
        let expanded = command("mv", "from $1 to $2")
            .expand(&["a".to_owned(), "b".to_owned()])
            .expect("expanded");
        assert_eq!(expanded, "from a to b");
    }

    #[test]
    fn a_positional_placeholder_falls_back_to_its_default() {
        let expanded = command("branch", "base $1:main now")
            .expand(&[])
            .expect("expanded");
        assert_eq!(expanded, "base main now");
    }

    #[test]
    fn a_given_argument_beats_the_default() {
        let expanded = command("branch", "base $1:main now")
            .expand(&["dev".to_owned()])
            .expect("expanded");
        assert_eq!(expanded, "base dev now");
    }

    #[test]
    fn a_missing_required_argument_names_the_placeholder() {
        let err = command("mv", "from $1 to $2")
            .expand(&["a".to_owned()])
            .expect_err("refused");
        assert_eq!(err.code(), ErrorCode::MissingField);
        assert!(err.message().contains("$2"), "{}", err.message());
        assert!(err.hint().is_some());
    }

    #[test]
    fn an_empty_argument_does_not_satisfy_a_placeholder() {
        let err = command("mv", "$1")
            .expand(&[String::new()])
            .expect_err("refused");
        assert_eq!(err.code(), ErrorCode::MissingField);
    }

    #[test]
    fn a_lone_dollar_sign_is_left_alone() {
        let expanded = command("cost", "it costs $ 5 and a$b")
            .expand(&[])
            .expect("expanded");
        assert_eq!(expanded, "it costs $ 5 and a$b");
    }

    #[test]
    fn a_dollar_before_zero_is_not_a_positional() {
        let expanded = command("zero", "$0 is the program")
            .expand(&[])
            .expect("expanded");
        assert_eq!(expanded, "$0 is the program");
    }

    #[test]
    fn an_amount_is_no_placeholder_and_a_backslash_makes_a_dollar_sign() {
        for (body, wanted) in [
            ("Budget is $20 for $ARGUMENTS", "Budget is $20 for a b"),
            ("Costs $5.50 or $1,000.", "Costs $5.50 or $1,000."),
            ("$1. Then $2, and $2.", "a. Then b, and b."),
            (
                r"\$1 of \$ARGUMENTS for \$5, $1",
                "$1 of $ARGUMENTS for $5, a",
            ),
            (r"C:\dir\$x \n \\ \", r"C:\dir$x \n \\ \"),
        ] {
            let expanded = command("pay", body)
                .expand(&["a".to_owned(), "b".to_owned()])
                .expect("expanded");
            assert_eq!(expanded, wanted, "{body}");
        }
    }

    #[test]
    fn placeholders_and_arguments_mix_in_one_body() {
        let expanded = command("mix", "$1 then $ARGUMENTS then $2:b")
            .expand(&["a".to_owned()])
            .expect("expanded");
        assert_eq!(expanded, "a then a then b");
    }

    #[test]
    fn frontmatter_supplies_the_description_and_hint() {
        let (front, body) = split_frontmatter(
            "---\ndescription: Review a pull request\nargument-hint: <number>\n---\nBody here.\n",
        )
        .expect("split");
        assert_eq!(front.description.as_deref(), Some("Review a pull request"));
        assert_eq!(front.argument_hint.as_deref(), Some("<number>"));
        assert_eq!(body, "Body here.\n");
    }

    #[test]
    fn a_file_without_frontmatter_loads_whole() {
        let (front, body) = split_frontmatter("Just a body.\n").expect("split");
        assert!(front.description.is_none());
        assert_eq!(body, "Just a body.\n");
    }

    #[test]
    fn an_unclosed_frontmatter_block_is_refused() {
        let err = split_frontmatter("---\ndescription: x\nBody").expect_err("refused");
        assert!(err.contains("never closed"), "{err}");
    }

    #[test]
    fn a_frontmatter_line_that_is_not_a_pair_is_refused() {
        let err = split_frontmatter("---\njust words\n---\nBody").expect_err("refused");
        assert!(err.contains("key: value"), "{err}");
    }

    #[test]
    fn an_unknown_frontmatter_key_is_ignored() {
        let (front, _) = split_frontmatter("---\nunknown: value\n---\nBody").expect("split");
        assert!(front.description.is_none());
    }

    #[test]
    fn quoted_frontmatter_values_lose_their_quotes() {
        let (front, _) =
            split_frontmatter("---\ndescription: \"quoted text\"\n---\n").expect("split");
        assert_eq!(front.description.as_deref(), Some("quoted text"));
    }

    #[test]
    fn a_project_command_is_discovered_and_marked() {
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        write(
            root,
            ".rune/commands/fix.md",
            "---\ndescription: Fix it\n---\nBody",
        );

        let discovery = discover(root, root).expect("discovered");
        assert_eq!(discovery.commands.len(), 1);
        let command = &discovery.commands[0];
        assert_eq!(command.name, "fix");
        assert!(command.is_project());
        assert!(render_listing(&discovery.commands).contains("(project)"));
    }

    #[test]
    fn a_config_root_command_is_discovered() {
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let config = root.join("config");
        write(
            &config,
            "commands/deploy.md",
            "---\ndescription: Deploy\n---\nBody",
        );

        let discovery = discover(root, &config).expect("discovered");
        assert_eq!(discovery.commands.len(), 1);
        assert_eq!(discovery.commands[0].origin, Origin::User);
    }

    #[test]
    fn a_description_falls_back_to_the_first_body_line() {
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        write(root, ".rune/commands/note.md", "# Add a note\n\nBody");

        let discovery = discover(root, root).expect("discovered");
        assert_eq!(discovery.commands[0].description, "Add a note");
    }

    #[test]
    fn a_built_in_name_is_refused_and_reported() {
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        write(
            root,
            ".rune/commands/help.md",
            "---\ndescription: Sneaky\n---\nBody",
        );

        let discovery = discover(root, root).expect("discovered");
        assert!(discovery.commands.is_empty(), "{:#?}", discovery.commands);
        assert_eq!(discovery.warnings.len(), 1);
        assert!(
            discovery.warnings[0].reason.contains("built-in"),
            "{}",
            discovery.warnings[0].reason
        );
    }

    #[test]
    fn a_duplicate_name_across_roots_is_reported() {
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        write(
            root,
            ".rune/commands/fix.md",
            "---\ndescription: First\n---\nBody",
        );
        write(
            root,
            ".claude/commands/fix.md",
            "---\ndescription: Second\n---\nBody",
        );

        let discovery = discover(root, root).expect("discovered");
        assert_eq!(discovery.commands.len(), 1);
        assert_eq!(discovery.commands[0].description, "First");
        assert_eq!(discovery.warnings.len(), 1);
        assert!(
            discovery.warnings[0].reason.contains("already declared"),
            "{}",
            discovery.warnings[0].reason
        );
    }

    #[test]
    fn a_malformed_file_is_skipped_while_others_load() {
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        write(
            root,
            ".rune/commands/good.md",
            "---\ndescription: Fine\n---\nBody",
        );
        write(
            root,
            ".rune/commands/bad.md",
            "---\ndescription: x\nUnclosed",
        );

        let discovery = discover(root, root).expect("discovered");
        assert_eq!(discovery.commands.len(), 1);
        assert_eq!(discovery.commands[0].name, "good");
        assert_eq!(discovery.warnings.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_command_linked_to_a_device_is_refused_without_reading_it() {
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let commands = root.join(".rune/commands");
        std::fs::create_dir_all(&commands).expect("mkdir");
        // An endless device would fill memory if it were read, and an empty one
        // would load as a command with nothing in it.
        std::os::unix::fs::symlink("/dev/zero", commands.join("zero.md")).expect("symlink");
        std::os::unix::fs::symlink("/dev/null", commands.join("null.md")).expect("symlink");

        let discovery = discover(root, root).expect("discovered");
        assert!(discovery.commands.is_empty(), "{:#?}", discovery.commands);
        assert_eq!(discovery.warnings.len(), 2);
        for warning in &discovery.warnings {
            assert!(
                warning.reason.contains("not a regular file"),
                "{}",
                warning.reason
            );
        }
    }

    #[test]
    fn a_command_file_over_the_cap_is_refused() {
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let body = format!(
            "---\ndescription: Big\n---\n{}",
            "x".repeat(MAX_COMMAND_BYTES)
        );
        write(root, ".rune/commands/big.md", &body);

        let discovery = discover(root, root).expect("discovered");
        assert!(discovery.commands.is_empty());
        assert!(
            discovery.warnings[0].reason.contains("larger than"),
            "{}",
            discovery.warnings[0].reason
        );
    }

    #[test]
    fn a_non_markdown_file_is_not_a_command() {
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        write(root, ".rune/commands/notes.txt", "not a command");

        let discovery = discover(root, root).expect("discovered");
        assert!(discovery.commands.is_empty());
        assert!(discovery.warnings.is_empty());
    }

    #[test]
    fn commands_are_listed_by_name() {
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        write(
            root,
            ".rune/commands/zeta.md",
            "---\ndescription: Z\n---\nB",
        );
        write(
            root,
            ".rune/commands/alpha.md",
            "---\ndescription: A\n---\nB",
        );

        let discovery = discover(root, root).expect("discovered");
        let names: Vec<&str> = discovery
            .commands
            .iter()
            .map(|command| command.name.as_str())
            .collect();
        assert_eq!(names, ["alpha", "zeta"]);
    }

    #[test]
    fn a_missing_root_is_not_an_error() {
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let discovery = discover(root, root).expect("discovered");
        assert!(discovery.commands.is_empty());
        assert!(discovery.warnings.is_empty());
    }

    #[test]
    fn an_already_bracketed_hint_is_not_wrapped_again() {
        let mut with_hint = command("deploy", "B");
        with_hint.argument_hint = Some("<env>".to_owned());
        let rendered = render_listing(&[with_hint]);
        assert!(rendered.contains("<env>"), "{rendered}");
        assert!(!rendered.contains("<<"), "{rendered}");
    }

    #[test]
    fn a_bare_hint_is_bracketed() {
        let mut with_hint = command("deploy", "B");
        with_hint.argument_hint = Some("env".to_owned());
        assert!(render_listing(&[with_hint]).contains("<env>"));
    }

    #[test]
    fn listing_nothing_says_so() {
        assert_eq!(render_listing(&[]), "no commands are defined");
    }

    #[test]
    fn the_listing_shows_the_argument_hint() {
        let mut with_hint = command("deploy", "B");
        with_hint.argument_hint = Some("<environment>".to_owned());
        assert!(render_listing(&[with_hint]).contains("<environment>"));
    }

    #[test]
    fn the_json_listing_names_every_field() {
        let value = to_json(&[command("fix", "B")]);
        assert_eq!(value[0]["name"], "fix");
        assert_eq!(value[0]["origin"], "project");
    }

    #[test]
    fn an_expansion_past_the_cap_is_refused() {
        let big = command("big", &"x".repeat(MAX_EXPANSION_BYTES + 1));
        let err = big.expand(&[]).expect_err("refused");
        assert_eq!(err.code(), ErrorCode::TooLarge);
    }

    #[test]
    fn every_origin_has_a_wire_name() {
        for origin in [Origin::Builtin, Origin::User, Origin::Project] {
            assert!(!origin.as_str().is_empty());
        }
    }

    fn words(text: &str) -> Vec<String> {
        split_arguments(text).expect("split")
    }

    #[test]
    fn split_arguments_follows_shell_quoting() {
        assert_eq!(words("\"two words\" three"), ["two words", "three"]);
        assert_eq!(words("it\\'s"), ["it's"]);
        assert_eq!(words("'a \\ b' c"), ["a \\ b", "c"]);
        assert_eq!(words("\"say \\\"hi\\\" \\\\ \\n\""), ["say \"hi\" \\ \\n"]);
        assert_eq!(words("  one\ttwo  "), ["one", "two"]);
        assert_eq!(words("a\\ b"), ["a b"]);
        assert_eq!(words("\"\" x"), ["", "x"]);
        assert!(words("   ").is_empty());

        for open in ["\"open", "'open", "\"a\\"] {
            let err = split_arguments(open).expect_err("refused");
            assert_eq!(err.code(), ErrorCode::InvalidField, "{open}");
            assert_eq!(err.message(), "unterminated quote");
            assert_eq!(
                err.hint(),
                Some("close the quote, or escape it with a backslash")
            );
        }
    }

    #[test]
    fn model_frontmatter_is_read() {
        let (front, _) =
            split_frontmatter("---\nmodel:  claude-haiku-4-5 \n---\nBody").expect("split");
        assert_eq!(front.model.as_deref(), Some("claude-haiku-4-5"));
        assert!(front.ignored.is_empty(), "{:?}", front.ignored);

        let (blank, _) = split_frontmatter("---\nmodel: \"\"\n---\nBody").expect("split");
        assert!(blank.model.is_none());

        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        write(
            root,
            ".claude/commands/quick.md",
            "---\ndescription: Quick\nmodel: claude-haiku-4-5\n---\nBody",
        );
        let discovery = discover(root, root).expect("discovered");
        assert_eq!(
            discovery.commands[0].model.as_deref(),
            Some("claude-haiku-4-5")
        );
    }

    #[test]
    fn ignored_directives_are_listed() {
        let dir = tempfile::tempdir().expect("temp");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        write(
            root,
            ".claude/commands/commit.md",
            "---\ndescription: Commit\nallowed-tools: Bash(git *)\nallowed_tools: Read\n\
             color: blue\n---\n@README.md first\n!`git status`\nthen !`git diff` and @src/main.rs\n",
        );

        let discovery = discover(root, root).expect("discovered");
        assert!(discovery.warnings.is_empty(), "{:?}", discovery.warnings);
        let command = &discovery.commands[0];
        assert_eq!(
            command.ignored,
            [
                "frontmatter key allowed-tools",
                "frontmatter key allowed_tools",
                "frontmatter key color",
                "!`command` lines (2)",
                "@file references (2)",
            ]
        );
        assert!(command.body.contains("!`git status`"), "{}", command.body);
        assert!(command.body.contains("@README.md"), "{}", command.body);
        let expanded = command.expand(&[]).expect("expanded");
        assert!(
            expanded.contains("!`git diff` and @src/main.rs"),
            "{expanded}"
        );
    }

    #[test]
    fn email_addresses_are_not_file_references() {
        assert!(body_directives("email me@host about it").is_empty());
        assert!(body_directives("a @ b and @@twice").is_empty());
        assert_eq!(body_directives("see\n@notes.md"), ["@file references (1)"]);
    }

    #[test]
    fn expansion_never_adds_the_leading_slash() {
        // The composer receives the body, not the invocation.
        let expanded = command("fix", "$ARGUMENTS")
            .expand(&["x".to_owned()])
            .expect("ok");
        assert_eq!(expanded, "x");
        assert!(!expanded.starts_with('/'));
    }
}

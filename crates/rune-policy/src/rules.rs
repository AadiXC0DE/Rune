//! Permission rules and their evaluation order.
//!
//! Specificity beats declaration order. A rule that names a narrower target
//! outranks one that names a broader target, regardless of where either appears
//! in the file. This replaces last-match-wins, which produced a denial for a
//! command a broad rule had already allowed, and it is the behavior a reader
//! expects from a list that reads "deny everything, except this".
//!
//! Ties are broken by layer, from most specific to least: a session rule beats
//! a user rule beats a project rule beats the default.

use camino::{Utf8Component, Utf8Path, Utf8PathBuf};
use rune_core::error::{ErrorCode, Result, RuneError};

use crate::approval::is_command_tool;
use crate::command::{does_more_than_read, is_reader, program_name};
use crate::command_line::{self, Command};
use crate::decision::{ConsideredRule, Decision, Layer, Outcome};
use crate::effects::{Dialect, reads_alike};
use crate::git_use::{self, StartedBy};
use crate::reach::Reach;

/// One permission rule.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Rule {
    /// The tool or tool class the rule applies to, or `*` for any.
    pub tool: String,
    /// The target pattern, matched against the action's target.
    pub pattern: String,
    /// What to do when it matches.
    pub outcome: Outcome,
    /// Where the rule came from.
    pub layer: Layer,
}

impl Rule {
    /// Builds a rule.
    #[must_use]
    pub fn new(
        tool: impl Into<String>,
        pattern: impl Into<String>,
        outcome: Outcome,
        layer: Layer,
    ) -> Self {
        Self {
            tool: tool.into(),
            pattern: pattern.into(),
            outcome,
            layer,
        }
    }

    /// Builds an allow rule.
    #[must_use]
    pub fn allow(tool: impl Into<String>, pattern: impl Into<String>, layer: Layer) -> Self {
        Self::new(tool, pattern, Outcome::Allow, layer)
    }

    /// Builds a deny rule.
    #[must_use]
    pub fn deny(tool: impl Into<String>, pattern: impl Into<String>, layer: Layer) -> Self {
        Self::new(tool, pattern, Outcome::Deny, layer)
    }

    /// Builds an ask rule.
    #[must_use]
    pub fn ask(tool: impl Into<String>, pattern: impl Into<String>, layer: Layer) -> Self {
        Self::new(tool, pattern, Outcome::Ask, layer)
    }

    /// Returns true when this rule applies to a tool.
    #[must_use]
    pub fn covers_tool(&self, tool: &str) -> bool {
        self.tool == "*"
            || self.tool == tool
            // A permission is for the tool it names and no other: `exec` can be a command
            // tool of the user's.
            || self.outcome != Outcome::Allow && same_tool(&self.tool, tool)
    }

    /// Returns the specificity of the target pattern.
    ///
    /// Longer literal prefixes are more specific. A wildcard-only pattern has
    /// the lowest possible score, and an exact match scores higher than any
    /// pattern containing a wildcard.
    #[must_use]
    fn specificity(&self) -> (u8, usize) {
        if self.pattern == "*" {
            return (0, 0);
        }
        if !self.pattern.contains('*') && !self.pattern.contains('?') {
            // An exact pattern is the most specific thing a rule can say.
            return (2, self.pattern.len());
        }
        (1, self.pattern.len())
    }

    /// Returns true when the pattern matches a target.
    #[must_use]
    fn matches(&self, target: &str) -> bool {
        glob_match(&self.pattern, target)
    }

    /// Returns true when the pattern matches a normalized file path.
    ///
    /// A file rule is written the way a person writes a path, with `/`, while
    /// the platform's own normalization spells a Windows path with `\`. Folding
    /// both sides to `/` on Windows keeps a rule's meaning, so `secrets/*`
    /// still covers `secrets\key` and an absolute rule still covers the target
    /// it names. Windows and macOS paths ignore case, so the comparison does
    /// too there. On Linux a backslash is an ordinary character and case
    /// matters, so the pattern is matched as written.
    #[must_use]
    fn matches_path(&self, target: &str) -> bool {
        if cfg!(windows) {
            // Windows paths ignore case, so `Secrets/k.pem` is `secrets/k.pem`.
            glob_match(
                &self.pattern.replace('\\', "/").to_lowercase(),
                &target.replace('\\', "/").to_lowercase(),
            )
        } else if cfg!(target_os = "macos") {
            // So do the paths of a default macOS volume.
            glob_match(&self.pattern.to_lowercase(), &target.to_lowercase())
        } else {
            glob_match(&self.pattern, target)
        }
    }

    /// Returns true when the pattern holds a wildcard.
    fn is_pattern(&self) -> bool {
        self.pattern.contains('*') || self.pattern.contains('?')
    }

    /// Returns true when the rule applies to one command of a line.
    ///
    /// A refusal or a question applies when it matches any spelling of the
    /// command, or the line as a whole. An allow applies only to the command's
    /// plain form, and a pattern cannot allow a command that writes through a
    /// redirection: `ls*` was written about listing, not about `ls > ~/.zshrc`.
    /// A rule of `*` allows everything, so it is the one pattern that still
    /// applies.
    ///
    /// A rule this build ships is written about what a program usually does,
    /// so it does not vouch for a command the classifier knows writes, destroys,
    /// or runs something else: `git diff*` covers a diff, not `git diff
    /// --output=file`.
    ///
    /// `on_line` says that the rule matches the line as a whole, which is the same for
    /// every command of it.
    fn matches_command(&self, command: &Spellings, on_line: bool) -> bool {
        match self.outcome {
            Outcome::Deny | Outcome::Ask => {
                on_line || command.deny.iter().any(|form| self.matches(form))
            }
            Outcome::Allow => {
                let shipped = self.layer == Layer::Default;
                if shipped && command.known_to_write {
                    return false;
                }
                let allow = if shipped {
                    &command.shipped_allow
                } else {
                    &command.allow
                };
                if !self.is_pattern() {
                    return self.pattern == command.raw
                        || (!command.needs_exact && self.pattern == *allow);
                }
                if command.needs_exact && self.pattern != "*" {
                    return false;
                }
                self.matches(allow)
            }
        }
    }

    /// Renders the rule for display.
    #[must_use]
    pub fn render(&self) -> String {
        if self.tool == "*" {
            self.pattern.clone()
        } else {
            format!("{} {}", self.tool, self.pattern)
        }
    }
}

/// Whether two names are of one tool: in other letters, or by a name the shell tool has
/// elsewhere. A refusal that is written `Bash` would do nothing without a word.
#[must_use]
pub fn same_tool(one: &str, other: &str) -> bool {
    const SHELL: [&str; 5] = ["bash", "exec", "execute_command", "run_command", "sh"];
    fn known(name: &str) -> String {
        let name = name.to_lowercase();
        if SHELL.contains(&name.as_str()) {
            "shell".to_owned()
        } else {
            name
        }
    }
    known(one) == known(other)
}

/// One command of a line, in each form a rule is matched against.
struct Spellings {
    raw: String,
    allow: String,
    /// The form a rule this build ships is matched against, which passes over
    /// what stands before the program and changes nothing. A rule someone wrote
    /// covers only what it says.
    shipped_allow: String,
    deny: Vec<String>,
    needs_exact: bool,
    known_to_write: bool,
}

impl Spellings {
    fn of(command: &Command) -> Self {
        let stripped = command.stripped();
        // A build or a test may act on any variable, a reader does not.
        let reads = stripped
            .argv()
            .first()
            .is_some_and(|program| is_reader(program_name(program)));
        let plain = if command.is_assigned() && !reads {
            command
        } else {
            &stripped
        };
        let mut deny = command.deny_forms();
        // A refusal holds behind `timeout` too.
        let behind = command.behind_prefixes().join(" ");
        if !deny.contains(&behind) {
            deny.push(behind);
        }
        Self {
            raw: command.raw.clone(),
            allow: command.allow_form(),
            shipped_allow: plain.allow_form(),
            deny,
            needs_exact: command.needs_exact,
            known_to_write: does_more_than_read(plain),
        }
    }
}

/// The deny or ask of two wildcard rules that disagree with an allow, if
/// that is what they are.
fn restrictive_of<'a>(one: &'a Rule, other: &'a Rule) -> Option<&'a Rule> {
    if !one.is_pattern() || !other.is_pattern() {
        return None;
    }
    match (one.outcome, other.outcome) {
        (Outcome::Deny | Outcome::Ask, Outcome::Allow) => Some(one),
        (Outcome::Allow, Outcome::Deny | Outcome::Ask) => Some(other),
        _ => None,
    }
}

/// Whether `allow` is a narrower exception to `restrictive`: everything up to
/// its first wildcard is already inside what `restrictive` covers, so the
/// allow carves a part out of it rather than reaching around it.
fn narrows(allow: &Rule, restrictive: &Rule) -> bool {
    let prefix = allow
        .pattern
        .split(['*', '?'])
        .next()
        .unwrap_or_default()
        .trim_end();
    !prefix.is_empty() && glob_match(&restrictive.pattern, prefix)
}

/// Matches a glob pattern against a target.
///
/// Supports `*` for any run of characters and `?` for one character. Deliberately
/// smaller than a full glob implementation: a permission rule is read by a human
/// deciding whether it is safe, so the pattern language must be obvious.
///
/// A pattern ending in a space and a star also matches the words before it on
/// their own, so `cargo test *` covers `cargo test` and `cargo test --lib` but
/// not `cargo testsuite`: the space keeps a rule to the words it names.
///
/// Uses a single-pass greedy algorithm with one backtrack point, which is linear
/// in the input size. A recursive matcher is easy to write and easy to make
/// non-terminating, which for a permission check would mean a hung agent.
#[must_use]
pub fn glob_match(pattern: &str, target: &str) -> bool {
    match_glob(pattern, target)
        || pattern
            .strip_suffix(" *")
            .is_some_and(|words| match_glob(words, target))
}

/// [`glob_match`] without the bare-words form.
fn match_glob(pattern: &str, target: &str) -> bool {
    // The position after the character that begins at `at`.
    let after = |at: usize| {
        let length = target[at..].chars().next().map_or(1, char::len_utf8);
        at.saturating_add(length)
    };
    let (wanted, given) = (pattern.as_bytes(), target.as_bytes());
    let mut p = 0_usize;
    let mut t = 0_usize;
    let mut star: Option<usize> = None;
    let mut star_target = 0_usize;

    while t < given.len() {
        match wanted.get(p) {
            // A literal or single-character wildcard consumes one character.
            Some(b'?') => {
                p = p.saturating_add(1);
                t = after(t);
            }
            // A star is tested before literal equality, so a target that itself
            // contains `*` is matched by the wildcard rather than having the
            // star consume that character. Targets are glob patterns whenever a
            // rule covers a tool that takes one, so `*` against `*.md` is an
            // ordinary case and not an exotic one.
            Some(b'*') => {
                star = Some(p);
                star_target = t;
                p = p.saturating_add(1);
            }
            Some(byte) if *byte == given[t] => {
                p = p.saturating_add(1);
                t = t.saturating_add(1);
            }
            _ => {
                // Mismatch. Let the last star consume one more character.
                match star {
                    Some(star_start) => {
                        star_target = after(star_target);
                        t = star_target;
                        p = star_start.saturating_add(1);
                    }
                    None => return false,
                }
            }
        }
    }

    // Trailing stars may match the empty remainder.
    while matches!(wanted.get(p), Some(b'*')) {
        p = p.saturating_add(1);
    }

    p == wanted.len()
}

/// Tools whose targets name a filesystem path. `glob_files` names a search
/// pattern, so its target is kept as written.
fn is_file_path_tool(tool: &str) -> bool {
    matches!(
        tool,
        "vision"
            | "read_file"
            | "write_file"
            | "edit_file"
            | "rename_file"
            | "create_directory"
            | "grep_files"
            | "syntax_diagnostics"
    )
}

/// Equivalent lexical spellings of a file target, using the same resolution
/// as the file tools. No filesystem lookup is needed, including for new files.
struct FileTargets {
    absolute: Utf8PathBuf,
    relative: Option<Utf8PathBuf>,
    /// Where the path leads once links are followed, when that differs:
    /// a rule about `secrets/*` also holds for a link `s` into it.
    real: Option<Utf8PathBuf>,
    /// The real path inside the real workspace, when it is inside.
    real_relative: Option<Utf8PathBuf>,
}

impl FileTargets {
    fn new(workspace: &Utf8Path, target: &str) -> Option<Self> {
        if target.is_empty() {
            return None;
        }
        let candidate = if target == "~" || target.starts_with("~/") {
            // The same home the file tools expand `~` to, which passes over a
            // Git Bash `HOME` such as `/c/Users/me` that Windows cannot open.
            rune_core::paths::home_directory()?.join(target.strip_prefix("~/").unwrap_or(""))
        } else {
            Utf8PathBuf::from(target)
        };
        let workspace = if workspace.is_absolute() {
            normalize_file_path(workspace)
        } else {
            normalize_file_path(&current_workspace()?.join(workspace))
        };
        let absolute = normalize_file_path(&workspace.join(candidate));
        let relative = absolute.strip_prefix(&workspace).ok().map(|path| {
            if path.as_str().is_empty() {
                Utf8PathBuf::from(".")
            } else {
                path.to_owned()
            }
        });
        let real = real_path(&absolute).filter(|real| *real != absolute);
        let real_relative = real.as_ref().and_then(|real| {
            let workspace = real_path(&workspace).unwrap_or(workspace);
            real.strip_prefix(&workspace).ok().map(Utf8Path::to_owned)
        });
        Some(Self {
            absolute,
            relative,
            real,
            real_relative,
        })
    }

    fn matches(&self, rule: &Rule) -> bool {
        [
            Some(&self.absolute),
            self.relative.as_ref(),
            self.real.as_ref(),
            self.real_relative.as_ref(),
        ]
        .into_iter()
        .flatten()
        .any(|path| !path.as_str().is_empty() && rule.matches_path(path.as_str()))
    }
}

/// The path with every link in its existing part followed: the deepest
/// ancestor that exists is resolved, and the rest is joined back on. `None`
/// when nothing along it can be resolved.
fn real_path(path: &Utf8Path) -> Option<Utf8PathBuf> {
    let mut existing = path;
    let mut rest = Vec::new();
    loop {
        if let Ok(real) = std::fs::canonicalize(existing) {
            let real = Utf8PathBuf::from_path_buf(real).ok()?;
            // Windows names a resolved path in its verbatim form, which a
            // rule written as `C:/...` would never match.
            let mut real = match real.as_str().strip_prefix(r"\\?\") {
                Some(plain) if !plain.starts_with("UNC") => Utf8PathBuf::from(plain),
                _ => real,
            };
            for part in rest.iter().rev() {
                real.push(part);
            }
            return Some(real);
        }
        rest.push(existing.file_name()?);
        existing = existing.parent()?;
    }
}

fn current_workspace() -> Option<Utf8PathBuf> {
    Utf8PathBuf::from_path_buf(std::env::current_dir().ok()?).ok()
}

/// Mirrors the lexical normalization used before a file tool opens a path.
fn normalize_file_path(path: &Utf8Path) -> Utf8PathBuf {
    let mut out = Utf8PathBuf::new();
    for component in path.components() {
        match component {
            Utf8Component::Prefix(prefix) => out.push(prefix.as_str()),
            Utf8Component::RootDir => out.push(std::path::MAIN_SEPARATOR_STR),
            Utf8Component::CurDir => {}
            Utf8Component::ParentDir => {
                let _ = out.pop();
            }
            Utf8Component::Normal(part) => {
                // Windows drops trailing dots and spaces from a name, so
                // `secrets./k.pem` opens `secrets/k.pem`.
                let trimmed = part.trim_end_matches(['.', ' ']);
                if cfg!(windows) && !trimmed.is_empty() {
                    out.push(trimmed);
                } else {
                    out.push(part);
                }
            }
        }
    }
    out
}

/// An ordered set of rules.
#[derive(Clone, Debug, Default)]
pub struct RuleSet {
    rules: Vec<Rule>,
    /// How the shell reads a line, when it is not a POSIX one.
    other_shell: Option<Dialect>,
    /// What a shipped rule does not let a command read.
    reach: Option<Reach>,
    /// Finds what a repository makes git start.
    started_by: Option<StartedBy>,
}

impl RuleSet {
    /// Returns an empty set.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Says which shell runs the commands. The rules read a line as a POSIX
    /// shell does; for another one they allow only what it reads the same way.
    #[must_use]
    pub fn for_shell(mut self, program: &str) -> Self {
        self.other_shell = match Dialect::of(program) {
            Some(Dialect::Posix) => None,
            // One this crate does not follow is taken for the stricter one.
            other => Some(other.unwrap_or(Dialect::Cmd)),
        };
        self
    }

    /// Leaves commands that may read beyond `reach` to whoever judges what no
    /// rule covers. A rule someone wrote still allows them.
    #[must_use]
    pub fn within(mut self, reach: Reach) -> Self {
        self.reach = Some(reach);
        self
    }

    /// Leaves git commands that would start a program their repository names to
    /// whoever judges what no rule covers. A rule someone wrote still allows them.
    #[must_use]
    pub fn asking_what_git_starts(mut self, started_by: StartedBy) -> Self {
        self.started_by = Some(started_by);
        self
    }

    /// Says what a git command of `line` would start that its repository names,
    /// when no shipped rule may let that pass.
    #[must_use]
    pub fn started_by_git(&self, line: &str, workspace: &Utf8Path) -> Option<String> {
        let started_by = self.started_by?;
        let commands = self.as_paths(line);
        let directories = git_use::directories(&commands, workspace);
        commands
            .iter()
            .find_map(|command| git_use::starts(command, directories.as_deref(), started_by))
    }

    /// The commands of a line with its paths readable: a backslash, which the
    /// POSIX reading drops, separates folders in the other shells.
    fn as_paths(&self, line: &str) -> Vec<Command> {
        match self.other_shell {
            Some(_) => command_line::split(&line.replace('\\', "/")),
            None => command_line::split(line),
        }
    }

    /// Returns true when no rules are configured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Returns the number of rules.
    #[must_use]
    pub fn len(&self) -> usize {
        self.rules.len()
    }

    /// Adds a rule.
    pub fn push(&mut self, rule: Rule) {
        self.rules.push(rule);
    }

    /// Returns every rule.
    #[must_use]
    pub fn rules(&self) -> &[Rule] {
        &self.rules
    }

    /// Evaluates an action.
    ///
    /// Denies are resolved before allows so a deny cannot be undone by a later
    /// allow of equal specificity.
    ///
    /// A target that is a command line is judged command by command: every
    /// command the line runs has to be allowed for the line to be allowed, and
    /// a refusal of any one of them refuses the line.
    ///
    /// File paths are also matched in normalized absolute and workspace-relative
    /// forms. This entry point uses the process working directory as the
    /// workspace; tool hosts use [`Self::evaluate_in_workspace`] instead.
    #[must_use]
    pub fn evaluate(&self, tool: &str, target: &str, fallback: Outcome) -> Decision {
        let workspace = is_file_path_tool(tool).then(current_workspace).flatten();
        self.evaluate_target(tool, target, fallback, workspace.as_deref())
    }

    /// Evaluates an action relative to the workspace used by its file tools.
    ///
    /// Original target spellings still match, so existing absolute patterns and
    /// patterns containing `./` keep their meaning. All matches participate in
    /// the same specificity and layer comparison.
    #[must_use]
    pub fn evaluate_in_workspace(
        &self,
        tool: &str,
        target: &str,
        fallback: Outcome,
        workspace: &Utf8Path,
    ) -> Decision {
        self.evaluate_target(tool, target, fallback, Some(workspace))
    }

    fn evaluate_target(
        &self,
        tool: &str,
        target: &str,
        fallback: Outcome,
        workspace: Option<&Utf8Path>,
    ) -> Decision {
        if is_command_tool(tool) {
            return self.evaluate_line(tool, target, fallback, workspace);
        }
        let paths = workspace
            .filter(|_| is_file_path_tool(tool))
            .and_then(|workspace| FileTargets::new(workspace, target));
        let (best, considered) = self.best(tool, |rule| {
            rule.matches(target) || paths.as_ref().is_some_and(|paths| paths.matches(rule))
        });
        match best {
            Some(rule) => Decision::matched(rule.outcome, rule.layer, rule.render())
                .with_considered(considered),
            None => Decision::default_for(fallback, Layer::Default, "no rule matched")
                .with_considered(considered),
        }
    }

    /// Whether these rules deny reading `path`, an absolute one, for a search that
    /// looks at every file of a project: a link is followed only where a pattern may be
    /// about it.
    #[must_use]
    pub fn deny_reading(&self, path: &Utf8Path, workspace: &Utf8Path) -> bool {
        let relative = path.strip_prefix(workspace).ok();
        let named = self.rules.iter().any(|rule| {
            rule.outcome == Outcome::Deny
                && rule.covers_tool("read_file")
                && relative.is_none_or(|relative| {
                    rule.matches_path(relative.as_str()) || rule.matches_path(path.as_str())
                })
        });
        named
            && self
                .evaluate_in_workspace("read_file", path.as_str(), Outcome::Ask, workspace)
                .outcome
                == Outcome::Deny
    }

    /// The refusal of a line that names a file which a written rule denies to every
    /// tool: `cat .env` says it to the shell as `read_file` does to Rune.
    fn denied_file(&self, commands: &[Command], workspace: Option<&Utf8Path>) -> Option<Decision> {
        let everywhere = |rule: &&Rule| rule.tool == "*" && rule.layer != Layer::Default;
        let denies = |rule: &Rule| rule.outcome == Outcome::Deny && rule.pattern != "*";
        if !self.rules.iter().filter(everywhere).any(denies) {
            return None;
        }
        let rules = Self {
            rules: self.rules.iter().filter(everywhere).cloned().collect(),
            ..Self::default()
        };
        commands
            .iter()
            .flat_map(Command::named_files)
            .map(|file| rules.evaluate_target("read_file", &file, Outcome::Allow, workspace))
            .find(|decision| decision.outcome == Outcome::Deny)
    }

    /// Takes back the first rule equal to `rule`, and says whether there was one.
    pub fn remove(&mut self, rule: &Rule) -> bool {
        let position = self.rules.iter().position(|kept| kept == rule);
        if let Some(position) = position {
            self.rules.remove(position);
        }
        position.is_some()
    }

    /// Evaluates a command line.
    fn evaluate_line(
        &self,
        tool: &str,
        line: &str,
        fallback: Outcome,
        workspace: Option<&Utf8Path>,
    ) -> Decision {
        let exact = line.trim_matches(command_line::BLANKS);
        // A rule someone wrote that names the whole line is about exactly this
        // line, so the line is judged as written. A shipped one says what its
        // program usually does.
        let named = self.rules.iter().any(|rule| {
            rule.layer != Layer::Default
                && rule.covers_tool(tool)
                && !rule.is_pattern()
                && rule.pattern == exact
        });
        let commands = command_line::split(line);
        if named || commands.is_empty() {
            let (best, considered) = self.best(tool, |rule| rule.matches(exact));
            return match best {
                Some(rule) => Decision::matched(rule.outcome, rule.layer, rule.render())
                    .with_considered(considered),
                None => Decision::default_for(fallback, Layer::Default, "no rule matched")
                    .with_considered(considered),
            };
        }

        if let Some(refusal) = self.denied_file(&commands, workspace) {
            return refusal;
        }

        let mut considered: Vec<ConsideredRule> = Vec::new();
        let mut refused: Option<&Rule> = None;
        let mut asked: Option<&Rule> = None;
        let mut allowed: Vec<&Rule> = Vec::new();
        let mut unmatched: Option<String> = None;
        if self
            .other_shell
            .is_some_and(|shell| !reads_alike(line, shell))
        {
            unmatched = Some("this shell may read the line another way than the rules do".into());
        }
        let as_paths = self
            .other_shell
            .map(|_| self.as_paths(line))
            .filter(|same| same.len() == commands.len());
        let directories = self.started_by.zip(workspace).map(|(_, workspace)| {
            git_use::directories(as_paths.as_ref().unwrap_or(&commands), workspace)
        });
        let on_line: Vec<&Rule> = self
            .rules
            .iter()
            .filter(|rule| {
                rule.outcome != Outcome::Allow && rule.covers_tool(tool) && rule.matches(line)
            })
            .collect();
        for (at, command) in commands.iter().enumerate() {
            let spelled = Spellings::of(command);
            let (best, seen) = self.best(tool, |rule| {
                let on_line = on_line.iter().any(|one| std::ptr::eq(*one, rule));
                rule.matches_command(&spelled, on_line)
            });
            if considered.is_empty() {
                considered = seen;
            } else {
                for (entry, other) in considered.iter_mut().zip(seen) {
                    entry.matched |= other.matched;
                }
            }
            match best.map(|rule| (rule, rule.outcome)) {
                Some((rule, Outcome::Deny)) => {
                    refused.get_or_insert(rule);
                }
                Some((rule, Outcome::Ask)) => {
                    asked.get_or_insert(rule);
                }
                Some((rule, Outcome::Allow)) => {
                    let shipped = rule.layer == Layer::Default;
                    let paths = as_paths
                        .as_ref()
                        .and_then(|commands| commands.get(at))
                        .unwrap_or(command);
                    let strays =
                        self.reach
                            .as_ref()
                            .zip(workspace)
                            .is_some_and(|(reach, workspace)| {
                                shipped && reach.may_enter_home(paths, workspace)
                            });
                    let started = self
                        .started_by
                        .zip(directories.as_ref())
                        .filter(|_| shipped && !strays)
                        .and_then(|(started_by, directories)| {
                            git_use::starts(paths, directories.as_deref(), started_by)
                        });
                    if strays {
                        unmatched.get_or_insert_with(|| {
                            format!("`{}` may read files in your home directory", command.raw)
                        });
                    } else if let Some(why) = started {
                        unmatched.get_or_insert_with(|| format!("`{}`: {why}", command.raw));
                    } else {
                        allowed.push(rule);
                    }
                }
                None => {
                    unmatched.get_or_insert_with(|| format!("no rule matched `{}`", command.raw));
                }
            }
        }

        for entry in &mut considered {
            entry.reason = (!entry.matched)
                .then(|| "pattern did not match any command the line runs".to_owned());
        }
        let unmatched_decision = |why: String| Decision::default_for(fallback, Layer::Default, why);

        let decision = if let Some(rule) = refused {
            Decision::matched(Outcome::Deny, rule.layer, rule.render())
        } else if let Some(why) = unmatched.clone().filter(|_| fallback == Outcome::Deny) {
            unmatched_decision(why)
        } else if let Some(rule) = asked {
            Decision::matched(Outcome::Ask, rule.layer, rule.render())
        } else if let Some(why) = unmatched {
            unmatched_decision(why)
        } else {
            let mut renders: Vec<String> = Vec::new();
            for rule in &allowed {
                let render = rule.render();
                if !renders.contains(&render) {
                    renders.push(render);
                }
            }
            // The weakest layer that allowed a command is the one the line
            // rests on.
            let layer = allowed
                .iter()
                .map(|rule| rule.layer)
                .min()
                .unwrap_or(Layer::Default);
            Decision::matched(Outcome::Allow, layer, renders.join(", "))
        };
        decision.with_considered(considered)
    }

    /// Returns the rule that decides among those `matcher` accepts, with every
    /// rule that was considered.
    fn best(
        &self,
        tool: &str,
        matcher: impl Fn(&Rule) -> bool,
    ) -> (Option<&Rule>, Vec<ConsideredRule>) {
        let mut considered = Vec::new();
        let mut best: Option<(&Rule, (u8, usize))> = None;

        for rule in &self.rules {
            if !rule.covers_tool(tool) {
                continue;
            }
            let matched = matcher(rule);
            considered.push(ConsideredRule {
                pattern: rule.render(),
                outcome: rule.outcome,
                layer: rule.layer,
                matched,
                reason: if matched {
                    None
                } else {
                    Some("pattern did not match the target".to_owned())
                },
            });
            if !matched {
                continue;
            }

            let specificity = rule.specificity();
            best = match best {
                None => Some((rule, specificity)),
                Some((current, current_specificity)) => {
                    // A rule this build shipped is a default: any rule a user,
                    // a project, a session or an approval wrote outranks it,
                    // however specific the shipped one is. Otherwise the
                    // shipped `git status` would overrule a written `git
                    // status*` refusal.
                    let shipped = (
                        rule.layer == Layer::Default,
                        current.layer == Layer::Default,
                    );
                    if shipped == (false, true) {
                        best = Some((rule, specificity));
                        continue;
                    }
                    if shipped == (true, false) {
                        best = Some((current, current_specificity));
                        continue;
                    }
                    // Between two patterns of either kind that disagree, a refusal
                    // or a question outranks a longer allow unless the allow is a
                    // narrower exception to it: `deny git push *--force*` holds
                    // against `allow git push origin main*`, while `deny *` with
                    // `allow git status*` still means the allow.
                    if shipped.0 == shipped.1
                        && let Some(restrictive) = restrictive_of(rule, current)
                    {
                        let permissive = if std::ptr::eq(restrictive, rule) {
                            current
                        } else {
                            rule
                        };
                        if !narrows(permissive, restrictive) {
                            best = Some((restrictive, restrictive.specificity()));
                            continue;
                        }
                    }
                    // More specific wins. A tie is settled by layer first, then
                    // by deny, which is what makes "deny everything, then allow
                    // this" mean the written allow rather than the default one:
                    // a rule a user wrote has to be able to overrule a rule
                    // this build shipped, or the shipped one is absolute and the
                    // action it names is unreachable.
                    let better = match specificity.cmp(&current_specificity) {
                        std::cmp::Ordering::Greater => true,
                        std::cmp::Ordering::Less => false,
                        std::cmp::Ordering::Equal => {
                            match rule.layer.cmp(&current.layer) {
                                std::cmp::Ordering::Greater => true,
                                std::cmp::Ordering::Less => false,
                                // Within one layer a deny still wins, so two
                                // rules from the same place resolve the safe way.
                                std::cmp::Ordering::Equal => {
                                    matches!((rule.outcome, current.outcome), (Outcome::Deny, _))
                                        && !matches!(current.outcome, Outcome::Deny)
                                }
                            }
                        }
                    };
                    if better {
                        Some((rule, specificity))
                    } else {
                        Some((current, current_specificity))
                    }
                }
            };
        }

        (best.map(|(rule, _)| rule), considered)
    }

    /// Validates the rules.
    pub fn validate(&self) -> Result<()> {
        for rule in &self.rules {
            if rule.tool.trim().is_empty() {
                return Err(RuneError::invalid_field(
                    "permission.tool",
                    "must not be empty",
                ));
            }
            if rule.pattern.trim().is_empty() {
                return Err(RuneError::invalid_field(
                    "permission.pattern",
                    format!("rule for `{}` has an empty pattern", rule.tool),
                ));
            }
            if rule.tool.len() > 128 {
                return Err(RuneError::too_large(
                    "permission.tool",
                    rule.tool.len(),
                    128,
                ));
            }
            if rule.pattern.len() > 1024 {
                return Err(RuneError::too_large(
                    "permission.pattern",
                    rule.pattern.len(),
                    1024,
                ));
            }
        }

        // A pattern that cannot match anything is almost always a typo.
        for rule in &self.rules {
            if rule.pattern.contains("**") {
                return Err(RuneError::new(
                    ErrorCode::InvalidField,
                    format!("rule `{}` uses `**`, which is not supported", rule.render()),
                )
                .with_hint("use a single `*` to match any run of characters"));
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each of these was read another way than a shell reads it, and got past a rule.
    #[test]
    fn a_rule_holds_for_what_a_shell_makes_of_a_line() {
        let mut open = RuleSet::new();
        open.push(Rule::allow("shell", "*", Layer::User));
        open.push(Rule::deny("shell", "rm -r build", Layer::User));
        open.push(Rule::deny("shell", "drop *", Layer::User));
        for line in [
            " rm -r build",
            "\trm -r build\n",
            "coproc rm -r build",
            "coproc WORK { drop x; }",
            "coproc WORK if drop x; then ls; fi",
            "make &>out.txt drop x",
            "make &>>out.txt drop x",
        ] {
            let decision = open.evaluate("shell", line, Outcome::Ask);
            assert_eq!(decision.outcome, Outcome::Deny, "{line:?}");
        }
        let mut one = RuleSet::new();
        one.push(Rule::allow("shell", "cat notes", Layer::User));
        one.push(Rule::allow("shell", "cat notes *", Layer::User));
        for line in [
            "cat notes > ~/.bashrc",
            "cat notes >> x",
            "cat notes<>x",
            "cat notes\\",
            "cat notes\r",
            "cat notes\rx",
            "cat notes\u{a0}",
            "cat notes\u{c}",
            "cat notes &>out.txt other",
        ] {
            let decision = one.evaluate("shell", line, Outcome::Ask);
            assert_eq!(decision.outcome, Outcome::Ask, "{line:?}");
        }
        for line in [
            "cat notes",
            " cat notes\n",
            "cat notes 2>&1",
            "cat notes > /dev/null",
            "cat notes &> /dev/null",
            "cat notes more",
        ] {
            let decision = one.evaluate("shell", line, Outcome::Ask);
            assert_eq!(decision.outcome, Outcome::Allow, "{line:?}");
        }
        // A rule that names the redirection as well is about exactly that.
        one.push(Rule::allow("shell", "cat notes > copy", Layer::User));
        let decision = one.evaluate("shell", "cat notes > copy", Outcome::Ask);
        assert_eq!(decision.outcome, Outcome::Allow);
    }

    #[test]
    fn a_wildcard_takes_whole_characters() {
        for (pattern, target, matches) in [
            ("?", "\u{e4}", true),
            ("??", "\u{e4}", false),
            ("a?c", "a\u{20ac}c", true),
            ("*\u{e4}*", "xx\u{e4}", true),
            ("*b", "\u{20ac}\u{20ac}b", true),
            ("\u{e4}", "\u{e5}", false),
            ("*", "", true),
            ("?", "", false),
        ] {
            assert_eq!(match_glob(pattern, target), matches, "{pattern} {target}");
        }
    }

    #[test]
    fn a_rule_holds_for_its_tool_by_the_names_it_has_elsewhere() {
        for name in ["Shell", "bash", "Bash", "run_command"] {
            let mut rules = RuleSet::new();
            rules.push(Rule::deny(name, "curl *", Layer::User));
            let decision = rules.evaluate("shell", "curl x", Outcome::Allow);
            assert_eq!(decision.outcome, Outcome::Deny, "{name}");
            assert!(!Rule::deny(name, "*", Layer::User).covers_tool("read_file"));
        }
        assert!(Rule::deny("Read_File", "*", Layer::User).covers_tool("read_file"));
        assert!(!Rule::deny("shel", "*", Layer::User).covers_tool("shell"));
        // `exec` can be a command tool of the user's, and allowing it opens nothing else.
        for name in ["exec", "sh", "bash", "Shell"] {
            assert!(Rule::ask(name, "*", Layer::User).covers_tool("shell"));
            assert!(!Rule::allow(name, "*", Layer::User).covers_tool("shell"));
            assert!(Rule::allow(name, "*", Layer::User).covers_tool(name));
        }
    }

    /// Twice the commands took four times as long: 1,600 of them a minute.
    #[test]
    fn a_long_script_is_judged_at_once() {
        let mut rules = RuleSet::new();
        for number in 0..60 {
            let pattern = format!("program-{number} *x*");
            rules.push(Rule::deny("shell", pattern.clone(), Layer::User));
            rules.push(Rule::allow("shell", pattern, Layer::User));
        }
        rules.push(Rule::allow("shell", "echo *", Layer::User));
        rules.push(Rule::ask("shell", "*echo never here*", Layer::User));
        let line = (0..2_000)
            .map(|number| format!("echo line {number} of a script"))
            .collect::<Vec<_>>()
            .join("\n");
        let started = std::time::Instant::now();
        let decision = rules.evaluate("shell", &line, Outcome::Ask);
        assert_eq!(decision.outcome, Outcome::Allow);
        let took = started.elapsed();
        assert!(took < std::time::Duration::from_secs(4), "{took:?}");
    }

    #[test]
    fn a_star_matches_a_target_that_contains_a_star() {
        // Targets are glob patterns whenever a rule covers a tool that takes
        // one, so a rule written as `*` has to match `*.md`. Testing literal
        // equality first made the pattern star consume the target star and the
        // rule silently failed to apply.
        assert!(glob_match("*", "*.md"));
        assert!(glob_match("*", "**/*.rs"));
        assert!(glob_match("*", "src/*.rs"));
        assert!(glob_match("*", "*"));
    }

    #[test]
    fn a_literal_star_in_a_pattern_still_matches_a_literal_star() {
        assert!(glob_match("*.md", "*.md"));
        assert!(glob_match("src/*.rs", "src/*.rs"));
        assert!(!glob_match("*.md", "*.rs"));
    }

    #[test]
    fn a_star_matches_anything() {
        assert!(glob_match("*", "anything at all"));
        assert!(glob_match("*", ""));
    }

    #[test]
    fn a_written_rule_outranks_a_shipped_one_however_specific() {
        let mut rules = RuleSet::new();
        rules.push(Rule::allow("shell", "git status", Layer::Default));
        rules.push(Rule::allow(
            "shell",
            "git status --porcelain*",
            Layer::Default,
        ));
        rules.push(Rule::allow("shell", "pwd", Layer::Default));
        rules.push(Rule::deny("web_fetch", "*", Layer::Default));
        rules.push(Rule::deny("shell", "git*", Layer::User));
        rules.push(Rule::deny("shell", "pwd*", Layer::Project));
        rules.push(Rule::allow("web_fetch", "https://docs.rs/*", Layer::User));
        let decide = |tool: &str, target: &str| rules.evaluate(tool, target, Outcome::Ask);

        assert_eq!(decide("shell", "git status").outcome, Outcome::Deny);
        assert_eq!(
            decide("shell", "git status --porcelain").outcome,
            Outcome::Deny
        );
        assert_eq!(decide("shell", "pwd").outcome, Outcome::Deny);
        assert_eq!(
            decide("web_fetch", "https://docs.rs/serde").outcome,
            Outcome::Allow
        );
        // Where nothing was written, the shipped rule still decides.
        assert_eq!(
            decide("web_fetch", "https://example.com").outcome,
            Outcome::Deny
        );
        let mut shipped = RuleSet::new();
        shipped.push(Rule::allow("shell", "git status", Layer::Default));
        assert_eq!(
            shipped
                .evaluate("shell", "git status", Outcome::Ask)
                .outcome,
            Outcome::Allow
        );
    }

    #[test]
    fn a_literal_pattern_matches_only_itself() {
        assert!(glob_match("git status", "git status"));
        assert!(!glob_match("git status", "git push"));
    }

    #[test]
    fn a_prefix_star_matches_a_command_family() {
        assert!(glob_match("git *", "git status"));
        assert!(glob_match("git *", "git push origin main"));
        // The words alone are covered too, but never a longer program name.
        assert!(glob_match("git *", "git"));
        assert!(!glob_match("git *", "gitk"));
        assert!(!glob_match("git *", "github status"));
        assert!(!glob_match("git *", "hg status"));
        // A star glued to a word still matches a longer word, as written.
        assert!(glob_match("git*", "gitk"));
    }

    #[test]
    fn a_suffix_star_matches_a_file_family() {
        assert!(glob_match("*.rs", "src/main.rs"));
        assert!(!glob_match("*.rs", "src/main.go"));
    }

    #[test]
    fn a_star_in_the_middle_matches_across_it() {
        assert!(glob_match("src/*/main.rs", "src/deep/nested/main.rs"));
        assert!(glob_match("a*c", "abbbc"));
        assert!(!glob_match("a*c", "abbbd"));
    }

    #[test]
    fn a_question_mark_matches_exactly_one_character() {
        assert!(glob_match("v?", "v1"));
        assert!(!glob_match("v?", "v"));
        assert!(!glob_match("v?", "v12"));
    }

    #[test]
    fn several_stars_backtrack_correctly() {
        assert!(glob_match("a*b*c", "axxbyyc"));
        assert!(glob_match("*b*", "abc"));
        assert!(!glob_match("*b*", "ac"));
        assert!(glob_match("a*a*a*a*a*b", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaab"));
    }

    #[test]
    fn an_empty_pattern_matches_only_an_empty_target() {
        assert!(glob_match("", ""));
        assert!(!glob_match("", "x"));
    }

    #[test]
    fn termination_is_bounded_for_patterns_that_would_run_away() {
        // A backtracking matcher that forgets to bound the target index loops
        // forever on these cases. A hung permission check is a hung agent, so
        // each of them is a regression test as well as a correctness check.
        let cases = [
            ("*a", "b"),
            ("a*a*a*a*a*b", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaac"),
            ("*", "x"),
            ("?*?", ""),
            ("***", "abc"),
            ("a*b*c*d", "axxxbxxxcxxxd"),
        ];
        for (pattern, target) in cases {
            // Completion is the assertion. A hang fails the test run.
            let _ = glob_match(pattern, target);
        }
    }

    #[test]
    fn a_failing_star_match_returns_false_and_terminates() {
        assert!(!glob_match("*a", "b"));
        assert!(!glob_match("a*", "ba"));
        assert!(!glob_match("*abc*", "ab"));
        assert!(!glob_match("a*b*c", "axxbyy"));
    }

    #[test]
    fn consecutive_stars_behave_like_one_star() {
        assert!(glob_match("***", "anything"));
        assert!(glob_match("a**b", "ab"));
        assert!(glob_match("a***b", "aXYb"));
    }

    #[test]
    fn a_star_and_a_question_mark_combine() {
        assert!(glob_match("*?", "ab"));
        assert!(glob_match("?*", "ab"));
        assert!(glob_match("*?*", "abc"));
        assert!(!glob_match("*?", ""));
    }

    #[test]
    fn a_pattern_longer_than_the_target_does_not_match() {
        assert!(!glob_match("abcdef", "abc"));
    }

    fn allow(pattern: &str) -> Rule {
        Rule::allow("*", pattern, Layer::User)
    }

    fn deny(pattern: &str) -> Rule {
        Rule::deny("*", pattern, Layer::User)
    }

    #[test]
    fn an_empty_ruleset_returns_the_fallback() {
        let set = RuleSet::new();
        let decision = set.evaluate("bash", "git status", Outcome::Ask);
        assert_eq!(decision.outcome, Outcome::Ask);
        assert_eq!(decision.layer, Layer::Default);
    }

    #[test]
    fn a_matching_rule_decides() {
        let mut set = RuleSet::new();
        set.push(allow("git *"));
        let decision = set.evaluate("bash", "git status", Outcome::Ask);
        assert_eq!(decision.outcome, Outcome::Allow);
        assert_eq!(decision.layer, Layer::User);
    }

    #[test]
    fn the_issue_859_rule_set_allows_a_broadly_permitted_command() {
        // Deny everything, then allow a narrower target. A narrower allow must
        // win even though the deny appears first.
        let mut set = RuleSet::new();
        set.push(deny("*"));
        set.push(allow("git status"));
        let decision = set.evaluate("bash", "git status", Outcome::Deny);
        assert_eq!(
            decision.outcome,
            Outcome::Allow,
            "a specific allow did not beat a broad deny: {}",
            decision.explain()
        );
    }

    #[test]
    fn a_specific_deny_beats_a_broad_allow() {
        let mut set = RuleSet::new();
        set.push(allow("*"));
        set.push(deny("git push *"));
        let decision = set.evaluate("bash", "git push origin main", Outcome::Allow);
        assert_eq!(decision.outcome, Outcome::Deny);
    }

    #[test]
    fn a_written_deny_holds_against_a_longer_allow_that_reaches_around_it() {
        // A user's refusal of force pushes against a project's allow for one
        // branch: the allow is longer, but it is not an exception carved out
        // of the deny, so the deny holds.
        let mut set = RuleSet::new();
        set.push(Rule::deny("shell", "git push *--force*", Layer::User));
        set.push(Rule::allow(
            "shell",
            "git push origin main*",
            Layer::Project,
        ));
        let decide = |line: &str| set.evaluate("shell", line, Outcome::Ask).outcome;
        assert_eq!(decide("git push origin main --force"), Outcome::Deny);
        assert_eq!(decide("git push origin main"), Outcome::Allow);
        // An ask holds the same way.
        let mut asked = RuleSet::new();
        asked.push(Rule::ask("shell", "npm publish*", Layer::User));
        asked.push(Rule::allow("shell", "npm *", Layer::User));
        assert_eq!(
            asked
                .evaluate("shell", "npm publish --tag next", Outcome::Allow)
                .outcome,
            Outcome::Ask
        );
        // A narrower allow inside a broad deny is still the exception it says.
        let mut carved = RuleSet::new();
        carved.push(Rule::deny("shell", "rm *", Layer::User));
        carved.push(Rule::allow("shell", "rm -rf build*", Layer::User));
        assert_eq!(
            carved
                .evaluate("shell", "rm -rf build/out", Outcome::Ask)
                .outcome,
            Outcome::Allow
        );
        assert_eq!(
            carved.evaluate("shell", "rm -rf src", Outcome::Ask).outcome,
            Outcome::Deny
        );
        let mut everything = RuleSet::new();
        everything.push(Rule::deny("shell", "*", Layer::User));
        everything.push(Rule::allow("shell", "git status*", Layer::User));
        assert_eq!(
            everything
                .evaluate("shell", "git status -s", Outcome::Ask)
                .outcome,
            Outcome::Allow
        );
    }

    #[test]
    fn a_file_rule_ignores_case_where_the_filesystem_does() {
        let workspace = if cfg!(windows) {
            Utf8Path::new(r"C:\work")
        } else {
            Utf8Path::new("/work")
        };
        let mut set = RuleSet::new();
        set.push(Rule::allow("read_file", "*", Layer::User));
        set.push(Rule::deny("read_file", "secrets/*", Layer::User));
        let decided = set
            .evaluate_in_workspace("read_file", "Secrets/k.pem", Outcome::Ask, workspace)
            .outcome;
        let folds = cfg!(windows) || cfg!(target_os = "macos");
        assert_eq!(decided, if folds { Outcome::Deny } else { Outcome::Allow });
        assert_eq!(
            set.evaluate_in_workspace("read_file", "secrets/k.pem", Outcome::Ask, workspace)
                .outcome,
            Outcome::Deny
        );
        // Windows opens `secrets./k.pem` as `secrets/k.pem`.
        let dotted = set
            .evaluate_in_workspace("read_file", "secrets./k.pem", Outcome::Ask, workspace)
            .outcome;
        assert_eq!(
            dotted,
            if cfg!(windows) {
                Outcome::Deny
            } else {
                Outcome::Allow
            }
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_file_rule_holds_for_a_link_into_what_it_names() {
        let dir = tempfile::tempdir().expect("tempdir");
        let workspace = Utf8PathBuf::from_path_buf(dir.path().to_owned()).expect("UTF-8");
        std::fs::create_dir(workspace.join("secrets")).expect("secrets");
        std::fs::write(workspace.join("secrets/k.pem"), "key").expect("key");
        std::os::unix::fs::symlink(workspace.join("secrets"), workspace.join("s")).expect("link");
        let mut set = RuleSet::new();
        set.push(Rule::allow("read_file", "*", Layer::User));
        set.push(Rule::deny("read_file", "secrets/*", Layer::User));
        for target in ["s/k.pem", "s/not-yet-written.pem"] {
            assert_eq!(
                set.evaluate_in_workspace("read_file", target, Outcome::Ask, &workspace)
                    .outcome,
                Outcome::Deny,
                "{target}"
            );
        }
        assert_eq!(
            set.evaluate_in_workspace("read_file", "src/main.rs", Outcome::Ask, &workspace)
                .outcome,
            Outcome::Allow
        );
    }

    #[test]
    fn a_file_denial_covers_equivalent_paths_in_the_current_workspace() {
        let workspace = std::env::current_dir().expect("workspace");
        let absolute = workspace.join(".env");
        let mut set = RuleSet::new();
        set.push(Rule::allow("read_file", "*", Layer::Default));
        set.push(Rule::deny("read_file", ".env", Layer::User));

        for target in [".env", "./.env", absolute.to_str().expect("UTF-8 path")] {
            let decision = set.evaluate("read_file", target, Outcome::Allow);
            assert_eq!(decision.outcome, Outcome::Deny, "{target}");
            assert_eq!(decision.rule, "read_file .env");
        }
        assert_eq!(
            set.evaluate("read_file", "unrelated.txt", Outcome::Ask)
                .outcome,
            Outcome::Allow
        );
    }

    #[test]
    fn taking_back_a_rule_leaves_the_rest_as_strict_as_before() {
        let (home, workspace) = if cfg!(windows) {
            ("C:/Users/ada", "C:/Users/ada/app")
        } else {
            ("/home/ada", "/home/ada/app")
        };
        let mine = Rule::allow("shell", "docker ps", Layer::User);
        let mut rules = RuleSet::new()
            .for_shell("cmd.exe")
            .within(Reach::new(Utf8Path::new(home), []));
        rules.push(Rule::allow("shell", "cat *", Layer::Default));
        rules.push(mine.clone());
        rules.push(mine.clone());
        assert!(rules.remove(&mine));
        assert_eq!(rules.len(), 2, "one of the two");
        assert!(rules.remove(&mine));
        assert!(!rules.remove(&mine));
        for line in ["cat ~/.netrc", "cat 'a & del b'"] {
            let decision =
                rules.evaluate_in_workspace("shell", line, Outcome::Ask, Utf8Path::new(workspace));
            assert_eq!(decision.outcome, Outcome::Ask, "{line}: {decision:?}");
        }
    }

    #[test]
    fn file_path_rules_use_the_explicit_workspace_without_requiring_a_file() {
        let base = current_workspace().expect("workspace");
        let workspace = base.join("rule-workspace");
        let absolute = workspace.join(".env");
        let outside = base.join("rule-workspace-other/.env");
        let mut set = RuleSet::new();
        set.push(allow("*"));
        set.push(deny(".env"));

        for tool in [
            "read_file",
            "write_file",
            "edit_file",
            "grep_files",
            "create_directory",
            "syntax_diagnostics",
        ] {
            for target in [
                ".env",
                "./.env",
                "nested/../.env",
                "./nested//.././.env",
                absolute.as_str(),
            ] {
                let decision = set.evaluate_in_workspace(tool, target, Outcome::Allow, &workspace);
                assert_eq!(decision.outcome, Outcome::Deny, "{tool}: {target}");
                assert!(decision.considered.iter().any(|rule| {
                    rule.pattern == ".env" && rule.matched && rule.outcome == Outcome::Deny
                }));
            }
            for target in [
                "unrelated.txt",
                "./unrelated.txt",
                "nested/.env",
                "../.env",
                outside.as_str(),
            ] {
                let decision = set.evaluate_in_workspace(tool, target, Outcome::Ask, &workspace);
                assert_eq!(decision.outcome, Outcome::Allow, "{tool}: {target}");
            }
        }
    }

    #[test]
    fn absolute_file_rules_cover_relative_targets_and_keep_their_explanation() {
        let workspace = current_workspace()
            .expect("workspace")
            .join("rule-workspace");
        let absolute = workspace.join(".env");
        let mut set = RuleSet::new();
        set.push(allow("*"));
        set.push(Rule::deny("read_file", absolute.as_str(), Layer::User));

        for target in [".env", "./.env", "nested/../.env", absolute.as_str()] {
            let decision =
                set.evaluate_in_workspace("read_file", target, Outcome::Allow, &workspace);
            assert_eq!(decision.outcome, Outcome::Deny, "{target}");
            assert_eq!(decision.rule, format!("read_file {absolute}"));
        }
    }

    #[test]
    fn normalized_file_targets_keep_globs_and_original_spellings() {
        let workspace = current_workspace()
            .expect("workspace")
            .join("rule-workspace");
        let absolute = workspace.join("secret/key.txt");
        let mut set = RuleSet::new();
        set.push(allow("*"));
        set.push(deny("secret/*.txt"));
        set.push(Rule::ask("read_file", "./other.txt", Layer::User));

        for target in ["./secret/key.txt", "secret/./key.txt", absolute.as_str()] {
            assert_eq!(
                set.evaluate_in_workspace("read_file", target, Outcome::Allow, &workspace)
                    .outcome,
                Outcome::Deny,
                "{target}"
            );
        }
        assert_eq!(
            set.evaluate_in_workspace("read_file", "./other.txt", Outcome::Allow, &workspace)
                .outcome,
            Outcome::Ask
        );
    }

    #[test]
    fn targets_that_are_not_file_paths_are_kept_as_written() {
        let workspace = current_workspace().expect("workspace");
        let mut set = RuleSet::new();
        set.push(allow("*"));
        set.push(deny(".env"));

        for tool in ["web_search", "web_fetch", "glob_files", "custom_tool"] {
            assert_eq!(
                set.evaluate_in_workspace(tool, "./.env", Outcome::Ask, &workspace)
                    .outcome,
                Outcome::Allow,
                "{tool}"
            );
        }
    }

    #[test]
    fn declaration_order_does_not_change_the_result() {
        let mut forward = RuleSet::new();
        forward.push(allow("*"));
        forward.push(deny("git push *"));

        let mut backward = RuleSet::new();
        backward.push(deny("git push *"));
        backward.push(allow("*"));

        let a = forward.evaluate("bash", "git push origin main", Outcome::Allow);
        let b = backward.evaluate("bash", "git push origin main", Outcome::Allow);
        assert_eq!(a.outcome, b.outcome);
        assert_eq!(a.outcome, Outcome::Deny);
    }

    #[test]
    fn a_deny_wins_a_tie_at_equal_specificity() {
        let mut set = RuleSet::new();
        set.push(allow("git *"));
        set.push(deny("git *"));
        let decision = set.evaluate("bash", "git status", Outcome::Allow);
        assert_eq!(decision.outcome, Outcome::Deny);
    }

    #[test]
    fn a_higher_layer_wins_a_tie_at_equal_specificity() {
        let mut set = RuleSet::new();
        set.push(Rule::allow("*", "git *", Layer::Project));
        set.push(Rule::deny("*", "git *", Layer::Session));
        let decision = set.evaluate("bash", "git status", Outcome::Allow);
        assert_eq!(decision.layer, Layer::Session);
        assert_eq!(decision.outcome, Outcome::Deny);
    }

    #[test]
    fn an_exact_pattern_beats_a_wildcard_pattern() {
        let mut set = RuleSet::new();
        set.push(allow("docs/*"));
        set.push(deny("docs/secret.txt"));
        let decision = set.evaluate("edit_file", "docs/secret.txt", Outcome::Allow);
        assert_eq!(decision.outcome, Outcome::Deny);
    }

    #[test]
    fn a_tool_specific_rule_only_applies_to_that_tool() {
        let mut set = RuleSet::new();
        set.push(Rule::deny("bash", "*", Layer::User));
        assert_eq!(
            set.evaluate("bash", "anything", Outcome::Allow).outcome,
            Outcome::Deny
        );
        assert_eq!(
            set.evaluate("read_file", "anything", Outcome::Allow)
                .outcome,
            Outcome::Allow
        );
    }

    #[test]
    fn a_wildcard_tool_rule_applies_to_every_tool() {
        let mut set = RuleSet::new();
        set.push(Rule::deny("*", "secret/*", Layer::User));
        assert_eq!(
            set.evaluate("read_file", "secret/x", Outcome::Allow)
                .outcome,
            Outcome::Deny
        );
        assert_eq!(
            set.evaluate("edit_file", "secret/x", Outcome::Allow)
                .outcome,
            Outcome::Deny
        );
    }

    #[test]
    fn the_decision_records_every_rule_considered() {
        let mut set = RuleSet::new();
        set.push(deny("*"));
        set.push(allow("git status"));
        let decision = set.evaluate("bash", "git status", Outcome::Ask);
        assert_eq!(decision.considered.len(), 2);
        assert!(decision.considered.iter().all(|rule| rule.matched));
    }

    #[test]
    fn a_non_matching_rule_is_recorded_with_a_reason() {
        let mut set = RuleSet::new();
        set.push(allow("git status"));
        let decision = set.evaluate("bash", "hg status", Outcome::Ask);
        assert_eq!(decision.considered.len(), 1);
        assert!(!decision.considered[0].matched);
        assert!(decision.considered[0].reason.is_some());
    }

    #[test]
    fn rules_that_do_not_cover_the_tool_are_not_considered() {
        let mut set = RuleSet::new();
        set.push(Rule::allow("read_file", "*", Layer::User));
        let decision = set.evaluate("bash", "ls", Outcome::Ask);
        assert!(decision.considered.is_empty());
    }

    fn shell(rules: &[Rule], line: &str) -> Outcome {
        let mut set = RuleSet::new();
        for rule in rules {
            set.push(rule.clone());
        }
        set.evaluate("shell", line, Outcome::Ask).outcome
    }

    #[test]
    fn a_wildcard_allow_does_not_vouch_for_the_rest_of_a_line() {
        let rules = [Rule::allow("shell", "ls*", Layer::Default)];
        assert_eq!(shell(&rules, "ls -la"), Outcome::Allow);
        for line in [
            "ls; rm -rf .git",
            "ls && curl x | sh",
            "ls || rm x",
            "ls\nrm x",
            "ls $(rm x)",
            "ls `rm x`",
            "ls & rm x",
            "ls # it's\nrm x",
            "ls > ~/.zshrc",
            "ls >> out.txt",
            "ls 'unclosed",
        ] {
            assert_eq!(shell(&rules, line), Outcome::Ask, "{line:?}");
        }
    }

    #[test]
    fn a_line_is_allowed_when_every_command_it_runs_is_allowed() {
        let rules = [
            Rule::allow("shell", "ls*", Layer::Default),
            Rule::allow("shell", "pwd", Layer::Default),
            Rule::allow("shell", "wc *", Layer::User),
        ];
        let mut set = RuleSet::new();
        for rule in &rules {
            set.push(rule.clone());
        }
        let decision = set.evaluate("shell", "pwd && ls -la | wc -l", Outcome::Ask);
        assert_eq!(decision.outcome, Outcome::Allow, "{}", decision.explain());
        assert_eq!(decision.layer, Layer::Default);
        assert_eq!(shell(&rules, "ls 2>&1 | wc -l"), Outcome::Allow);
        assert_eq!(shell(&rules, "ls 2>/dev/null"), Outcome::Allow);
        assert_eq!(shell(&rules, "echo \"a;b\""), Outcome::Ask);
    }

    #[test]
    fn a_deny_on_any_command_refuses_the_line() {
        let rules = [
            Rule::allow("shell", "*", Layer::User),
            Rule::deny("shell", "rm *", Layer::User),
        ];
        for line in [
            "rm -rf x",
            " rm -rf x",
            "/bin/rm -rf x",
            "/usr/bin/rm -rf x",
            "command rm -rf x",
            "env FOO=1 rm -rf x",
            "FOO=1 rm -rf x",
            "'rm' -rf x",
            "ls; rm -rf x",
            "echo $(rm -rf x)",
            "(rm -rf x)",
            "bash -c 'rm -rf x'",
            "env -S 'rm -rf x'",
            "if true; then rm -rf x; fi",
        ] {
            assert_eq!(shell(&rules, line), Outcome::Deny, "{line:?}");
        }
        assert_eq!(shell(&rules, "echo rm -rf x"), Outcome::Allow);
    }

    #[test]
    fn an_assignment_or_a_wrapper_is_not_covered_by_an_allow_for_the_program() {
        let rules = [Rule::allow("shell", "ls*", Layer::Default)];
        assert_eq!(shell(&rules, "PATH=/tmp/evil ls"), Outcome::Ask);
        assert_eq!(shell(&rules, "env PATH=/tmp/evil ls"), Outcome::Ask);
        assert_eq!(shell(&rules, "PATH=/tmp/evil; ls"), Outcome::Ask);
        assert_eq!(shell(&rules, "/bin/ls -la"), Outcome::Allow);
        assert_eq!(shell(&rules, "  ls"), Outcome::Allow);
    }

    #[test]
    fn a_rule_naming_the_whole_line_decides_it_as_written() {
        let rules = [
            Rule::deny("shell", "rm *", Layer::User),
            Rule::allow("shell", "make clean && rm -rf build", Layer::User),
            Rule::allow("shell", "ls > listing.txt", Layer::User),
        ];
        assert_eq!(shell(&rules, "make clean && rm -rf build"), Outcome::Allow);
        assert_eq!(shell(&rules, "ls > listing.txt"), Outcome::Allow);
        assert_eq!(shell(&rules, "make clean && rm -rf src"), Outcome::Deny);
    }

    #[test]
    fn a_match_all_allow_still_allows_a_redirection() {
        let rules = [Rule::allow("shell", "*", Layer::User)];
        assert_eq!(shell(&rules, "echo hi > out.txt"), Outcome::Allow);
    }

    #[test]
    fn a_line_is_explained_by_the_command_no_rule_covered() {
        let mut set = RuleSet::new();
        set.push(Rule::allow("shell", "ls*", Layer::Default));
        let decision = set.evaluate("shell", "ls; curl x", Outcome::Ask);
        assert_eq!(decision.outcome, Outcome::Ask);
        assert!(decision.rule.contains("curl x"), "{}", decision.rule);
        assert!(decision.considered[0].matched);
    }

    #[test]
    fn validation_rejects_an_empty_pattern() {
        let mut set = RuleSet::new();
        set.push(Rule::allow("bash", "", Layer::User));
        let err = set.validate().expect_err("rejected");
        assert_eq!(err.code(), ErrorCode::InvalidField);
    }

    #[test]
    fn validation_rejects_a_double_star_with_a_remedy() {
        let mut set = RuleSet::new();
        set.push(Rule::allow("bash", "src/**/*.rs", Layer::User));
        let err = set.validate().expect_err("rejected");
        assert!(err.message().contains("**"));
        assert!(err.detail().hint.is_some());
    }

    #[test]
    fn validation_accepts_an_ordinary_rule_set() {
        let mut set = RuleSet::new();
        set.push(Rule::deny("*", "*", Layer::User));
        set.push(Rule::allow("bash", "git *", Layer::User));
        set.push(Rule::ask("edit_file", "*.md", Layer::Project));
        set.validate().expect("valid");
    }

    #[test]
    fn rules_report_their_count_and_content() {
        let mut set = RuleSet::new();
        assert!(set.is_empty());
        assert_eq!(set.len(), 0);
        set.push(allow("git *"));
        assert!(!set.is_empty());
        assert_eq!(set.len(), 1);
        assert_eq!(set.rules().len(), 1);
    }

    #[test]
    fn a_rule_renders_with_its_tool_when_one_is_named() {
        let rule = Rule::allow("bash", "git *", Layer::User);
        assert_eq!(rule.render(), "bash git *");
        let any = Rule::allow("*", "git *", Layer::User);
        assert_eq!(any.render(), "git *");
    }
}

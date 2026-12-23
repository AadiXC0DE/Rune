//! Splitting a command line into the commands it runs.
//!
//! A permission rule names one command, but one line can run several: `ls;
//! rm -rf .git` runs two, `ls $(curl x)` runs two, and `bash -c 'rm x'` runs
//! the script it is handed. Matching a rule against the whole string lets the
//! first command vouch for everything after it, so a line is split into the
//! commands it runs and each one is matched on its own.
//!
//! The reading is conservative in one direction only. Quoting is honoured, so
//! a separator inside quotes does not split a command, but syntax this module
//! does not follow turns into one more command a rule has to cover, or into a
//! command only an exact rule can allow. A misreading can make a line harder to
//! allow; it cannot make one easier.

use crate::command::{
    SHELLS, WindowsScript, is_assignment, program_name, script_argument, windows_script,
    windows_shell,
};

/// Nesting deeper than this is not followed, and the line is then only allowed
/// by a rule that names it exactly.
const MAX_DEPTH: usize = 32;

/// Words that open or continue a compound command rather than name a program.
const LEADING_KEYWORDS: &[&str] = &[
    "!", "{", "do", "elif", "else", "if", "then", "until", "while",
];

/// Words that close a compound command and run nothing themselves.
const CLOSING_KEYWORDS: &[&str] = &["}", "done", "esac", "fi"];

/// Programs that run the command after their own options, each with the
/// options that consume the word after them.
///
/// Only a refusal looks through these. An allow does not, because a wrapper can
/// change which program runs: `env PATH=/tmp ls` is not the `ls` a rule for
/// `ls` was written about.
const WRAPPERS: &[(&str, &[&str])] = &[
    ("builtin", &[]),
    ("command", &[]),
    ("doas", &["-C", "-u"]),
    (
        "env",
        &["-C", "-S", "-u", "--chdir", "--split-string", "--unset"],
    ),
    ("exec", &["-a"]),
    ("nice", &["-n", "--adjustment"]),
    ("nohup", &[]),
    (
        "sudo",
        &[
            "-C", "-D", "-R", "-T", "-U", "-g", "-h", "-p", "-r", "-t", "-u",
        ],
    ),
    ("time", &["-f", "-o", "--format", "--output"]),
];

/// One simple command a line runs.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Command {
    /// The command as written, trimmed.
    pub raw: String,
    /// The words after quoting is removed, redirections left out.
    pub words: Vec<String>,
    /// True when only a rule naming the command exactly can allow it: it
    /// writes a file through a redirection, or its text could not be read to
    /// the end.
    pub needs_exact: bool,
    /// How each of `words` was written.
    pub(crate) shapes: Vec<Shape>,
    /// The command as written with its redirections cut out.
    pub(crate) bare: String,
    /// The files its redirections write.
    pub(crate) writes: Vec<Word>,
    /// The files its redirections read.
    pub(crate) reads: Vec<Word>,
    /// True when part of the command was not read: a here-document, whose body
    /// is input and not commands, or a quotation without its end.
    pub(crate) unread: bool,
    /// True when a parenthesis follows its words, as where a function is defined.
    pub(crate) opens_group: bool,
}

/// What quoting left for the shell to do with a word.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) struct Shape {
    /// The shell puts something else in its place: a variable, the output of a
    /// command, the home directory, one word per brace, or an escape this
    /// reader does not decode.
    pub(crate) expands: bool,
    /// It names files by a pattern.
    pub(crate) pattern: bool,
    /// Part of it was quoted, so a pattern character in it may stand for itself.
    pub(crate) quoted: bool,
}

/// A word with how it was written.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct Word {
    pub(crate) text: String,
    pub(crate) shape: Shape,
}

impl Command {
    /// Returns the words an allow rule reads, from the program on.
    ///
    /// Only spellings that cannot change which program runs are passed over:
    /// the keywords of a compound command, and `command` or `time` in front of
    /// the program.
    #[must_use]
    pub fn argv(&self) -> &[String] {
        let mut words = self.words.as_slice();
        while let Some((first, rest)) = words.split_first() {
            if LEADING_KEYWORDS.contains(&first.as_str()) {
                words = rest;
            } else if first == "command" || first == "time" {
                words = match rest.split_first() {
                    Some((flag, after)) if flag == "-p" => after,
                    _ => rest,
                };
            } else {
                break;
            }
        }
        words
    }

    /// Returns the words [`Self::argv`] returns, each with how it was written.
    pub(crate) fn shaped(&self) -> Vec<Word> {
        let passed = self.words.len().saturating_sub(self.argv().len());
        self.words
            .iter()
            .zip(&self.shapes)
            .skip(passed)
            .map(|(text, shape)| Word {
                text: text.clone(),
                shape: *shape,
            })
            .collect()
    }

    /// Returns the command without what stands before its program and leaves
    /// open neither which program runs nor what it does: `timeout` with its
    /// limit, and assignments of variables no program is known to act on.
    ///
    /// An assignment that could change what runs, such as `PATH=/tmp`, stays,
    /// and the command is then one no rule for its program was written about.
    #[must_use]
    pub fn stripped(&self) -> Self {
        let passed = self.words.len().saturating_sub(self.argv().len());
        let words = self.argv();
        let shape = |at: usize| {
            self.shapes
                .get(passed.saturating_add(at))
                .copied()
                .unwrap_or_default()
        };
        let mut at = 0_usize;
        while words.get(at).is_some_and(|word| {
            is_harmless_assignment(word) && !shape(at).expands && !shape(at).pattern
        }) {
            at = at.saturating_add(1);
        }
        while let Some(length) = timeout_prefix(words.get(at..).unwrap_or_default()) {
            at = at.saturating_add(length);
        }
        // With nothing left to run, the assignment is the command.
        if at >= words.len() {
            return self.clone();
        }
        Self {
            words: words.get(at..).unwrap_or_default().to_vec(),
            shapes: self
                .shapes
                .get(passed.saturating_add(at)..)
                .unwrap_or_default()
                .to_vec(),
            ..self.clone()
        }
    }

    /// Whether an assignment stands before the program.
    pub(crate) fn is_assigned(&self) -> bool {
        self.argv().first().is_some_and(|word| is_assignment(word))
    }

    /// Returns the words from the program on, passing over every assignment
    /// and `timeout`. Only a refusal may read these: an assignment can change
    /// which program the name stands for.
    #[must_use]
    pub fn behind_prefixes(&self) -> &[String] {
        let mut words = self.argv();
        while let Some((first, rest)) = words.split_first() {
            if is_assignment(first) {
                words = rest;
            } else if let Some(length) = timeout_prefix(words) {
                words = words.get(length..).unwrap_or_default();
            } else {
                break;
            }
        }
        words
    }

    /// Returns the form an allow rule is matched against, with a program named
    /// from a system directory reduced to its name.
    #[must_use]
    pub fn allow_form(&self) -> String {
        join(self.argv(), program_name)
    }

    /// Returns every form a deny or ask rule is matched against.
    ///
    /// A refusal has to hold however one program is spelled, so beyond the
    /// allow form this looks through assignments and wrappers and reduces a
    /// program named by any path to its file name.
    #[must_use]
    pub fn deny_forms(&self) -> Vec<String> {
        let mut forms = vec![self.raw.clone(), self.allow_form()];
        let unwrapped = unwrap(&self.words, &mut Vec::new());
        forms.push(join(unwrapped, base_name));
        let mut unique = Vec::with_capacity(forms.len());
        for form in forms {
            if !unique.contains(&form) {
                unique.push(form);
            }
        }
        unique
    }

    /// Returns the command lines this command hands to another interpreter.
    pub(crate) fn scripts(&self) -> Vec<String> {
        let mut scripts = Vec::new();
        let unwrapped = unwrap(&self.words, &mut scripts);
        if let Some((program, arguments)) = unwrapped.split_first() {
            let name = base_name(program);
            if SHELLS.contains(&name) {
                if let Some(script) = script_argument(arguments) {
                    scripts.push(script.to_owned());
                }
            } else if let Some(shell) = windows_shell(name) {
                if let WindowsScript::Text(script) = windows_script(shell, arguments) {
                    scripts.push(script);
                }
            } else if name == "eval" {
                scripts.push(arguments.join(" "));
            }
        }
        scripts
    }
}

/// Returns how many words `timeout` and its own arguments take, when the words
/// start with it and a command follows.
fn timeout_prefix(words: &[String]) -> Option<usize> {
    if program_name(words.first()?) != "timeout" {
        return None;
    }
    let mut at = 1_usize;
    loop {
        match words.get(at)?.as_str() {
            "-k" | "--kill-after" | "-s" | "--signal" => at = at.saturating_add(2),
            "--preserve-status" | "--foreground" | "-v" | "--verbose" => {
                at = at.saturating_add(1);
            }
            option if option.starts_with("--kill-after=") || option.starts_with("--signal=") => {
                at = at.saturating_add(1);
            }
            limit => {
                let number = limit.strip_suffix(['s', 'm', 'h', 'd']).unwrap_or(limit);
                let is_limit = number.starts_with(|first: char| first.is_ascii_digit())
                    && number
                        .chars()
                        .all(|letter| letter.is_ascii_digit() || letter == '.');
                at = at.saturating_add(1);
                return (is_limit && words.len() > at).then_some(at);
            }
        }
    }
}

/// Variables that change how a program prints, counts or finds the time, and
/// never what it starts or loads. Any other one stays part of the command, since
/// nearly every tool has one that names a program: `RUSTFMT`, `VISUAL`, `CC`.
const HARMLESS_VARIABLES: &[&str] = &[
    "CARGO_INCREMENTAL",
    "CARGO_TERM_COLOR",
    "CI",
    "CLICOLOR",
    "CLICOLOR_FORCE",
    "COLUMNS",
    "DEBUG",
    "FORCE_COLOR",
    "LANG",
    "LANGUAGE",
    "LINES",
    "NODE_ENV",
    "NO_COLOR",
    "PORT",
    "PYTHONDONTWRITEBYTECODE",
    "PYTHONIOENCODING",
    "PYTHONUNBUFFERED",
    "PYTHONUTF8",
    "RUST_BACKTRACE",
    "RUST_LOG",
    "TERM",
    "TZ",
];

/// Whether a word assigns a variable that is not known to change what a
/// program does beyond its own output, such as `LC_ALL=C` or `NO_COLOR=1`.
fn is_harmless_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=').filter(|_| is_assignment(word)) else {
        return false;
    };
    let name = name.to_ascii_uppercase();
    name.starts_with("LC_") || HARMLESS_VARIABLES.contains(&name.as_str())
}

/// Splits a command line into the commands it runs, nested ones included.
///
/// A substitution, a subshell, and a script handed to a shell or to
/// `env -S` each contribute their own commands, so a rule has to cover every
/// one of them.
#[must_use]
pub fn split(line: &str) -> Vec<Command> {
    let mut parser = Parser::new(line, 0);
    let _ = parser.list(None);
    parser.into_commands()
}

/// Joins words back into a line, with the program rewritten by `name`.
fn join(words: &[String], name: fn(&str) -> &str) -> String {
    let mut out = String::new();
    for (index, word) in words.iter().enumerate() {
        if index > 0 {
            out.push(' ');
        }
        out.push_str(if index == 0 { name(word) } else { word });
    }
    out
}

/// Returns the file name a program is named by, whatever path precedes it.
fn base_name(program: &str) -> &str {
    program.rsplit(['/', '\\']).next().unwrap_or(program)
}

/// Removes what runs before the program: keywords, assignments, and wrappers.
///
/// A string handed to `env -S` is a command line of its own, so it is
/// collected into `scripts` as it is passed over.
fn unwrap<'a>(mut words: &'a [String], scripts: &mut Vec<String>) -> &'a [String] {
    while let Some((first, rest)) = words.split_first() {
        if LEADING_KEYWORDS.contains(&first.as_str()) || is_assignment(first) {
            words = rest;
            continue;
        }
        let name = base_name(first);
        let Some((_, takes_value)) = WRAPPERS.iter().find(|(wrapper, _)| *wrapper == name) else {
            break;
        };
        let mut index = 0_usize;
        while let Some(option) = rest.get(index) {
            if option == "--" {
                index = index.saturating_add(1);
                break;
            }
            if !option.starts_with('-') {
                break;
            }
            let (consumes, value) =
                option_value(option, takes_value, rest.get(index.saturating_add(1)));
            if name == "env"
                && let Some(value) = value
                && is_split_string(option)
            {
                scripts.push(value.to_owned());
            }
            index = index.saturating_add(if consumes { 2 } else { 1 });
        }
        words = rest.get(index..).unwrap_or_default();
    }
    words
}

/// Returns whether an option consumes the next word, and the value it takes.
///
/// A short cluster such as `-iS` takes its value from the rest of the cluster
/// or, when the value-taking letter is last, from the next word.
fn option_value<'a>(
    option: &'a str,
    takes_value: &[&str],
    next: Option<&'a String>,
) -> (bool, Option<&'a str>) {
    if takes_value.contains(&option) {
        return (true, next.map(String::as_str));
    }
    if let Some((flag, value)) = option.split_once('=')
        && flag.starts_with("--")
    {
        return (false, takes_value.contains(&flag).then_some(value));
    }
    if option.starts_with("--") {
        return (false, None);
    }
    for (offset, letter) in option.char_indices().skip(1) {
        let short = format!("-{letter}");
        if takes_value.contains(&short.as_str()) {
            let rest = &option[offset.saturating_add(letter.len_utf8())..];
            return if rest.is_empty() {
                (true, next.map(String::as_str))
            } else {
                (false, Some(rest))
            };
        }
    }
    (false, None)
}

/// Returns true for the `env` option that splits its value into a command.
fn is_split_string(option: &str) -> bool {
    option.starts_with("--split-string")
        || (option.starts_with('-') && !option.starts_with("--") && option.contains('S'))
}

/// How a redirection treats its target.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Redirect {
    /// Writes the target, unless it is `/dev/null`.
    Output,
    /// Duplicates a descriptor when the target is one, and writes a file
    /// otherwise.
    Duplicate,
    /// Reads the target, which changes nothing.
    Input,
    /// Hands the target on as text.
    Text,
    /// A here-document, whose body this reader does not follow.
    HereDocument,
}

impl Redirect {
    /// Returns true when redirecting to `target` writes a file.
    fn writes_to(self, target: &str) -> bool {
        match self {
            Self::Output => target != "/dev/null",
            Self::Duplicate => {
                target != "-" && !target.chars().all(|character| character.is_ascii_digit())
            }
            Self::Input | Self::Text => false,
            Self::HereDocument => true,
        }
    }
}

/// The command being read, until a separator ends it.
#[derive(Debug)]
struct Pending {
    start: usize,
    words: Vec<String>,
    shapes: Vec<Shape>,
    word: String,
    shape: Shape,
    in_word: bool,
    redirect: Option<Redirect>,
    writes: Vec<Word>,
    reads: Vec<Word>,
    /// Where the redirection being read starts.
    redirect_at: usize,
    /// Where each redirection starts and ends.
    cuts: Vec<(usize, usize)>,
    needs_exact: bool,
    unread: bool,
    opens_group: bool,
}

impl Pending {
    fn at(start: usize) -> Self {
        Self {
            start,
            words: Vec::new(),
            shapes: Vec::new(),
            word: String::new(),
            shape: Shape::default(),
            in_word: false,
            redirect: None,
            writes: Vec::new(),
            reads: Vec::new(),
            redirect_at: start,
            cuts: Vec::new(),
            needs_exact: false,
            unread: false,
            opens_group: false,
        }
    }

    fn push(&mut self, character: char) {
        self.word.push(character);
        self.in_word = true;
    }

    /// Adds a character no quote covers, noting what the shell makes of it.
    fn push_bare(&mut self, character: char) {
        match character {
            '$' | '{' | '}' => self.shape.expands = true,
            '~' if !self.in_word || self.word.ends_with(['=', ':']) => self.shape.expands = true,
            '*' | '?' | '[' => self.shape.pattern = true,
            _ => {}
        }
        self.push(character);
    }

    /// Ends the word being read, which `at` follows.
    fn end_word(&mut self, at: usize) {
        if !self.in_word {
            return;
        }
        let word = std::mem::take(&mut self.word);
        let shape = std::mem::take(&mut self.shape);
        self.in_word = false;
        if let Some(redirect) = self.redirect.take() {
            self.cuts.push((self.redirect_at, at));
            if redirect.writes_to(&word) {
                self.needs_exact = true;
                self.writes.push(Word { text: word, shape });
            } else if redirect == Redirect::Input {
                self.reads.push(Word { text: word, shape });
            }
        } else {
            self.words.push(word);
            self.shapes.push(shape);
        }
    }
}

/// A reader over one command line.
struct Parser {
    chars: Vec<char>,
    pos: usize,
    depth: usize,
    commands: Vec<Command>,
    too_deep: bool,
}

impl Parser {
    fn new(line: &str, depth: usize) -> Self {
        Self {
            chars: line.chars().collect(),
            pos: 0,
            depth,
            commands: Vec::new(),
            too_deep: false,
        }
    }

    fn into_commands(mut self) -> Vec<Command> {
        if self.too_deep {
            for command in &mut self.commands {
                command.needs_exact = true;
                command.unread = true;
            }
        }
        self.commands
    }

    fn peek(&self, ahead: usize) -> Option<char> {
        self.chars.get(self.pos.saturating_add(ahead)).copied()
    }

    fn advance(&mut self, count: usize) {
        self.pos = self.pos.saturating_add(count).min(self.chars.len());
    }

    /// Reads commands until `close` or the end of the line, returning true
    /// when the list ended where it was expected to.
    fn list(&mut self, close: Option<char>) -> bool {
        let mut pending = Pending::at(self.pos);
        while let Some(character) = self.peek(0) {
            if close == Some(character) {
                self.finish(pending, self.pos);
                self.advance(1);
                return true;
            }
            match character {
                '\\' => self.escape(&mut pending),
                '\'' => self.single_quoted(&mut pending, false),
                '"' => self.double_quoted(&mut pending),
                '$' if self.peek(1) == Some('\'') => {
                    self.advance(1);
                    self.single_quoted(&mut pending, true);
                }
                '$' if self.peek(1) == Some('"') => {
                    self.advance(1);
                    // The shell looks this text up in a translation.
                    pending.shape.expands = true;
                    self.double_quoted(&mut pending);
                }
                '$' if self.peek(1) == Some('(') => self.substitution(&mut pending, 2, ')'),
                '`' => self.substitution(&mut pending, 1, '`'),
                '<' | '>' if self.peek(1) == Some('(') => self.substitution(&mut pending, 2, ')'),
                '<' | '>' => self.redirect(&mut pending),
                '&' if self.peek(1) == Some('>') => self.redirect(&mut pending),
                '(' => {
                    pending.opens_group = pending.in_word
                        || pending
                            .words
                            .iter()
                            .any(|word| !LEADING_KEYWORDS.contains(&word.as_str()));
                    self.finish(pending, self.pos);
                    self.advance(1);
                    let _ = self.nest(Some(')'));
                    pending = Pending::at(self.pos);
                }
                ')' | ';' | '&' | '|' | '\n' => {
                    self.finish(pending, self.pos);
                    self.advance(1);
                    pending = Pending::at(self.pos);
                }
                '#' if !pending.in_word => self.comment(),
                ' ' | '\t' | '\r' => {
                    pending.end_word(self.pos);
                    self.advance(1);
                }
                other => {
                    pending.push_bare(other);
                    self.advance(1);
                }
            }
        }
        if close.is_some() {
            pending.needs_exact = true;
            pending.unread = true;
        }
        self.finish(pending, self.pos);
        close.is_none()
    }

    /// Reads a nested list, unless the line is nested too deeply to follow.
    fn nest(&mut self, close: Option<char>) -> bool {
        if self.depth >= MAX_DEPTH {
            self.too_deep = true;
            self.pos = self.chars.len();
            return false;
        }
        self.depth = self.depth.saturating_add(1);
        let closed = self.list(close);
        self.depth = self.depth.saturating_sub(1);
        closed
    }

    /// Reads a command line handed to another interpreter.
    fn nest_line(&mut self, line: &str) {
        if self.depth >= MAX_DEPTH {
            self.too_deep = true;
            return;
        }
        let mut nested = Parser::new(line, self.depth.saturating_add(1));
        let _ = nested.list(None);
        self.too_deep |= nested.too_deep;
        self.commands.append(&mut nested.commands);
    }

    /// Records the command read so far, and any command line it hands on.
    fn finish(&mut self, mut pending: Pending, end: usize) {
        pending.end_word(end);
        if pending.redirect.is_some() {
            pending.needs_exact = true;
            pending.unread = true;
        }
        let closing_only = pending
            .words
            .iter()
            .all(|word| CLOSING_KEYWORDS.contains(&word.as_str()));
        if closing_only && !pending.needs_exact {
            return;
        }
        let start = pending.start.min(end);
        let written = |from: usize, to: usize| -> String {
            let text = self.chars.get(from..to).unwrap_or_default();
            text.iter().collect::<String>().trim().to_owned()
        };
        let raw = written(start, end);
        let mut kept: Vec<String> = Vec::new();
        let mut from = start;
        for &(cut, after) in pending.cuts.iter().chain(&[(end, end)]) {
            let part = written(from, cut);
            if !part.is_empty() {
                kept.push(part);
            }
            from = after;
        }
        let command = Command {
            raw,
            words: pending.words,
            needs_exact: pending.needs_exact,
            shapes: pending.shapes,
            bare: kept.join(" "),
            writes: pending.writes,
            reads: pending.reads,
            unread: pending.unread,
            opens_group: pending.opens_group,
        };
        for script in command.scripts() {
            self.nest_line(&script);
        }
        self.commands.push(command);
    }

    fn escape(&mut self, pending: &mut Pending) {
        match self.peek(1) {
            // A line continuation joins the two lines into one word.
            Some('\n') => self.advance(2),
            Some(next) => {
                pending.push(next);
                pending.shape.quoted = true;
                self.advance(2);
            }
            None => self.advance(1),
        }
    }

    fn single_quoted(&mut self, pending: &mut Pending, escapes: bool) {
        self.advance(1);
        pending.in_word = true;
        pending.shape.quoted = true;
        // `$'...'` decodes escapes that this reader only passes over.
        pending.shape.expands |= escapes;
        loop {
            match self.peek(0) {
                Some('\'') => {
                    self.advance(1);
                    return;
                }
                Some('\\') if escapes => {
                    if let Some(next) = self.peek(1) {
                        pending.word.push(next);
                    }
                    self.advance(2);
                }
                Some(character) => {
                    pending.word.push(character);
                    self.advance(1);
                }
                None => {
                    pending.needs_exact = true;
                    pending.unread = true;
                    return;
                }
            }
        }
    }

    fn double_quoted(&mut self, pending: &mut Pending) {
        self.advance(1);
        pending.in_word = true;
        pending.shape.quoted = true;
        loop {
            match self.peek(0) {
                Some('"') => {
                    self.advance(1);
                    return;
                }
                Some('\\') => match self.peek(1) {
                    Some('\n') => self.advance(2),
                    Some(next @ ('"' | '\\' | '$' | '`')) => {
                        pending.word.push(next);
                        self.advance(2);
                    }
                    _ => {
                        pending.word.push('\\');
                        self.advance(1);
                    }
                },
                Some('$') if self.peek(1) == Some('(') => self.substitution(pending, 2, ')'),
                Some('`') => self.substitution(pending, 1, '`'),
                Some(character) => {
                    pending.shape.expands |= character == '$';
                    pending.word.push(character);
                    self.advance(1);
                }
                None => {
                    pending.needs_exact = true;
                    pending.unread = true;
                    return;
                }
            }
        }
    }

    /// Reads a substitution, whose commands run before the one around it.
    fn substitution(&mut self, pending: &mut Pending, open: usize, close: char) {
        let start = self.pos;
        self.advance(open);
        if !self.nest(Some(close)) {
            pending.needs_exact = true;
            pending.unread = true;
        }
        pending.shape.expands = true;
        let end = self.pos.min(self.chars.len());
        pending.word.extend(&self.chars[start..end]);
        pending.in_word = true;
    }

    fn redirect(&mut self, pending: &mut Pending) {
        let mut start = self.pos;
        // A descriptor number written against the operator belongs to it.
        if pending.in_word
            && !pending.word.is_empty()
            && pending
                .word
                .chars()
                .all(|character| character.is_ascii_digit())
        {
            start = start.saturating_sub(pending.word.chars().count());
            pending.word.clear();
            pending.shape = Shape::default();
            pending.in_word = false;
        } else {
            pending.end_word(start);
        }
        pending.redirect_at = start;
        let (redirect, length) = match (self.peek(0), self.peek(1), self.peek(2)) {
            (Some('<'), Some('<'), Some('<')) => (Redirect::Text, 3),
            (Some('<'), Some('<'), Some('-')) => (Redirect::HereDocument, 3),
            (Some('<'), Some('<'), _) => (Redirect::HereDocument, 2),
            (Some('<'), Some('&'), _) => (Redirect::Input, 2),
            (Some('<'), Some('>'), _) => (Redirect::Output, 2),
            (Some('<'), _, _) => (Redirect::Input, 1),
            (Some('>'), Some('&'), _) => (Redirect::Duplicate, 2),
            (Some('>'), Some('>' | '|'), _) => (Redirect::Output, 2),
            (Some('&'), Some('>'), Some('>')) => (Redirect::Output, 3),
            (Some('&'), Some('>'), _) => (Redirect::Output, 2),
            _ => (Redirect::Output, 1),
        };
        self.advance(length);
        if redirect == Redirect::HereDocument {
            pending.needs_exact = true;
            pending.unread = true;
        }
        pending.redirect = Some(redirect);
    }

    fn comment(&mut self) {
        while let Some(character) = self.peek(0) {
            if character == '\n' {
                return;
            }
            self.advance(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raws(line: &str) -> Vec<String> {
        split(line).into_iter().map(|command| command.raw).collect()
    }

    fn allow_forms(line: &str) -> Vec<String> {
        split(line)
            .iter()
            .map(Command::allow_form)
            .collect::<Vec<_>>()
    }

    #[test]
    fn a_command_handed_to_a_windows_shell_is_split_too() {
        let commands = raws("pwsh -NoProfile -c 'Get-ChildItem; Remove-Item build'");
        assert!(
            commands
                .iter()
                .any(|command| command == "Remove-Item build"),
            "{commands:?}"
        );
        let commands = raws("cmd /c \"dir && del out.txt\"");
        assert!(
            commands.iter().any(|command| command == "del out.txt"),
            "{commands:?}"
        );
    }

    #[test]
    fn a_plain_command_is_one_command() {
        assert_eq!(raws("  git status --short "), vec!["git status --short"]);
        assert_eq!(allow_forms("git  status"), vec!["git status"]);
    }

    #[test]
    fn every_separator_starts_another_command() {
        for (line, count) in [
            ("ls; rm -rf .git", 2),
            ("ls && rm x", 2),
            ("ls || rm x", 2),
            ("ls | sh", 2),
            ("ls & rm x", 2),
            ("ls\nrm x", 2),
            ("ls |& tee", 2),
            ("ls && curl x | sh", 3),
        ] {
            assert_eq!(split(line).len(), count, "{line}");
        }
    }

    #[test]
    fn a_quoted_separator_does_not_split() {
        assert_eq!(
            allow_forms("echo \"a;b\" 'c|d' e\\&f"),
            vec!["echo a;b c|d e&f"]
        );
    }

    #[test]
    fn substitutions_and_subshells_contribute_their_commands() {
        for line in [
            "echo $(rm -rf x)",
            "echo `rm -rf x`",
            "echo \"$(rm -rf x)\"",
            "(rm -rf x)",
            "cat <(rm -rf x)",
            "bash -c 'rm -rf x'",
            "sh -lc \"rm -rf x\"",
            "env -S 'rm -rf x'",
            "env --split-string='rm -rf x'",
            "eval rm -rf x",
        ] {
            let commands = split(line);
            assert!(
                commands
                    .iter()
                    .any(|command| command.allow_form() == "rm -rf x"),
                "{line}: {commands:?}"
            );
        }
    }

    #[test]
    fn a_comment_ends_at_the_newline() {
        let commands = split("ls # it's fine\nrm -rf x");
        let forms = commands.iter().map(Command::allow_form).collect::<Vec<_>>();
        assert_eq!(forms, vec!["ls", "rm -rf x"]);
    }

    #[test]
    fn a_redirection_that_writes_needs_an_exact_rule() {
        for line in [
            "ls > out.txt",
            "ls >> out",
            "ls &> out",
            "ls >&out",
            "> out",
            "cat <<EOF",
        ] {
            assert!(
                split(line).iter().any(|command| command.needs_exact),
                "{line}"
            );
        }
        for line in [
            "ls 2>&1",
            "ls >&2",
            "ls 2>/dev/null",
            "ls < in.txt",
            "ls 2>&-",
        ] {
            let commands = split(line);
            assert_eq!(commands.len(), 1, "{line}");
            assert!(!commands[0].needs_exact, "{line}");
            assert_eq!(commands[0].allow_form(), "ls", "{line}");
        }
    }

    #[test]
    fn an_unterminated_quote_needs_an_exact_rule() {
        assert!(
            split("ls 'unclosed")
                .iter()
                .all(|command| command.needs_exact)
        );
        assert!(split("ls $(pwd").iter().any(|command| command.needs_exact));
    }

    #[test]
    fn the_allow_form_drops_only_what_cannot_change_the_program() {
        assert_eq!(allow_forms("/bin/ls -la"), vec!["ls -la"]);
        assert_eq!(allow_forms("command ls"), vec!["ls"]);
        assert_eq!(allow_forms("if ls; then pwd; fi"), vec!["ls", "pwd"]);
        assert_eq!(allow_forms("PATH=/tmp ls"), vec!["PATH=/tmp ls"]);
        assert_eq!(allow_forms("env FOO=1 ls"), vec!["env FOO=1 ls"]);
        assert_eq!(allow_forms("./ls"), vec!["./ls"]);
    }

    #[test]
    fn the_deny_forms_see_through_every_spelling_of_a_program() {
        for line in [
            " rm -rf x",
            "/bin/rm -rf x",
            "/usr/bin/rm -rf x",
            "./rm -rf x",
            "command rm -rf x",
            "env FOO=1 rm -rf x",
            "env -i rm -rf x",
            "FOO=1 rm -rf x",
            "sudo -u root rm -rf x",
            "nice -n 5 rm -rf x",
            "'rm' -rf x",
            "r\\m -rf x",
        ] {
            let forms = split(line)
                .iter()
                .flat_map(Command::deny_forms)
                .collect::<Vec<_>>();
            assert!(forms.contains(&"rm -rf x".to_owned()), "{line}: {forms:?}");
        }
    }

    #[test]
    fn what_stands_before_a_program_is_passed_over_when_it_changes_nothing() {
        let stripped = |line: &str| split(line)[0].stripped().argv().join(" ");
        for (line, expected) in [
            ("LANG=C ls", "ls"),
            ("LC_ALL=C NO_COLOR=1 sort a", "sort a"),
            ("timeout 5 ls", "ls"),
            ("timeout -k 5 -s KILL 1.5m ls -l", "ls -l"),
            ("CI=1 timeout --signal=INT 10s ls", "ls"),
            ("if timeout 5 ls", "ls"),
            // These say what runs, or are read by what runs.
            ("PATH=/tmp ls", "PATH=/tmp ls"),
            // Nor is a name nobody here knows: it may name a program.
            ("FOO=1 ls", "FOO=1 ls"),
            ("RUSTFMT=./x cargo fmt", "RUSTFMT=./x cargo fmt"),
            ("VISUAL=./x git commit", "VISUAL=./x git commit"),
            ("LD_PRELOAD=x ls", "LD_PRELOAD=x ls"),
            ("GIT_PAGER=x git log", "GIT_PAGER=x git log"),
            ("RIPGREP_CONFIG_PATH=x rg a", "RIPGREP_CONFIG_PATH=x rg a"),
            ("FOO=$(id) ls", "FOO=$(id) ls"),
            ("FOO=1", "FOO=1"),
            ("timeout ls", "timeout ls"),
            ("timeout 5", "timeout 5"),
            ("timeout --unknown 5 ls", "timeout --unknown 5 ls"),
            ("timeout 5 FOO=1 ls", "FOO=1 ls"),
        ] {
            let line_commands = split(line);
            let command = line_commands.last().expect("a command");
            assert_eq!(command.stripped().argv().join(" "), expected, "{line}");
        }
        assert_eq!(stripped("ls"), "ls");
        for line in ["PATH=/tmp timeout 5 rm a", "FOO=1 rm a", "timeout 5 rm a"] {
            assert_eq!(split(line)[0].behind_prefixes().join(" "), "rm a", "{line}");
        }
    }

    #[test]
    fn a_command_without_its_redirections_reads_back_the_same() {
        for (line, expected) in [
            ("cargo test > out.txt 2>&1", "cargo test"),
            ("grep 'a b' f >> out", "grep 'a b' f"),
            ("echo it\\'s '' > out", "echo it\\'s ''"),
            // A quote would keep the shell from putting anything in its place.
            (">out cat ~/a*  <\"$HOME/b c\" $X", "cat ~/a* $X"),
            ("cat 2>/dev/null a 1>&2", "cat a"),
            ("cat a <<< \"b c\"", "cat a"),
        ] {
            let command = split(line).swap_remove(0);
            assert_eq!(command.bare, expected, "{line}");
            let again = split(&command.bare).swap_remove(0);
            assert_eq!(again.words, command.words, "{line}");
            assert_eq!(again.shapes, command.shapes, "{line}");
        }
    }

    #[test]
    fn closing_keywords_run_nothing() {
        assert_eq!(
            allow_forms("for f in a; do rm $f; done"),
            vec!["for f in a", "rm $f"]
        );
        assert_eq!(allow_forms("{ ls; }"), vec!["ls"]);
    }

    #[test]
    fn deep_nesting_is_bounded_and_needs_an_exact_rule() {
        let line = format!("{}ls{}", "$(".repeat(10_000), ")".repeat(10_000));
        let commands = split(&line);
        assert!(!commands.is_empty());
        assert!(commands.iter().all(|command| command.needs_exact));
    }
}

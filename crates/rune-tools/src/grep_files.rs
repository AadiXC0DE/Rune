//! Regular-expression and plain-text search with pagination, counts, and
//! explicit truncation.

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

use camino::{Utf8Path, Utf8PathBuf};
use rune_core::channel::{Receiver, Sender, unbounded};
use rune_core::encoding;
use rune_core::error::{ErrorCode, Result, RuneError};

use crate::contract::{Activity, ExecutionContext, Tool, ToolOutput, validate_closed_arguments};
use crate::workspace::{
    FileLimits, MAX_MATCH_LINE_BYTES, Walker, bool_arg, compile_glob, default_root, display_in,
    join_capped, read_line_bounded_observed, resolve, roots, string_arg, summarize, usize_arg,
    walk_notes,
};

/// How often traversal checks for cancellation between files.
const CANCEL_CHECK_INTERVAL: usize = 256;

/// Most bytes shown of a line. A file on one line would otherwise fill the whole answer.
const SHOWN_BYTES: usize = 300;

/// How much of a cut line is shown before the first match in it.
const LEAD_BYTES: usize = 100;

/// Bytes read to decide whether a file is binary.
const PROBE_BYTES: usize = 8 * 1024;

/// Names listed before a footer says how many more there are.
const MAX_LISTED_NAMES: usize = 20;

/// Largest context window a model may request, bounding the ring allocation.
const MAX_CONTEXT_LINES: usize = 1000;

/// Characters that make a pattern a regular expression rather than plain text.
const REGEX_METACHARACTERS: &[char] = &[
    '\\', '.', '+', '*', '?', '(', ')', '[', ']', '{', '}', '^', '$', '|',
];

/// Largest compiled regular expression, in bytes.
const REGEX_SIZE_LIMIT: usize = 1 << 20;

/// Most threads one search reads files with, and never more than the machine
/// has processors.
///
/// Opening a file is what a first search waits for where a virus scanner reads
/// each one before it is handed over: on such a machine 16 threads read a new
/// tree about 1.7 times as fast as 8.
const MAX_THREADS: usize = 16;

/// Files read ahead of the first one whose findings are not in the report yet,
/// for each thread. Bounds what waits for a slow file in front of it.
const READ_AHEAD: usize = 4;

/// Bytes of one file's findings, and of one of its lines, that a thread holds
/// while files before it are still being read. A file that needs more is read
/// when its turn comes, so only one file at a time ever takes more than this.
const HELD_BYTES: usize = 64 * 1024;

/// Searches file contents with a regular expression, or for plain text.
#[derive(Clone, Copy, Debug, Default)]
pub struct GrepFiles {
    limits: FileLimits,
}

impl GrepFiles {
    /// Builds a search with the configured caps.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds a search with explicit caps.
    #[must_use]
    pub const fn with_limits(limits: FileLimits) -> Self {
        Self { limits }
    }

    /// Runs a search with up to `threads` threads, reading each file through
    /// `open`.
    fn search(
        &self,
        arguments: &serde_json::Value,
        context: &ExecutionContext,
        threads: usize,
        open: &Opener<'_>,
    ) -> Result<ToolOutput> {
        context.check_cancelled()?;
        validate_closed_arguments(arguments, &self.input_schema())?;
        let query = parse(self, arguments, context)?;
        let include = match query.include.as_deref() {
            Some(pattern) => Some(compile_glob("include", pattern, &query.root)?),
            None => None,
        };

        let normalised = roots(context);
        let label = display_in(&normalised, &query.root);
        let mut walker =
            Walker::new(&query.root, self.limits.walk_files)?.without_private(context.workspace());
        let mut report = Report::default();
        let mut scanned = 0_usize;
        let mut searched = 0_usize;
        let files = std::iter::from_fn(|| {
            for entry in walker.by_ref() {
                if scanned.is_multiple_of(CANCEL_CHECK_INTERVAL)
                    && let Err(err) = context.check_cancelled()
                {
                    return Some(Err(err));
                }
                scanned = scanned.saturating_add(1);
                if include
                    .as_ref()
                    .is_none_or(|include| include.is_match(&entry.relative))
                {
                    searched = searched.saturating_add(1);
                    return Some(Ok(Candidate {
                        display: display_in(&normalised, &entry.path),
                        path: entry.path,
                    }));
                }
            }
            None
        });
        let search = Search {
            query: &query,
            context,
            open,
            page_full: AtomicBool::new(false),
        };
        search.run(files, threads, &mut report)?;
        report.searched = searched;

        context.check_cancelled()?;
        Ok(ToolOutput::success(render(
            &query,
            &label,
            &report,
            &walker,
            self.limits.output_cap(context),
        )))
    }
}

impl Tool for GrepFiles {
    fn name(&self) -> &'static str {
        "grep_files"
    }

    fn description(&self) -> &'static str {
        "Search file contents with a regular expression. Skips binary files."
    }

    fn input_schema(&self) -> serde_json::Value {
        let mut schema = rune_core::tool_schema!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string"
                },
                "literal": {
                    "type": "boolean",
                    "description": "Match the pattern as plain text."
                },
                "path": {
                    "type": "string",
                    "description": "Defaults to the workspace root."
                },
                "include": {
                    "type": "string",
                    "description": "Glob filter, for example `**/*.rs`."
                },
                "case_insensitive": {
                    "type": "boolean"
                },
                "mode": {
                    "type": "string",
                    "enum": ["matches", "files_with_matches", "count"],
                    "description": "Lines, file names, or counts."
                },
                "head_limit": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Entries to return."
                },
                "offset": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Entries to skip."
                },
                "context_lines": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": 0,
                    "description": "Lines around each match."
                }
            },
            "required": ["pattern"],
            "additionalProperties": false
        });
        schema["properties"]["context_lines"]["maximum"] = MAX_CONTEXT_LINES.into();
        schema
    }

    fn activity(&self) -> Activity {
        Activity::Search
    }

    fn permission_target(&self, arguments: &serde_json::Value) -> Option<String> {
        arguments
            .get("path")
            .and_then(serde_json::Value::as_str)
            .or_else(|| arguments.get("pattern").and_then(serde_json::Value::as_str))
            .map(str::to_owned)
    }

    fn call(
        &self,
        arguments: &serde_json::Value,
        context: &ExecutionContext,
    ) -> Result<ToolOutput> {
        // A platform without threads, such as a browser, reports no parallelism.
        let threads = std::thread::available_parallelism()
            .map_or(1, std::num::NonZero::get)
            .min(MAX_THREADS);
        self.search(arguments, context, threads, &|path| {
            File::open(path.as_std_path())
        })
    }
}

/// Opens a file for reading.
type Opener<'a> = dyn Fn(&Utf8Path) -> std::io::Result<File> + Sync + 'a;

/// One file to search.
struct Candidate {
    path: Utf8PathBuf,
    /// The path as the model should see it.
    display: String,
}

/// What one search shares between the threads that read files.
struct Search<'a> {
    query: &'a Query,
    context: &'a ExecutionContext,
    open: &'a Opener<'a>,
    /// Whether the report holds every line it can show, so a file read from now
    /// on is only counted.
    page_full: AtomicBool,
}

/// What a thread found in a file whose place in the result is not known yet.
enum Ahead {
    /// The whole file was read, or could not be.
    Read(std::result::Result<Found, ScanError>),
    /// The file has to be read when its turn comes.
    Later,
}

impl Search<'_> {
    /// Searches `files`, folding what each holds into the report in order.
    ///
    /// Several threads read files, and this one lists them and adds their
    /// findings to the report in the order they were listed, so a result does
    /// not depend on which file was read first. Which lines of a file are on the
    /// page depends on how many matches came before it, which a thread cannot
    /// know, so it holds the lines a page starting before the file would show.
    /// Where that is not what the page needs, the file is read again here.
    ///
    /// With one thread, or when none can be started, every file is read here.
    fn run(
        &self,
        mut files: impl Iterator<Item = Result<Candidate>>,
        threads: usize,
        report: &mut Report,
    ) -> Result<()> {
        if threads < 2 {
            return files.try_for_each(|file| self.read_now(&file?, report));
        }
        let ahead = threads.saturating_mul(READ_AHEAD);
        // Declared outside the scope, which waits for the threads: they borrow
        // the receiver and stop once the sender is gone.
        let (jobs, waiting) = unbounded::<(usize, Candidate)>();
        let waiting = Mutex::new(waiting);
        std::thread::scope(|scope| {
            let jobs = jobs;
            let (done, results) = unbounded::<(usize, Candidate, Ahead)>();
            let mut running = 0_usize;
            // Files handed out and not in the report yet, the first one in front.
            let mut held: VecDeque<Option<(Candidate, Ahead)>> = VecDeque::new();
            let mut first = 0_usize;
            loop {
                while held.len() < ahead
                    && let Some(file) = files.next()
                {
                    let file = file?;
                    // One thread for each file up to the most there may be, so a
                    // search of a few files starts only a few.
                    if running < threads {
                        let done = done.clone();
                        let waiting = &waiting;
                        let started = std::thread::Builder::new()
                            .name("rune-search".to_owned())
                            .spawn_scoped(scope, move || self.work(waiting, &done));
                        if started.is_ok() {
                            running = running.saturating_add(1);
                        }
                    }
                    if running == 0 {
                        self.read_now(&file, report)?;
                        continue;
                    }
                    let index = first.saturating_add(held.len());
                    held.push_back(None);
                    let _ = jobs.send((index, file));
                }
                if held.is_empty() {
                    return Ok(());
                }
                while !matches!(held.front(), Some(Some(_))) {
                    let Ok((index, file, found)) = results.recv() else {
                        return Err(RuneError::new(
                            ErrorCode::Internal,
                            "a search thread stopped early",
                        ));
                    };
                    if let Some(slot) = held.get_mut(index.saturating_sub(first)) {
                        *slot = Some((file, found));
                    }
                }
                while let Some(Some((file, found))) = held.pop_front_if(|slot| slot.is_some()) {
                    first = first.saturating_add(1);
                    self.fold(&file, found, report)?;
                }
            }
        })
    }

    /// Reads files as they are handed out, until there are no more.
    fn work(
        &self,
        waiting: &Mutex<Receiver<(usize, Candidate)>>,
        done: &Sender<(usize, Candidate, Ahead)>,
    ) {
        loop {
            // The lock is held only while waiting for a file, never while one
            // is read.
            let job = waiting
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .recv();
            let Ok((index, file)) = job else {
                return;
            };
            // A panic here would leave the search waiting for this file. Read
            // again in its turn, it panics where the caller handles it.
            let found =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.read_ahead(&file)))
                    .unwrap_or(Ahead::Later);
            if done.send((index, file, found)).is_err() {
                return;
            }
        }
    }

    /// Reads a file before its turn, holding a bounded part of what it shows.
    fn read_ahead(&self, file: &Candidate) -> Ahead {
        let hold = Hold::Ahead {
            lines: !self.page_full.load(Ordering::Relaxed),
        };
        match self.read(file, 0, hold) {
            Err(ScanError::TooLong) => Ahead::Later,
            read => Ahead::Read(read),
        }
    }

    /// Reads a file in its turn and adds it to the report.
    fn read_now(&self, file: &Candidate, report: &mut Report) -> Result<()> {
        let skip = self.query.offset.saturating_sub(report.matches);
        let read = self.read(file, skip, Hold::Page);
        self.add(file, read, report)
    }

    /// Adds a file read ahead to the report, reading it again when what was
    /// held is not what the page needs.
    fn fold(&self, file: &Candidate, ahead: Ahead, report: &mut Report) -> Result<()> {
        let Ahead::Read(mut read) = ahead else {
            return self.read_now(file, report);
        };
        // What was held starts at the file's first match, so it is what the
        // page shows only when the page starts before this file.
        if let Ok(found) = &mut read
            && !(found.complete && report.matches >= self.query.offset)
        {
            let on_the_page = self.query.mode == Mode::Matches
                && found.matches > 0
                && report.hits.len() < self.query.head_limit
                && report.matches.saturating_add(found.matches) > self.query.offset;
            if on_the_page {
                return self.read_now(file, report);
            }
            found.hits.clear();
        }
        self.add(file, read, report)
    }

    /// Adds what one file held to the report.
    fn add(
        &self,
        file: &Candidate,
        read: std::result::Result<Found, ScanError>,
        report: &mut Report,
    ) -> Result<()> {
        match read {
            Ok(found) => report.add(found, &file.display, self.query),
            Err(ScanError::Binary) => report.binary.push(file.display.clone()),
            Err(ScanError::Unreadable(reason)) => {
                report.unreadable.push((file.display.clone(), reason));
            }
            Err(ScanError::Cancelled(err)) => return Err(err),
            // Only a file read ahead is given up on for its size.
            Err(ScanError::TooLong) => {}
        }
        if report.hits.len() >= self.query.head_limit {
            self.page_full.store(true, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Searches one file whose first `skip` matches are before the page.
    fn read(
        &self,
        file: &Candidate,
        skip: usize,
        hold: Hold,
    ) -> std::result::Result<Found, ScanError> {
        let display = &file.display;
        self.context
            .check_cancelled()
            .map_err(ScanError::Cancelled)?;
        let opened = (self.open)(&file.path).map_err(|err| {
            ScanError::Unreadable(format!("`{display}` could not be read: {err}"))
        })?;
        let mut reader = BufReader::with_capacity(PROBE_BYTES, opened);
        let found = |mut reader: &mut dyn BufRead| {
            read_matches(&mut reader, display, self.query, skip, hold, self.context)
        };
        // Its zero bytes would have it taken for no text.
        if let Some(encoding) = encoding::utf16(reader.fill_buf().unwrap_or_default()) {
            reader.consume(2);
            let text = crate::utf16::Utf16::new(reader, encoding);
            return found(&mut BufReader::with_capacity(PROBE_BYTES, text));
        }
        found(&mut reader)
    }
}

/// Everything a call asked for, already validated.
struct Query {
    pattern: String,
    root: Utf8PathBuf,
    include: Option<String>,
    case_insensitive: bool,
    mode: Mode,
    head_limit: usize,
    offset: usize,
    context_lines: usize,
    /// How each line is tested.
    matcher: Pattern,
    /// Why a pattern that looked like a regular expression was searched as
    /// plain text.
    fallback: Option<String>,
}

impl Query {
    /// Where the first match in a line begins and ends, and how many follow it.
    fn matches_in(&self, text: &str) -> (Option<(usize, usize)>, usize) {
        let literal;
        let regex = match &self.matcher {
            Pattern::Regex(regex) => regex,
            Pattern::Literal => {
                let built = regex::bytes::RegexBuilder::new(&regex::escape(&self.pattern))
                    .case_insensitive(self.case_insensitive)
                    .size_limit(REGEX_SIZE_LIMIT)
                    .build();
                let Ok(built) = built else {
                    return (None, 0);
                };
                literal = built;
                &literal
            }
        };
        let mut found = regex.find_iter(text.as_bytes());
        let first = found.next().map(|first| (first.start(), first.end()));
        (first, found.count())
    }
}

/// How a line is tested against the pattern.
enum Pattern {
    /// The streaming plain-text matcher.
    Literal,
    /// A compiled regular expression, tested on each line without its terminator.
    Regex(regex::bytes::Regex),
}

/// Chooses the matcher for a pattern, falling back to plain text with a reason
/// when the pattern does not compile.
fn compile(pattern: &str, literal: bool, case_insensitive: bool) -> (Pattern, Option<String>) {
    if literal || !pattern.contains(REGEX_METACHARACTERS) {
        return (Pattern::Literal, None);
    }
    let built = regex::bytes::RegexBuilder::new(pattern)
        .case_insensitive(case_insensitive)
        .unicode(true)
        .multi_line(true)
        .size_limit(REGEX_SIZE_LIMIT)
        .build();
    match built {
        Ok(regex) => (Pattern::Regex(regex), None),
        Err(err) => {
            let reason = match err {
                regex::Error::Syntax(text) => text
                    .lines()
                    .filter_map(|line| line.strip_prefix("error: "))
                    .next_back()
                    .unwrap_or("unsupported pattern")
                    .to_owned(),
                regex::Error::CompiledTooBig(_) => "the compiled pattern is over 1 MiB".to_owned(),
                _ => "unsupported pattern".to_owned(),
            };
            (Pattern::Literal, Some(reason))
        }
    }
}

/// Parses and validates the arguments.
fn parse(
    tool: &GrepFiles,
    arguments: &serde_json::Value,
    context: &ExecutionContext,
) -> Result<Query> {
    let pattern = string_arg(arguments, "pattern")?
        .ok_or_else(|| RuneError::missing_field("pattern"))?
        .to_owned();
    if pattern.is_empty() {
        return Err(RuneError::invalid_field("pattern", "pattern is empty"));
    }
    if pattern.contains('\n') || pattern.contains('\r') {
        return Err(RuneError::invalid_field(
            "pattern",
            "pattern spans lines, and this search is line-oriented",
        ));
    }

    let context_lines = usize_arg(arguments, "context_lines")?.unwrap_or(0);
    if context_lines > MAX_CONTEXT_LINES {
        return Err(RuneError::invalid_field(
            "context_lines",
            format!("`context_lines` must be at most {MAX_CONTEXT_LINES}"),
        )
        .with_observed(context_lines.to_string()));
    }

    let root = match string_arg(arguments, "path")? {
        Some(raw) => resolve(context, raw)?.path,
        None => default_root(context)?.path,
    };
    let head_limit = match usize_arg(arguments, "head_limit")? {
        Some(0) => {
            return Err(RuneError::invalid_field(
                "head_limit",
                "head_limit must be at least 1; omit it to use the list_entries limit",
            ));
        }
        Some(value) => value.min(tool.limits.list_entries),
        None => tool.limits.list_entries,
    };
    let case_insensitive = bool_arg(arguments, "case_insensitive")?.unwrap_or(false);
    let literal = bool_arg(arguments, "literal")?.unwrap_or(false);
    let (matcher, fallback) = compile(&pattern, literal, case_insensitive);
    Ok(Query {
        pattern,
        root,
        include: string_arg(arguments, "include")?.map(str::to_owned),
        case_insensitive,
        matcher,
        fallback,
        mode: Mode::of(arguments)?,
        head_limit,
        offset: usize_arg(arguments, "offset")?.unwrap_or(0),
        context_lines,
    })
}

/// The shape of the result a call asked for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Matches,
    FilesWithMatches,
    Count,
}

impl Mode {
    /// Reads the mode argument.
    fn of(arguments: &serde_json::Value) -> Result<Self> {
        match string_arg(arguments, "mode")? {
            None | Some("matches") => Ok(Self::Matches),
            Some("files_with_matches") => Ok(Self::FilesWithMatches),
            Some("count") => Ok(Self::Count),
            Some(other) => Err(RuneError::invalid_field(
                "mode",
                format!(
                    "`{other}` is not a mode; expected `matches`, `files_with_matches`, or `count`"
                ),
            )),
        }
    }
}

/// One matching line, with the lines shown around it.
#[derive(Clone, PartialEq, Eq, Debug)]
struct Hit {
    /// File the line belongs to, as the model should see it.
    file: String,
    /// 1-based line number.
    number: usize,
    /// Line text, as [`shorten`] gives it.
    text: String,
    /// Lines shown before the match, rendered as `number-text`.
    leading: Vec<String>,
    /// Lines shown after the match, rendered as `number-text`.
    trailing: Vec<String>,
}

/// What a search found.
#[derive(Default)]
struct Report {
    /// Total matching lines across every file.
    matches: usize,
    /// Files that contained at least one match.
    files: usize,
    /// Matching file names, limited to the entries this call can return.
    named: Vec<String>,
    /// The page of hits this call can return.
    hits: Vec<Hit>,
    /// Files skipped because they are binary.
    binary: Vec<String>,
    /// Files that could not be read, with the reason.
    unreadable: Vec<(String, String)>,
    /// Files the `include` filter let through, whether or not they matched.
    searched: usize,
}

/// Why a file was not searched.
#[derive(Debug)]
enum ScanError {
    /// The file is binary and was skipped.
    Binary,
    /// The file could not be read.
    Unreadable(String),
    /// Cancellation stops the entire search rather than skipping the file.
    Cancelled(RuneError),
    /// A line is longer than a file read before its turn may hold.
    TooLong,
}

/// How much of what a file shows is held while it is read.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Hold {
    /// Everything the page can show.
    Page,
    /// At most [`HELD_BYTES`], for a file read before its turn, or no line at
    /// all when `lines` is false.
    Ahead { lines: bool },
}

impl Report {
    /// Adds what one file held, keeping only what the page can show.
    fn add(&mut self, found: Found, display: &str, query: &Query) {
        self.matches = self.matches.saturating_add(found.matches);
        if found.matches > 0 {
            let file_index = self.files;
            self.files = self.files.saturating_add(1);
            if query.mode == Mode::FilesWithMatches
                && file_index >= query.offset
                && self.named.len() < query.head_limit
            {
                self.named.push(display.to_owned());
            }
        }
        // A page never exceeds head_limit, however many files contribute to it.
        for hit in found.hits {
            if self.hits.len() >= query.head_limit {
                break;
            }
            self.hits.push(hit);
        }
    }
}

/// Scans buffered chunks with cancellation checks, including oversized lines.
///
/// The plain-text matcher sees every byte of a line. A regular expression is
/// tested on the retained head of the line, so only the first
/// `MAX_MATCH_LINE_BYTES` of a longer line can match it.
///
/// Every line is examined so the counts stay exact, but only the entries inside
/// the requested page are retained, the first `skip` matches being before it.
/// That keeps memory proportional to the page rather than to the result,
/// whatever `offset` is.
fn read_matches<R: BufRead>(
    reader: &mut R,
    display: &str,
    query: &Query,
    skip: usize,
    hold: Hold,
    context: &ExecutionContext,
) -> std::result::Result<Found, ScanError> {
    context.check_cancelled().map_err(ScanError::Cancelled)?;
    let binary = reader.fill_buf().unwrap_or_default().contains(&0);
    context.check_cancelled().map_err(ScanError::Cancelled)?;
    if binary {
        return Err(ScanError::Binary);
    }

    let needle = if query.case_insensitive {
        query.pattern.to_lowercase()
    } else {
        query.pattern.clone()
    };
    let literal = match &query.matcher {
        Pattern::Literal => Some(LiteralMatcher::new(&needle, query.case_insensitive)?),
        Pattern::Regex(_) => None,
    };

    // Findings are staged here and added to the report only when the whole file
    // has been read, so a file rejected partway through leaves no trace in it.
    let mut listing = query.mode == Mode::Matches && hold != (Hold::Ahead { lines: false });
    let context_lines = if listing { query.context_lines } else { 0 };
    let mut found = Found {
        complete: listing,
        ..Found::default()
    };
    // Bytes held for a file read before its turn: its hits and context window.
    let mut held = 0_usize;
    // The context window is a ring, so only context_lines lines are ever held.
    // Every line enters it, a match included, because a match can be the line
    // before the next one.
    let mut recent: VecDeque<(usize, String)> = VecDeque::with_capacity(context_lines);
    // Lines still owed as context after the last hit on this page.
    let mut trailing = 0_usize;
    // The last line already shown, so overlapping context is shown once.
    let mut shown_through = 0_usize;
    let mut number = 0_usize;
    let mut buffer = Vec::new();

    loop {
        let mut matching = literal.as_ref().map(LiteralMatcher::line);
        let mut beyond = Beyond::default();
        let line_bytes = Cell::new(0_usize);
        let line = read_line_bounded_observed(
            reader,
            &mut buffer,
            MAX_MATCH_LINE_BYTES,
            || {
                context.check_cancelled().map_err(LineError::Failed)?;
                if hold != Hold::Page && line_bytes.get() > HELD_BYTES {
                    return Err(LineError::TooLong);
                }
                Ok(())
            },
            |chunk| {
                let before = line_bytes.get();
                line_bytes.set(before.saturating_add(chunk.len()));
                if let Some(matching) = &mut matching {
                    matching.feed(chunk);
                    beyond.note(chunk, before, matching.has_matched());
                }
            },
        )
        .map_err(|err| match err {
            LineError::TooLong => ScanError::TooLong,
            LineError::Failed(err) if err.code() == ErrorCode::Cancelled => {
                ScanError::Cancelled(err)
            }
            LineError::Failed(err) => {
                ScanError::Unreadable(format!("`{display}` could not be read: {}", err.message()))
            }
        })?;
        if line.consumed == 0 {
            break;
        }
        // Only the leading bytes were classified, so a NUL anywhere later still
        // skips the file rather than emitting mojibake or a false match.
        if line.has_nul {
            return Err(ScanError::Binary);
        }
        number = number.saturating_add(1);
        // In a file of an older program such a line is in a code page, and is searched and
        // shown as the text it is.
        let decoded = (std::str::from_utf8(&buffer).is_err() && encoding::utf16(&buffer).is_none())
            .then(|| encoding::text(&buffer, line.length > buffer.len()))
            .flatten();
        let text = decoded
            .as_deref()
            .map_or_else(|| String::from_utf8_lossy(&buffer), Cow::Borrowed);
        let text = text.trim_end_matches(['\n', '\r']);
        let matched = match &query.matcher {
            Pattern::Regex(regex) => {
                let end = buffer
                    .iter()
                    .rposition(|byte| !matches!(byte, b'\n' | b'\r'))
                    .map_or(0, |index| index.saturating_add(1));
                regex.is_match(&buffer[..end])
                    || (decoded.is_some() && regex.is_match(text.as_bytes()))
            }
            // All source chunks are searched independently of the retained head.
            Pattern::Literal => {
                matching.is_some_and(MatchingLine::finish)
                    || (decoded.is_some()
                        && !needle.is_ascii()
                        && if query.case_insensitive {
                            text.to_lowercase().contains(&needle)
                        } else {
                            text.contains(&needle)
                        })
            }
        };
        let mut recorded = false;
        if matched {
            found.matches = found.matches.saturating_add(1);
            recorded = listing && found.matches > skip && found.hits.len() < query.head_limit;
        }
        let shown = if recorded || trailing > 0 || context_lines > 0 {
            shorten(text, line.length, query, matched, &beyond)
        } else {
            String::new()
        };
        if recorded {
            let leading: Vec<String> = recent
                .iter()
                .filter(|(line, _)| *line > shown_through)
                .map(|(line, text)| format!("{line:>6}-{text}"))
                .collect();
            held = leading.iter().fold(
                held.saturating_add(size_of::<Hit>())
                    .saturating_add(display.len())
                    .saturating_add(shown.len()),
                |held, line| held.saturating_add(held_line(line)),
            );
            found.hits.push(Hit {
                file: display.to_owned(),
                number,
                text: shown.clone(),
                leading,
                trailing: Vec::new(),
            });
            shown_through = number;
            trailing = context_lines;
        } else if trailing > 0 {
            // A line after the last hit is its context whether or not it
            // matches. A match left off the page opens no window of its own,
            // so nothing after it is shown as some earlier hit's context.
            if let Some(hit) = found.hits.last_mut() {
                let line = format!("{number:>6}-{shown}");
                held = held.saturating_add(held_line(&line));
                hit.trailing.push(line);
                shown_through = number;
            }
            trailing = trailing.saturating_sub(1);
        }

        if listing && context_lines > 0 {
            held = held.saturating_add(held_line(&shown));
            recent.push_back((number, shown));
            if recent.len() > context_lines
                && let Some((_, dropped)) = recent.pop_front()
            {
                held = held.saturating_sub(held_line(&dropped));
            }
        }
        if hold != Hold::Page && held > HELD_BYTES {
            // The count is still worth finishing: by the time this file's turn
            // comes, the page may be full without it.
            listing = false;
            found.complete = false;
            found.hits = Vec::new();
            recent = VecDeque::new();
            trailing = 0;
            held = 0;
        }
    }
    Ok(found)
}

/// The part of a line around its first match, where that is past what is kept of it.
#[derive(Default)]
struct Beyond {
    /// The end of what was read of the line so far.
    tail: Vec<u8>,
    /// Where in the line the part begins, and the part.
    part: Option<(usize, Vec<u8>)>,
}

impl Beyond {
    /// Takes the next `chunk` of a line of which `before` bytes were read, in which the
    /// first match ends if `matched` says so for the first time.
    fn note(&mut self, chunk: &[u8], before: usize, matched: bool) {
        // The tail is only needed near the end of what is kept, and behind it.
        if self.part.is_some() || before < MAX_MATCH_LINE_BYTES / 2 {
            return;
        }
        let after = before.saturating_add(chunk.len());
        if !matched {
            self.tail.extend_from_slice(chunk);
            let more = self.tail.len().saturating_sub(2 * SHOWN_BYTES);
            self.tail.drain(..more);
        } else if after > MAX_MATCH_LINE_BYTES {
            let mut part = std::mem::take(&mut self.tail);
            let at = before.saturating_sub(part.len());
            part.extend_from_slice(chunk);
            self.part = Some((at, part));
        }
    }
}

/// A line as it is shown: whole when it is short, and otherwise the part around its first
/// match, with its size, where the match is and how many more there are.
fn shorten(text: &str, length: usize, query: &Query, matched: bool, beyond: &Beyond) -> String {
    if text.len() <= SHOWN_BYTES && length <= SHOWN_BYTES {
        return text.to_owned();
    }
    let (first, more) = if matched {
        query.matches_in(text)
    } else {
        (None, 0)
    };
    let part = beyond.part.as_ref().filter(|_| first.is_none());
    let part = part.map(|(at, part)| (*at, String::from_utf8_lossy(part)));
    let (offset, text, first) = match &part {
        Some((at, part)) => {
            let part = part.trim_end_matches(['\n', '\r']);
            (*at, part, query.matches_in(part).0)
        }
        None => (0, text, first),
    };
    let start = first.map_or(0, |(start, end)| {
        if offset == 0 && end <= SHOWN_BYTES {
            0
        } else {
            text.floor_char_boundary(start.saturating_sub(LEAD_BYTES))
        }
    });
    let end = text.floor_char_boundary(start.saturating_add(SHOWN_BYTES));
    let shown = text.get(start..end).unwrap_or_default();
    let mut line = String::with_capacity(SHOWN_BYTES + 80);
    if offset.saturating_add(start) > 0 {
        line.push_str("...");
    }
    line.push_str(shown);
    if offset.saturating_add(end) < length {
        line.push_str("...");
    }
    let _ = write!(line, " [line of {}", size(length));
    if let Some((start, _)) = first {
        let at = offset.saturating_add(start).saturating_add(1);
        let _ = write!(line, ", match at byte {at}");
    }
    if more > 0 {
        let _ = write!(line, ", {more} more in this line");
    }
    line.push(']');
    line
}

/// A size in the unit a person would say it in.
fn size(bytes: usize) -> String {
    match bytes {
        ..1024 => format!("{bytes} bytes"),
        1024..1_048_576 => format!("{} KB", bytes / 1024),
        _ => format!(
            "{}.{} MB",
            bytes / 1_048_576,
            bytes % 1_048_576 * 10 / 1_048_576
        ),
    }
}

/// The bytes one held line takes.
const fn held_line(line: &str) -> usize {
    size_of::<String>().saturating_add(line.len())
}

/// Why a line could not be read.
enum LineError {
    /// The read failed or was cancelled.
    Failed(RuneError),
    /// The line is longer than a file read before its turn may hold.
    TooLong,
}

impl From<std::io::Error> for LineError {
    fn from(err: std::io::Error) -> Self {
        Self::Failed(err.into())
    }
}

/// What one file contributed, staged until the file has been read in full.
#[derive(Default)]
struct Found {
    /// Matching lines in this file.
    matches: usize,
    /// Hits to report, already limited to the page.
    hits: Vec<Hit>,
    /// Whether `hits` holds every line of the page this file has.
    complete: bool,
}

/// A streaming literal search. The prefix table bounds both memory and work
/// even for patterns longer than the reader's buffer or with repeated prefixes.
struct LiteralMatcher {
    needle: Vec<u8>,
    prefixes: Vec<usize>,
    case_insensitive: bool,
    /// Lowercasing Greek sigma depends on surrounding cased characters, ignoring
    /// case-ignorable characters. Other lowercase mappings are per character.
    sigma_context: Option<(regex::Regex, regex::Regex)>,
}

impl LiteralMatcher {
    fn new(needle: &str, case_insensitive: bool) -> std::result::Result<Self, ScanError> {
        let sigma_context = if case_insensitive && needle.contains(['σ', 'ς']) {
            let compile = |pattern| {
                regex::Regex::new(pattern)
                    .map_err(|err| ScanError::Unreadable(format!("Unicode matcher: {err}")))
            };
            Some((
                compile(r"\A\p{Cased}\z")?,
                compile(r"\A\p{Case_Ignorable}\z")?,
            ))
        } else {
            None
        };
        let needle = needle.as_bytes().to_vec();
        let mut prefixes = vec![0; needle.len()];
        let mut prefix = 0;
        for index in 1..needle.len() {
            while prefix > 0 && needle[index] != needle[prefix] {
                prefix = prefixes[prefix.saturating_sub(1)];
            }
            if needle[index] == needle[prefix] {
                prefix = prefix.saturating_add(1);
            }
            prefixes[index] = prefix;
        }
        Ok(Self {
            needle,
            prefixes,
            case_insensitive,
            sigma_context,
        })
    }

    fn line(&self) -> MatchingLine<'_> {
        MatchingLine {
            matcher: self,
            state: MatchState::default(),
            final_sigma: None,
            preceding_cased: false,
            undecoded: Vec::new(),
        }
    }

    fn advance(&self, state: &mut MatchState, bytes: &[u8]) {
        for byte in bytes {
            if state.matched {
                return;
            }
            while state.prefix > 0 && *byte != self.needle[state.prefix] {
                state.prefix = self.prefixes[state.prefix.saturating_sub(1)];
            }
            if *byte == self.needle[state.prefix] {
                state.prefix = state.prefix.saturating_add(1);
            }
            state.matched = state.prefix == self.needle.len();
        }
    }
}

#[derive(Clone, Copy, Default)]
struct MatchState {
    prefix: usize,
    matched: bool,
}

/// Per-line state holds only the matcher prefix, incomplete UTF-8, and two
/// possible sigma states until its following context decides the lowercase form.
struct MatchingLine<'a> {
    matcher: &'a LiteralMatcher,
    state: MatchState,
    final_sigma: Option<MatchState>,
    preceding_cased: bool,
    undecoded: Vec<u8>,
}

impl MatchingLine<'_> {
    fn feed(&mut self, chunk: &[u8]) {
        if self.state.matched && self.final_sigma.is_none() {
            return;
        }
        // Carry incomplete UTF-8 into the next chunk. Invalid sequences have
        // exactly the same replacement characters as from_utf8_lossy on a line.
        if self.undecoded.is_empty() {
            self.decode(chunk);
        } else {
            let mut bytes = std::mem::take(&mut self.undecoded);
            bytes.extend_from_slice(chunk);
            self.decode(&bytes);
        }
    }

    fn decode(&mut self, mut rest: &[u8]) {
        while !rest.is_empty() {
            match std::str::from_utf8(rest) {
                Ok(text) => {
                    self.text(text);
                    rest = &[];
                }
                Err(err) => {
                    let valid = err.valid_up_to();
                    if let Ok(text) = std::str::from_utf8(&rest[..valid]) {
                        self.text(text);
                    }
                    rest = &rest[valid..];
                    if let Some(invalid) = err.error_len() {
                        self.character('�');
                        rest = &rest[invalid..];
                    } else {
                        break;
                    }
                }
            }
        }
        self.undecoded.extend_from_slice(rest);
    }

    fn text(&mut self, text: &str) {
        if self.matcher.case_insensitive {
            for character in text.chars() {
                self.character(character);
                if self.state.matched && self.final_sigma.is_none() {
                    break;
                }
            }
        } else {
            self.matcher.advance(&mut self.state, text.as_bytes());
        }
    }

    fn character(&mut self, character: char) {
        let mut encoded = [0; 4];
        if let Some((cased, ignorable)) = &self.matcher.sigma_context {
            let text = character.encode_utf8(&mut encoded);
            let (is_cased, is_ignorable) = if character.is_ascii_alphabetic() {
                (true, false)
            } else {
                (cased.is_match(text), ignorable.is_match(text))
            };
            if !is_ignorable
                && let Some(final_sigma) = self.final_sigma.take()
                && !is_cased
            {
                self.state = final_sigma;
            }
            if character == 'Σ' && self.preceding_cased {
                let mut alternate = self.state;
                self.matcher.advance(&mut alternate, "ς".as_bytes());
                self.final_sigma = Some(alternate);
                self.matcher.advance(&mut self.state, "σ".as_bytes());
                self.preceding_cased = true;
                return;
            }
            if !is_ignorable {
                self.preceding_cased = is_cased;
            }
        }
        if self.matcher.case_insensitive {
            for lower in character.to_lowercase() {
                self.advance(lower.encode_utf8(&mut encoded).as_bytes());
            }
        } else {
            self.advance(character.encode_utf8(&mut encoded).as_bytes());
        }
    }

    fn advance(&mut self, bytes: &[u8]) {
        self.matcher.advance(&mut self.state, bytes);
        if let Some(alternate) = &mut self.final_sigma {
            self.matcher.advance(alternate, bytes);
        }
    }

    /// Whether a match has ended in what was read so far.
    const fn has_matched(&self) -> bool {
        self.state.matched
    }

    fn finish(mut self) -> bool {
        if !self.undecoded.is_empty() {
            self.character('�');
        }
        self.final_sigma.unwrap_or(self.state).matched
    }
}

/// Renders the report for the model.
fn render(query: &Query, label: &str, report: &Report, walker: &Walker, cap: usize) -> String {
    let mut body = String::new();
    let mut footer = String::new();

    if let Some(reason) = &query.fallback {
        let _ = writeln!(
            body,
            "[not a valid regular expression ({reason}); searched for it as plain text]"
        );
    }
    match query.mode {
        Mode::Count => {}
        Mode::FilesWithMatches => {
            for file in &report.named {
                body.push_str(file);
                body.push('\n');
            }
        }
        Mode::Matches => {
            for hit in &report.hits {
                for line in &hit.leading {
                    let _ = writeln!(body, "{}:{line}", hit.file);
                }
                let _ = writeln!(body, "{}:{:>6}:{}", hit.file, hit.number, hit.text);
                for line in &hit.trailing {
                    let _ = writeln!(body, "{}:{line}", hit.file);
                }
            }
        }
    }

    // Without this a filter that lets nothing through reads like a search that
    // looked and found nothing.
    let _ = match &query.include {
        Some(include) if report.searched == 0 => writeln!(
            footer,
            "[nothing was searched: no file under `{label}` has a name that matches include \
             `{include}`]"
        ),
        _ => writeln!(
            footer,
            "[{} matching lines in {} files, searched {} files under `{label}`]",
            report.matches, report.files, report.searched
        ),
    };

    let listed = match query.mode {
        Mode::Count => 0,
        Mode::FilesWithMatches => report.named.len(),
        Mode::Matches => report.hits.len(),
    };
    let total = match query.mode {
        Mode::Count => 0,
        Mode::FilesWithMatches => report.files,
        Mode::Matches => report.matches,
    };
    if query.mode != Mode::Count && total > 0 {
        let start = query.offset.min(total);
        let next = start.saturating_add(listed);
        if query.offset >= total {
            let _ = writeln!(
                footer,
                "[page is empty: offset {} is past the {total} entries]",
                query.offset
            );
        } else if query.offset > 0 || next < total {
            let first = start.saturating_add(1);
            if next < total {
                let _ = writeln!(
                    footer,
                    "[page: entries {first} to {next} of {total}; pass offset={next} for the next \
                     page]"
                );
            } else {
                let _ = writeln!(footer, "[page: entries {first} to {next} of {total}]");
            }
        }
    }
    if query.context_lines > 0 && query.mode != Mode::Matches {
        footer.push_str("[context_lines applies only to matches mode]\n");
    }
    if !report.binary.is_empty() {
        let _ = writeln!(
            footer,
            "[{} binary files skipped: {}]",
            report.binary.len(),
            summarize(&report.binary, MAX_LISTED_NAMES)
        );
    }
    if !report.unreadable.is_empty() {
        let reasons = report
            .unreadable
            .iter()
            .take(MAX_LISTED_NAMES)
            .map(|(file, reason)| format!("{file} ({reason})"))
            .collect::<Vec<_>>()
            .join("; ");
        let _ = writeln!(
            footer,
            "[{} files could not be read: {reasons}]",
            report.unreadable.len()
        );
    }
    footer.push_str(&walk_notes(walker));

    if body.len().saturating_add(footer.len()) > cap {
        footer.push_str(
            "[the byte cap cut this page, so the summary above counts matches that are not \
             listed; lower head_limit or narrow the pattern]\n",
        );
    }
    join_capped(body, &footer, cap)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::Cancellation;
    use crate::workspace::fixture::{MATCH_FILES, MATCH_LINES, Repo, budget_with_list_entries};

    /// Reads one file's lines into a report that already counts `base` matches.
    fn scan_reader<R: BufRead>(
        reader: &mut R,
        display: &str,
        query: &Query,
        base: usize,
        report: &mut Report,
        context: &ExecutionContext,
    ) -> std::result::Result<(), ScanError> {
        let skip = query.offset.saturating_sub(base);
        let found = read_matches(reader, display, query, skip, Hold::Page, context)?;
        report.add(found, display, query);
        Ok(())
    }

    /// Opens a file as a search does.
    fn open(path: &Utf8Path) -> std::io::Result<File> {
        File::open(path.as_std_path())
    }

    /// A tree whose files hold none, one, a few and very many matches, long
    /// lines, a file too long to hold ahead, and files that are not text.
    fn varied() -> Repo {
        let repo = Repo::new();
        for index in 0..100_usize {
            let mut body = String::new();
            for line in 0..index % 7 {
                let _ = writeln!(body, "plain {line}\nmark {index} {line}\nMark again");
            }
            repo.write(&format!("tree/d{}/f{index:03}.txt", index % 9), &body);
        }
        // More than a thread holds for one file: by its matches, by its context
        // and by one line, which holds a match past what is shown of it.
        repo.write("tree/d3/many.txt", &"mark of many\n".repeat(3_000));
        repo.write(
            "tree/d4/wide.txt",
            &format!("{0}\nmark\n{0}\n", "w".repeat(HELD_BYTES / 2)),
        );
        repo.write(
            "tree/d5/long.txt",
            &format!("mark\n{} mark\nmark\n", "x".repeat(3 * HELD_BYTES)),
        );
        repo.write_bytes("tree/d2/blob.bin", b"mark\0mark\n");
        // Text at first, so the bytes that rule it out come after a match.
        let mut late = b"mark\n".repeat(PROBE_BYTES);
        late.push(0);
        repo.write_bytes("tree/d6/late.bin", &late);
        repo
    }

    #[test]
    fn a_search_with_several_threads_answers_as_one_thread_does() {
        let repo = varied();
        let context = repo.context();
        for (mode, context_lines) in [
            ("matches", 0),
            ("matches", 2),
            ("files_with_matches", 0),
            ("count", 0),
        ] {
            for (pattern, case_insensitive) in
                [("mark", false), ("mark", true), (r"^mark \d", false)]
            {
                // The start, inside a file, either side of a file's first
                // match, inside the long file, past it, past the end.
                for offset in [0, 1, 7, 45, 46, 2_000, 3_100, 100_000] {
                    for head_limit in [1, 1_000] {
                        let arguments = serde_json::json!({
                            "pattern": pattern,
                            "path": "tree",
                            "mode": mode,
                            "case_insensitive": case_insensitive,
                            "offset": offset,
                            "head_limit": head_limit,
                            "context_lines": context_lines,
                        });
                        let run = |threads| {
                            GrepFiles::new()
                                .search(&arguments, &context, threads, &open)
                                .expect("search")
                                .text
                        };
                        let alone = run(1);
                        assert!(alone.contains("2 binary files skipped"), "{alone}");
                        assert_eq!(run(8), alone, "{arguments}");
                    }
                }
            }
        }
    }

    #[test]
    fn pages_read_with_several_threads_join_into_the_whole_result() {
        let repo = varied();
        let context = repo.context();
        let page = |offset: usize, head_limit: usize| {
            let output = GrepFiles::new()
                .search(
                    &serde_json::json!({
                        "pattern": "mark \\d", "path": "tree",
                        "offset": offset, "head_limit": head_limit,
                    }),
                    &context,
                    8,
                    &open,
                )
                .expect("search");
            output
                .text
                .lines()
                .filter(|line| !line.starts_with('['))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let whole = page(0, 1_000);
        assert!(whole.len() > 250, "{}", whole.len());
        for size in [1_usize, 13, 50] {
            let mut joined = Vec::new();
            while joined.len() < whole.len() {
                let next = page(joined.len(), size);
                assert_eq!(next.len(), size.min(whole.len() - joined.len()));
                joined.extend(next);
            }
            assert_eq!(joined, whole);
        }
    }

    #[test]
    fn a_file_that_cannot_be_opened_is_reported_in_its_place() {
        let repo = varied();
        let context = repo.context();
        let refusing = |path: &Utf8Path| {
            if path.as_str().ends_with("7.txt") {
                return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
            }
            open(path)
        };
        let run = |threads| {
            GrepFiles::new()
                .search(
                    &serde_json::json!({ "pattern": "mark", "path": "tree" }),
                    &context,
                    threads,
                    &refusing,
                )
                .expect("search")
                .text
        };
        let alone = run(1);
        assert!(
            alone.contains("[10 files could not be read: tree/d"),
            "{alone}"
        );
        assert_eq!(run(8), alone);
    }

    /// Counts the files opened, and lets a test wait until enough are.
    #[derive(Default)]
    struct Opened {
        count: Mutex<usize>,
        more: std::sync::Condvar,
    }

    impl Opened {
        /// Counts one more file and returns which one it is.
        fn add(&self) -> usize {
            let mut count = self.count.lock().expect("count");
            *count = count.saturating_add(1);
            self.more.notify_all();
            *count
        }

        /// Waits until `wanted` files were opened. The limit is only there so
        /// that a search which never opens them fails instead of hanging.
        fn wait_for(&self, wanted: usize) {
            let count = self.count.lock().expect("count");
            let (_count, waited) = self
                .more
                .wait_timeout_while(count, std::time::Duration::from_mins(1), |count| {
                    *count < wanted
                })
                .expect("count");
            assert!(!waited.timed_out(), "only one file is read at a time");
        }

        fn total(&self) -> usize {
            *self.count.lock().expect("count")
        }
    }

    #[test]
    fn files_are_read_while_a_slow_one_is_still_being_opened() {
        let repo = varied();
        let opened = Opened::default();
        let most = 4 * READ_AHEAD;
        // The first file opens only once every other file that may be read
        // ahead of it was opened, so this ends only if threads read at once,
        // and nothing past that bound is read before it.
        let slow = |path: &Utf8Path| {
            let _ = opened.add();
            if path.as_str().ends_with("f000.txt") {
                opened.wait_for(most);
                assert_eq!(opened.total(), most);
            }
            open(path)
        };
        let arguments = serde_json::json!({ "pattern": "mark", "path": "tree", "mode": "count" });
        let context = repo.context();
        let found = GrepFiles::new()
            .search(&arguments, &context, 4, &slow)
            .expect("search");
        let alone = GrepFiles::new()
            .search(&arguments, &context, 1, &open)
            .expect("search");
        assert_eq!(found.text, alone.text);
    }

    #[test]
    fn a_file_is_opened_once_unless_the_page_starts_inside_it() {
        let repo = Repo::new();
        for index in 0..100 {
            repo.write(&format!("tree/f{index:03}.txt"), "mark\nmark\nmark\n");
        }
        let context = repo.context();
        // Page starts: at the first file, between two files, inside one.
        for (offset, again) in [(0, 0), (150, 0), (151, 1)] {
            let opened = Opened::default();
            let counting = |path: &Utf8Path| {
                let _ = opened.add();
                open(path)
            };
            let _ = GrepFiles::new()
                .search(
                    &serde_json::json!({
                        "pattern": "mark", "path": "tree", "offset": offset, "head_limit": 1_000,
                    }),
                    &context,
                    4,
                    &counting,
                )
                .expect("search");
            assert_eq!(opened.total(), 100 + again, "offset {offset}");
        }
    }

    #[test]
    fn cancelling_stops_every_thread_of_a_search() {
        let repo = varied();
        for threads in [1, 4] {
            let context = repo.context();
            let opened = Opened::default();
            let cancelling = |path: &Utf8Path| {
                if opened.add() == 10 {
                    context.cancellation().cancel();
                }
                open(path)
            };
            let error = GrepFiles::new()
                .search(
                    &serde_json::json!({ "pattern": "mark", "path": "tree" }),
                    &context,
                    threads,
                    &cancelling,
                )
                .expect_err("cancelled");
            assert_eq!(error.code(), ErrorCode::Cancelled);
            // Files already handed out may still be opened, and no others.
            assert!(
                opened.total() <= 10 + threads * READ_AHEAD,
                "{}",
                opened.total()
            );
        }
    }

    #[test]
    fn a_file_read_ahead_holds_a_bounded_part_of_what_it_shows() {
        let repo = Repo::new();
        let context = repo.context();
        let ahead = |body: &str, arguments: &serde_json::Value| {
            let query = parse(&GrepFiles::new(), arguments, &context).expect("query");
            read_matches(
                &mut BufReader::with_capacity(PROBE_BYTES, body.as_bytes()),
                "large.txt",
                &query,
                0,
                Hold::Ahead { lines: true },
                &context,
            )
        };
        let pattern = serde_json::json!({ "pattern": "mark" });

        let few = ahead("mark\nother\nmark\n", &pattern).expect("read");
        assert!(few.complete);
        assert_eq!((few.matches, few.hits.len()), (2, 2));

        // Too many hits: counted to the end, none held.
        let line = format!("mark {}\n", "m".repeat(1_000));
        let many = ahead(&line.repeat(200), &pattern).expect("read");
        assert!(!many.complete);
        assert_eq!((many.matches, many.hits.len()), (200, 0));

        // Too much context before the first match.
        let wide = format!("{}mark\n", format!("{}\n", "w".repeat(1_000)).repeat(200));
        let wide = ahead(
            &wide,
            &serde_json::json!({ "pattern": "mark", "context_lines": 1_000 }),
        )
        .expect("read");
        assert!(!wide.complete);
        assert_eq!((wide.matches, wide.hits.len()), (1, 0));

        // One line that is too long is given up on before it is read in full.
        assert!(matches!(
            ahead(&"x".repeat(2 * HELD_BYTES), &pattern),
            Err(ScanError::TooLong)
        ));
    }

    /// Cancels at a known byte boundary without relying on thread scheduling.
    struct CancellingReader<R> {
        inner: R,
        cancellation: Cancellation,
        cancel_after: usize,
        consumed: usize,
        fills: usize,
    }

    impl<R: std::io::Read> std::io::Read for CancellingReader<R> {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            self.inner.read(buffer)
        }
    }

    impl<R: BufRead> BufRead for CancellingReader<R> {
        fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
            self.fills = self.fills.checked_add(1).expect("buffer fills");
            self.inner.fill_buf()
        }

        fn consume(&mut self, amount: usize) {
            self.inner.consume(amount);
            self.consumed = self.consumed.checked_add(amount).expect("consumed bytes");
            if self.consumed >= self.cancel_after {
                self.cancellation.cancel();
            }
        }
    }

    #[test]
    fn a_cancelled_call_stops_before_accessing_the_file() {
        let repo = Repo::new();
        let context = repo.context();
        context.cancellation().cancel();

        for path in ["README.md", "absent.txt"] {
            let error = GrepFiles::new()
                .call(
                    &serde_json::json!({ "pattern": "needle", "path": path }),
                    &context,
                )
                .expect_err("cancelled before file access");
            assert_eq!(error.code(), ErrorCode::Cancelled);
        }
    }

    #[test]
    fn a_cancelled_scan_does_no_io() {
        let repo = Repo::new();
        let context = repo.context();
        let query = parse(
            &GrepFiles::new(),
            &serde_json::json!({ "pattern": "needle" }),
            &context,
        )
        .expect("query");
        context.cancellation().cancel();
        let mut reader = CancellingReader {
            inner: std::io::Cursor::new(b"needle\n"),
            cancellation: context.cancellation(),
            cancel_after: usize::MAX,
            consumed: 0,
            fills: 0,
        };
        let mut report = Report::default();

        let error = scan_reader(&mut reader, "large.txt", &query, 0, &mut report, &context)
            .expect_err("cancelled before reading");
        assert!(matches!(error, ScanError::Cancelled(err) if err.code() == ErrorCode::Cancelled));
        assert_eq!(reader.consumed, 0);
        assert_eq!(reader.fills, 0);
    }

    #[test]
    fn cancellation_stops_within_one_large_file_in_every_mode() {
        let repo = Repo::new();
        let body = "needle on a short line\n".repeat(64 * 1024);
        repo.write("large.txt", &body);
        for (mode, offset) in [
            ("matches", 0),
            ("matches", 100_000),
            ("files_with_matches", 0),
            ("count", 0),
        ] {
            let context = repo.context();
            let query = parse(
                &GrepFiles::new(),
                &serde_json::json!({
                    "pattern": "NEEDLE",
                    "path": "large.txt",
                    "case_insensitive": true,
                    "mode": mode,
                    "offset": offset,
                    "head_limit": 1,
                    "context_lines": 2,
                }),
                &context,
            )
            .expect("query");
            let mut reader = CancellingReader {
                inner: BufReader::with_capacity(
                    PROBE_BYTES,
                    File::open(&query.root).expect("open"),
                ),
                cancellation: context.cancellation(),
                cancel_after: 3 * PROBE_BYTES,
                consumed: 0,
                fills: 0,
            };
            let mut report = Report::default();

            let error = scan_reader(&mut reader, "large.txt", &query, 0, &mut report, &context)
                .expect_err("cancelled during a single-file search");
            assert!(
                matches!(error, ScanError::Cancelled(err) if err.code() == ErrorCode::Cancelled)
            );
            assert!(reader.consumed >= reader.cancel_after);
            assert!(reader.consumed <= reader.cancel_after + PROBE_BYTES);
            assert!(reader.consumed < body.len());
            assert_eq!(report.matches, 0);
            assert_eq!(report.files, 0);
            assert!(report.hits.is_empty());
            assert!(report.named.is_empty());
        }
    }

    #[test]
    fn cancellation_stops_while_discarding_an_oversized_line() {
        let repo = Repo::new();
        let context = repo.context();
        let query = parse(
            &GrepFiles::new(),
            &serde_json::json!({ "pattern": "x" }),
            &context,
        )
        .expect("query");
        let body = "x".repeat(8 * MAX_MATCH_LINE_BYTES);
        let mut reader = CancellingReader {
            inner: BufReader::with_capacity(PROBE_BYTES, body.as_bytes()),
            cancellation: context.cancellation(),
            cancel_after: MAX_MATCH_LINE_BYTES + 3 * PROBE_BYTES,
            consumed: 0,
            fills: 0,
        };
        let mut report = Report::default();

        let error = scan_reader(&mut reader, "large.txt", &query, 0, &mut report, &context)
            .expect_err("cancelled while discarding a long line");
        assert!(matches!(error, ScanError::Cancelled(err) if err.code() == ErrorCode::Cancelled));
        assert_eq!(reader.consumed, reader.cancel_after);
        assert!(reader.consumed < body.len());
        assert_eq!(report.matches, 0);
        assert!(report.hits.is_empty());
    }

    #[test]
    fn cancellation_on_the_final_chunk_does_not_merge_partial_matches() {
        let repo = Repo::new();
        for body in [
            b"needle\nlast line\n".as_slice(),
            b"needle\nlast line".as_slice(),
        ] {
            let context = repo.context();
            let query = parse(
                &GrepFiles::new(),
                &serde_json::json!({ "pattern": "needle" }),
                &context,
            )
            .expect("query");
            let mut reader = CancellingReader {
                inner: BufReader::with_capacity(PROBE_BYTES, body),
                cancellation: context.cancellation(),
                cancel_after: body.len(),
                consumed: 0,
                fills: 0,
            };
            let mut report = Report::default();

            let error = scan_reader(&mut reader, "large.txt", &query, 0, &mut report, &context)
                .expect_err("cancelled at end of file");
            assert!(
                matches!(error, ScanError::Cancelled(err) if err.code() == ErrorCode::Cancelled)
            );
            assert_eq!(reader.consumed, body.len());
            assert_eq!(report.matches, 0);
            assert_eq!(report.files, 0);
            assert!(report.hits.is_empty());
        }
    }

    /// Builds a search with a lowered listing cap.
    fn search(entries: usize) -> GrepFiles {
        GrepFiles::with_limits(FileLimits::from_budget(&budget_with_list_entries(entries)))
    }

    /// Builds many matching lines of a fixed width.
    fn wide_lines(count: usize) -> String {
        let mut body = String::new();
        for n in 1..=count {
            let _ = writeln!(body, "wideword on line {n} {}", "z".repeat(40));
        }
        body
    }

    /// Returns the summary line of a result.
    fn summary(text: &str) -> String {
        text.lines()
            .find(|line| line.starts_with('['))
            .unwrap_or_default()
            .to_owned()
    }

    #[test]
    fn literal_matches_are_found_with_line_numbers() {
        let repo = Repo::new();
        let output = GrepFiles::default()
            .call(&serde_json::json!({ "pattern": "needle" }), &repo.context())
            .expect("call");
        assert!(!output.is_error);
        assert!(
            output.text.contains("README.md:     2:needle one"),
            "{}",
            output.text
        );
        assert!(
            output.text.contains("src/main.rs:     2:let needle = 1;"),
            "{}",
            output.text
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_search_never_reaches_through_a_link_that_leads_outside() {
        let repo = Repo::new();
        let elsewhere = tempfile::tempdir().expect("temp dir");
        std::fs::write(elsewhere.path().join("secret.txt"), "needle outside\n").expect("write");
        std::os::unix::fs::symlink(elsewhere.path(), repo.path().join("up")).expect("symlink");

        let err = GrepFiles::default()
            .call(
                &serde_json::json!({ "pattern": "needle", "path": "up" }),
                &repo.context(),
            )
            .expect_err("refused");
        assert_eq!(err.code(), ErrorCode::PathOutsideWorkspace);

        let whole = GrepFiles::default()
            .call(&serde_json::json!({ "pattern": "needle" }), &repo.context())
            .expect("call");
        assert!(!whole.text.contains("needle outside"), "{}", whole.text);
        assert!(whole.text.contains("README.md"), "{}", whole.text);
    }

    /// Runs a search and returns its text.
    fn grep(repo: &Repo, arguments: &serde_json::Value) -> String {
        let output = GrepFiles::default()
            .call(arguments, &repo.context())
            .expect("call");
        assert!(!output.is_error, "{}", output.text);
        output.text
    }

    /// Returns the text of the matching lines listed for `file`, without context.
    fn matched(text: &str, file: &str) -> Vec<String> {
        lines_for(text, file)
            .into_iter()
            .filter_map(|line| {
                let (number, rest) = line.split_once(':')?;
                number.trim().parse::<usize>().ok()?;
                Some(rest.to_owned())
            })
            .collect()
    }

    #[test]
    fn alternation_finds_either_word() {
        let repo = Repo::new();
        repo.write("alt/a.txt", "foo here\nbar there\nbaz elsewhere\n");
        let text = grep(
            &repo,
            &serde_json::json!({ "pattern": "foo|bar", "path": "alt" }),
        );
        assert_eq!(
            matched(&text, "alt/a.txt"),
            ["foo here", "bar there"],
            "{text}"
        );
        assert!(!text.contains("not a valid"), "{text}");
    }

    #[test]
    fn anchors_match_line_starts_and_ends() {
        let repo = Repo::new();
        repo.write(
            "anchor/a.rs",
            "fn main() {\n    let x = 1;\n    fn inner() {}\n}\nlet y = 2\n",
        );
        let starts = grep(
            &repo,
            &serde_json::json!({ "pattern": "^fn ", "path": "anchor" }),
        );
        assert_eq!(matched(&starts, "anchor/a.rs"), ["fn main() {"], "{starts}");
        let ends = grep(
            &repo,
            &serde_json::json!({ "pattern": ";$", "path": "anchor" }),
        );
        assert_eq!(matched(&ends, "anchor/a.rs"), ["    let x = 1;"], "{ends}");
        let every = grep(
            &repo,
            &serde_json::json!({ "pattern": ".*", "path": "anchor", "mode": "count" }),
        );
        assert!(
            summary(&every).contains("5 matching lines in 1 files"),
            "{every}"
        );
    }

    #[test]
    fn word_boundaries_and_classes_work() {
        let repo = Repo::new();
        repo.write(
            "words/a.txt",
            "value = 1\nvalues = 2\nuser_id = 3\nid = 4\n",
        );
        let bounded = grep(
            &repo,
            &serde_json::json!({ "pattern": r"\bvalue\b", "path": "words" }),
        );
        assert_eq!(matched(&bounded, "words/a.txt"), ["value = 1"], "{bounded}");
        let class = grep(
            &repo,
            &serde_json::json!({ "pattern": r"\w+_id", "path": "words" }),
        );
        assert_eq!(matched(&class, "words/a.txt"), ["user_id = 3"], "{class}");
    }

    #[test]
    fn an_invalid_pattern_is_searched_as_plain_text_and_says_so() {
        let repo = Repo::new();
        repo.write("paren/a.txt", "call(x)\nno paren\n");
        let text = grep(
            &repo,
            &serde_json::json!({ "pattern": "(", "path": "paren" }),
        );
        assert_eq!(
            text.lines().next(),
            Some(
                "[not a valid regular expression (unclosed group); searched for it as plain text]"
            ),
            "{text}"
        );
        assert_eq!(matched(&text, "paren/a.txt"), ["call(x)"], "{text}");

        repo.write("paren/b.txt", "a(?=x)b\n");
        for mode in ["matches", "files_with_matches", "count"] {
            let text = grep(
                &repo,
                &serde_json::json!({ "pattern": "(?=x)", "path": "paren", "mode": mode }),
            );
            assert!(
                text.starts_with("[not a valid regular expression (look-around"),
                "{text}"
            );
            assert!(text.contains("\n[1 matching lines in 1 files"), "{text}");
        }
    }

    #[test]
    fn literal_mode_matches_metacharacters_as_text() {
        let repo = Repo::new();
        repo.write("lit/a.txt", "a.b\naxb\n");
        let literal = grep(
            &repo,
            &serde_json::json!({ "pattern": "a.b", "path": "lit", "literal": true }),
        );
        assert_eq!(matched(&literal, "lit/a.txt"), ["a.b"], "{literal}");
        let regex = grep(
            &repo,
            &serde_json::json!({ "pattern": "a.b", "path": "lit" }),
        );
        assert_eq!(matched(&regex, "lit/a.txt"), ["a.b", "axb"], "{regex}");
    }

    #[test]
    fn a_plain_pattern_uses_the_literal_matcher() {
        let repo = Repo::new();
        let context = repo.context();
        let query = |pattern: &str| {
            parse(
                &GrepFiles::new(),
                &serde_json::json!({ "pattern": pattern }),
                &context,
            )
            .expect("query")
        };
        for plain in ["alpha", "needle", "fn main"] {
            let parsed = query(plain);
            assert!(matches!(parsed.matcher, Pattern::Literal), "{plain}");
            assert!(parsed.fallback.is_none(), "{plain}");
        }
        for regex in [r"\d+", "a.*b", "[abc]"] {
            assert!(matches!(query(regex).matcher, Pattern::Regex(_)), "{regex}");
        }

        repo.write("plain/a.txt", "alpha one\nbeta two\n");
        let text = grep(
            &repo,
            &serde_json::json!({ "pattern": "alpha", "path": "plain" }),
        );
        assert_eq!(matched(&text, "plain/a.txt"), ["alpha one"], "{text}");
        assert!(!text.contains("regular expression"), "{text}");
        assert!(!text.contains("plain text"), "{text}");
    }

    #[test]
    fn case_insensitive_regex_folds_non_ascii() {
        let repo = Repo::new();
        repo.write("fold/a.txt", "äpfel\nbirne\n");
        let insensitive = grep(
            &repo,
            &serde_json::json!({ "pattern": "ÄPF.L", "path": "fold", "case_insensitive": true }),
        );
        assert_eq!(
            matched(&insensitive, "fold/a.txt"),
            ["äpfel"],
            "{insensitive}"
        );
        let sensitive = grep(
            &repo,
            &serde_json::json!({ "pattern": "ÄPF.L", "path": "fold" }),
        );
        assert!(matched(&sensitive, "fold/a.txt").is_empty(), "{sensitive}");
    }

    #[test]
    fn a_crlf_line_matches_an_end_anchor() {
        let repo = Repo::new();
        repo.write("crlfend/a.txt", "abx\r\nxab\r\n");
        let text = grep(
            &repo,
            &serde_json::json!({ "pattern": "x$", "path": "crlfend" }),
        );
        assert_eq!(matched(&text, "crlfend/a.txt"), ["abx"], "{text}");
        assert!(!text.contains('\r'), "{text:?}");
    }

    #[test]
    fn regex_matches_respect_context_lines_and_paging() {
        let repo = Repo::new();
        repo.write("ctx/block.txt", "before\nneedle here\nafter\n");
        let output = grep(
            &repo,
            &serde_json::json!({ "pattern": r"needle\s+here", "context_lines": 1 }),
        );
        assert!(output.contains("-before"), "{output}");
        assert!(output.contains("-after"), "{output}");
        assert!(output.contains(":needle here"), "{output}");

        let repo = Repo::new();
        let page = |offset: usize| {
            grep(
                &repo,
                &serde_json::json!({
                    "pattern": "need(l)e",
                    "head_limit": 3,
                    "offset": offset,
                }),
            )
        };
        let pages = [page(0), page(3), page(6)];
        let entries = |text: &str| {
            text.lines()
                .filter(|line| !line.starts_with('['))
                .filter(|line| line.contains("needle"))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let first = entries(&pages[0]);
        let second = entries(&pages[1]);
        let third = entries(&pages[2]);
        assert_eq!(first.len(), 3, "{}", pages[0]);
        assert_eq!(second.len(), 3, "{}", pages[1]);
        assert_eq!(third.len(), 3, "{}", pages[2]);
        assert!(pages[0].contains("pass offset=3"), "{}", pages[0]);
        assert!(pages[1].contains("pass offset=6"), "{}", pages[1]);

        let mut union = first
            .into_iter()
            .chain(second)
            .chain(third)
            .collect::<Vec<_>>();
        let count = union.len();
        union.sort();
        union.dedup();
        assert_eq!(union.len(), count, "pages overlap: {union:?}");
        assert_eq!(union.len(), MATCH_LINES);
    }

    #[test]
    fn the_schema_grows_by_at_most_sixty_bytes() {
        let spec = crate::contract::model_spec(&GrepFiles::default());
        let bytes = serde_json::json!({
            "name": spec.name,
            "description": spec.description,
            "input_schema": spec.input_schema,
        })
        .to_string()
        .len();
        assert!(bytes <= 850 + 60, "{bytes} bytes");
    }

    #[test]
    fn case_insensitive_matching_finds_other_cases() {
        let repo = Repo::new();
        repo.write("case/upper.txt", "NEEDLE upper\n");
        let insensitive = GrepFiles::default()
            .call(
                &serde_json::json!({ "pattern": "needle", "case_insensitive": true }),
                &repo.context(),
            )
            .expect("call");
        assert!(
            insensitive.text.contains("case/upper.txt"),
            "{}",
            insensitive.text
        );

        let sensitive = GrepFiles::default()
            .call(&serde_json::json!({ "pattern": "needle" }), &repo.context())
            .expect("call");
        assert!(
            !sensitive.text.contains("case/upper.txt"),
            "{}",
            sensitive.text
        );
    }

    #[test]
    fn count_is_exact_regardless_of_the_page_size() {
        let repo = Repo::new();
        let output = search(2)
            .call(
                &serde_json::json!({ "pattern": "needle", "mode": "count" }),
                &repo.context(),
            )
            .expect("call");
        assert!(
            summary(&output.text).contains(&format!(
                "{MATCH_LINES} matching lines in {MATCH_FILES} files"
            )),
            "{}",
            output.text
        );
    }

    #[test]
    fn every_mode_agrees_on_the_counts() {
        let repo = Repo::new();
        let context = repo.context();
        let mut counts = Vec::new();
        for mode in ["matches", "files_with_matches", "count"] {
            let output = GrepFiles::default()
                .call(
                    &serde_json::json!({ "pattern": "needle", "mode": mode }),
                    &context,
                )
                .expect("call");
            counts.push(summary(&output.text));
        }
        assert_eq!(counts[0], counts[1]);
        assert_eq!(counts[1], counts[2]);
        assert!(
            counts[0].contains(&format!("{MATCH_LINES} matching lines")),
            "{counts:?}"
        );
        assert!(
            counts[0].contains(&format!("{MATCH_FILES} files")),
            "{counts:?}"
        );
    }

    #[test]
    fn pagination_returns_disjoint_pages_covering_everything() {
        let repo = Repo::new();
        let context = repo.context();
        let page = |offset: usize| {
            GrepFiles::default()
                .call(
                    &serde_json::json!({
                        "pattern": "needle",
                        "head_limit": 3,
                        "offset": offset,
                    }),
                    &context,
                )
                .expect("call")
                .text
        };
        let pages = [page(0), page(3), page(6)];
        let entries = |text: &str| {
            text.lines()
                .filter(|line| !line.starts_with('['))
                .filter(|line| line.contains("needle"))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let first = entries(&pages[0]);
        let second = entries(&pages[1]);
        let third = entries(&pages[2]);
        assert_eq!(first.len(), 3, "{}", pages[0]);
        assert_eq!(second.len(), 3, "{}", pages[1]);
        assert_eq!(third.len(), 3, "{}", pages[2]);
        assert!(pages[0].contains("pass offset=3"), "{}", pages[0]);
        assert!(pages[1].contains("pass offset=6"), "{}", pages[1]);

        let mut union = first
            .into_iter()
            .chain(second)
            .chain(third)
            .collect::<Vec<_>>();
        let count = union.len();
        union.sort();
        union.dedup();
        assert_eq!(union.len(), count, "pages overlap: {union:?}");
        assert_eq!(union.len(), MATCH_LINES);
    }

    #[test]
    fn every_page_reports_the_same_totals() {
        let repo = Repo::new();
        let context = repo.context();
        let mut totals = Vec::new();
        for offset in [0, 4, 8] {
            let output = GrepFiles::default()
                .call(
                    &serde_json::json!({
                        "pattern": "needle",
                        "head_limit": 4,
                        "offset": offset,
                    }),
                    &context,
                )
                .expect("call");
            totals.push(summary(&output.text));
        }
        assert_eq!(totals[0], totals[1]);
        assert_eq!(totals[1], totals[2]);
        assert!(
            totals[0].contains(&format!("{MATCH_LINES} matching lines")),
            "{totals:?}"
        );
    }

    #[test]
    fn pagination_in_file_mode_is_disjoint_too() {
        let repo = Repo::new();
        let context = repo.context();
        let page = |offset: usize| {
            GrepFiles::default()
                .call(
                    &serde_json::json!({
                        "pattern": "needle",
                        "mode": "files_with_matches",
                        "head_limit": 4,
                        "offset": offset,
                    }),
                    &context,
                )
                .expect("call")
                .text
        };
        let names = |text: &str| {
            text.lines()
                .filter(|line| !line.starts_with('['))
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let first = names(&page(0));
        let second = names(&page(4));
        assert_eq!(first.len(), 4, "{first:?}");
        assert_eq!(second.len(), MATCH_FILES - 4, "{second:?}");
        for name in &first {
            assert!(!second.contains(name), "overlap on {name}");
        }
        assert!(page(0).contains("pass offset=4"), "{}", page(0));
        // The second page is the last, so it offers no further page.
        assert!(!page(4).contains("next page"), "{}", page(4));
    }

    #[test]
    fn an_offset_past_the_end_returns_an_empty_page_and_the_true_totals() {
        let repo = Repo::new();
        let output = GrepFiles::default()
            .call(
                &serde_json::json!({ "pattern": "needle", "head_limit": 5, "offset": 500 }),
                &repo.context(),
            )
            .expect("call");
        assert!(!output.is_error);
        assert!(
            output
                .text
                .contains("page is empty: offset 500 is past the"),
            "{}",
            output.text
        );
        assert!(
            output
                .text
                .contains(&format!("{MATCH_LINES} matching lines")),
            "{}",
            output.text
        );
    }

    #[test]
    fn context_lines_are_shown_around_a_match() {
        let repo = Repo::new();
        repo.write("ctx/block.txt", "before\nneedle here\nafter\n");
        let output = GrepFiles::default()
            .call(
                &serde_json::json!({ "pattern": "needle here", "context_lines": 1 }),
                &repo.context(),
            )
            .expect("call");
        assert!(output.text.contains("-before"), "{}", output.text);
        assert!(output.text.contains("-after"), "{}", output.text);
        assert!(output.text.contains(":needle here"), "{}", output.text);
    }

    #[test]
    fn an_extreme_context_argument_returns_a_validation_error() {
        let repo = Repo::new();
        repo.write("fixture.txt", "x\n");
        let arguments = serde_json::from_str(
            r#"{"pattern":"x","path":"fixture.txt","context_lines":18446744073709551615}"#,
        )
        .expect("arguments");
        let err = GrepFiles::default()
            .call(&arguments, &repo.context())
            .expect_err("context must be bounded before allocation");
        assert_eq!(err.code(), ErrorCode::InvalidField);
        assert_eq!(err.detail().field.as_deref(), Some("context_lines"));
    }

    #[test]
    fn context_over_the_maximum_is_rejected_in_every_mode() {
        let repo = Repo::new();
        repo.write("fixture.txt", "x\n");
        for mode in ["matches", "files_with_matches", "count"] {
            let err = GrepFiles::default()
                .call(
                    &serde_json::json!({
                        "pattern": "x",
                        "path": "fixture.txt",
                        "mode": mode,
                        "context_lines": MAX_CONTEXT_LINES.saturating_add(1),
                    }),
                    &repo.context(),
                )
                .expect_err("context exceeds the maximum");
            assert_eq!(err.code(), ErrorCode::InvalidField);
            assert_eq!(err.detail().field.as_deref(), Some("context_lines"));
            assert!(
                err.message().contains(&MAX_CONTEXT_LINES.to_string()),
                "{err}"
            );
        }
    }

    #[test]
    fn zero_and_maximum_context_windows_are_accepted_without_clamping() {
        let repo = Repo::new();
        let before = "before\n".repeat(MAX_CONTEXT_LINES);
        let after = "after\n".repeat(MAX_CONTEXT_LINES);
        repo.write("fixture.txt", &format!("{before}x\n{after}"));
        let limits = FileLimits {
            output_bytes: 64 * 1024,
            ..FileLimits::default()
        };
        for context_lines in [0, MAX_CONTEXT_LINES] {
            let output = GrepFiles::with_limits(limits)
                .call(
                    &serde_json::json!({
                        "pattern": "x",
                        "path": "fixture.txt",
                        "context_lines": context_lines,
                    }),
                    &repo.context(),
                )
                .expect("valid context");
            assert!(!output.is_error);
            assert_eq!(
                lines_for(&output.text, "fixture.txt").len(),
                context_lines.saturating_mul(2).saturating_add(1),
                "{}",
                output.text
            );
        }
    }

    /// Returns the lines a search printed for one file, in order.
    fn lines_for(text: &str, file: &str) -> Vec<String> {
        let prefix = format!("{file}:");
        text.lines()
            .filter_map(|line| line.strip_prefix(&prefix))
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn overlapping_context_is_shown_once_and_in_order() {
        let repo = Repo::new();
        repo.write("ctx/two.txt", "x\ny\nneedle A\nz\nneedle B\n");
        let output = GrepFiles::default()
            .call(
                &serde_json::json!({
                    "pattern": "needle",
                    "path": "ctx/two.txt",
                    "context_lines": 2,
                }),
                &repo.context(),
            )
            .expect("call");
        assert_eq!(
            lines_for(&output.text, "ctx/two.txt"),
            vec![
                "     1-x",
                "     2-y",
                "     3:needle A",
                "     4-z",
                "     5:needle B",
            ],
            "{}",
            output.text
        );
    }

    #[test]
    fn a_match_left_off_the_page_lends_no_context_to_an_earlier_hit() {
        let repo = Repo::new();
        repo.write("ctx/far.txt", "needle 1\na\nb\nc\nd\nneedle 2\ne\nf\n");
        let output = GrepFiles::default()
            .call(
                &serde_json::json!({
                    "pattern": "needle",
                    "path": "ctx/far.txt",
                    "context_lines": 1,
                    "head_limit": 1,
                }),
                &repo.context(),
            )
            .expect("call");
        assert_eq!(
            lines_for(&output.text, "ctx/far.txt"),
            vec!["     1:needle 1", "     2-a"],
            "{}",
            output.text
        );

        let later = GrepFiles::default()
            .call(
                &serde_json::json!({
                    "pattern": "needle",
                    "path": "ctx/far.txt",
                    "context_lines": 1,
                    "offset": 1,
                }),
                &repo.context(),
            )
            .expect("call");
        assert_eq!(
            lines_for(&later.text, "ctx/far.txt"),
            vec!["     5-d", "     6:needle 2", "     7-e"],
            "{}",
            later.text
        );
    }

    #[test]
    fn context_is_noted_as_ignored_outside_matches_mode() {
        let repo = Repo::new();
        let output = GrepFiles::default()
            .call(
                &serde_json::json!({
                    "pattern": "needle",
                    "mode": "count",
                    "context_lines": 2,
                }),
                &repo.context(),
            )
            .expect("call");
        assert!(
            output
                .text
                .contains("context_lines applies only to matches mode"),
            "{}",
            output.text
        );
    }

    #[test]
    fn the_include_filter_limits_which_files_are_searched() {
        let repo = Repo::new();
        let only_rust = GrepFiles::default()
            .call(
                &serde_json::json!({ "pattern": "needle", "include": "**/*.rs" }),
                &repo.context(),
            )
            .expect("call");
        assert!(only_rust.text.contains("src/main.rs"), "{}", only_rust.text);
        assert!(!only_rust.text.contains("README.md"), "{}", only_rust.text);

        let by_suffix = GrepFiles::default()
            .call(
                &serde_json::json!({ "pattern": "needle", "include": "*.rs" }),
                &repo.context(),
            )
            .expect("call");
        assert!(
            by_suffix.text.contains("src/nested/deep/mod.rs"),
            "{}",
            by_suffix.text
        );
    }

    #[test]
    fn a_filter_that_lets_no_file_through_is_told_from_a_search_without_a_match() {
        let repo = Repo::new();
        let said = |pattern: &str, include: &str| {
            GrepFiles::default()
                .call(
                    &serde_json::json!({ "pattern": pattern, "include": include }),
                    &repo.context(),
                )
                .expect("call")
                .text
        };
        let full = format!("{}/src/*.rs", repo.path());
        for include in ["./src/*.rs", "src", "src/", "*.rs,*.none", &full] {
            let text = said("needle", include);
            assert!(text.contains("src/main.rs"), "{include}: {text}");
        }
        let text = said("needle", "*.none");
        assert!(
            text.contains("nothing was searched") && text.contains("`*.none`"),
            "{text}"
        );
        assert!(!text.contains("0 matching lines"), "{text}");
        // One file is looked at, and the rest are not counted as searched.
        let text = said("nowhere to be found", "src/main.rs");
        assert!(
            text.contains("[0 matching lines in 0 files, searched 1 files"),
            "{text}"
        );
    }

    #[test]
    fn an_ignored_directory_is_never_searched() {
        let repo = Repo::new();
        let output = GrepFiles::default()
            .call(&serde_json::json!({ "pattern": "needle" }), &repo.context())
            .expect("call");
        assert!(
            !output.text.contains("build/ignored.txt"),
            "{}",
            output.text
        );
        assert!(!output.text.contains("target/"), "{}", output.text);
        assert!(!output.text.contains(".git/"), "{}", output.text);
    }

    /// Such files were passed over as binary, and a word with an umlaut in an old file was
    /// not found, which nobody was told.
    #[test]
    fn files_in_the_encodings_of_windows_are_searched() {
        use rune_core::encoding::Encoding;
        let repo = Repo::new();
        let text = "\u{feff}first\r\nsetUser(\"Gr\u{f6}\u{df}e\")\r\n";
        for (name, encoding) in [
            ("w/le.sql", Encoding::Utf16Le),
            ("w/be.rc", Encoding::Utf16Be),
        ] {
            repo.write_bytes(name, &encoding.encode(text).expect("bytes"));
        }
        let old = Encoding::Windows1252.encode(&text[3..]).expect("bytes");
        repo.write_bytes("w/old.cs", &old);
        // The mark of UTF-16 and no text: UTF-32, among others.
        repo.write_bytes("w/raw.bin", b"\xff\xfe\0\0s\0\0\0");
        let search = |arguments: serde_json::Value| {
            let output = GrepFiles::new().call(&arguments, &repo.context());
            output.expect("call").text
        };
        for (pattern, case_insensitive) in [
            ("setUser", false),
            ("Gr\u{f6}\u{df}e", false),
            ("GR\u{d6}\u{df}E", true),
            ("Gr.\u{df}e", false),
            (r"^setUser\(.*\)$", false),
        ] {
            let found = search(serde_json::json!({
                "pattern": pattern, "path": "w", "case_insensitive": case_insensitive,
            }));
            for name in ["w/be.rc", "w/le.sql", "w/old.cs"] {
                let line = format!("{name}:     2:setUser(\"Gr\u{f6}\u{df}e\")\n");
                assert!(found.contains(&line), "{pattern}: {found}");
            }
            assert!(
                found.contains("[1 binary files skipped: w/raw.bin]"),
                "{found}"
            );
        }
    }

    #[test]
    fn a_binary_file_is_skipped_and_reported() {
        let repo = Repo::new();
        let output = GrepFiles::default()
            .call(&serde_json::json!({ "pattern": "needle" }), &repo.context())
            .expect("call");
        assert!(
            output.text.contains("binary files skipped"),
            "{}",
            output.text
        );
        assert!(output.text.contains("data/blob.bin"), "{}", output.text);
        assert!(
            summary(&output.text).contains(&format!("{MATCH_LINES} matching lines")),
            "{}",
            output.text
        );
    }

    #[test]
    fn no_match_is_reported_with_zero_counts() {
        let repo = Repo::new();
        let output = GrepFiles::default()
            .call(
                &serde_json::json!({ "pattern": "nothinghere" }),
                &repo.context(),
            )
            .expect("call");
        assert!(!output.is_error);
        assert!(
            output.text.contains("0 matching lines in 0 files"),
            "{}",
            output.text
        );
    }

    #[test]
    fn an_empty_pattern_is_refused() {
        let repo = Repo::new();
        let err = GrepFiles::default()
            .call(&serde_json::json!({ "pattern": "" }), &repo.context())
            .expect_err("refused");
        assert_eq!(err.code(), ErrorCode::InvalidField);
        assert_eq!(err.field(), Some("pattern"));
    }

    #[test]
    fn a_multiline_pattern_is_refused() {
        let repo = Repo::new();
        let err = GrepFiles::default()
            .call(&serde_json::json!({ "pattern": "a\nb" }), &repo.context())
            .expect_err("refused");
        assert_eq!(err.code(), ErrorCode::InvalidField);
    }

    #[test]
    fn an_invalid_mode_is_refused() {
        let repo = Repo::new();
        let err = GrepFiles::default()
            .call(
                &serde_json::json!({ "pattern": "needle", "mode": "everything" }),
                &repo.context(),
            )
            .expect_err("refused");
        assert_eq!(err.code(), ErrorCode::InvalidField);
        assert_eq!(err.field(), Some("mode"));
    }

    #[test]
    fn a_zero_head_limit_is_refused() {
        let repo = Repo::new();
        let err = GrepFiles::default()
            .call(
                &serde_json::json!({ "pattern": "needle", "head_limit": 0 }),
                &repo.context(),
            )
            .expect_err("refused");
        assert_eq!(err.code(), ErrorCode::InvalidField);
        assert_eq!(err.field(), Some("head_limit"));
    }

    #[test]
    fn a_negative_offset_is_refused_rather_than_clamped() {
        let repo = Repo::new();
        let err = GrepFiles::default()
            .call(
                &serde_json::json!({ "pattern": "needle", "offset": -1 }),
                &repo.context(),
            )
            .expect_err("refused");
        assert_eq!(err.code(), ErrorCode::InvalidField);
        assert_eq!(err.field(), Some("offset"));
    }

    #[test]
    fn a_wrongly_typed_argument_is_refused() {
        let repo = Repo::new();
        let err = GrepFiles::default()
            .call(&serde_json::json!({ "pattern": 7 }), &repo.context())
            .expect_err("refused");
        assert_eq!(err.code(), ErrorCode::InvalidField);
        assert_eq!(err.field(), Some("pattern"));
    }

    #[test]
    fn an_invalid_include_glob_is_refused() {
        let repo = Repo::new();
        let err = GrepFiles::default()
            .call(
                &serde_json::json!({ "pattern": "needle", "include": "[oops" }),
                &repo.context(),
            )
            .expect_err("refused");
        assert_eq!(err.code(), ErrorCode::InvalidField);
        assert_eq!(err.field(), Some("include"));
    }

    #[test]
    fn an_escaping_search_root_is_refused() {
        let repo = Repo::new();
        let err = GrepFiles::default()
            .call(
                &serde_json::json!({ "pattern": "needle", "path": "../elsewhere" }),
                &repo.context(),
            )
            .expect_err("refused");
        assert_eq!(err.code(), ErrorCode::PathOutsideWorkspace);
    }

    #[test]
    fn output_never_exceeds_the_byte_cap_and_the_true_count_survives() {
        let repo = Repo::new();
        let body = wide_lines(500);
        repo.write("wide/many.txt", &body);

        let context = repo.context().with_output_cap(4096);
        let output = GrepFiles::default()
            .call(&serde_json::json!({ "pattern": "wideword" }), &context)
            .expect("call");
        assert!(output.text.len() <= 4096, "{}", output.text.len());
        assert!(
            output.text.contains("500 matching lines in 1 files"),
            "{}",
            output.text
        );
        assert!(
            output.text.contains("byte cap cut this page"),
            "{}",
            output.text
        );
        assert_eq!(output.produced_bytes, output.text.len() as u64);
    }

    #[test]
    fn a_lowered_head_limit_keeps_the_counts_exact() {
        let repo = Repo::new();
        let output = GrepFiles::default()
            .call(
                &serde_json::json!({ "pattern": "needle", "head_limit": 1 }),
                &repo.context(),
            )
            .expect("call");
        assert!(
            output.text.contains("entries 1 to 1 of 9"),
            "{}",
            output.text
        );
        assert!(
            summary(&output.text).contains("9 matching lines in 7 files"),
            "{}",
            output.text
        );
    }

    #[test]
    fn a_very_long_line_is_cut_before_it_can_flood_the_result() {
        let repo = Repo::new();
        let mut line = String::from("wideword ");
        line.push_str(&"q".repeat(200_000));
        line.push('\n');
        repo.write("wide/one.txt", &line);

        let context = repo.context().with_output_cap(64 * 1024);
        let output = GrepFiles::default()
            .call(&serde_json::json!({ "pattern": "wideword" }), &context)
            .expect("call");
        assert!(output.text.len() <= 64 * 1024, "{}", output.text.len());
        assert!(
            output.text.contains("1 matching lines in 1 files"),
            "{}",
            output.text
        );
    }

    #[test]
    fn streaming_search_preserves_whole_line_text_at_chunk_boundaries() {
        let repo = Repo::new();
        let cases: &[(&[u8], &[&str])] = &[
            (
                "prefix Éİ🦀 ΟΣ ΟΣΑ Σ AΣ' AΣ'B AΣ\u{301} AΣ\u{301}B\r\n".as_bytes(),
                &[
                    "Éİ🦀",
                    "éİ🦀",
                    "ΟΣ",
                    "οσ",
                    "ος",
                    "σ",
                    "ς",
                    "aς'",
                    "aσ'b",
                    "aς\u{301}",
                    "aσ\u{301}b",
                ],
            ),
            (b"a\xffb\xe2\x82c\xf0\x9f", &["a�b", "b�c�", "�", "absent"]),
            (b"ababababac\n", &["ababac", "abababad", "abac"]),
            (b"hidden\nneedle\n", &["hiddenneedle"]),
        ];
        for (bytes, patterns) in cases {
            repo.write_bytes("chunks.txt", bytes);
            for pattern in *patterns {
                for case_insensitive in [false, true] {
                    let source = String::from_utf8_lossy(bytes);
                    let expected = source
                        .lines()
                        .filter(|line| {
                            if case_insensitive {
                                line.to_lowercase().contains(&pattern.to_lowercase())
                            } else {
                                line.contains(pattern)
                            }
                        })
                        .count();
                    let context = repo.context();
                    let query = parse(
                        &GrepFiles::new(),
                        &serde_json::json!({ "pattern": pattern, "case_insensitive": case_insensitive }),
                        &context,
                    ).expect("query");
                    for capacity in [1, 2, 3, 7, PROBE_BYTES] {
                        let mut reader = BufReader::with_capacity(capacity, *bytes);
                        let mut report = Report::default();
                        scan_reader(&mut reader, "chunks.txt", &query, 0, &mut report, &context)
                            .expect("scan");
                        assert_eq!(
                            report.matches, expected,
                            "pattern={pattern:?}, insensitive={case_insensitive}, capacity={capacity}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn long_line_matches_span_chunks_and_the_retained_head_boundary() {
        let repo = Repo::new();
        for start in [
            MAX_MATCH_LINE_BYTES - 5,
            MAX_MATCH_LINE_BYTES + PROBE_BYTES - 5,
        ] {
            for ending in ["\n", "\r\n", ""] {
                repo.write(
                    "long.txt",
                    &format!("{}hiddenneedle{ending}", "a".repeat(start)),
                );
                let output = GrepFiles::new().call(
                    &serde_json::json!({ "pattern": "hiddenneedle", "path": "long.txt", "mode": "count" }),
                    &repo.context(),
                ).expect("call");
                assert!(summary(&output.text).contains("1 matching lines in 1 files"));
            }
        }
        let pattern = format!("{}b", "a".repeat(MAX_MATCH_LINE_BYTES + 1));
        repo.write("long.txt", &format!("aaaa{pattern}\n"));
        let output = GrepFiles::new()
            .call(
                &serde_json::json!({ "pattern": pattern, "path": "long.txt", "mode": "count" }),
                &repo.context(),
            )
            .expect("call");
        assert!(summary(&output.text).contains("1 matching lines in 1 files"));
    }

    #[test]
    fn long_line_tail_matches_keep_pagination_context_and_binary_detection() {
        let repo = Repo::new();
        let line = format!("{}hiddenneedle", "a".repeat(MAX_MATCH_LINE_BYTES + 1));
        repo.write(
            "long.txt",
            &format!("hiddenneedle\nbefore\n{line}\nafter\n"),
        );
        let context = repo.context().with_output_cap(4096);
        let output = GrepFiles::new()
            .call(
                &serde_json::json!({
                    "pattern": "hiddenneedle", "path": "long.txt",
                    "head_limit": 1, "offset": 1, "context_lines": 1,
                }),
                &context,
            )
            .expect("call");
        assert!(summary(&output.text).contains("2 matching lines in 1 files"));
        assert!(output.text.contains("long.txt:     2-before"));
        assert!(output.text.contains("long.txt:     3:"));
        assert!(!output.text.contains("long.txt:     1:"));
        assert!(output.text.len() <= 4096);

        // Finding a match does not stop reading or checking the rest of a file.
        repo.write_bytes("long.txt", format!("{line}\0\n").as_bytes());
        for mode in ["matches", "files_with_matches", "count"] {
            let output = GrepFiles::new().call(
                &serde_json::json!({ "pattern": "hiddenneedle", "path": "long.txt", "mode": mode }),
                &context,
            ).expect("call");
            assert!(summary(&output.text).contains("0 matching lines in 0 files"));
            assert!(output.text.contains("1 binary files skipped"));
        }
    }

    #[test]
    fn matches_past_the_retained_line_head_are_counted_in_every_mode() {
        let repo = Repo::new();
        repo.write(
            "long.txt",
            &format!(
                "{}hiddenneedle hiddenneedle\n",
                "a".repeat(MAX_MATCH_LINE_BYTES + 1)
            ),
        );
        let context = repo.context().with_output_cap(4096);
        for mode in ["matches", "files_with_matches", "count"] {
            for case_insensitive in [false, true] {
                let output = GrepFiles::new()
                    .call(
                        &serde_json::json!({
                            "pattern": if case_insensitive { "HIDDENNEEDLE" } else { "hiddenneedle" },
                            "path": "long.txt",
                            "mode": mode,
                            "case_insensitive": case_insensitive,
                        }),
                        &context,
                    )
                    .expect("call");
                assert!(!output.is_error);
                assert!(summary(&output.text).contains("1 matching lines in 1 files"));
                assert!(output.text.len() <= 4096);
                if mode == "matches" {
                    assert!(output.text.contains("long.txt:     1:"));
                    let shown =
                        "aaahiddenneedle hiddenneedle [line of 1.0 MB, match at byte 1048578]";
                    assert!(output.text.contains(shown), "{}", output.text);
                }
            }
        }
    }

    #[test]
    fn a_long_line_truncation_annotation_is_not_searched() {
        let repo = Repo::new();
        let line = format!("wideword {}\n", "q".repeat(MAX_MATCH_LINE_BYTES + 1));
        assert!(!line.contains("line truncated"));
        repo.write("wide/one.txt", &line);

        let cap = 2 * MAX_MATCH_LINE_BYTES;
        let context = repo.context().with_output_cap(cap);
        let tool = GrepFiles::with_limits(FileLimits {
            output_bytes: cap,
            ..FileLimits::default()
        });
        let rendered = tool
            .call(
                &serde_json::json!({ "pattern": "wideword", "path": "wide/one.txt" }),
                &context,
            )
            .expect("call");
        assert!(!rendered.is_error);
        assert!(
            rendered
                .text
                .contains("qqq... [line of 1.0 MB, match at byte 1]")
        );
        assert!(summary(&rendered.text).contains("1 matching lines in 1 files"));
        assert!(rendered.text.len() <= cap);

        for mode in ["matches", "files_with_matches", "count"] {
            for case_insensitive in [false, true] {
                let pattern = if case_insensitive {
                    "LINE TRUNCATED"
                } else {
                    "line truncated"
                };
                let output = tool
                    .call(
                        &serde_json::json!({
                            "pattern": pattern,
                            "path": "wide/one.txt",
                            "mode": mode,
                            "case_insensitive": case_insensitive,
                        }),
                        &context,
                    )
                    .expect("call");
                assert!(!output.is_error);
                assert!(
                    summary(&output.text).contains("0 matching lines in 0 files"),
                    "mode={mode}, case_insensitive={case_insensitive}: {}",
                    summary(&output.text)
                );
            }
        }
    }

    /// One minified file filled the whole answer, without the word that was searched for.
    #[test]
    fn a_match_in_a_very_long_line_is_shown_and_leaves_room_for_the_others() {
        let repo = Repo::new();
        let code = "var a=1;".repeat(40_000);
        let line = format!("{code}function setUser(b){{}}{code}setUser(1);setUser(2);");
        repo.write("one/a.min.js", &line);
        repo.write("one/z.js", "setUser(3);\n");
        let search = |arguments: serde_json::Value| {
            let output = GrepFiles::new().call(&arguments, &repo.context());
            output.expect("call").text
        };
        for case_insensitive in [false, true] {
            for pattern in ["setUser", r"setUser\b"] {
                let text = search(serde_json::json!({
                    "pattern": pattern, "path": "one", "case_insensitive": case_insensitive,
                }));
                let first = text.lines().next().expect("a line");
                assert!(first.len() < 450, "{} bytes", first.len());
                assert!(first.contains("...") && first.contains("function setUser(b){}"));
                assert!(
                    first.ends_with(
                        "... [line of 625 KB, match at byte 320010, 2 more in this line]"
                    ),
                    "{first}"
                );
                assert!(text.contains("one/z.js:     1:setUser(3);\n"), "{text}");
            }
        }
        // A context line has no match to show, and a line in another alphabet is cut
        // between two characters.
        let wide = "日本語".repeat(100);
        repo.write("two/a.txt", &format!("{code}\n{wide}needle\n"));
        let text = search(serde_json::json!({
            "pattern": "needle", "path": "two", "context_lines": 1,
        }));
        let mut lines = text.lines();
        let before = lines.next().expect("the line before");
        assert!(before.ends_with("var ... [line of 312 KB]"), "{before}");
        let found = lines.next().expect("the match");
        assert!(
            found.ends_with("本語needle [line of 906 bytes, match at byte 901]"),
            "{found}"
        );
    }

    #[test]
    fn a_literal_truncation_phrase_in_a_long_line_still_matches() {
        let repo = Repo::new();
        let line = format!("LINE TRUNCATED {}\n", "q".repeat(MAX_MATCH_LINE_BYTES + 1));
        repo.write("wide/one.txt", &line);

        for mode in ["matches", "files_with_matches", "count"] {
            for case_insensitive in [false, true] {
                let pattern = if case_insensitive {
                    "line truncated"
                } else {
                    "LINE TRUNCATED"
                };
                let output = GrepFiles::default()
                    .call(
                        &serde_json::json!({
                            "pattern": pattern,
                            "path": "wide/one.txt",
                            "mode": mode,
                            "case_insensitive": case_insensitive,
                        }),
                        &repo.context(),
                    )
                    .expect("call");
                assert!(!output.is_error);
                assert!(
                    summary(&output.text).contains("1 matching lines in 1 files"),
                    "mode={mode}, case_insensitive={case_insensitive}: {}",
                    summary(&output.text)
                );
            }
        }
    }

    #[test]
    fn a_walk_cap_is_reported_in_the_result() {
        let repo = Repo::new();
        for index in 0..70 {
            repo.write(&format!("many/file_{index}.txt"), "wideword\n");
        }
        let capped = GrepFiles::with_limits(FileLimits {
            walk_files: 4,
            ..FileLimits::default()
        });
        let output = capped
            .call(
                &serde_json::json!({ "pattern": "wideword" }),
                &repo.context(),
            )
            .expect("call");
        assert!(output.text.contains("searched 4 files"), "{}", output.text);
        assert!(
            output.text.contains("the walk stopped after 4 files"),
            "{}",
            output.text
        );

        // Without a cap the same search sees every seeded file.
        let full = GrepFiles::default()
            .call(
                &serde_json::json!({ "pattern": "wideword" }),
                &repo.context(),
            )
            .expect("call");
        assert!(
            full.text.contains("70 matching lines in 70 files"),
            "{}",
            full.text
        );
    }

    #[test]
    fn binary_content_past_the_probe_is_skipped_without_counting_matches() {
        let repo = Repo::new();
        let mut bytes = "wideword here\n".repeat(2000).into_bytes();
        bytes.extend_from_slice(&[0x00, 0x01]);
        bytes.extend_from_slice(b"wideword later\n");
        repo.write_bytes("data/late.bin", &bytes);

        let output = GrepFiles::default()
            .call(
                &serde_json::json!({ "pattern": "wideword" }),
                &repo.context(),
            )
            .expect("call");
        assert!(!output.is_error);
        assert!(output.text.contains("data/late.bin"), "{}", output.text);
        assert!(
            output.text.contains("binary files skipped"),
            "{}",
            output.text
        );
        assert!(
            output.text.contains("0 matching lines in 0 files"),
            "{}",
            output.text
        );
    }

    #[test]
    fn a_crlf_line_matches_without_its_carriage_return() {
        let repo = Repo::new();
        let output = GrepFiles::default()
            .call(
                &serde_json::json!({ "pattern": "needle crlf" }),
                &repo.context(),
            )
            .expect("call");
        assert!(output.text.contains("crlf/win.txt"), "{}", output.text);
        assert!(!output.text.contains('\r'), "{:?}", output.text);
    }

    #[test]
    fn a_named_file_is_searched_directly() {
        let repo = Repo::new();
        let output = GrepFiles::default()
            .call(
                &serde_json::json!({ "pattern": "needle", "path": "nested/untracked.txt" }),
                &repo.context(),
            )
            .expect("call");
        assert!(
            output.text.contains("nested/untracked.txt"),
            "{}",
            output.text
        );
        assert!(
            output.text.contains("1 matching lines in 1 files"),
            "{}",
            output.text
        );
    }

    #[test]
    fn a_cancelled_call_stops_with_a_typed_error() {
        let repo = Repo::new();
        let context = repo.context();
        context.cancellation().cancel();
        let err = GrepFiles::default()
            .call(&serde_json::json!({ "pattern": "needle" }), &context)
            .expect_err("cancelled");
        assert_eq!(err.code(), ErrorCode::Cancelled);
    }

    #[test]
    fn the_declared_schema_names_only_the_accepted_arguments() {
        let schema = GrepFiles::default().input_schema();
        assert_eq!(schema["required"][0], "pattern");
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(schema["properties"]["context_lines"]["minimum"], 0);
        assert_eq!(
            schema["properties"]["context_lines"]["maximum"],
            MAX_CONTEXT_LINES
        );
        assert_eq!(
            schema["properties"]["mode"]["enum"],
            serde_json::json!(["matches", "files_with_matches", "count"])
        );
    }
}

//! The file patch format: `*** Begin Patch`, file sections, `*** End Patch`.

use std::collections::HashMap;
use std::sync::Mutex;

use camino::{Utf8Path, Utf8PathBuf};
use rune_core::error::{ErrorCode, Result, RuneError};

use crate::contract::{Activity, ExecutionContext, Tool, ToolOutput, validate_closed_arguments};
use crate::matching::{closest_lines, fold, indents_with_tabs, level};
use crate::mutation;
use crate::workspace::{display_path, real_path, resolve};

const BEGIN: &str = "*** Begin Patch";
const END: &str = "*** End Patch";
const ENVIRONMENT: &str = "*** Environment ID:";
const ADD: &str = "*** Add File:";
const DELETE: &str = "*** Delete File:";
const UPDATE: &str = "*** Update File:";
const MOVE: &str = "*** Move to:";
const END_OF_FILE: &str = "*** End of File";

/// Most characters of an input line quoted in a parse error.
const MAX_QUOTED_CHARS: usize = 120;

/// A parsed patch.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Patch {
    pub sections: Vec<Section>,
}

/// One file operation of a patch.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Section {
    Add {
        path: String,
        contents: String,
    },
    Delete {
        path: String,
    },
    Update {
        path: String,
        move_to: Option<String>,
        chunks: Vec<Chunk>,
    },
}

/// One run of changed lines in an updated file.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Chunk {
    /// Text after `@@ `, sought before the chunk's old lines.
    pub context: Option<String>,
    /// The chunk's lines in order, each tagged.
    pub lines: Vec<(LineKind, String)>,
    pub end_of_file: bool,
}

/// What a chunk line contributes: to both versions, the old only, or the new only.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LineKind {
    Context,
    Old,
    New,
}

impl Chunk {
    /// Context and old lines, in order.
    #[must_use]
    pub fn old_lines(&self) -> Vec<&str> {
        self.lines
            .iter()
            .filter(|(kind, _)| *kind != LineKind::New)
            .map(|(_, text)| text.as_str())
            .collect()
    }

    /// Context and new lines, in order.
    #[must_use]
    pub fn new_lines(&self) -> Vec<&str> {
        self.lines
            .iter()
            .filter(|(kind, _)| *kind != LineKind::Old)
            .map(|(_, text)| text.as_str())
            .collect()
    }
}

/// Every path the patch names (sources and move destinations), in order;
/// empty when it does not parse.
#[must_use]
pub fn paths(input: &str) -> Vec<String> {
    let Ok(patch) = parse(input) else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    for section in patch.sections {
        match section {
            Section::Add { path, .. } | Section::Delete { path } => paths.push(path),
            Section::Update { path, move_to, .. } => {
                paths.push(path);
                paths.extend(move_to);
            }
        }
    }
    paths
}

/// Parses a patch.
///
/// # Errors
///
/// Returns an `invalid_field` error on `input` that names the offending line.
pub fn parse(input: &str) -> Result<Patch> {
    let trimmed = input.trim();
    let leading = input.len().saturating_sub(input.trim_start().len());
    let first_number = input
        .get(..leading)
        .unwrap_or_default()
        .matches('\n')
        .count()
        .saturating_add(1);
    let lines: Vec<&str> = trimmed
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    let (body, first_number) = match envelope(&lines) {
        Ok(body) => (body, first_number.saturating_add(1)),
        Err(error) => match unwrap_heredoc(&lines) {
            Some(inner) => (envelope(inner)?, first_number.saturating_add(2)),
            None => return Err(error),
        },
    };
    Parser {
        lines: body,
        first_number,
        index: 0,
    }
    .sections()
}

/// The lines between the markers, or the marker error.
fn envelope<'a>(lines: &'a [&'a str]) -> Result<&'a [&'a str]> {
    let first = "the first line of the patch must be '*** Begin Patch'";
    let last = "the last line of the patch must be '*** End Patch'";
    match lines.split_first() {
        Some((begin, rest)) if begin.trim() == BEGIN => match rest.split_last() {
            Some((end, body)) if end.trim() == END => Ok(body),
            _ => Err(invalid(last)),
        },
        _ => Err(invalid(first)),
    }
}

/// The lines inside a `<<EOF` ... `EOF` wrapper.
fn unwrap_heredoc<'a>(lines: &'a [&'a str]) -> Option<&'a [&'a str]> {
    if lines.len() < 4 {
        return None;
    }
    let (first, rest) = lines.split_first()?;
    let (last, inner) = rest.split_last()?;
    let opener = first
        .strip_prefix("apply_patch ")
        .or_else(|| first.strip_prefix("cat "))
        .unwrap_or(first);
    if !matches!(opener, "<<EOF" | "<<'EOF'" | "<<\"EOF\"") {
        return None;
    }
    last.ends_with("EOF").then_some(inner)
}

struct Parser<'a> {
    lines: &'a [&'a str],
    /// The 1-based input line number of `lines[0]`.
    first_number: usize,
    index: usize,
}

impl Parser<'_> {
    fn number(&self, index: usize) -> usize {
        self.first_number.saturating_add(index)
    }

    fn sections(mut self) -> Result<Patch> {
        if self
            .lines
            .first()
            .is_some_and(|line| line.trim().starts_with(ENVIRONMENT))
        {
            self.index = 1;
        }
        let mut sections = Vec::new();
        while self.index < self.lines.len() {
            let at = self.index;
            let line = self.lines[at].trim();
            self.index = self.index.saturating_add(1);
            if let Some(rest) = line.strip_prefix(ADD) {
                let path = self.path(rest, at)?;
                sections.push(self.add(path)?);
            } else if let Some(rest) = line.strip_prefix(DELETE) {
                let path = self.path(rest, at)?;
                sections.push(Section::Delete { path });
            } else if let Some(rest) = line.strip_prefix(UPDATE) {
                let path = self.path(rest, at)?;
                sections.push(self.update(path, at)?);
            } else {
                return Err(invalid(format!(
                    "line {}: '{}' is not a section header; use '*** Add File: <path>', \
                     '*** Delete File: <path>' or '*** Update File: <path>'",
                    self.number(at),
                    quoted(self.lines[at]),
                )));
            }
        }
        Ok(Patch { sections })
    }

    fn path(&self, rest: &str, at: usize) -> Result<String> {
        let path = rest.trim();
        if path.is_empty() {
            return Err(invalid(format!(
                "line {}: a section header needs a path",
                self.number(at)
            )));
        }
        Ok(path.to_owned())
    }

    /// Whether the next line opens a section. Inside an update only trailing
    /// space is ignored, so an indented context line is never a header.
    fn at_header(&self, trim_start: bool) -> bool {
        self.lines.get(self.index).is_some_and(|line| {
            let line = line.trim_end();
            is_header(if trim_start { line.trim_start() } else { line })
        })
    }

    fn add(&mut self, path: String) -> Result<Section> {
        let mut contents = String::new();
        while self.index < self.lines.len() && !self.at_header(true) {
            let at = self.index;
            let Some(text) = self.lines[at].strip_prefix('+') else {
                return Err(invalid(format!(
                    "line {}: every line of the added file '{path}' starts with '+'",
                    self.number(at)
                )));
            };
            contents.push_str(text);
            contents.push('\n');
            self.index = self.index.saturating_add(1);
        }
        Ok(Section::Add { path, contents })
    }

    fn update(&mut self, path: String, header: usize) -> Result<Section> {
        let mut move_to = None;
        if let Some(rest) = self
            .lines
            .get(self.index)
            .and_then(|line| line.trim().strip_prefix(MOVE))
        {
            move_to = Some(self.path(rest, self.index)?);
            self.index = self.index.saturating_add(1);
        }
        let mut chunks: Vec<Chunk> = Vec::new();
        // The open chunk and the line that opened it.
        let mut open: Option<(Chunk, usize)> = None;
        let mut closed_at_end = false;
        while self.index < self.lines.len() && !self.at_header(false) {
            let at = self.index;
            let line = self.lines[at];
            let marker = line.trim_end();
            self.index = self.index.saturating_add(1);
            if marker.starts_with(MOVE) {
                return Err(invalid(format!(
                    "line {}: '*** Move to:' must directly follow '*** Update File: {path}'",
                    self.number(at)
                )));
            }
            if marker == "@@" || marker.starts_with("@@ ") {
                if let Some(chunk) = self.close(open.take(), &path)? {
                    chunks.push(chunk);
                }
                let context = marker
                    .strip_prefix("@@ ")
                    .filter(|text| !text.trim().is_empty())
                    .map(str::to_owned);
                open = Some((
                    Chunk {
                        context,
                        lines: Vec::new(),
                        end_of_file: false,
                    },
                    at,
                ));
                closed_at_end = false;
                continue;
            }
            if marker == END_OF_FILE {
                let Some((mut chunk, opened)) = open.take() else {
                    return Err(self.stray(&path, at));
                };
                chunk.end_of_file = true;
                if let Some(chunk) = self.close(Some((chunk, opened)), &path)? {
                    chunks.push(chunk);
                }
                closed_at_end = true;
                continue;
            }
            if closed_at_end {
                if line.trim().is_empty() {
                    continue;
                }
                return Err(self.stray(&path, at));
            }
            let (kind, text) = if line.is_empty() {
                (LineKind::Context, "")
            } else if let Some(text) = line.strip_prefix(' ') {
                (LineKind::Context, text)
            } else if let Some(text) = line.strip_prefix('-') {
                (LineKind::Old, text)
            } else if let Some(text) = line.strip_prefix('+') {
                (LineKind::New, text)
            } else {
                return Err(self.stray(&path, at));
            };
            let (chunk, _) = open.get_or_insert_with(|| {
                (
                    Chunk {
                        context: None,
                        lines: Vec::new(),
                        end_of_file: false,
                    },
                    at,
                )
            });
            chunk.lines.push((kind, text.to_owned()));
        }
        if let Some(chunk) = self.close(open.take(), &path)? {
            chunks.push(chunk);
        }
        if chunks.is_empty() && move_to.is_none() {
            return Err(invalid(format!(
                "line {}: the update of '{path}' has no changes",
                self.number(header)
            )));
        }
        Ok(Section::Update {
            path,
            move_to,
            chunks,
        })
    }

    fn close(&self, open: Option<(Chunk, usize)>, path: &str) -> Result<Option<Chunk>> {
        let Some((chunk, opened)) = open else {
            return Ok(None);
        };
        if chunk.lines.is_empty() {
            return Err(invalid(format!(
                "line {}: a chunk of '{path}' has no lines",
                self.number(opened)
            )));
        }
        Ok(Some(chunk))
    }

    fn stray(&self, path: &str, at: usize) -> RuneError {
        invalid(format!(
            "line {}: in the update of '{path}', '{}' does not start with ' ', '-' or '+'",
            self.number(at),
            quoted(self.lines[at]),
        ))
    }
}

/// Finds `pattern` in `lines` at or after `start`: exact, then equal after trim_end, then
/// after trim, then after trim and the punctuation fold. Each pass scans the whole range
/// before the next. With `eof`, the search starts at `lines.len() - pattern.len()`.
#[must_use]
pub fn seek(lines: &[&str], pattern: &[&str], start: usize, eof: bool) -> Option<usize> {
    if pattern.is_empty() {
        return Some(if eof { lines.len() } else { start });
    }
    let last = lines.len().checked_sub(pattern.len())?;
    let from = if eof { start.max(last) } else { start };
    if from > last {
        return None;
    }
    (0..4u8).find_map(|pass| {
        (from..=last).find(|&at| {
            lines.get(at..).is_some_and(|window| {
                window
                    .iter()
                    .zip(pattern)
                    .all(|(line, wanted)| equal_in_pass(pass, line, wanted))
            })
        })
    })
}

/// Line equality for one pass of `seek`.
fn equal_in_pass(pass: u8, line: &str, wanted: &str) -> bool {
    match pass {
        0 => line == wanted,
        1 => line.trim_end() == wanted.trim_end(),
        2 => line.trim() == wanted.trim(),
        _ => line
            .trim()
            .chars()
            .map(fold)
            .eq(wanted.trim().chars().map(fold)),
    }
}

/// A file's new state after one section, computed without writing.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Change {
    Add {
        path: String,
        contents: String,
    },
    Delete {
        path: String,
    },
    Update {
        path: String,
        move_to: Option<String>,
        contents: String,
        added: usize,
        removed: usize,
    },
}

/// Computes every section's result in memory, in order; writes nothing.
///
/// `read` returns the current text of a path, `None` when it is missing.
/// Sections that touch a path an earlier section changed see that result.
/// With `quote`, a missed chunk quotes the closest file lines.
///
/// # Errors
///
/// Returns the first section that cannot apply, named by number, or an
/// error from `read`.
pub fn compute(
    patch: &Patch,
    read: &dyn Fn(&str) -> Result<Option<String>>,
    quote: bool,
) -> Result<Vec<Change>> {
    let mut overlay: Vec<(String, Option<String>)> = Vec::new();
    let current = |overlay: &[(String, Option<String>)], path: &str| -> Result<Option<String>> {
        match overlay.iter().rev().find(|(known, _)| known == path) {
            Some((_, text)) => Ok(text.clone()),
            None => read(path),
        }
    };
    let mut changes = Vec::with_capacity(patch.sections.len());
    for (index, section) in patch.sections.iter().enumerate() {
        let k = index.saturating_add(1);
        match section {
            Section::Add { path, contents } => {
                if current(&overlay, path)?.is_some() {
                    return Err(RuneError::new(
                        ErrorCode::AlreadyExists,
                        format!("section {k}: `{path}` already exists; use '*** Update File'"),
                    ));
                }
                overlay.push((path.clone(), Some(contents.clone())));
                changes.push(Change::Add {
                    path: path.clone(),
                    contents: contents.clone(),
                });
            }
            Section::Delete { path } => {
                if current(&overlay, path)?.is_none() {
                    return Err(missing(k, path));
                }
                overlay.push((path.clone(), None));
                changes.push(Change::Delete { path: path.clone() });
            }
            Section::Update {
                path,
                move_to,
                chunks,
            } => {
                let Some(source) = current(&overlay, path)? else {
                    return Err(missing(k, path));
                };
                if let Some(dest) = move_to
                    && dest != path
                    && current(&overlay, dest)?.is_some()
                {
                    return Err(RuneError::new(
                        ErrorCode::AlreadyExists,
                        format!(
                            "section {k}: `{dest}` already exists, so `{path}` cannot be moved there"
                        ),
                    ));
                }
                let (contents, added, removed) = update(&source, chunks, k, path, quote)?;
                match move_to {
                    Some(dest) => {
                        overlay.push((path.clone(), None));
                        overlay.push((dest.clone(), Some(contents.clone())));
                    }
                    None => overlay.push((path.clone(), Some(contents.clone()))),
                }
                changes.push(Change::Update {
                    path: path.clone(),
                    move_to: move_to.clone(),
                    contents,
                    added,
                    removed,
                });
            }
        }
    }
    Ok(changes)
}

fn missing(k: usize, path: &str) -> RuneError {
    RuneError::new(
        ErrorCode::NotFound,
        format!("section {k}: `{path}` does not exist; use '*** Add File' to create it"),
    )
}

/// One file line: its text and its terminator (`\n`, `\r\n` or empty).
#[derive(Clone, Copy)]
struct Line<'a> {
    text: &'a str,
    ending: &'a str,
}

fn split_lines(source: &str) -> Vec<Line<'_>> {
    source
        .split_inclusive('\n')
        .map(|line| {
            let text = line
                .strip_suffix("\r\n")
                .or_else(|| line.strip_suffix('\n'))
                .unwrap_or(line);
            Line {
                text,
                ending: line.get(text.len()..).unwrap_or_default(),
            }
        })
        .collect()
}

/// The terminator for lines written next to line `at`: its own, else the
/// nearest earlier one, else the nearest later one, else `\n`.
fn ending_near<'a>(lines: &[Line<'a>], at: usize) -> &'a str {
    let at = at.min(lines.len().saturating_sub(1));
    let earlier = lines.get(..=at).unwrap_or_default().iter().rev();
    let later = lines.get(at..).unwrap_or_default().iter();
    earlier
        .chain(later)
        .map(|line| line.ending)
        .find(|ending| !ending.is_empty())
        .unwrap_or("\n")
}

/// A run of output lines replacing `len` original lines from `start`.
struct Replacement {
    start: usize,
    len: usize,
    lines: Vec<(String, String)>,
}

/// Applies one Update section's chunks to `source`.
fn update(
    source: &str,
    chunks: &[Chunk],
    k: usize,
    path: &str,
    quote: bool,
) -> Result<(String, usize, usize)> {
    let bom = source.starts_with('\u{FEFF}');
    let lines = split_lines(source);
    let texts: Vec<&str> = lines
        .iter()
        .enumerate()
        .map(|(at, line)| {
            if at == 0 {
                line.text.strip_prefix('\u{FEFF}').unwrap_or(line.text)
            } else {
                line.text
            }
        })
        .collect();
    let mut cursor = 0usize;
    let mut replacements: Vec<Replacement> = Vec::with_capacity(chunks.len());
    let (mut added, mut removed) = (0usize, 0usize);
    for (index, chunk) in chunks.iter().enumerate() {
        let c = index.saturating_add(1);
        if let Some(context) = &chunk.context {
            let context = rune_core::secrets::restore(path.into(), source, context)?;
            let Some(at) = seek(&texts, &[context.as_ref()], cursor, false) else {
                return Err(RuneError::new(
                    ErrorCode::NotFound,
                    format!(
                        "section {k}, chunk {c}: the line `{context}` was not found in `{path}`"
                    ),
                ));
            };
            cursor = at.saturating_add(1);
        }
        let restored = chunk
            .lines
            .iter()
            .map(|(kind, text)| {
                Ok((
                    *kind,
                    rune_core::secrets::restore(path.into(), source, text)?,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        let mut tagged: Vec<(LineKind, &str)> = restored
            .iter()
            .map(|(kind, text)| (*kind, text.as_ref()))
            .collect();
        let mut old = old_of(&tagged);
        if old.is_empty() {
            let at = if chunk.context.is_some() {
                cursor
            } else {
                lines.len()
            };
            let ending = ending_near(&lines, at.saturating_sub(1));
            let new: Vec<(String, String)> = tagged
                .iter()
                .map(|(_, text)| ((*text).to_owned(), ending.to_owned()))
                .collect();
            added = added.saturating_add(new.len());
            replacements.push(Replacement {
                start: at,
                len: 0,
                lines: new,
            });
            continue;
        }
        let mut found = seek(&texts, &old, cursor, chunk.end_of_file);
        if found.is_none() && old.last() == Some(&"") {
            drop_trailing_empty(&mut tagged);
            old = old_of(&tagged);
            found = seek(&texts, &old, cursor, chunk.end_of_file);
        }
        let Some(at) = found else {
            return Err(expected_lines(
                source,
                &chunk.old_lines(),
                k,
                c,
                path,
                quote,
            ));
        };
        let ending = ending_near(&lines, at);
        // Lines found only after levelling have the new ones levelled as well.
        let held = texts
            .get(at..at.saturating_add(old.len()))
            .unwrap_or_default();
        let mut leveled = (old != held)
            .then(|| level(held, &tagged, indents_with_tabs(source)))
            .flatten()
            .unwrap_or_default()
            .into_iter();
        let mut out = Vec::with_capacity(tagged.len());
        let mut original = at;
        for (kind, text) in &tagged {
            match kind {
                LineKind::Context => {
                    if let Some(line) = lines.get(original) {
                        out.push((line.text.to_owned(), line.ending.to_owned()));
                    }
                    original = original.saturating_add(1);
                }
                LineKind::Old => {
                    removed = removed.saturating_add(1);
                    original = original.saturating_add(1);
                }
                LineKind::New => {
                    added = added.saturating_add(1);
                    let text = leveled
                        .next()
                        .map_or_else(|| (*text).to_owned(), |(text, _)| text);
                    out.push((text, ending.to_owned()));
                }
            }
        }
        replacements.push(Replacement {
            start: at,
            len: old.len(),
            lines: out,
        });
        cursor = at.saturating_add(old.len());
    }
    rune_core::sort::by_key(&mut replacements, |replacement| replacement.start);
    let mut output: Vec<(String, String)> = Vec::with_capacity(lines.len());
    let mut copied = 0usize;
    for replacement in replacements {
        for line in lines.get(copied..replacement.start).unwrap_or_default() {
            output.push((line.text.to_owned(), line.ending.to_owned()));
        }
        output.extend(replacement.lines);
        copied = copied.max(replacement.start.saturating_add(replacement.len));
    }
    for line in lines.get(copied..).unwrap_or_default() {
        output.push((line.text.to_owned(), line.ending.to_owned()));
    }
    let fallback = ending_near(&lines, 0);
    let last = output.len().saturating_sub(1);
    let mut contents = String::with_capacity(source.len());
    for (at, (text, ending)) in output.iter().enumerate() {
        contents.push_str(text);
        if !ending.is_empty() {
            contents.push_str(ending);
        } else if at < last {
            contents.push_str(fallback);
        }
    }
    if !source.is_empty()
        && !source.ends_with('\n')
        && let Some(stripped) = contents
            .strip_suffix("\r\n")
            .or_else(|| contents.strip_suffix('\n'))
    {
        contents.truncate(stripped.len());
    }
    if bom && !contents.starts_with('\u{FEFF}') {
        contents.insert(0, '\u{FEFF}');
    }
    Ok((contents, added, removed))
}

fn old_of<'a>(tagged: &[(LineKind, &'a str)]) -> Vec<&'a str> {
    tagged
        .iter()
        .filter(|(kind, _)| *kind != LineKind::New)
        .map(|(_, text)| *text)
        .collect()
}

/// Drops the last old line (an empty one) and, when it was only old, a
/// trailing empty new line.
fn drop_trailing_empty(tagged: &mut Vec<(LineKind, &str)>) {
    let Some(at) = tagged.iter().rposition(|(kind, _)| *kind != LineKind::New) else {
        return;
    };
    let (kind, _) = tagged.remove(at);
    if kind == LineKind::Old
        && let Some(new) = tagged.iter().rposition(|(kind, _)| *kind == LineKind::New)
        && tagged.get(new).is_some_and(|(_, text)| text.is_empty())
        && tagged
            .iter()
            .skip(new.saturating_add(1))
            .all(|(kind, _)| *kind == LineKind::New)
    {
        tagged.remove(new);
    }
}

fn expected_lines(
    source: &str,
    old: &[&str],
    k: usize,
    c: usize,
    path: &str,
    quote: bool,
) -> RuneError {
    let missing = format!("section {k}, chunk {c}: the expected lines were not found in `{path}`");
    if quote && let Some(closest) = closest_lines(source, &old.join("\n")) {
        let lines = if closest.first == closest.last {
            format!("is line {}", closest.first)
        } else {
            format!("is lines {}-{}", closest.first, closest.last)
        };
        let mut message = format!("{missing}. The closest text {lines}:\n{}", closest.numbered);
        if let Some(note) = closest.indent_note {
            message.push('\n');
            message.push_str(note);
        }
        return RuneError::new(ErrorCode::NotFound, message)
            .with_hint("copy those lines exactly into the patch; nothing was written");
    }
    RuneError::new(ErrorCode::NotFound, missing)
        .with_hint("read the file again; nothing was written")
}

/// Recognises a shell command that is only an apply_patch heredoc: `apply_patch` or
/// `applypatch`, then `<<EOF`, `<<'EOF'` or `<<"EOF"`, the patch, and a final `EOF`
/// line, optionally preceded by `cd <dir> && `. Returns the directory and the patch.
///
/// With a directory, each relative path in a section header is rewritten to
/// `<dir>/<path>`.
#[must_use]
pub fn intercept(command: &str) -> Option<(Option<String>, String)> {
    let text = command.trim();
    let (first, rest) = text.split_once('\n')?;
    let first = first.trim();
    let (dir, invocation) = match first.strip_prefix("cd ") {
        Some(after) => {
            let (dir, after) = shell_word(after.trim_start())?;
            (
                Some(dir),
                after.trim_start().strip_prefix("&&")?.trim_start(),
            )
        }
        None => (None, first),
    };
    let marker = invocation
        .strip_prefix("apply_patch")
        .or_else(|| invocation.strip_prefix("applypatch"))?;
    if !marker.starts_with([' ', '\t']) {
        return None;
    }
    if !matches!(marker.trim(), "<<EOF" | "<<'EOF'" | "<<\"EOF\"") {
        return None;
    }
    let (body, last) = rest.rsplit_once('\n').unwrap_or(("", rest));
    if last.trim() != "EOF" {
        return None;
    }
    let patch = match &dir {
        Some(dir) => body
            .split('\n')
            .map(|line| under_directory(line, dir))
            .collect::<Vec<_>>()
            .join("\n"),
        None => body.to_owned(),
    };
    Some((dir, patch))
}

/// The first shell word of `text`, plain or in single or double quotes, and
/// what follows it.
fn shell_word(text: &str) -> Option<(String, &str)> {
    let quote = text.chars().next()?;
    if quote == '\'' || quote == '"' {
        let inner = text.get(1..)?;
        let end = inner.find(quote)?;
        let word = inner.get(..end)?;
        let after = inner.get(end.saturating_add(1)..)?;
        return (!word.is_empty()).then(|| (word.to_owned(), after));
    }
    let end = text.find(char::is_whitespace).unwrap_or(text.len());
    let word = text.get(..end)?;
    (!word.is_empty() && !word.contains(['\'', '"', ';', '|', '&', '<', '>']))
        .then(|| (word.to_owned(), text.get(end..).unwrap_or_default()))
}

/// A section header line with a relative path, rewritten to lie under `dir`.
fn under_directory(line: &str, dir: &str) -> String {
    if line.starts_with([' ', '+', '-']) {
        return line.to_owned();
    }
    let trimmed = line.trim_end_matches('\r');
    for header in [ADD, DELETE, UPDATE, MOVE] {
        if let Some(path) = trimmed.trim_start().strip_prefix(header) {
            let path = path.trim();
            if path.is_empty() || path.starts_with('/') || path.starts_with('~') {
                return line.to_owned();
            }
            let dir = dir.trim_end_matches('/');
            return format!("{header} {dir}/{path}");
        }
    }
    line.to_owned()
}

/// A file's text and the hash of its bytes, as read.
type Snapshot = (String, [u8; 32]);

/// Edits, adds, deletes and renames files from one patch, all or nothing.
#[derive(Clone, Copy, Debug, Default)]
pub struct ApplyPatch {
    advertised: bool,
}

impl ApplyPatch {
    /// Creates the tool; `advertised` decides whether models are offered it.
    #[must_use]
    pub const fn new(advertised: bool) -> Self {
        Self { advertised }
    }
}

impl Tool for ApplyPatch {
    fn name(&self) -> &'static str {
        "apply_patch"
    }

    fn description(&self) -> &'static str {
        "Edit files with a patch, passed whole as input:
*** Begin Patch
*** Update File: src/app.py
@@ def greet():
-    print(\"Hi\")
+    print(\"Hello\")
*** Add File: notes.txt
+first line
*** Delete File: old.txt
*** End Patch
In an update, \"@@ <text>\" names a line just above the change; then each line starts with \" \" (unchanged, about 3 around each change), \"-\" (removed) or \"+\" (added). \"*** Move to: <path>\" after an Update header renames. Paths are relative to the workspace root. Nothing is written unless every change applies."
    }

    fn input_schema(&self) -> serde_json::Value {
        rune_core::tool_schema!({
            "type": "object",
            "properties": {
                "input": {"type": "string", "description": "The whole patch."}
            },
            "required": ["input"],
            "additionalProperties": false
        })
    }

    fn activity(&self) -> Activity {
        Activity::Edit
    }

    fn permission_target(&self, arguments: &serde_json::Value) -> Option<String> {
        arguments
            .get("input")
            .and_then(serde_json::Value::as_str)
            .and_then(|input| paths(input).into_iter().next())
    }

    fn is_advertised(&self) -> bool {
        self.advertised
    }

    fn validate(&self, arguments: &serde_json::Value) -> Result<()> {
        validate_closed_arguments(arguments, &self.input_schema())?;
        mutation::required_string(self.name(), arguments, "input")?;
        Ok(())
    }

    fn call(
        &self,
        arguments: &serde_json::Value,
        context: &ExecutionContext,
    ) -> Result<ToolOutput> {
        context.check_cancelled()?;
        validate_closed_arguments(arguments, &self.input_schema())?;
        let input = mutation::required_string(self.name(), arguments, "input")?;
        let staged = stage(input, context)?;
        context.check_cancelled()?;
        commit(staged, context)
    }
}

/// A patch computed and prepared, not yet written.
struct Staged {
    writes: Vec<mutation::Prepared>,
    removals: Vec<(Utf8PathBuf, [u8; 32])>,
    previews: Vec<String>,
    lines: Vec<String>,
}

/// Computes a patch and prepares every write; writes nothing.
fn stage(input: &str, context: &ExecutionContext) -> Result<Staged> {
    let mut patch = parse(input)?;
    let mut resolved: Vec<(String, Utf8PathBuf)> = Vec::new();
    // The first spelling of each file, by where it really is.
    let mut files: Vec<(Utf8PathBuf, String)> = Vec::new();
    let mut spelled: HashMap<String, String> = HashMap::new();
    for raw in paths(input) {
        if !resolved.iter().any(|(known, _)| *known == raw) {
            let path = resolve(context, &raw)?.path;
            let file = real_path(&path).unwrap_or_else(|_| path.clone());
            let known = files.iter().find(|(known, _)| *known == file);
            let first = known.map_or(&raw, |(_, first)| first).clone();
            if known.is_none() {
                files.push((file, raw.clone()));
            }
            spelled.insert(raw.clone(), first);
            resolved.push((raw, path));
        }
    }
    // Every section names a file as the first one did, so a later one starts
    // from what an earlier one left.
    for section in &mut patch.sections {
        let (path, dest) = match section {
            Section::Add { path, .. } | Section::Delete { path } => (path, None),
            Section::Update { path, move_to, .. } => (path, move_to.as_mut()),
        };
        if let Some(first) = spelled.get(path) {
            path.clone_from(first);
        }
        // A file moved onto itself is refused by its own spelling.
        if let Some(dest) = dest
            && let Some(first) = spelled
                .get(dest)
                .filter(|first| first.as_str() != path.as_str())
        {
            dest.clone_from(first);
        }
    }
    let path_of = |raw: &str| -> Result<Utf8PathBuf> {
        resolved
            .iter()
            .find(|(known, _)| known == raw)
            .map(|(_, path)| path.clone())
            .ok_or_else(|| RuneError::invalid_field("input", format!("unknown path `{raw}`")))
    };
    // What each file held when the patch was computed, so a write can
    // refuse a file that changed since.
    let seen: Mutex<Vec<(Utf8PathBuf, Option<Snapshot>)>> = Mutex::new(Vec::new());
    let read = |raw: &str| -> Result<Option<String>> {
        let path = path_of(raw)?;
        let current = mutation::read_text(&path)?;
        let text = current.as_ref().map(|(text, _)| text.clone());
        if let Ok(mut seen) = seen.lock()
            && !seen.iter().any(|(known, _)| *known == path)
        {
            seen.push((path, current));
        }
        Ok(text)
    };
    let changes = compute(&patch, &read, context.quote_files)?;
    context.check_cancelled()?;
    let seen = seen.into_inner().unwrap_or_default();
    let original = |path: &Utf8Path| -> Option<&Snapshot> {
        seen.iter()
            .find(|(known, _)| known == path)
            .and_then(|(_, state)| state.as_ref())
    };

    // Where the file at a path came from, when the patch moved it there.
    let mut moved: HashMap<Utf8PathBuf, Utf8PathBuf> = HashMap::new();
    // The final state of every touched path, in the order first touched.
    let mut finals: Vec<(Utf8PathBuf, Option<String>)> = Vec::new();
    let mut set = |path: Utf8PathBuf, state: Option<String>| match finals
        .iter_mut()
        .find(|(known, _)| *known == path)
    {
        Some((_, slot)) => *slot = state,
        None => finals.push((path, state)),
    };
    for change in &changes {
        match change {
            Change::Add { path, contents } => {
                let path = path_of(path)?;
                moved.remove(&path);
                set(path, Some(contents.clone()));
            }
            Change::Delete { path } => set(path_of(path)?, None),
            Change::Update {
                path,
                move_to,
                contents,
                ..
            } => match move_to {
                Some(dest) => {
                    let source = path_of(path)?;
                    let dest = path_of(dest)?;
                    if source != dest {
                        let origin = moved.remove(&source).unwrap_or_else(|| source.clone());
                        moved.insert(dest.clone(), origin);
                        set(source, None);
                    }
                    set(dest, Some(contents.clone()));
                }
                None => set(path_of(path)?, Some(contents.clone())),
            },
        }
    }

    let mut writes = Vec::new();
    let mut removals = Vec::new();
    let mut previews = Vec::new();
    for (path, state) in &finals {
        let before = original(path);
        match state {
            Some(contents) => {
                if before.is_some_and(|(text, _)| text == contents) {
                    continue;
                }
                let mut prepared = mutation::prepare(path, contents)?;
                if let Some(origin) = moved.get(path) {
                    prepared.keep_form_of(origin, contents)?;
                }
                mutation::check_preimage(&prepared, before.map(|(_, hash)| hash))?;
                previews.extend(mutation::shown_diff(prepared.preview()));
                writes.push(prepared);
            }
            None => {
                if let Some((text, hash)) = before {
                    previews.extend(mutation::shown_diff(&mutation::preview_between(text, "")));
                    removals.push((path.clone(), *hash));
                }
            }
        }
    }
    let shown = |raw: &str| -> Result<String> { Ok(display_path(context, &path_of(raw)?)) };
    let mut lines: Vec<String> = Vec::with_capacity(changes.len());
    for change in &changes {
        lines.push(match change {
            Change::Add { path, contents } => {
                format!("A {} (+{})", shown(path)?, contents.lines().count())
            }
            Change::Delete { path } => format!("D {}", shown(path)?),
            Change::Update {
                path,
                move_to: Some(dest),
                added,
                removed,
                ..
            } => format!(
                "R {} -> {} (+{added} -{removed})",
                shown(path)?,
                shown(dest)?
            ),
            Change::Update {
                path,
                added,
                removed,
                ..
            } => format!("M {} (+{added} -{removed})", shown(path)?),
        });
    }
    Ok(Staged {
        writes,
        removals,
        previews,
        lines,
    })
}

/// Writes a staged patch: every write, then every removal.
fn commit(staged: Staged, context: &ExecutionContext) -> Result<ToolOutput> {
    let Staged {
        writes,
        removals,
        previews,
        lines,
    } = staged;
    let mut changed: Vec<String> = Vec::new();
    let partial = |error: RuneError, changed: &[String]| -> RuneError {
        if changed.is_empty() {
            return error;
        }
        let message = format!(
            "{}; already changed: {}",
            error.message(),
            changed.join(", ")
        );
        let detail = error.detail();
        let mut rebuilt = RuneError::new(error.code(), message);
        if let Some(hint) = &detail.hint {
            rebuilt = rebuilt.with_hint(hint.clone());
        }
        if let Some(invariant) = &detail.invariant {
            rebuilt = rebuilt.with_invariant(invariant.clone());
        }
        if let Some(observed) = &detail.observed {
            rebuilt = rebuilt.with_observed(observed.clone());
        }
        rebuilt
    };
    let mut written = Vec::with_capacity(writes.len());
    for prepared in writes {
        let applied = mutation::apply(prepared).map_err(|error| partial(error, &changed))?;
        changed.push(display_path(context, applied.path()));
        written.push(applied);
    }
    for (path, hash) in &removals {
        mutation::remove(path, hash).map_err(|error| partial(error, &changed))?;
        changed.push(display_path(context, path));
    }

    let noun = if lines.len() == 1 { "file" } else { "files" };
    let mut output = ToolOutput::success(format!(
        "Updated {} {noun}:\n{}",
        lines.len(),
        lines.join("\n")
    ));
    output.diff = (!previews.is_empty()).then(|| previews.join("\n\n"));
    crate::edit_check::add_note(&mut output, &written, context);
    Ok(output)
}

fn is_header(line: &str) -> bool {
    [ADD, DELETE, UPDATE]
        .iter()
        .any(|header| line.starts_with(header))
}

fn quoted(line: &str) -> String {
    line.chars().take(MAX_QUOTED_CHARS).collect()
}

fn invalid(message: impl Into<String>) -> RuneError {
    RuneError::invalid_field("input", message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn message(input: &str) -> String {
        parse(input).unwrap_err().message().to_owned()
    }

    fn update_chunks(patch: &Patch) -> &[Chunk] {
        match &patch.sections[0] {
            Section::Update { chunks, .. } => chunks,
            other => panic!("expected an update, got {other:?}"),
        }
    }

    const EXAMPLE: &str = "*** Begin Patch
*** Add File: hello.txt
+Hello world
*** Update File: src/app.py
*** Move to: src/main.py
@@ def greet():
-print(\"Hi\")
+print(\"Hello, world!\")
*** Delete File: obsolete.txt
*** End Patch";

    #[test]
    fn the_reference_example_parses() {
        let patch = parse(EXAMPLE).unwrap();
        assert_eq!(
            patch.sections,
            vec![
                Section::Add {
                    path: "hello.txt".into(),
                    contents: "Hello world\n".into(),
                },
                Section::Update {
                    path: "src/app.py".into(),
                    move_to: Some("src/main.py".into()),
                    chunks: vec![Chunk {
                        context: Some("def greet():".into()),
                        lines: vec![
                            (LineKind::Old, "print(\"Hi\")".into()),
                            (LineKind::New, "print(\"Hello, world!\")".into()),
                        ],
                        end_of_file: false,
                    }],
                },
                Section::Delete {
                    path: "obsolete.txt".into(),
                },
            ]
        );
    }

    #[test]
    fn a_heredoc_wrapper_is_stripped() {
        for opener in [
            "<<EOF",
            "<<'EOF'",
            "<<\"EOF\"",
            "apply_patch <<'EOF'",
            "cat <<EOF",
        ] {
            let wrapped = format!("{opener}\n{EXAMPLE}\nEOF\n");
            assert_eq!(
                parse(&wrapped).unwrap(),
                parse(EXAMPLE).unwrap(),
                "{opener}"
            );
        }
    }

    #[test]
    fn a_mismatched_heredoc_quote_is_rejected() {
        let wrapped = format!("<<\"EOF'\n{EXAMPLE}\nEOF");
        assert_eq!(
            message(&wrapped),
            "the first line of the patch must be '*** Begin Patch'"
        );
    }

    #[test]
    fn a_heredoc_keeps_input_line_numbers() {
        let wrapped = "<<'EOF'\n*** Begin Patch\nstray\n*** End Patch\nEOF";
        assert!(message(wrapped).starts_with("line 3: 'stray' is not a section header"));
    }

    #[test]
    fn markers_with_surrounding_spaces_are_accepted() {
        let spaced = "\n  *** Begin Patch  \n*** Delete File: a.txt\n   *** End Patch \n\n";
        assert_eq!(
            parse(spaced).unwrap().sections,
            vec![Section::Delete {
                path: "a.txt".into()
            }]
        );
    }

    #[test]
    fn missing_markers_are_named() {
        assert_eq!(
            message("*** Delete File: a\n*** End Patch"),
            "the first line of the patch must be '*** Begin Patch'"
        );
        assert_eq!(
            message("*** Begin Patch\n*** Delete File: a"),
            "the last line of the patch must be '*** End Patch'"
        );
        assert_eq!(
            message("*** Begin Patch"),
            "the last line of the patch must be '*** End Patch'"
        );
    }

    #[test]
    fn an_environment_line_is_ignored() {
        let patch =
            parse("*** Begin Patch\n*** Environment ID: dev\n*** Delete File: a\n*** End Patch")
                .unwrap();
        assert_eq!(patch.sections.len(), 1);
    }

    #[test]
    fn an_implicit_first_chunk_needs_no_marker() {
        let patch = parse(
            "*** Begin Patch\n*** Update File: a.txt\n one\n-two\n+three\n@@ four\n-five\n*** End Patch",
        )
        .unwrap();
        let chunks = update_chunks(&patch);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].context, None);
        assert_eq!(chunks[0].old_lines(), ["one", "two"]);
        assert_eq!(chunks[0].new_lines(), ["one", "three"]);
        assert_eq!(chunks[1].context.as_deref(), Some("four"));
        assert_eq!(chunks[1].old_lines(), ["five"]);
        assert!(chunks[1].new_lines().is_empty());
    }

    #[test]
    fn an_empty_line_is_an_empty_context_line() {
        let patch =
            parse("*** Begin Patch\n*** Update File: a.txt\n@@\n a\n\n-b\n*** End Patch").unwrap();
        assert_eq!(
            update_chunks(&patch)[0].lines,
            vec![
                (LineKind::Context, "a".into()),
                (LineKind::Context, String::new()),
                (LineKind::Old, "b".into()),
            ]
        );
    }

    #[test]
    fn end_of_file_marks_the_chunk() {
        let patch = parse(
            "*** Begin Patch\n*** Update File: a.txt\n@@\n-last\n+final\n*** End of File\n\n@@\n-x\n*** End Patch",
        )
        .unwrap();
        let chunks = update_chunks(&patch);
        assert!(chunks[0].end_of_file);
        assert!(!chunks[1].end_of_file);
        assert_eq!(
            message(
                "*** Begin Patch\n*** Update File: a.txt\n-a\n*** End of File\n-b\n*** End Patch"
            ),
            "line 5: in the update of 'a.txt', '-b' does not start with ' ', '-' or '+'"
        );
    }

    #[test]
    fn an_add_with_no_lines_is_an_empty_file() {
        let patch = parse("*** Begin Patch\n*** Add File: pkg/__init__.py\n*** End Patch").unwrap();
        assert_eq!(
            patch.sections,
            vec![Section::Add {
                path: "pkg/__init__.py".into(),
                contents: String::new(),
            }]
        );
    }

    #[test]
    fn an_add_line_without_a_plus_is_named() {
        assert_eq!(
            message("*** Begin Patch\n*** Add File: a.txt\n+one\ntwo\n*** End Patch"),
            "line 4: every line of the added file 'a.txt' starts with '+'"
        );
    }

    #[test]
    fn an_update_with_only_a_move_is_a_rename() {
        let patch =
            parse("*** Begin Patch\n*** Update File: a.txt\n*** Move to: b.txt\n*** End Patch")
                .unwrap();
        assert_eq!(
            patch.sections,
            vec![Section::Update {
                path: "a.txt".into(),
                move_to: Some("b.txt".into()),
                chunks: Vec::new(),
            }]
        );
    }

    #[test]
    fn an_update_with_nothing_is_an_error() {
        assert_eq!(
            message("*** Begin Patch\n*** Update File: a.txt\n*** Delete File: b\n*** End Patch"),
            "line 2: the update of 'a.txt' has no changes"
        );
    }

    #[test]
    fn an_empty_chunk_is_an_error() {
        assert_eq!(
            message("*** Begin Patch\n*** Update File: a.txt\n@@ one\n@@ two\n-x\n*** End Patch"),
            "line 3: a chunk of 'a.txt' has no lines"
        );
    }

    #[test]
    fn a_late_move_is_an_error() {
        assert_eq!(
            message(
                "*** Begin Patch\n*** Update File: a.txt\n-x\n*** Move to: b.txt\n*** End Patch"
            ),
            "line 4: '*** Move to:' must directly follow '*** Update File: a.txt'"
        );
    }

    #[test]
    fn a_header_without_a_path_is_an_error() {
        assert_eq!(
            message("*** Begin Patch\n*** Delete File:   \n*** End Patch"),
            "line 2: a section header needs a path"
        );
    }

    #[test]
    fn a_stray_line_names_its_line_number() {
        assert_eq!(
            message("*** Begin Patch\n*** Update File: a.txt\n@@\n a\n?b\n*** End Patch"),
            "line 5: in the update of 'a.txt', '?b' does not start with ' ', '-' or '+'"
        );
        assert_eq!(
            message("\n\n*** Begin Patch\nnot a header\n*** End Patch"),
            "line 4: 'not a header' is not a section header; use '*** Add File: <path>', \
             '*** Delete File: <path>' or '*** Update File: <path>'"
        );
    }

    #[test]
    fn a_long_stray_line_is_cut() {
        let long = "x".repeat(300);
        let text = message(&format!("*** Begin Patch\n{long}\n*** End Patch"));
        assert!(text.contains(&format!("'{}'", "x".repeat(120))));
        assert!(!text.contains(&"x".repeat(121)));
    }

    #[test]
    fn an_indented_header_inside_an_update_is_context() {
        let patch =
            parse("*** Begin Patch\n*** Update File: a.md\n *** Delete File: b\n-x\n*** End Patch")
                .unwrap();
        assert_eq!(patch.sections.len(), 1);
        assert_eq!(
            update_chunks(&patch)[0].old_lines(),
            ["*** Delete File: b", "x"]
        );
    }

    #[test]
    fn a_crlf_patch_parses_like_lf() {
        let crlf = EXAMPLE.replace('\n', "\r\n");
        assert_eq!(parse(&crlf).unwrap(), parse(EXAMPLE).unwrap());
    }

    #[test]
    fn paths_lists_sources_and_move_destinations() {
        assert_eq!(
            paths(EXAMPLE),
            ["hello.txt", "src/app.py", "src/main.py", "obsolete.txt"]
        );
        assert!(paths("not a patch").is_empty());
    }

    #[test]
    fn errors_name_the_input_field() {
        let error = parse("nope").unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidField);
    }

    fn run(files: &[(&str, &str)], patch: &str, quote: bool) -> Result<Vec<Change>> {
        let files: HashMap<String, String> = files
            .iter()
            .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
            .collect();
        let read = move |path: &str| -> Result<Option<String>> { Ok(files.get(path).cloned()) };
        compute(&parse(patch).unwrap(), &read, quote)
    }

    fn updated(files: &[(&str, &str)], patch: &str) -> String {
        match run(files, patch, false).unwrap().pop() {
            Some(Change::Update { contents, .. }) => contents,
            other => panic!("expected an update, got {other:?}"),
        }
    }

    fn update_of(path: &str, body: &str) -> String {
        format!("*** Begin Patch\n*** Update File: {path}\n{body}\n*** End Patch")
    }

    #[test]
    fn each_seek_pass_finds_what_the_previous_missed() {
        let lines = ["a ", "  b", "\u{201C}c\u{201D}\u{00A0}", "d"];
        assert_eq!(seek(&lines, &["d"], 0, false), Some(3));
        assert_eq!(seek(&lines, &["a"], 0, false), Some(0));
        assert_eq!(seek(&lines, &["b"], 0, false), Some(1));
        assert_eq!(seek(&lines, &["\"c\""], 0, false), Some(2));
        assert_eq!(seek(&lines, &["e"], 0, false), None);
    }

    #[test]
    fn an_exact_match_later_wins_over_a_loose_match_earlier() {
        let lines = ["x ", "x"];
        assert_eq!(seek(&lines, &["x"], 0, false), Some(1));
    }

    #[test]
    fn seek_handles_empty_and_oversized_patterns() {
        let lines = ["a", "b"];
        assert_eq!(seek(&lines, &[], 1, false), Some(1));
        assert_eq!(seek(&lines, &[], 0, true), Some(2));
        assert_eq!(seek(&lines, &["a", "b", "c"], 0, false), None);
        assert_eq!(seek(&lines, &["a"], 5, false), None);
        assert_eq!(seek(&[], &["a"], 0, true), None);
    }

    #[test]
    fn end_of_file_binds_to_the_last_lines() {
        let source = "end\nmiddle\nend\n";
        let patch = update_of("a.txt", "@@\n-end\n+last\n*** End of File");
        assert_eq!(updated(&[("a.txt", source)], &patch), "end\nmiddle\nlast\n");
    }

    #[test]
    fn a_context_line_moves_past_an_earlier_identical_block() {
        let source = "fn one() {\n    x();\n}\nfn two() {\n    x();\n}\n";
        let patch = update_of("a.rs", "@@ fn two() {\n-    x();\n+    y();");
        assert_eq!(
            updated(&[("a.rs", source)], &patch),
            "fn one() {\n    x();\n}\nfn two() {\n    y();\n}\n"
        );
    }

    #[test]
    fn a_missing_context_line_is_named() {
        let error = run(
            &[("a.txt", "a\n")],
            &update_of("a.txt", "@@ zzz\n-a"),
            false,
        )
        .unwrap_err();
        assert_eq!(error.code(), ErrorCode::NotFound);
        assert_eq!(
            error.message(),
            "section 1, chunk 1: the line `zzz` was not found in `a.txt`"
        );
    }

    #[test]
    fn an_insertion_with_a_context_line_goes_after_it() {
        let patch = update_of("a.txt", "@@ one\n+inserted");
        assert_eq!(
            updated(&[("a.txt", "one\ntwo\n")], &patch),
            "one\ninserted\ntwo\n"
        );
    }

    #[test]
    fn an_insertion_without_a_context_line_goes_at_the_end() {
        let patch = update_of("a.txt", "@@\n+appended");
        assert_eq!(
            updated(&[("a.txt", "one\ntwo\n")], &patch),
            "one\ntwo\nappended\n"
        );
        assert_eq!(updated(&[("a.txt", "")], &patch), "appended\n");
    }

    #[test]
    fn a_trailing_empty_old_line_is_retried_without_it() {
        let patch = update_of("a.txt", "@@\n-two\n+2\n");
        assert_eq!(updated(&[("a.txt", "one\ntwo")], &patch), "one\n2");
        let patch = update_of("a.txt", " one\n-two\n-\n+2");
        assert_eq!(updated(&[("a.txt", "one\ntwo")], &patch), "one\n2");
    }

    #[test]
    fn a_crlf_file_keeps_crlf_on_context_and_new_lines() {
        let patch = update_of("a.txt", " one\n-two\n+2\n+3\n three");
        assert_eq!(
            updated(&[("a.txt", "one\r\ntwo\r\nthree\r\n")], &patch),
            "one\r\n2\r\n3\r\nthree\r\n"
        );
    }

    #[test]
    fn a_mixed_ending_file_keeps_each_untouched_ending() {
        let source = "a\r\nb\nc\r\nd\n";
        let patch = update_of("a.txt", "-c\n+C");
        assert_eq!(updated(&[("a.txt", source)], &patch), "a\r\nb\nC\r\nd\n");
        // New lines take the ending of the first line the chunk matched.
        let patch = update_of("a.txt", " b\n-c\n+C");
        assert_eq!(updated(&[("a.txt", source)], &patch), "a\r\nb\nC\nd\n");
    }

    #[test]
    fn a_file_without_a_final_newline_stays_without_one() {
        let patch = update_of("a.txt", " one\n-two\n+2");
        assert_eq!(updated(&[("a.txt", "one\ntwo")], &patch), "one\n2");
        let patch = update_of("a.txt", "@@\n+three");
        assert_eq!(updated(&[("a.txt", "one\ntwo")], &patch), "one\ntwo\nthree");
    }

    #[test]
    fn a_byte_order_mark_survives_a_change_to_the_first_line() {
        let patch = update_of("a.txt", "-one\n+1");
        assert_eq!(
            updated(&[("a.txt", "\u{FEFF}one\ntwo\n")], &patch),
            "\u{FEFF}1\ntwo\n"
        );
    }

    #[test]
    fn a_loose_match_keeps_the_files_context_bytes() {
        let patch = update_of("a.py", " def f():  \n-    return 1\n+    return 2");
        assert_eq!(
            updated(&[("a.py", "def f():\t\n    return 1\n")], &patch),
            "def f():\t\n    return 2\n"
        );
    }

    #[test]
    fn a_loose_match_writes_the_new_lines_as_the_file_is_spelled() {
        let source = "def f():\n\tif x:\n\t\ty = \"one\"\n";
        let patch = update_of(
            "a.py",
            "     if x:\n-        y = \u{201C}one\u{201D}\n+        y = \u{201C}two\u{201D}\n+        z()",
        );
        assert_eq!(
            updated(&[("a.py", source)], &patch),
            "def f():\n\tif x:\n\t\ty = \"two\"\n\t\tz()\n"
        );
        // Lines found as they stand bring theirs as they are.
        let patch = update_of("a.py", "-\tif x:\n+    if \u{201C}x\u{201D}:");
        assert_eq!(
            updated(&[("a.py", source)], &patch),
            "def f():\n    if \u{201C}x\u{201D}:\n\t\ty = \"one\"\n"
        );
    }

    #[test]
    fn two_sections_on_one_file_apply_in_order() {
        let patch = "*** Begin Patch\n*** Update File: a.txt\n-one\n+1\n*** Update File: a.txt\n-1\n+uno\n*** End Patch";
        let changes = run(&[("a.txt", "one\n")], patch, false).unwrap();
        assert_eq!(changes.len(), 2);
        assert!(matches!(&changes[1], Change::Update { contents, .. } if contents == "uno\n"));
    }

    #[test]
    fn a_move_with_changes_and_a_pure_rename() {
        let patch =
            "*** Begin Patch\n*** Update File: a.txt\n*** Move to: b.txt\n-one\n+1\n*** End Patch";
        assert_eq!(
            run(&[("a.txt", "one\ntwo\n")], patch, false).unwrap(),
            [Change::Update {
                path: "a.txt".into(),
                move_to: Some("b.txt".into()),
                contents: "1\ntwo\n".into(),
                added: 1,
                removed: 1,
            }]
        );
        let rename = "*** Begin Patch\n*** Update File: a.txt\n*** Move to: b.txt\n*** End Patch";
        assert_eq!(
            run(&[("a.txt", "one\n")], rename, false).unwrap(),
            [Change::Update {
                path: "a.txt".into(),
                move_to: Some("b.txt".into()),
                contents: "one\n".into(),
                added: 0,
                removed: 0,
            }]
        );
        let error = run(&[("a.txt", "one\n"), ("b.txt", "")], rename, false).unwrap_err();
        assert_eq!(error.code(), ErrorCode::AlreadyExists);
        assert_eq!(
            error.message(),
            "section 1: `b.txt` already exists, so `a.txt` cannot be moved there"
        );
    }

    #[test]
    fn a_delete_and_an_update_after_it() {
        let patch = "*** Begin Patch\n*** Delete File: a.txt\n*** End Patch";
        assert_eq!(
            run(&[("a.txt", "x\n")], patch, false).unwrap(),
            [Change::Delete {
                path: "a.txt".into()
            }]
        );
        let twice =
            "*** Begin Patch\n*** Delete File: a.txt\n*** Update File: a.txt\n-x\n*** End Patch";
        assert_eq!(
            run(&[("a.txt", "x\n")], twice, false)
                .unwrap_err()
                .message(),
            "section 2: `a.txt` does not exist; use '*** Add File' to create it"
        );
    }

    #[test]
    fn an_add_over_an_existing_file_is_refused() {
        let patch = "*** Begin Patch\n*** Add File: a.txt\n+new\n*** End Patch";
        let error = run(&[("a.txt", "old\n")], patch, false).unwrap_err();
        assert_eq!(error.code(), ErrorCode::AlreadyExists);
        assert_eq!(
            error.message(),
            "section 1: `a.txt` already exists; use '*** Update File'"
        );
    }

    #[test]
    fn an_update_of_a_missing_file_is_refused() {
        let error = run(&[], &update_of("a.txt", "-x"), false).unwrap_err();
        assert_eq!(error.code(), ErrorCode::NotFound);
        assert_eq!(
            error.message(),
            "section 1: `a.txt` does not exist; use '*** Add File' to create it"
        );
    }

    #[test]
    fn a_failing_second_section_returns_only_the_error() {
        let patch = "*** Begin Patch\n*** Add File: new.txt\n+n\n*** Update File: a.txt\n-missing\n+x\n*** End Patch";
        let error = run(&[("a.txt", "one\n")], patch, false).unwrap_err();
        assert_eq!(
            error.message(),
            "section 2, chunk 1: the expected lines were not found in `a.txt`"
        );
        assert_eq!(
            error.hint(),
            Some("read the file again; nothing was written")
        );
    }

    #[test]
    fn a_missed_chunk_quotes_the_closest_lines_when_allowed() {
        let source = "fn main() {\n    let x = compute(1);\n    print(x);\n}\n";
        let patch = update_of(
            "a.rs",
            "-    let x = compute(2);\n-    print(x);\n+    done();",
        );
        let error = run(&[("a.rs", source)], &patch, true).unwrap_err();
        assert!(
            error.message().starts_with(
                "section 1, chunk 1: the expected lines were not found in `a.rs`. The closest text is lines 2-3:\n"
            ),
            "{}",
            error.message()
        );
        assert!(error.message().contains("compute(1)"));
        assert_eq!(
            error.hint(),
            Some("copy those lines exactly into the patch; nothing was written")
        );
        let quiet = run(&[("a.rs", source)], &patch, false).unwrap_err();
        assert!(!quiet.message().contains("compute(1)"));
    }

    #[test]
    fn counts_follow_the_tagged_lines() {
        let patch = update_of("a.txt", " a\n-b\n-c\n+B");
        let changes = run(&[("a.txt", "a\nb\nc\n")], &patch, false).unwrap();
        assert!(matches!(
            &changes[0],
            Change::Update {
                added: 1,
                removed: 2,
                ..
            }
        ));
    }

    fn workspace() -> (tempfile::TempDir, ExecutionContext) {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let path = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8 path");
        (dir, ExecutionContext::new(path))
    }

    fn seed(dir: &tempfile::TempDir, name: &str, body: &str) {
        let path = dir.path().join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("parent");
        }
        std::fs::write(path, body).expect("seed");
    }

    fn contents(dir: &tempfile::TempDir, name: &str) -> Option<String> {
        std::fs::read_to_string(dir.path().join(name)).ok()
    }

    fn call(context: &ExecutionContext, patch: &str) -> Result<ToolOutput> {
        ApplyPatch::new(false).call(&json!({ "input": patch }), context)
    }

    #[test]
    fn two_spellings_of_one_file_keep_both_changes() {
        let (dir, context) = workspace();
        let whole = context.workspace().join("src/a.rs").to_string();
        let mut others = vec!["./src/a.rs", "src/../src/a.rs", whole.as_str()];
        if cfg!(windows) {
            others.push(r"src\a.rs");
        }
        for other in others {
            seed(&dir, "src/a.rs", "one\ntwo\nthree\n");
            let patch = format!(
                "*** Begin Patch\n*** Update File: src/a.rs\n-one\n+1\n*** Update File: {other}\n-three\n+3\n*** End Patch"
            );
            call(&context, &patch).expect("applied");
            assert_eq!(
                contents(&dir, "src/a.rs").as_deref(),
                Some("1\ntwo\n3\n"),
                "{other}"
            );
        }
    }

    /// Two names of one file where case is ignored. Saying it was renamed would
    /// be wrong, since a write keeps the name the folder has.
    #[cfg(windows)]
    #[test]
    fn a_move_in_case_alone_is_refused_and_changes_nothing() {
        let (dir, context) = workspace();
        seed(&dir, "a.rs", "one\n");
        let patch =
            "*** Begin Patch\n*** Update File: a.rs\n*** Move to: A.rs\n-one\n+1\n*** End Patch";
        let error = call(&context, patch).expect_err("refused");
        assert_eq!(error.code(), ErrorCode::AlreadyExists, "{error}");
        assert_eq!(contents(&dir, "a.rs").as_deref(), Some("one\n"));
    }

    #[test]
    fn a_moved_file_keeps_its_encoding() {
        let (dir, context) = workspace();
        let utf16 =
            |text: &str| -> Vec<u8> { text.encode_utf16().flat_map(u16::to_le_bytes).collect() };
        std::fs::write(dir.path().join("a.txt"), utf16("\u{feff}one\r\ntwo\r\n")).expect("seed");
        std::fs::write(dir.path().join("b.txt"), b"caf\xe9\nend\n").expect("seed");
        call(
            &context,
            "*** Begin Patch\n*** Update File: a.txt\n*** Move to: c.txt\n-two\n+2\n\
             *** Update File: b.txt\n*** Move to: d.txt\n*** End Patch",
        )
        .expect("applied");
        assert_eq!(
            std::fs::read(dir.path().join("c.txt")).expect("moved"),
            utf16("\u{feff}one\r\n2\r\n")
        );
        assert_eq!(
            std::fs::read(dir.path().join("d.txt")).expect("moved"),
            b"caf\xe9\nend\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_moved_script_can_still_be_run() {
        use std::os::unix::fs::PermissionsExt as _;
        let (dir, context) = workspace();
        seed(&dir, "deploy.sh", "#!/bin/sh\necho one\n");
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(dir.path().join("deploy.sh"), mode).expect("mode");
        call(
            &context,
            "*** Begin Patch\n*** Update File: deploy.sh\n*** Move to: bin/deploy.sh\n-echo one\n+echo two\n*** End Patch",
        )
        .expect("applied");
        let moved = std::fs::metadata(dir.path().join("bin/deploy.sh")).expect("moved");
        assert_eq!(moved.permissions().mode() & 0o777, 0o755);
    }

    #[test]
    fn a_patch_changes_three_files_and_reports_each() {
        let (dir, context) = workspace();
        seed(&dir, "src/app.py", "def greet():\n    print(\"Hi\")\n");
        seed(&dir, "old.txt", "gone\n");
        let patch = "*** Begin Patch
*** Update File: src/app.py
@@ def greet():
-    print(\"Hi\")
+    print(\"Hello\")
*** Add File: notes.txt
+first line
*** Delete File: old.txt
*** End Patch";
        let output = call(&context, patch).unwrap();
        assert!(!output.is_error);
        assert_eq!(
            output.text,
            "Updated 3 files:\nM src/app.py (+1 -1)\nA notes.txt (+1)\nD old.txt"
        );
        assert_eq!(
            contents(&dir, "src/app.py").as_deref(),
            Some("def greet():\n    print(\"Hello\")\n")
        );
        assert_eq!(contents(&dir, "notes.txt").as_deref(), Some("first line\n"));
        assert_eq!(contents(&dir, "old.txt"), None);
        let diff = output.diff.expect("diff");
        assert!(diff.contains("ello"), "{diff}");
        assert!(diff.contains("+ first line"), "{diff}");
        assert!(diff.contains("- gone"), "{diff}");
    }

    #[test]
    fn a_move_is_reported_with_both_paths() {
        let (dir, context) = workspace();
        seed(&dir, "src/a.py", "one\ntwo\n");
        let patch = "*** Begin Patch\n*** Update File: src/a.py\n*** Move to: src/b.py\n-one\n+1\n+uno\n*** End Patch";
        let output = call(&context, patch).unwrap();
        assert_eq!(
            output.text,
            "Updated 1 file:\nR src/a.py -> src/b.py (+2 -1)"
        );
        assert_eq!(contents(&dir, "src/a.py"), None);
        assert_eq!(contents(&dir, "src/b.py").as_deref(), Some("1\nuno\ntwo\n"));
    }

    #[test]
    fn a_failing_section_writes_nothing() {
        let (dir, context) = workspace();
        seed(&dir, "a.txt", "alpha\n");
        seed(&dir, "b.txt", "beta\n");
        let patch = "*** Begin Patch
*** Update File: a.txt
-alpha
+ALPHA
*** Add File: c.txt
+new
*** Update File: b.txt
-missing
+x
*** End Patch";
        let error = call(&context, patch).unwrap_err();
        assert!(
            error.message().starts_with("section 3, chunk 1:"),
            "{}",
            error.message()
        );
        assert_eq!(contents(&dir, "a.txt").as_deref(), Some("alpha\n"));
        assert_eq!(contents(&dir, "b.txt").as_deref(), Some("beta\n"));
        assert_eq!(contents(&dir, "c.txt"), None);
    }

    #[test]
    fn an_empty_add_creates_an_empty_file() {
        let (dir, context) = workspace();
        let patch = "*** Begin Patch\n*** Add File: pkg/__init__.py\n*** End Patch";
        let output = call(&context, patch).unwrap();
        assert_eq!(output.text, "Updated 1 file:\nA pkg/__init__.py (+0)");
        assert_eq!(contents(&dir, "pkg/__init__.py").as_deref(), Some(""));
    }

    #[test]
    fn a_file_changed_after_compute_is_not_overwritten() {
        let (dir, context) = workspace();
        seed(&dir, "a.txt", "alpha\n");
        seed(&dir, "b.txt", "beta\n");
        let patch = "*** Begin Patch
*** Update File: a.txt
-alpha
+ALPHA
*** Update File: b.txt
-beta
+BETA
*** End Patch";
        let staged = stage(patch, &context).unwrap();
        seed(&dir, "b.txt", "changed elsewhere\n");
        let error = commit(staged, &context).unwrap_err();
        assert_eq!(error.code(), ErrorCode::StalePreimage);
        assert!(
            error.message().ends_with("; already changed: a.txt"),
            "{}",
            error.message()
        );
        assert_eq!(
            contents(&dir, "b.txt").as_deref(),
            Some("changed elsewhere\n")
        );
    }

    #[test]
    fn a_file_deleted_after_compute_is_not_recreated_or_removed_twice() {
        let (dir, context) = workspace();
        seed(&dir, "a.txt", "alpha\n");
        let patch = "*** Begin Patch\n*** Delete File: a.txt\n*** End Patch";
        let staged = stage(patch, &context).unwrap();
        seed(&dir, "a.txt", "rewritten\n");
        let error = commit(staged, &context).unwrap_err();
        assert_eq!(error.code(), ErrorCode::StalePreimage);
        assert_eq!(contents(&dir, "a.txt").as_deref(), Some("rewritten\n"));
    }

    #[test]
    fn a_path_outside_the_workspace_is_refused() {
        let (_dir, context) = workspace();
        let patch = "*** Begin Patch\n*** Add File: ../outside.txt\n+x\n*** End Patch";
        let error = call(&context, patch).unwrap_err();
        assert_eq!(error.code(), ErrorCode::PathOutsideWorkspace);
    }

    #[test]
    fn apply_patch_refuses_paths_outside_the_workspace() {
        let (dir, context) = workspace();
        let outside = tempfile::TempDir::new().expect("temp dir");
        let absolute = outside.path().join("absolute.txt");
        std::fs::write(&absolute, "keep\n").expect("seed");
        let absolute = absolute.to_str().expect("utf8").to_owned();
        let escape = format!("rune-patch-escape-{}", std::process::id());
        for patch in [
            format!("*** Begin Patch\n*** Add File: ../../{escape}\n+x\n*** End Patch"),
            format!("*** Begin Patch\n*** Add File: {absolute}.new\n+x\n*** End Patch"),
            format!("*** Begin Patch\n*** Update File: {absolute}\n-keep\n+changed\n*** End Patch"),
            format!("*** Begin Patch\n*** Delete File: {absolute}\n*** End Patch"),
        ] {
            let error = call(&context, &patch).unwrap_err();
            assert_eq!(error.code(), ErrorCode::PathOutsideWorkspace, "{patch}");
        }
        assert_eq!(std::fs::read_to_string(&absolute).expect("read"), "keep\n");
        assert!(!std::path::Path::new(&format!("{absolute}.new")).exists());
        let grandparent = dir
            .path()
            .parent()
            .and_then(std::path::Path::parent)
            .expect("up");
        assert!(!grandparent.join(&escape).exists());
    }

    #[test]
    fn quoting_follows_the_context() {
        let (dir, context) = workspace();
        seed(
            &dir,
            "a.rs",
            "fn main() {\n    let x = compute(1);\n    print(x);\n}\n",
        );
        let patch = "*** Begin Patch\n*** Update File: a.rs\n-    let x = compute(2);\n-    print(x);\n+    y();\n*** End Patch";
        let quoted = call(&context, patch).unwrap_err();
        assert!(
            quoted.message().contains("compute(1)"),
            "{}",
            quoted.message()
        );
        let quiet = call(&context.clone().with_quote_files(false), patch).unwrap_err();
        assert!(
            !quiet.message().contains("compute(1)"),
            "{}",
            quiet.message()
        );
    }

    #[test]
    fn the_description_is_under_700_bytes() {
        let tool = ApplyPatch::new(false);
        assert_eq!(tool.description().len(), 527);
        let encoded = serde_json::to_string(tool.description()).unwrap();
        assert!(encoded.len() < 700, "{}", encoded.len());
        assert!(!tool.is_advertised());
        assert!(ApplyPatch::new(true).is_advertised());
    }

    #[test]
    fn the_permission_target_is_the_first_path() {
        let tool = ApplyPatch::new(false);
        assert_eq!(
            tool.permission_target(&json!({ "input": EXAMPLE }))
                .as_deref(),
            Some("hello.txt")
        );
        assert_eq!(tool.permission_target(&json!({ "input": "nope" })), None);
    }

    const HEREDOC_PATCH: &str =
        "*** Begin Patch\n*** Update File: a.txt\n-old\n+new\n*** End Patch";

    #[test]
    fn each_heredoc_form_is_intercepted() {
        for opener in [
            "apply_patch <<EOF",
            "apply_patch <<'EOF'",
            "apply_patch <<\"EOF\"",
            "applypatch <<'EOF'",
        ] {
            let command = format!("  {opener}\n{HEREDOC_PATCH}\nEOF\n");
            assert_eq!(
                intercept(&command),
                Some((None, HEREDOC_PATCH.to_owned())),
                "{opener}"
            );
        }
    }

    #[test]
    fn a_directory_prefix_moves_the_paths_under_it() {
        let patch = "*** Begin Patch\n*** Add File: new.txt\n+x\n*** Update File: /abs/a.txt\n*** Move to: b.txt\n-a\n+b\n context *** Add File: kept\n*** End Patch";
        let command = format!("cd sub && applypatch <<EOF\n{patch}\nEOF");
        let (dir, rewritten) = intercept(&command).unwrap();
        assert_eq!(dir.as_deref(), Some("sub"));
        assert_eq!(
            rewritten,
            "*** Begin Patch\n*** Add File: sub/new.txt\n+x\n*** Update File: /abs/a.txt\n*** Move to: sub/b.txt\n-a\n+b\n context *** Add File: kept\n*** End Patch"
        );
        let quoted = format!("cd 'my dir' && apply_patch <<'EOF'\n{HEREDOC_PATCH}\nEOF");
        let (dir, rewritten) = intercept(&quoted).unwrap();
        assert_eq!(dir.as_deref(), Some("my dir"));
        assert!(rewritten.contains("*** Update File: my dir/a.txt"));
    }

    #[test]
    fn a_trailing_command_is_not_intercepted() {
        let command = format!("apply_patch <<'EOF'\n{HEREDOC_PATCH}\nEOF && cargo test");
        assert_eq!(intercept(&command), None);
        let command = format!("apply_patch <<'EOF'\n{HEREDOC_PATCH}\nEOF\ncargo test");
        assert_eq!(intercept(&command), None);
    }

    #[test]
    fn mismatched_quotes_are_not_intercepted() {
        let command = format!("apply_patch <<\"EOF'\n{HEREDOC_PATCH}\nEOF");
        assert_eq!(intercept(&command), None);
    }

    #[test]
    fn a_pipe_or_redirect_is_not_intercepted() {
        for opener in [
            "apply_patch <<'EOF' | cat",
            "apply_patch <<'EOF' > out.txt",
            "cat file | apply_patch <<'EOF'",
        ] {
            let command = format!("{opener}\n{HEREDOC_PATCH}\nEOF");
            assert_eq!(intercept(&command), None, "{opener}");
        }
        assert_eq!(intercept("apply_patch_tool <<'EOF'\nx\nEOF"), None);
        assert_eq!(intercept("cd a; apply_patch <<'EOF'\nx\nEOF"), None);
    }

    #[test]
    fn apply_patch_parse_never_panics() {
        let seeds = [
            "*** Begin Patch\n*** Add File: notes/a.txt\n+first\n+second\n*** End Patch\n",
            "*** Begin Patch\n*** Update File: src/lib.rs\n@@ fn main\n-old line\n+new line\n context\n*** End Patch\n",
            "*** Begin Patch\n*** Delete File: old.txt\n*** Update File: a.rs\n*** Move to: b.rs\n@@\n-x\n+y\n*** End of File\n*** End Patch\n",
        ];
        let mut garble = rune_testkit::garble::Garble::new("apply_patch_parse_never_panics");
        for seed in seeds {
            for variant in garble.variants(seed, 5_000) {
                let _ = parse(&variant);
            }
        }
    }
}

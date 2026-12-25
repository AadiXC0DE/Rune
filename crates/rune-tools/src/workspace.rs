//! Path resolution and the one ignore policy every file tool walks with.
//!
//! A tool never decides where it may operate. The caller resolves policy and
//! hands the tool a context carrying the roots and whether external access was
//! granted. This module turns a raw argument into the absolute path to use, and
//! reports the single case a tool can detect for itself: a path that lands
//! outside every permitted root.

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::io::BufRead;

use camino::{Utf8Component, Utf8Path, Utf8PathBuf};
use globset::{Glob, GlobBuilder, GlobSet, GlobSetBuilder};
use ignore::{Walk, WalkBuilder};
use rune_core::LimitName;
use rune_core::budget::BudgetSet;
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::private_files::{self, Below, Denied, PrivateFiles};

use crate::contract::ExecutionContext;

/// A path resolved against the permitted roots.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ResolvedPath {
    /// Absolute path with `.` and `..` removed lexically.
    pub path: Utf8PathBuf,
    /// True when the path lies outside every permitted root.
    pub external: bool,
}

/// Files one walk visits for each entry the caller may list.
///
/// A traversal cap has to be larger than a listing cap: an exact count must see
/// every file even when the listing it produces is truncated.
pub const WALK_ENTRY_FACTOR: usize = 64;

/// Largest number of files one walk visits, whatever the listing cap.
pub const MAX_WALK_FILES: usize = 1_000_000;

/// Line length the search tools display before truncating.
pub const MAX_MATCH_LINE_BYTES: usize = 1024 * 1024;

/// Bytes held back inside a byte cap so a summary line always fits.
pub const SUMMARY_RESERVE_BYTES: usize = 512;

/// The caps a file tool applies, resolved once from the limit set.
///
/// Configurable bounds come from here, so `rune limits` reports their values.
/// Tools may also enforce fixed safety ceilings, such as grep's context window.
#[derive(Clone, Copy, Debug)]
pub struct FileLimits {
    /// Lines returned by one read.
    pub read_lines: usize,
    /// Bytes kept from one line.
    pub line_bytes: usize,
    /// Entries returned by one listing.
    pub list_entries: usize,
    /// Files one walk visits.
    pub walk_files: usize,
    /// Bytes one result may occupy.
    pub output_bytes: usize,
}

impl FileLimits {
    /// Resolves every cap from a limit set.
    #[must_use]
    pub fn from_budget(budget: &BudgetSet) -> Self {
        let list_entries = budget.get_usize(LimitName::ListEntries);
        Self {
            read_lines: budget.get_usize(LimitName::ReadFileLines),
            line_bytes: budget.get_usize(LimitName::ReadFileLineBytes),
            list_entries,
            walk_files: list_entries
                .saturating_mul(WALK_ENTRY_FACTOR)
                .min(MAX_WALK_FILES),
            output_bytes: budget.get_usize(LimitName::CommandOutputBytes),
        }
    }

    /// Returns the byte budget for one call.
    ///
    /// The context carries the cap resolved for this call; the limit set holds
    /// the configured cap. The smaller of the two wins, so neither widens the
    /// other.
    #[must_use]
    pub const fn output_cap(&self, context: &ExecutionContext) -> usize {
        if context.max_output_bytes < self.output_bytes {
            context.max_output_bytes
        } else {
            self.output_bytes
        }
    }
}

impl Default for FileLimits {
    fn default() -> Self {
        Self::from_budget(&BudgetSet::new())
    }
}

/// Resolves an argument into the absolute path a tool should use.
///
/// Accepts a workspace-relative path, an absolute path, `~` for the home
/// directory, and a relative escape such as `../sibling`. A relative path is
/// resolved against the primary workspace root, never against the process
/// working directory, so a call means the same thing in every process.
///
/// Containment is decided on where the path leads rather than on how it is
/// spelled. A tool opens the path and the file system follows every link in
/// it, so `link/secret` is outside the workspace when `link` points outside,
/// however the name reads. The path returned is still the spelled one, which
/// is what a result shows the model.
pub fn resolve(context: &ExecutionContext, raw: &str) -> Result<ResolvedPath> {
    if raw.is_empty() {
        return Err(RuneError::invalid_field("path", "path is empty"));
    }
    if raw.contains('\0') {
        return Err(RuneError::invalid_field("path", "path contains a NUL byte")
            .with_observed(raw.escape_debug().to_string()));
    }
    if cfg!(windows)
        && let Some(problem) = rune_core::paths::windows_name_problem(raw)
    {
        return Err(RuneError::invalid_field("path", problem)
            .with_observed(raw)
            .with_hint("choose another name"));
    }
    let candidate = if let Some(rest) = raw.strip_prefix("~/") {
        home()?.join(rest)
    } else if raw == "~" {
        home()?
    } else if raw.starts_with('~') {
        return Err(RuneError::invalid_field(
            "path",
            "only `~` and `~/` expand to the home directory",
        ));
    } else {
        Utf8PathBuf::from(raw)
    };

    let path = if candidate.is_absolute() {
        normalize(&candidate)
    } else {
        normalize(&absolute(context.workspace()).join(candidate))
    };
    let permitted = roots(context);
    let real = match real_path(&path) {
        Ok(real) => real,
        Err(_) if context.external_access => {
            return Ok(ResolvedPath {
                path,
                external: true,
            });
        }
        Err(err) => return Err(err.with_observed(raw)),
    };
    // What is written in the place of a file has the name it was written under. Under a
    // short name of Windows, `ALPHAF~1.TXT`, the file would lose its own.
    let path = match (path.file_name(), real.file_name()) {
        (Some(named), Some(called))
            if cfg!(windows)
                && named.contains('~')
                && std::fs::symlink_metadata(&path).is_ok_and(|meta| !meta.is_symlink()) =>
        {
            path.with_file_name(called)
        }
        _ => path,
    };
    let inside = permitted.iter().any(|root| {
        // A root that cannot be resolved is compared as spelled, which can
        // only narrow what it admits.
        let root = real_path(root).unwrap_or_else(|_| root.clone());
        contains(&root, &real)
    });
    if inside {
        return Ok(ResolvedPath {
            path,
            external: false,
        });
    }
    if context.external_access {
        return Ok(ResolvedPath {
            path,
            external: true,
        });
    }

    let names = permitted
        .iter()
        .map(|root| display_separators(root.as_str()))
        .collect::<Vec<_>>()
        .join(", ");
    let message = if permitted.iter().any(|root| contains(root, &path)) {
        let real = display_separators(&rune_core::paths::display_path(real.as_str()));
        format!("`{raw}` leads through a link to `{real}`, outside every permitted root")
    } else {
        format!("`{raw}` resolves to `{path}`, outside every permitted root")
    };
    Err(RuneError::new(ErrorCode::PathOutsideWorkspace, message)
        .with_observed(raw)
        .with_invariant("path_inside_roots")
        .with_hint(format!("permitted roots are {names}")))
}

/// Returns where a normalised path leads once every link in it is followed.
///
/// The nearest ancestor that exists is resolved by the file system and the
/// rest is appended as written. The rest holds no `..`, because the path was
/// normalised first, and a name that does not exist cannot be a link, so the
/// result is where a file created at the path would land.
///
/// A platform that cannot resolve links has none to follow, so the path is
/// already where it leads. That is the case on WASI, whose file system reports
/// resolution as unsupported rather than answering it.
pub(crate) fn real_path(path: &Utf8Path) -> Result<Utf8PathBuf> {
    if cfg!(target_os = "wasi") {
        return Ok(path.to_owned());
    }
    for ancestor in path.ancestors() {
        match ancestor.canonicalize_utf8() {
            Ok(real) => {
                let rest = path.strip_prefix(ancestor).unwrap_or(Utf8Path::new(""));
                return Ok(if rest.as_str().is_empty() {
                    real
                } else {
                    real.join(rest)
                });
            }
            Err(err) if err.kind() == std::io::ErrorKind::Unsupported => {
                return Ok(path.to_owned());
            }
            // A link whose target is missing still decides where a file
            // created through it lands, and that place cannot be checked.
            Err(_)
                if std::fs::symlink_metadata(ancestor)
                    .is_ok_and(|metadata| metadata.file_type().is_symlink()) =>
            {
                return Err(RuneError::new(
                    ErrorCode::UnsafePath,
                    format!("`{ancestor}` is a link whose target cannot be resolved"),
                )
                .with_invariant("path_inside_roots"));
            }
            Err(_) => {}
        }
    }
    Ok(path.to_owned())
}

/// Returns the primary workspace root as a resolved path.
pub fn default_root(context: &ExecutionContext) -> Result<ResolvedPath> {
    Ok(ResolvedPath {
        path: absolute(context.workspace()),
        external: false,
    })
}

/// Returns the permitted roots in absolute, normalised form, primary first.
#[must_use]
pub fn roots(context: &ExecutionContext) -> Vec<Utf8PathBuf> {
    context.roots().into_iter().map(absolute).collect()
}

/// Returns a path as the model should see it, given the normalised roots.
///
/// A path inside a root is shown relative to it, which keeps the output of a
/// tool independent of where the workspace happens to live. Separators are
/// forward slashes on every platform: the model reads these paths and repeats
/// them as arguments, so one spelling on every platform is what makes a result
/// portable rather than a transcript that has to be translated.
#[must_use]
pub fn display_in(roots: &[Utf8PathBuf], path: &Utf8Path) -> String {
    for root in roots {
        if let Ok(relative) = path.strip_prefix(root) {
            return if relative.as_str().is_empty() {
                String::from(".")
            } else {
                display_separators(relative.as_str())
            };
        }
    }
    display_separators(path.as_str())
}

/// Rewrites a path's separators to the spelling the model is given.
fn display_separators(path: &str) -> String {
    if std::path::MAIN_SEPARATOR == '/' {
        return path.to_owned();
    }
    path.replace(std::path::MAIN_SEPARATOR, "/")
}

/// Returns a path as the model should see it.
#[must_use]
pub fn display_path(context: &ExecutionContext, path: &Utf8Path) -> String {
    display_in(&roots(context), path)
}

/// Returns the shortest spelling of a path that still names this file when the
/// model gives it back: relative inside the workspace, absolute elsewhere, an
/// added directory included.
#[must_use]
pub fn shown_path(context: &ExecutionContext, path: &Utf8Path) -> String {
    display_in(&[absolute(context.workspace())], path)
}

/// Returns an optional string argument.
pub fn string_arg<'a>(arguments: &'a serde_json::Value, name: &str) -> Result<Option<&'a str>> {
    match arguments.get(name) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(value) => value
            .as_str()
            .map(Some)
            .ok_or_else(|| RuneError::invalid_field(name, format!("`{name}` must be a string"))),
    }
}

/// Returns an optional non-negative integer argument.
pub fn usize_arg(arguments: &serde_json::Value, name: &str) -> Result<Option<usize>> {
    match arguments.get(name) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .and_then(|raw| usize::try_from(raw).ok())
            .map(Some)
            .ok_or_else(|| {
                RuneError::invalid_field(name, format!("`{name}` must be a non-negative integer"))
            }),
    }
}

/// Returns an optional boolean argument.
pub fn bool_arg(arguments: &serde_json::Value, name: &str) -> Result<Option<bool>> {
    match arguments.get(name) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(value) => value
            .as_bool()
            .map(Some)
            .ok_or_else(|| RuneError::invalid_field(name, format!("`{name}` must be a boolean"))),
    }
}

/// Returns the longest prefix of `text` that fits in `limit` bytes.
#[must_use]
pub fn truncate_to_bytes(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    &text[..end]
}

/// Splits at most `budget` bytes of `text` into a start and an end.
///
/// A third goes to the start and the rest to the end.
pub(crate) fn head_and_tail(text: &str, budget: usize) -> (&str, &str) {
    head_and_tail_split(text, budget, 3)
}

/// Furthest a cut moves to reach a line break, in bytes.
const LINE_SNAP_BYTES: usize = 256;

/// Splits at most `budget` bytes of `text` into a start and an end, giving the
/// start `budget / head_share` and the end the rest.
///
/// Each cut falls on a character boundary and moves to a line break only when
/// one is within [`LINE_SNAP_BYTES`], so neither side shows a broken line
/// without giving up much of its room to avoid one.
pub(crate) fn head_and_tail_split(text: &str, budget: usize, head_share: usize) -> (&str, &str) {
    if text.len() <= budget {
        return (text, "");
    }
    let head_budget = budget.checked_div(head_share).unwrap_or(0);
    let mut start = truncate_to_bytes(text, head_budget);
    let window = start.len().saturating_sub(LINE_SNAP_BYTES);
    if let Some(line) = start.as_bytes()[window..]
        .iter()
        .rposition(|byte| *byte == b'\n')
    {
        start = &text[..=window.saturating_add(line)];
    }
    let tail_budget = budget.saturating_sub(start.len());
    let mut from = text.len().saturating_sub(tail_budget);
    while from < text.len() && !text.is_char_boundary(from) {
        from = from.saturating_add(1);
    }
    let reach = from.saturating_add(LINE_SNAP_BYTES).min(text.len());
    if let Some(offset) = text.as_bytes()[from..reach]
        .iter()
        .position(|byte| *byte == b'\n')
    {
        from = from.saturating_add(offset).saturating_add(1);
    }
    (start, &text[from.max(start.len())..])
}

/// Returns one line of file content, cut to `limit` bytes with a marker.
///
/// `length` is the line's true length, which is more than `line` holds when
/// the read kept only the head of it.
#[must_use]
pub fn truncate_line(line: &str, length: usize, limit: usize) -> String {
    if line.len() <= limit && length <= limit {
        return line.to_owned();
    }
    let head = truncate_to_bytes(line, limit);
    format!("{head}{LINE_CUT}{length} bytes]")
}

/// What follows the part of a line that [`truncate_line`] keeps, before its length.
pub const LINE_CUT: &str = "... [line truncated, the line is ";

/// What one bounded line read found.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct LineRead {
    /// Bytes the line occupied, terminator included. Zero at the end of input.
    pub consumed: usize,
    /// Length of the line without its terminator, whatever part was kept.
    pub length: usize,
    /// True when a NUL byte appeared anywhere in the line.
    pub has_nul: bool,
}

/// Reads one line into `buffer`, keeping at most `keep` bytes of it.
///
/// The rest of a longer line is read and discarded rather than collected, so a
/// single line of any size costs `keep` bytes of memory. The true length and
/// whether the line held a NUL byte are still reported, because both describe
/// the whole line rather than the part that was kept.
pub fn read_line_bounded<R: BufRead>(
    reader: &mut R,
    buffer: &mut Vec<u8>,
    keep: usize,
) -> std::io::Result<LineRead> {
    read_line_bounded_checked(reader, buffer, keep, || Ok(()))
}

/// Reads a bounded line, checking for cancellation before each buffered chunk
/// and before returning. Work between checks is bounded by the reader's buffer
/// capacity, including when discarding the rest of an oversized line.
pub fn read_line_bounded_checked<R: BufRead, E: From<std::io::Error>>(
    reader: &mut R,
    buffer: &mut Vec<u8>,
    keep: usize,
    check: impl FnMut() -> std::result::Result<(), E>,
) -> std::result::Result<LineRead, E> {
    read_line_bounded_observed(reader, buffer, keep, check, |_| {})
}

/// Reads a bounded line with cancellation checks, passing every source chunk
/// to `observe`, including bytes beyond the retained head and the terminator.
pub fn read_line_bounded_observed<R: BufRead, E: From<std::io::Error>>(
    reader: &mut R,
    buffer: &mut Vec<u8>,
    keep: usize,
    mut check: impl FnMut() -> std::result::Result<(), E>,
    mut observe: impl FnMut(&[u8]),
) -> std::result::Result<LineRead, E> {
    buffer.clear();
    let mut read = LineRead::default();
    // Line terminators at the end of what has been seen so far, which are not
    // part of the line's length.
    let mut terminators = 0_usize;
    loop {
        check()?;
        let available = match reader.fill_buf() {
            Ok(available) => available,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err.into()),
        };
        if available.is_empty() {
            break;
        }
        let (chunk, ends) = match available.iter().position(|byte| *byte == b'\n') {
            Some(index) => (&available[..=index], true),
            None => (available, false),
        };
        let room = keep.saturating_sub(buffer.len()).min(chunk.len());
        buffer.extend_from_slice(&chunk[..room]);
        observe(chunk);
        read.has_nul |= chunk.contains(&0);
        let tail = chunk
            .iter()
            .rev()
            .take_while(|byte| matches!(byte, b'\n' | b'\r'))
            .count();
        terminators = if tail == chunk.len() {
            terminators.saturating_add(tail)
        } else {
            tail
        };
        let used = chunk.len();
        read.consumed = read.consumed.saturating_add(used);
        reader.consume(used);
        if ends {
            break;
        }
    }
    check()?;
    read.length = read.consumed.saturating_sub(terminators);
    Ok(read)
}

/// Appends a footer to a body, cutting the body when the pair exceeds `cap`.
///
/// The footer carries the true counts, so it survives the cut even when the
/// body does not.
#[must_use]
pub fn join_capped(body: String, footer: &str, cap: usize) -> String {
    if cap == 0 {
        return String::new();
    }
    // The footer carries the true counts, so it is kept whole in preference to
    // the body. A cap smaller than the footer itself cuts the counts, which is
    // the last resort rather than dropping them.
    let marker = "\n[output truncated at the byte cap]";
    let mut footer = footer.to_owned();
    if footer.len() > cap {
        let end = truncate_to_bytes(&footer, cap).len();
        footer.truncate(end);
        return footer;
    }

    let mut out = body;
    if out.len().saturating_add(footer.len()) > cap {
        let room = cap.saturating_sub(footer.len());
        if room > marker.len() {
            let end = truncate_to_bytes(&out, room.saturating_sub(marker.len())).len();
            out.truncate(end);
            out.push_str(marker);
        } else {
            let end = truncate_to_bytes(&out, room).len();
            out.truncate(end);
        }
    }
    out.push_str(&footer);
    out
}

/// Returns at most `max` names, with a count of the rest.
#[must_use]
pub fn summarize(names: &[String], max: usize) -> String {
    if names.len() <= max {
        return names.join(", ");
    }
    let shown = names
        .iter()
        .take(max)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    format!("{shown} and {} more", names.len().saturating_sub(max))
}

/// Compiles a file name filter for a walk that starts at `root`.
///
/// `*` and `?` never cross a path separator, and a pattern that names no
/// separator also matches at any depth, which is what `*.rs` is read to mean.
/// Several patterns can be given with commas between them. A leading `./` says
/// nothing, a full path below `root` counts from `root`, and a pattern that ends
/// in a folder means every file below it.
///
/// A failure names `field`, the argument the pattern came from.
pub fn compile_glob(field: &str, pattern: &str, root: &Utf8Path) -> Result<GlobSet> {
    if pattern.trim().is_empty() {
        return Err(RuneError::invalid_field(field, "the glob is empty"));
    }
    let root = display_separators(root.as_str());
    let whole = display_separators(pattern);
    // The folder's own name may hold a comma, so it goes before the split.
    let whole = below(&root, &whole);
    let parts = split_list(whole);
    let mut builder = GlobSetBuilder::new();
    if parts.len() > 1 {
        // A file name may hold a comma as well.
        let _ = builder.add(build_glob(field, whole)?);
    }
    for part in parts {
        let part = below(&root, part.trim());
        if part.is_empty() {
            let _ = builder.add(build_glob(field, "**")?);
            continue;
        }
        let anywhere = if part.contains('/') { "" } else { "**/" };
        let folder = part.trim_end_matches('/');
        let last = folder.rsplit('/').next().unwrap_or(folder);
        if folder == part {
            let _ = builder.add(build_glob(field, &format!("{anywhere}{part}"))?);
        }
        if folder != part || !last.contains(['*', '?', '[', '{']) {
            let _ = builder.add(build_glob(field, &format!("{anywhere}{folder}/**"))?);
        }
    }
    builder
        .build()
        .map_err(|err| RuneError::invalid_field(field, format!("invalid glob `{pattern}`: {err}")))
}

/// `pattern` as it counts from `root`: without `root` in front of it and without
/// a leading `./`. Empty when it names `root` itself.
fn below<'a>(root: &str, pattern: &'a str) -> &'a str {
    let root = root.trim_end_matches('/');
    let mut rest = match pattern.split_at_checked(root.len()) {
        Some((start, rest))
            if !root.is_empty()
                && (rest.is_empty() || rest.starts_with('/'))
                && (start == root || cfg!(windows) && start.eq_ignore_ascii_case(root)) =>
        {
            rest.trim_start_matches('/')
        }
        _ => pattern,
    };
    while let Some(after) = rest.strip_prefix("./") {
        rest = after.trim_start_matches('/');
    }
    if rest == "." { "" } else { rest }
}

/// The patterns of a list: `pattern` cut at the commas that stand outside
/// braces and brackets, without empty parts.
fn split_list(pattern: &str) -> Vec<&str> {
    let mut depth = 0_usize;
    let parts: Vec<&str> = pattern
        .split(|character| {
            match character {
                '{' | '[' => depth = depth.saturating_add(1),
                '}' | ']' => depth = depth.saturating_sub(1),
                _ => {}
            }
            character == ',' && depth == 0
        })
        .filter(|part| !part.trim().is_empty())
        .collect();
    if parts.is_empty() {
        vec![pattern]
    } else {
        parts
    }
}

/// Builds one glob with the path separator treated literally.
fn build_glob(field: &str, pattern: &str) -> Result<Glob> {
    GlobBuilder::new(pattern)
        .literal_separator(true)
        .build()
        .map_err(|err| RuneError::invalid_field(field, format!("invalid glob `{pattern}`: {err}")))
}

/// Notes produced by a finished walk, for the result footer.
#[must_use]
pub fn walk_notes(walker: &Walker) -> String {
    let mut out = String::new();
    if walker.stopped() {
        let _ = writeln!(
            out,
            "[the walk stopped after {} files; later files were not searched]",
            walker.visited()
        );
    }
    let unreadable = walker.unreadable();
    if unreadable > 0 {
        let _ = writeln!(out, "[{unreadable} entries could not be read]");
    }
    if walker.private > 0 {
        let _ = writeln!(
            out,
            "[private files passed over: {}; name one to ask for it]",
            walker.private
        );
    }
    if walker.denied > 0 {
        let _ = writeln!(
            out,
            "[files that a rule denies passed over: {}]",
            walker.denied
        );
    }
    out
}

/// One entry produced by a walk.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Walked {
    /// Absolute path.
    pub path: Utf8PathBuf,
    /// Path relative to the walk root, which is what a glob matches against.
    pub relative: Utf8PathBuf,
}

/// The one walker every file tool uses.
///
/// The policy is fixed here rather than at each call site: `.gitignore` files
/// inside the tree are honoured even when the tree is not a git repository,
/// global git configuration is ignored so a result depends only on the
/// workspace, `.git` is skipped at every depth, symbolic links are never
/// followed, and traversal stops after the entry cap instead of quietly
/// returning fewer files.
pub struct Walker {
    root: Utf8PathBuf,
    walk: Option<Walk>,
    single: Option<Utf8PathBuf>,
    is_file: bool,
    limit: usize,
    visited: usize,
    stopped: bool,
    unreadable: usize,
    /// Private locations this walk passes over, and how many files it met there.
    below: Below,
    private: usize,
    /// What a written rule denies reading in a project, and how many files it met.
    kept: Option<(Denied, Utf8PathBuf)>,
    denied: usize,
}

impl std::fmt::Debug for Walker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Walker")
            .field("root", &self.root)
            .field("walk", &self.walk.as_ref().map(|_| "active"))
            .field("single", &self.single)
            .field("is_file", &self.is_file)
            .field("limit", &self.limit)
            .field("visited", &self.visited)
            .field("stopped", &self.stopped)
            .field("unreadable", &self.unreadable)
            .field("private", &self.private)
            .finish_non_exhaustive()
    }
}

impl Walker {
    /// Builds a walker over a file or a directory.
    ///
    /// A directory is walked recursively; a file is the only entry, because a
    /// caller that names a file has already said what it wants.
    pub fn new(root: &Utf8Path, limit: usize) -> Result<Self> {
        let metadata = std::fs::metadata(root).map_err(|err| match err.kind() {
            std::io::ErrorKind::NotFound => {
                RuneError::new(ErrorCode::NotFound, format!("`{root}` does not exist"))
            }
            _ => RuneError::new(
                ErrorCode::Unsupported,
                format!("`{root}` could not be opened: {err}"),
            ),
        })?;

        if metadata.is_file() {
            return Ok(Self {
                root: root.to_owned(),
                walk: None,
                single: Some(root.to_owned()),
                is_file: true,
                limit,
                visited: 0,
                stopped: false,
                unreadable: 0,
                below: Below::default(),
                private: 0,
                kept: None,
                denied: 0,
            });
        }
        if !metadata.is_dir() {
            return Err(RuneError::invalid_field(
                "path",
                format!("`{root}` is neither a file nor a directory"),
            ));
        }

        let mut builder = WalkBuilder::new(root);
        let _ = builder
            .hidden(false)
            .parents(true)
            .git_global(false)
            .require_git(false)
            .follow_links(false)
            .sort_by_file_path(std::path::Path::cmp)
            .filter_entry(|entry| entry.file_name() != OsStr::new(".git"));

        Ok(Self {
            root: root.to_owned(),
            walk: Some(builder.build()),
            single: None,
            is_file: false,
            limit,
            visited: 0,
            stopped: false,
            unreadable: 0,
            below: Below::default(),
            private: 0,
            kept: None,
            denied: 0,
        })
    }

    /// Passes over the user's private files and what a rule denies reading, for a tool
    /// that works in `workspace`. A private file or folder that is itself the root was asked
    /// for by name, which the permission rules decide.
    #[must_use]
    pub fn without_private(mut self, workspace: &Utf8Path) -> Self {
        self.below = PrivateFiles::current().below(workspace, &self.root);
        self.kept = private_files::denied().map(|denied| (denied, workspace.to_owned()));
        self
    }

    /// Returns the root the walk started at.
    #[must_use]
    pub fn root(&self) -> &Utf8Path {
        self.root.as_path()
    }

    /// Returns the number of entries produced, whether or not they were used.
    #[must_use]
    pub const fn visited(&self) -> usize {
        self.visited
    }

    /// Returns true when the walk stopped at the entry cap.
    #[must_use]
    pub const fn stopped(&self) -> bool {
        self.stopped
    }

    /// Returns the number of entries that could not be read.
    #[must_use]
    pub const fn unreadable(&self) -> usize {
        self.unreadable
    }

    /// Returns the relative form of a walked path.
    ///
    /// A file named directly has no root to be relative to, so its own name is
    /// what a pattern matches against.
    fn relative(&self, path: &Utf8Path) -> Utf8PathBuf {
        if self.is_file {
            return path
                .file_name()
                .map_or_else(|| path.to_owned(), Utf8PathBuf::from);
        }
        path.strip_prefix(&self.root).unwrap_or(path).to_owned()
    }
}

impl Iterator for Walker {
    type Item = Walked;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(single) = self.single.take() {
            if self.limit == 0 {
                self.stopped = true;
                return None;
            }
            self.visited = self.visited.saturating_add(1);
            return Some(Walked {
                relative: self.relative(&single),
                path: single,
            });
        }

        let walk = self.walk.as_mut()?;
        loop {
            let entry = match walk.next() {
                Some(Ok(entry)) => entry,
                Some(Err(_)) => {
                    self.unreadable = self.unreadable.saturating_add(1);
                    continue;
                }
                None => return None,
            };
            if entry.depth() == 0 || !entry.file_type().is_some_and(|kind| kind.is_file()) {
                continue;
            }
            if self.visited >= self.limit {
                self.stopped = true;
                return None;
            }
            let Ok(path) = Utf8PathBuf::from_path_buf(entry.into_path()) else {
                self.unreadable = self.unreadable.saturating_add(1);
                continue;
            };
            if self.below.holds(&path) {
                self.private = self.private.saturating_add(1);
                continue;
            }
            if let Some((denied, workspace)) = &self.kept
                && denied.holds(workspace, &path)
            {
                self.denied = self.denied.saturating_add(1);
                continue;
            }
            self.visited = self.visited.saturating_add(1);
            let relative = self.relative(&path);
            return Some(Walked { path, relative });
        }
    }
}

/// Returns the absolute, normalised form of a path.
fn absolute(path: &Utf8Path) -> Utf8PathBuf {
    if path.is_absolute() {
        return normalize(path);
    }
    match std::env::current_dir() {
        Ok(dir) => match Utf8PathBuf::from_path_buf(dir) {
            Ok(dir) => normalize(&dir.join(path)),
            Err(_) => normalize(path),
        },
        Err(_) => normalize(path),
    }
}

/// Removes `.` and `..` components without touching the filesystem.
///
/// A `..` above the root is dropped, so the result is the path the file system
/// would use and an escape can be detected without a stat call.
fn normalize(path: &Utf8Path) -> Utf8PathBuf {
    let mut out = Utf8PathBuf::new();
    for component in path.components() {
        match component {
            Utf8Component::Prefix(prefix) => out.push(prefix.as_str()),
            Utf8Component::RootDir => out.push(std::path::MAIN_SEPARATOR_STR),
            Utf8Component::CurDir => {}
            Utf8Component::ParentDir => {
                let _ = out.pop();
            }
            Utf8Component::Normal(part) => out.push(part),
        }
    }
    out
}

/// Returns true when `path` equals `root` or lies below it.
fn contains(root: &Utf8Path, path: &Utf8Path) -> bool {
    path == root || path.starts_with(root)
}

/// Returns the home directory.
///
/// An absolute one only: under Git Bash on Windows `HOME` holds a path such as
/// `/c/Users/me`, which Windows cannot open, so `USERPROFILE` decides there.
fn home() -> Result<Utf8PathBuf> {
    rune_core::paths::home_directory().ok_or_else(|| {
        RuneError::new(
            ErrorCode::Unsupported,
            "the home directory is not set, so `~` cannot be expanded",
        )
    })
}

#[cfg(test)]
pub(crate) mod fixture {
    use camino::{Utf8Path, Utf8PathBuf};
    use rune_core::LimitName;
    use rune_core::budget::{Budget, BudgetSet};
    use rune_core::config::Layer;

    use crate::contract::ExecutionContext;

    /// Lines the fixture writes into every counted file.
    pub const MATCH_LINES: usize = 9;
    /// Files the fixture seeds that contain a match.
    pub const MATCH_FILES: usize = 7;

    /// A temporary repository shared by the file tool tests.
    pub struct Repo {
        dir: tempfile::TempDir,
    }

    impl Repo {
        /// Builds the fixture tree.
        pub fn new() -> Self {
            let repo = Self {
                dir: tempfile::tempdir().expect("temp dir"),
            };
            repo.write(".gitignore", "build/\ntarget/\n");
            repo.write(".git/HEAD", "ref: refs/heads/main\n");
            repo.write("README.md", "Rune fixture\nneedle one\n");
            repo.write("src/main.rs", "fn main() {}\nlet needle = 1;\n");
            repo.write("src/nested/deep/mod.rs", "needle nested\n");
            repo.write("nested/untracked.txt", "untracked needle\n");
            repo.write("build/ignored.txt", "needle in an ignored directory\n");
            repo.write(
                "target/ignored/deep.txt",
                "needle in a nested ignored directory\n",
            );
            repo.write("crlf/win.txt", "alpha\r\nbeta\r\nneedle crlf\r\n");
            repo.write("empty.txt", "");
            repo.write(
                "counts/known.txt",
                "alpha needle\nbeta\nneedle needle\ngamma\ndelta needle\n",
            );

            let mut long = String::from("needle ");
            long.push_str(&"x".repeat(5000));
            long.push('\n');
            repo.write("long/line.txt", &long);
            repo.write_bytes("data/blob.bin", &binary());
            repo
        }

        /// Returns the repository root.
        pub fn path(&self) -> &Utf8Path {
            Utf8Path::from_path(self.dir.path()).expect("a UTF-8 temporary path")
        }

        /// Returns an execution context rooted at the repository.
        pub fn context(&self) -> ExecutionContext {
            ExecutionContext::new(self.path().to_owned())
        }

        /// Writes a text file, creating parent directories.
        pub fn write(&self, relative: &str, contents: &str) {
            self.write_bytes(relative, contents.as_bytes());
        }

        /// Writes bytes, creating parent directories.
        pub fn write_bytes(&self, relative: &str, contents: &[u8]) {
            let path = Utf8PathBuf::from(self.path()).join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("create a parent directory");
            }
            std::fs::write(path, contents).expect("write a fixture file");
        }
    }

    /// Returns the bytes of a file that is not text.
    pub fn binary() -> Vec<u8> {
        let mut bytes = vec![0x00, 0x01, 0x02, 0x03];
        bytes.extend_from_slice(b"needle in a binary file\n");
        bytes.extend_from_slice(&[0xFF, 0xFE, 0x00, 0x10]);
        bytes
    }

    /// Returns a limit set with a lowered listing cap.
    pub fn budget_with_list_entries(entries: usize) -> BudgetSet {
        let mut budget = BudgetSet::new();
        budget
            .set(
                LimitName::ListEntries,
                Budget::Bounded(entries as u64),
                Layer::CommandLine,
            )
            .expect("a valid limit");
        budget
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::fixture::Repo;

    #[test]
    fn a_workspace_relative_path_resolves_against_the_root() {
        let repo = Repo::new();
        let context = repo.context();
        let resolved = resolve(&context, "src/main.rs").expect("resolve");
        assert_eq!(resolved.path, repo.path().join("src/main.rs"));
        assert!(!resolved.external);
    }

    #[test]
    fn an_absolute_path_inside_the_root_is_not_external() {
        let repo = Repo::new();
        let context = repo.context();
        let raw = repo.path().join("README.md");
        let resolved = resolve(&context, raw.as_str()).expect("resolve");
        assert_eq!(resolved.path, raw);
        assert!(!resolved.external);
    }

    #[test]
    fn a_path_escaping_every_root_is_refused_and_names_them() {
        let repo = Repo::new();
        let context = repo.context();
        let err = resolve(&context, "../outside.txt").expect_err("refused");
        assert_eq!(err.code(), ErrorCode::PathOutsideWorkspace);
        let hint = err.detail().hint.clone().unwrap_or_default();
        // The hint is shown the way a path is shown everywhere else, so the
        // expected form is the displayed one rather than the host's spelling.
        assert!(
            hint.contains(&display_separators(repo.path().as_str())),
            "{hint}"
        );
        assert!(
            err.message().contains("../outside.txt"),
            "{}",
            err.message()
        );
    }

    #[test]
    fn an_escaped_path_resolves_when_external_access_is_granted() {
        let repo = Repo::new();
        let context = repo.context().with_external_access(true);
        let resolved = resolve(&context, "../outside.txt").expect("resolve");
        assert!(resolved.external);
        assert_eq!(
            resolved.path,
            repo.path().parent().expect("parent").join("outside.txt")
        );
    }

    #[test]
    fn an_additional_root_is_permitted() {
        let repo = Repo::new();
        let extra = repo.path().join("nested");
        let context = repo.context().with_root(extra.clone());
        let resolved = resolve(&context, extra.join("untracked.txt").as_str()).expect("resolve");
        assert!(!resolved.external);
    }

    /// Returns a directory outside the fixture holding `secret.txt`.
    #[cfg(unix)]
    fn outside() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::write(dir.path().join("secret.txt"), "needle outside\n").expect("write");
        dir
    }

    #[cfg(unix)]
    #[test]
    fn a_link_that_leads_outside_every_root_is_refused() {
        let repo = Repo::new();
        let elsewhere = outside();
        std::os::unix::fs::symlink(elsewhere.path(), repo.path().join("link")).expect("symlink");
        let context = repo.context();

        for raw in [
            "link",
            "link/secret.txt",
            "link/new.txt",
            "link/deeper/new.txt",
        ] {
            let err = resolve(&context, raw).expect_err("refused");
            assert_eq!(err.code(), ErrorCode::PathOutsideWorkspace, "{raw}");
            assert!(err.message().contains("link"), "{}", err.message());
        }

        let granted = context.with_external_access(true);
        let resolved = resolve(&granted, "link/secret.txt").expect("resolve");
        assert!(resolved.external);
    }

    /// Returns the workspace path spelled with its drive letter in the other
    /// case, such as `c:\...` for `C:\...`.
    #[cfg(windows)]
    fn with_other_drive_case(path: &Utf8Path) -> String {
        let text = path.as_str();
        let mut letters = text.chars();
        let drive = letters.next().expect("a drive letter");
        assert_eq!(letters.next(), Some(':'), "{text}");
        let swapped = if drive.is_ascii_uppercase() {
            drive.to_ascii_lowercase()
        } else {
            drive.to_ascii_uppercase()
        };
        format!("{swapped}{}", &text[1..])
    }

    #[cfg(windows)]
    #[test]
    fn drive_letter_case_is_ignored_for_containment() {
        let repo = Repo::new();
        let workspace = repo.path().to_owned();
        let context = ExecutionContext::new(workspace.clone());
        let raw = with_other_drive_case(&workspace.join("README.md"));
        let resolved = resolve(&context, &raw).expect("inside the workspace");
        assert!(!resolved.external, "{raw}");
        // A workspace named with the other case admits the usual spelling.
        let context = ExecutionContext::new(Utf8PathBuf::from(with_other_drive_case(&workspace)));
        let resolved =
            resolve(&context, workspace.join("README.md").as_str()).expect("inside the workspace");
        assert!(!resolved.external);
    }

    #[cfg(windows)]
    #[test]
    fn verbatim_paths_resolve_inside_the_workspace() {
        let repo = Repo::new();
        let context = repo.context();
        for name in ["README.md", r"src\main.rs", "new.txt"] {
            let raw = format!(r"\\?\{}\{name}", repo.path());
            let resolved = resolve(&context, &raw).expect("inside the workspace");
            assert!(!resolved.external, "{raw}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn another_drive_is_outside() {
        let repo = Repo::new();
        let drive = repo.path().as_str().chars().next().expect("a drive letter");
        let other = if drive.eq_ignore_ascii_case(&'D') {
            'E'
        } else {
            'D'
        };
        let raw = format!(r"{other}:\x");
        let error = resolve(&repo.context(), &raw).expect_err("another drive");
        assert_eq!(error.code(), ErrorCode::PathOutsideWorkspace, "{raw}");
    }

    #[cfg(unix)]
    #[test]
    fn a_link_that_stays_inside_the_workspace_is_permitted() {
        let repo = Repo::new();
        std::os::unix::fs::symlink(repo.path().join("src"), repo.path().join("alias"))
            .expect("symlink");
        let resolved = resolve(&repo.context(), "alias/main.rs").expect("resolve");
        assert!(!resolved.external);
        assert_eq!(resolved.path, repo.path().join("alias/main.rs"));
    }

    #[cfg(unix)]
    #[test]
    fn a_root_named_through_a_link_admits_the_place_it_leads_to() {
        let repo = Repo::new();
        let holder = tempfile::tempdir().expect("temp dir");
        let named = Utf8Path::from_path(holder.path())
            .expect("a UTF-8 temporary path")
            .join("named");
        std::os::unix::fs::symlink(repo.path(), &named).expect("symlink");
        let context = ExecutionContext::new(named);

        let real = repo
            .path()
            .canonicalize_utf8()
            .expect("resolved")
            .join("README.md");
        let resolved = resolve(&context, real.as_str()).expect("resolve");
        assert!(!resolved.external);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_whose_target_is_missing_is_refused() {
        let repo = Repo::new();
        std::os::unix::fs::symlink(
            "/nonexistent-rune-link-target/dir",
            repo.path().join("dangling"),
        )
        .expect("symlink");
        let err = resolve(&repo.context(), "dangling/new.txt").expect_err("refused");
        assert_eq!(err.code(), ErrorCode::UnsafePath);
    }

    #[cfg(unix)]
    #[test]
    fn a_walk_does_not_follow_a_link_that_leads_outside() {
        let repo = Repo::new();
        let elsewhere = outside();
        std::os::unix::fs::symlink(elsewhere.path(), repo.path().join("up")).expect("symlink");
        std::os::unix::fs::symlink(
            elsewhere.path().join("secret.txt"),
            repo.path().join("secret-link.txt"),
        )
        .expect("symlink");

        let walker = Walker::new(repo.path(), FileLimits::default().walk_files).expect("walker");
        let found = walker
            .map(|entry| display_separators(entry.relative.as_str()))
            .collect::<Vec<_>>();
        assert!(found.contains(&"README.md".to_owned()), "{found:?}");
        assert!(
            !found.iter().any(|path| path.starts_with("up")),
            "{found:?}"
        );
        assert!(!found.contains(&"secret-link.txt".to_owned()), "{found:?}");
    }

    #[cfg(windows)]
    #[test]
    fn a_short_name_of_a_file_is_resolved_to_its_own() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        std::fs::write(root.join("Alpha File.txt"), "x").expect("file");
        let context = ExecutionContext::new(root.to_owned());
        // A volume may keep no short names; then there is nothing to resolve.
        if root.join("ALPHAF~1.TXT").exists() {
            let resolved = resolve(&context, "ALPHAF~1.TXT").expect("resolves").path;
            assert_eq!(resolved.file_name(), Some("Alpha File.txt"));
        }
        let new = resolve(&context, "new~1.txt").expect("resolves").path;
        assert_eq!(new.file_name(), Some("new~1.txt"));
    }

    #[test]
    fn a_tilde_path_expands_to_the_home_directory() {
        let repo = Repo::new();
        let context = repo.context().with_external_access(true);
        // The absolute home, so a Git Bash `HOME` of `/c/Users/me` on Windows
        // does not decide where `~` points.
        let Some(home) = rune_core::paths::home_directory() else {
            return;
        };
        let resolved = resolve(&context, "~").expect("resolve");
        let nested = resolve(&context, "~/child").expect("resolve");
        assert_eq!(resolved.path, home);
        assert_eq!(nested.path, home.join("child"));
    }

    #[test]
    fn a_named_user_tilde_is_refused() {
        let repo = Repo::new();
        let err = resolve(&repo.context(), "~other/file").expect_err("refused");
        assert_eq!(err.code(), ErrorCode::InvalidField);
        assert_eq!(err.field(), Some("path"));
    }

    #[test]
    fn a_nul_byte_in_a_path_is_refused() {
        let repo = Repo::new();
        let err = resolve(&repo.context(), "src/\0main.rs").expect_err("refused");
        assert_eq!(err.code(), ErrorCode::InvalidField);
        assert_eq!(err.field(), Some("path"));
    }

    #[test]
    fn an_empty_path_is_refused() {
        let repo = Repo::new();
        let err = resolve(&repo.context(), "").expect_err("refused");
        assert_eq!(err.code(), ErrorCode::InvalidField);
    }

    #[test]
    fn normalisation_never_rises_above_the_root() {
        assert_eq!(normalize(Utf8Path::new("/a/../b")), Utf8PathBuf::from("/b"));
        assert_eq!(normalize(Utf8Path::new("/../b")), Utf8PathBuf::from("/b"));
        assert_eq!(
            normalize(Utf8Path::new("/a/./b/../c")),
            Utf8PathBuf::from("/a/c")
        );
    }

    #[test]
    fn the_display_form_is_relative_inside_the_workspace() {
        let repo = Repo::new();
        let context = repo.context();
        let inside = repo.path().join("src/main.rs");
        assert_eq!(display_path(&context, &inside), "src/main.rs");
        assert_eq!(display_path(&context, repo.path()), ".");
        assert_eq!(
            display_path(&context, Utf8Path::new("/etc/hosts")),
            "/etc/hosts"
        );
    }

    #[test]
    fn the_walk_finds_nested_untracked_files_and_skips_ignored_ones() {
        let repo = Repo::new();
        let walker = Walker::new(repo.path(), FileLimits::default().walk_files).expect("walker");
        let found = walker
            .map(|entry| display_separators(entry.relative.as_str()))
            .collect::<Vec<_>>();

        assert!(
            found.contains(&"nested/untracked.txt".to_owned()),
            "{found:?}"
        );
        assert!(
            found.contains(&"src/nested/deep/mod.rs".to_owned()),
            "{found:?}"
        );
        assert!(
            !found.iter().any(|path| path.starts_with("build/")),
            "{found:?}"
        );
        assert!(
            !found.iter().any(|path| path.starts_with("target/")),
            "{found:?}"
        );
        assert!(
            !found.iter().any(|path| path.starts_with(".git/")),
            "{found:?}"
        );
    }

    #[test]
    fn a_nested_gitignore_is_read_at_its_own_depth() {
        let repo = Repo::new();
        repo.write("nested/.gitignore", "secret.txt\n");
        repo.write("nested/secret.txt", "needle\n");
        let walker = Walker::new(repo.path(), FileLimits::default().walk_files).expect("walker");
        let found = walker
            .map(|entry| display_separators(entry.relative.as_str()))
            .collect::<Vec<_>>();
        assert!(
            found.contains(&"nested/untracked.txt".to_owned()),
            "{found:?}"
        );
        assert!(
            !found.contains(&"nested/secret.txt".to_owned()),
            "{found:?}"
        );
    }

    #[test]
    fn ignores_apply_without_a_git_directory() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = Utf8Path::from_path(dir.path()).expect("a UTF-8 temporary path");
        std::fs::write(root.join(".gitignore"), "skipped/\n").expect("write");
        std::fs::create_dir_all(root.join("skipped")).expect("mkdir");
        std::fs::write(root.join("skipped/file.txt"), "no\n").expect("write");
        std::fs::write(root.join("kept.txt"), "yes\n").expect("write");

        let walker = Walker::new(root, FileLimits::default().walk_files).expect("walker");
        let found = walker
            .map(|entry| display_separators(entry.relative.as_str()))
            .collect::<Vec<_>>();
        assert!(found.contains(&"kept.txt".to_owned()), "{found:?}");
        assert!(
            !found.iter().any(|path| path.starts_with("skipped")),
            "{found:?}"
        );
    }

    #[test]
    fn a_nested_walk_finds_the_same_file() {
        let repo = Repo::new();
        let nested = repo.path().join("nested");
        let walker = Walker::new(&nested, FileLimits::default().walk_files).expect("walker");
        let found = walker
            .map(|entry| display_separators(entry.relative.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(found, vec!["untracked.txt".to_owned()]);
    }

    #[test]
    fn a_named_file_walks_as_a_single_entry() {
        let repo = Repo::new();
        let file = repo.path().join("src/main.rs");
        let walker = Walker::new(&file, FileLimits::default().walk_files).expect("walker");
        let found = walker.collect::<Vec<_>>();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].relative, Utf8PathBuf::from("main.rs"));
    }

    #[test]
    fn the_walk_stops_at_the_entry_cap_and_says_so() {
        let repo = Repo::new();
        for index in 0..70 {
            repo.write(&format!("many/file_{index}.txt"), "content\n");
        }
        let mut walker = Walker::new(repo.path(), 8).expect("walker");
        let found = walker.by_ref().count();
        assert_eq!(found, 8);
        assert!(walker.stopped());
        assert_eq!(walker.visited(), 8);
    }

    #[test]
    fn a_walk_that_visits_everything_is_not_reported_as_stopped() {
        let repo = Repo::new();
        let mut walker =
            Walker::new(repo.path(), FileLimits::default().walk_files).expect("walker");
        let found = walker.by_ref().count();
        assert!(found > 8, "{found}");
        assert!(!walker.stopped());
    }

    #[test]
    fn a_missing_root_is_reported() {
        let repo = Repo::new();
        let err = Walker::new(&repo.path().join("absent"), 8).expect_err("refused");
        assert_eq!(err.code(), ErrorCode::NotFound);
    }

    #[test]
    fn globs_do_not_cross_a_separator_but_match_a_name_at_any_depth() {
        let root = Utf8Path::new("/work");
        let nested = compile_glob("pattern", "*.rs", root).expect("compile");
        assert!(nested.is_match("src/main.rs"));
        assert!(nested.is_match("mod.rs"));

        let rooted = compile_glob("pattern", "src/*.rs", root).expect("compile");
        assert!(rooted.is_match("src/main.rs"));
        assert!(!rooted.is_match("src/deep/main.rs"));

        let deep = compile_glob("pattern", "**/*.rs", root).expect("compile");
        assert!(deep.is_match("src/nested/deep/mod.rs"));
    }

    #[test]
    fn a_pattern_is_read_the_way_people_write_it() {
        let root = if cfg!(windows) {
            r"C:\work\a,b"
        } else {
            "/work/a,b"
        };
        let full = format!("{root}/src/*.ts");
        let every = &["src/a.ts", "src/b.tsx", "src/deep/c.ts", "lib/src/d.ts"][..];
        for (pattern, wanted) in [
            ("./src/*.ts", &["src/a.ts"][..]),
            (&full, &["src/a.ts"]),
            ("*.tsx, ./src/*.ts", &["src/a.ts", "src/b.tsx"]),
            ("src/{a,b}.{ts,tsx},", &["src/a.ts", "src/b.tsx"]),
            ("src/", &["src/a.ts", "src/b.tsx", "src/deep/c.ts"]),
            ("src/deep", &["src/deep/c.ts"]),
            ("src", every),
            (root, every),
            (".", every),
            ("src/*", &["src/a.ts", "src/b.tsx"]),
        ] {
            let glob = compile_glob("pattern", pattern, Utf8Path::new(root)).expect("compile");
            let found: Vec<&str> = every
                .iter()
                .copied()
                .filter(|path| glob.is_match(path))
                .collect();
            assert_eq!(found, wanted, "{pattern}");
        }
        let glob = compile_glob("pattern", "a,b.txt", Utf8Path::new(root)).expect("compile");
        assert!(glob.is_match("a,b.txt"), "a comma can be in a name");
    }

    #[test]
    fn an_empty_or_invalid_glob_is_refused() {
        let root = Utf8Path::new("/work");
        let err = compile_glob("pattern", "", root).expect_err("refused");
        assert_eq!(err.code(), ErrorCode::InvalidField);
        assert_eq!(err.field(), Some("pattern"));

        let err = compile_glob("pattern", "[unclosed", root).expect_err("refused");
        assert_eq!(err.code(), ErrorCode::InvalidField);
        assert!(err.message().contains("[unclosed"), "{}", err.message());
    }

    #[test]
    fn a_truncated_line_names_its_true_length() {
        let line = "x".repeat(3000);
        let cut = truncate_line(&line, line.len(), 2000);
        assert!(cut.len() < line.len());
        assert!(cut.contains("3000 bytes"), "{cut}");
        assert_eq!(truncate_line("short", 5, 2000), "short");
        // A head kept by a bounded read still names the whole line.
        let head = truncate_line(&line[..2000], 3000, 2000);
        assert!(head.contains("3000 bytes"), "{head}");
    }

    #[test]
    fn a_bounded_read_keeps_the_head_of_a_long_line_and_counts_all_of_it() {
        let mut long = vec![b'x'; 5 * 1024 * 1024];
        long.extend_from_slice(b"\r\nnext\n");
        let mut reader = std::io::BufReader::with_capacity(8 * 1024, long.as_slice());
        let mut buffer = Vec::new();

        let first = read_line_bounded(&mut reader, &mut buffer, 16).expect("read");
        assert_eq!(buffer, vec![b'x'; 16]);
        assert!(buffer.capacity() < 64 * 1024, "{}", buffer.capacity());
        assert_eq!(first.length, 5 * 1024 * 1024);
        assert_eq!(first.consumed, 5 * 1024 * 1024 + 2);
        assert!(!first.has_nul);

        let second = read_line_bounded(&mut reader, &mut buffer, 16).expect("read");
        assert_eq!(buffer, b"next\n");
        assert_eq!(second.length, 4);

        let end = read_line_bounded(&mut reader, &mut buffer, 16).expect("read");
        assert_eq!(end.consumed, 0);
        assert!(buffer.is_empty());
    }

    #[test]
    fn a_bounded_read_sees_a_nul_past_the_kept_bytes() {
        let mut line = vec![b'a'; 100];
        line.push(0);
        line.extend_from_slice(b"tail");
        let mut reader = std::io::BufReader::new(line.as_slice());
        let mut buffer = Vec::new();
        let read = read_line_bounded(&mut reader, &mut buffer, 10).expect("read");
        assert!(read.has_nul);
        assert_eq!(read.length, 105);
        assert_eq!(buffer.len(), 10);
    }

    #[test]
    fn the_footer_survives_a_cut_body() {
        let body = "a".repeat(1000);
        let footer = "\n[footer]";
        let joined = join_capped(body.clone(), footer, 200);
        assert!(joined.len() <= 200, "{joined}");
        assert!(joined.ends_with(footer), "{joined}");
        assert!(joined.contains("truncated"), "{joined}");
        assert!(join_capped(body, footer, 2000).ends_with(footer));
    }

    #[test]
    fn a_capped_result_never_exceeds_its_cap() {
        for cap in [1, 16, 64, 200, 4096] {
            let joined = join_capped("x".repeat(10_000), "\n[footer]", cap);
            assert!(
                joined.len() <= cap,
                "cap {cap} produced {} bytes",
                joined.len()
            );
        }
        assert!(join_capped(String::from("body"), "footer", 0).is_empty());
    }

    #[test]
    fn limits_come_from_the_limit_set() {
        let limits = FileLimits::from_budget(&fixture::budget_with_list_entries(5));
        assert_eq!(limits.list_entries, 5);
        assert_eq!(limits.walk_files, 5 * WALK_ENTRY_FACTOR);
        assert_eq!(
            FileLimits::default().list_entries,
            LimitName::ListEntries
                .default_value()
                .value()
                .expect("bounded") as usize
        );
        assert_eq!(
            FileLimits::default().output_bytes,
            LimitName::CommandOutputBytes
                .default_value()
                .value()
                .expect("bounded") as usize
        );
    }

    #[test]
    fn the_context_cap_and_the_limit_cap_take_the_smaller() {
        let repo = Repo::new();
        let limits = FileLimits::default();
        let narrow = repo.context().with_output_cap(64);
        assert_eq!(limits.output_cap(&narrow), 64);
        let wide = repo.context().with_output_cap(usize::MAX);
        assert_eq!(limits.output_cap(&wide), limits.output_bytes);
    }

    #[test]
    fn cuts_move_to_a_line_break_only_within_256_bytes() {
        // The head budget is 1000 bytes. A break 100 bytes before the cut is
        // reached; one 300 bytes before it is not.
        let near = format!("{}\n{}", "a".repeat(899), "b".repeat(10_000));
        let (start, _) = head_and_tail_split(&near, 3000, 3);
        assert_eq!(start.len(), 900);
        assert!(start.ends_with('\n'));
        let far = format!("{}\n{}", "a".repeat(699), "b".repeat(10_000));
        let (start, _) = head_and_tail_split(&far, 3000, 3);
        assert_eq!(start.len(), 1000);

        // The tail starts 2000 bytes from the end. A break 100 bytes after
        // that start is reached; one 300 bytes after it is not.
        let near = format!("{}\n{}", "c".repeat(10_000), "d".repeat(1899));
        let (_, end) = head_and_tail_split(&near, 3000, 3);
        assert_eq!(end, "d".repeat(1899));
        let far = format!("{}\n{}", "c".repeat(10_000), "d".repeat(1699));
        let (_, end) = head_and_tail_split(&far, 3000, 3);
        assert_eq!(end.len(), 2000);
        assert!(end.starts_with('c'));
    }

    #[test]
    fn cuts_never_split_a_character() {
        let text = "é€😀".repeat(15_000);
        for budget in [1000, 1001, 1002, 4096, 32_768] {
            for share in [3, 5] {
                let (start, end) = head_and_tail_split(&text, budget, share);
                assert!(start.len() + end.len() <= budget);
                assert!(text.starts_with(start));
                assert!(text.ends_with(end));
                assert!(!start.is_empty() && !end.is_empty());
                assert!(!start.contains('\n') && !end.contains('\n'));
            }
        }
    }

    #[test]
    fn a_head_share_of_five_keeps_four_fifths_for_the_tail() {
        let text = "x".repeat(100_000);
        let (start, end) = head_and_tail_split(&text, 10_000, 5);
        assert_eq!(start.len(), 2000);
        assert_eq!(end.len(), 8000);
        let (start, end) = head_and_tail(&text, 9000);
        assert_eq!(start.len(), 3000);
        assert_eq!(end.len(), 6000);
    }

    #[cfg(windows)]
    #[test]
    fn a_name_windows_takes_for_something_else_is_refused_by_every_file_tool() {
        let repo = Repo::new();
        let registry = crate::inventory::builtin_default().expect("registry");
        for (path, part) in [
            ("nul", "name of a device"),
            ("src/CON", "name of a device"),
            ("logs/com1.txt", "name of a device"),
            ("notes.txt:hidden", "hidden stream"),
            ("draft.", "ends in a dot or a space"),
            ("folder /a.txt", "ends in a dot or a space"),
        ] {
            for (tool, arguments) in [
                (
                    "write_file",
                    serde_json::json!({ "path": path, "content": "x" }),
                ),
                ("read_file", serde_json::json!({ "path": path })),
                ("create_directory", serde_json::json!({ "path": path })),
                (
                    "rename_file",
                    serde_json::json!({ "path": "README.md", "new_path": path }),
                ),
            ] {
                let output = registry
                    .call(tool, &arguments, &repo.context())
                    .expect("call");
                assert!(output.is_error, "{tool} {path}");
                assert!(output.text.contains(part), "{tool} {path}: {}", output.text);
            }
        }
        // Names that only look like one.
        for path in ["null.txt", "console.log", "src/aux_.rs", "./a.txt", "../x"] {
            assert_eq!(rune_core::paths::windows_name_problem(path), None, "{path}");
        }
        let absolute = repo.path().join("a.txt");
        assert_eq!(
            rune_core::paths::windows_name_problem(absolute.as_str()),
            None
        );
    }
}

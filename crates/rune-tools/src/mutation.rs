//! Atomic file mutation.
//!
//! A change is prepared and then applied. Preparing captures everything needed
//! to make the change safe: the resolved path, the file identity, the hash of
//! the bytes that were read, the exact postimage, and a bounded preview.
//! Applying stages the postimage in the target directory, revalidates that the
//! file is still the one that was read, and renames it into place, so a reader
//! sees either the whole old file or the whole new one.
//!
//! Content is never normalized. Matching tries exact bytes first and then
//! lossless normalisations (line endings, typographic punctuation); a match
//! found that way is mapped back to the original bytes, and every byte outside
//! a match is written verbatim, so CRLF and lone CR endings survive. Inserted
//! text takes the terminator of the line it lands in unless it carries `\r`
//! itself, and a byte order mark is kept through edits and whole-file writes. A
//! file in UTF-16 or a code page is matched as text and written back as it was.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::fs::{File, OpenOptions, Permissions};
use std::io::{ErrorKind, Read, Write};
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use camino::{Utf8Path, Utf8PathBuf};
use rune_core::encoding::decode;
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::secrets;
use sha2::{Digest, Sha256};

/// Largest postimage accepted by one mutation.
pub const MAX_WRITE_BYTES: usize = 4 * 1024 * 1024;
/// Largest combined preimage and postimage accepted by one mutation.
pub const MAX_TOTAL_BYTES: usize = 8 * 1024 * 1024;
/// Largest number of literal hunks accepted by one mutation.
pub const MAX_EDIT_HUNKS: usize = 128;

/// Lines rendered in one change preview.
const PREVIEW_LINES: usize = 6;
/// Part of the preview budget reserved for removals and for additions.
const PREVIEW_HALF: usize = PREVIEW_LINES / 2;
/// Bytes rendered in one change preview.
const PREVIEW_BYTES: usize = 1024;
/// Characters kept from one previewed line.
const PREVIEW_LINE_CHARS: usize = 200;
/// Prefix of the staging file that apply renames into place.
const STAGE_PREFIX: &str = ".rune-stage-";
/// Attempts made to allocate a unique staging name.
const STAGE_ATTEMPTS: usize = 8;
/// Buffer used while hashing a file that is not read into memory.
const HASH_BUFFER_BYTES: usize = 64 * 1024;

/// Identity of one file on disk.
///
/// The preimage hash proves the bytes are the ones that were read; the identity
/// proves it is still the same file, which catches a replacement that happens
/// to carry identical bytes.
///
/// The value is the digest of a handle to the file, which every platform can
/// produce: one numbers a file by the device and inode it lives at, another by
/// its volume and file index. A file's size and times are not an identity, since
/// two files created in the same instant share them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FileIdentity(u64);

impl FileIdentity {
    /// Returns the identity of an open file.
    ///
    /// The handle is taken from the open file rather than from its path, so the
    /// identity describes the file that was read even if that name now points
    /// somewhere else. One platform numbers a file by the device and inode it
    /// lives at, the other by its volume and file index.
    fn of(file: &File) -> Self {
        use std::hash::{Hash as _, Hasher as _};

        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        // A file whose handle cannot be taken has no identity, so nothing is
        // written into the digest and every such file compares equal to every
        // other. The preimage hash is then the only check left, which is the
        // guarantee this had before an identity existed.
        if let Ok(Ok(handle)) = file.try_clone().map(same_file::Handle::from_file) {
            handle.hash(&mut hasher);
        }
        Self(hasher.finish())
    }
}

/// Which occurrence of a match an edit replaces.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Occurrence {
    /// The match must occur exactly once.
    Unique,
    /// Every match is replaced.
    All,
    /// Only the given one-based index is replaced.
    Index(usize),
}

/// One literal replacement in an ordered, atomic edit.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct LiteralEdit<'a> {
    /// Exact text to find in the current in-memory content.
    pub old: &'a str,
    /// Replacement text, written verbatim.
    pub new: &'a str,
    /// Which matches this hunk replaces.
    pub occurrence: Occurrence,
}

/// One-based inclusive line range a change produced in the resulting file.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ChangeSpan {
    /// First changed line.
    pub first_line: usize,
    /// Last changed line, never before `first_line`.
    pub last_line: usize,
}

/// A bounded rendering of what a mutation changes.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Preview {
    /// Rendered lines, removals before additions.
    pub text: String,
    /// Whether the rendering dropped content.
    pub truncated: bool,
}

/// A mutation that has been captured but not yet applied.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Prepared {
    resolved: Utf8PathBuf,
    identity: Option<FileIdentity>,
    hash: [u8; 32],
    preimage_len: usize,
    /// The bytes that were read, empty when the file did not exist.
    preimage: Vec<u8>,
    postimage: Vec<u8>,
    permissions: Option<Permissions>,
    preview: Preview,
    span: Option<ChangeSpan>,
    lines: LineChanges,
    replacements: usize,
    /// Distinct non-exact tiers the hunks matched at, sorted.
    relaxed: Vec<crate::matching::Tier>,
}

impl Prepared {
    /// Writes `text` as the file at `origin` is kept: in its encoding and with
    /// its permissions. A file moved and changed in one step stays what it was.
    ///
    /// # Errors
    ///
    /// Returns what reading `origin` or encoding `text` failed with.
    pub(crate) fn keep_form_of(&mut self, origin: &Utf8Path, text: &str) -> Result<()> {
        if let Some(origin) = read_preimage(origin)?
            && let Some((_, encoding)) = decode(&origin.bytes)
        {
            self.postimage = encoding.encode(text)?;
            self.permissions = Some(origin.permissions);
        }
        Ok(())
    }

    /// The normalisations an edit needed to match, if any.
    #[must_use]
    pub fn relaxed(&self) -> &[crate::matching::Tier] {
        &self.relaxed
    }

    /// Returns the resolved path the mutation targets.
    #[must_use]
    pub fn path(&self) -> &Utf8Path {
        self.resolved.as_path()
    }

    /// Returns the hash of the bytes that were read.
    #[must_use]
    pub const fn preimage_hash(&self) -> &[u8; 32] {
        &self.hash
    }

    /// Returns the size of the file that was read, zero when it did not exist.
    #[must_use]
    pub const fn preimage_len(&self) -> usize {
        self.preimage_len
    }

    /// Returns the size of the content that will be written.
    #[must_use]
    pub fn postimage_len(&self) -> usize {
        self.postimage.len()
    }

    /// Returns the bounded preview of the change.
    #[must_use]
    pub const fn preview(&self) -> &Preview {
        &self.preview
    }

    /// Returns the line range the change produces, absent when nothing changes.
    #[must_use]
    pub const fn span(&self) -> Option<ChangeSpan> {
        self.span
    }

    /// Returns how many matches the mutation replaces.
    #[must_use]
    pub const fn replacements(&self) -> usize {
        self.replacements
    }

    /// Returns true when the target does not exist yet.
    #[must_use]
    pub const fn creates_file(&self) -> bool {
        self.identity.is_none()
    }
}

/// The result of applying a mutation.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Applied {
    path: Utf8PathBuf,
    bytes_before: usize,
    bytes_after: usize,
    span: Option<ChangeSpan>,
    lines: LineChanges,
    replacements: usize,
    created: bool,
    /// Distinct non-exact tiers the hunks matched at, sorted.
    relaxed: Vec<crate::matching::Tier>,
    before: Vec<u8>,
    after: Vec<u8>,
}

impl Applied {
    /// The file before and after; before is empty when it did not exist.
    #[must_use]
    pub fn contents(&self) -> (&[u8], &[u8]) {
        (&self.before, &self.after)
    }

    /// The normalisations an edit needed to match, if any.
    #[must_use]
    pub fn relaxed(&self) -> &[crate::matching::Tier] {
        &self.relaxed
    }

    /// Returns the resolved path that was written.
    #[must_use]
    pub fn path(&self) -> &Utf8Path {
        self.path.as_path()
    }

    /// Returns the size of the file before the mutation.
    #[must_use]
    pub const fn bytes_before(&self) -> usize {
        self.bytes_before
    }

    /// Returns the size of the file after the mutation.
    #[must_use]
    pub const fn bytes_after(&self) -> usize {
        self.bytes_after
    }

    /// Returns the signed size change.
    #[must_use]
    pub fn byte_delta(&self) -> i64 {
        let after = i64::try_from(self.bytes_after).unwrap_or(i64::MAX);
        let before = i64::try_from(self.bytes_before).unwrap_or(i64::MAX);
        after.saturating_sub(before)
    }

    /// Returns the line range the change produced, absent when nothing changed.
    #[must_use]
    pub const fn span(&self) -> Option<ChangeSpan> {
        self.span
    }

    /// Returns how many matches were replaced.
    #[must_use]
    pub const fn replacements(&self) -> usize {
        self.replacements
    }

    /// Returns the lines removed and added.
    #[must_use]
    pub const fn lines(&self) -> LineChanges {
        self.lines
    }

    /// Returns true when the mutation created the file.
    #[must_use]
    pub const fn created(&self) -> bool {
        self.created
    }
}

/// Lines a mutation removed and added.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct LineChanges {
    /// Lines of the old text that are gone.
    pub removed: usize,
    /// Lines of the new text that were not there.
    pub added: usize,
}

/// Differing lines up to which two texts are compared line by line. Beyond it
/// all lines between the first and the last that differ count as changed, so the
/// work stays small for two texts that have little in common.
const COUNTED_EDITS: usize = 2_000;

/// Counts the lines removed and added, as a diff of the two texts shows them.
pub fn line_changes(before: &str, after: &str) -> LineChanges {
    let old: Vec<&str> = before.split_inclusive('\n').collect();
    let new: Vec<&str> = after.split_inclusive('\n').collect();
    let shared_start = old
        .iter()
        .zip(&new)
        .take_while(|(left, right)| left == right)
        .count();
    let shared_end = old[shared_start..]
        .iter()
        .rev()
        .zip(new[shared_start..].iter().rev())
        .take_while(|(left, right)| left == right)
        .count();
    let old = &old[shared_start..old.len().saturating_sub(shared_end)];
    let new = &new[shared_start..new.len().saturating_sub(shared_end)];
    // Every edit removes or adds one line, and the lengths say how many more
    // were added than removed.
    let kept = edits_between(old, new).map_or(0, |edits| {
        old.len()
            .saturating_add(new.len())
            .saturating_sub(edits)
            .div_euclid(2)
    });
    LineChanges {
        removed: old.len().saturating_sub(kept),
        added: new.len().saturating_sub(kept),
    }
}

/// The fewest lines to remove and add that make `new` of `old`, or `None` above
/// [`COUNTED_EDITS`].
///
/// For each number of edits it keeps how far into `old` each diagonal of the
/// comparison gets, a diagonal being how many more lines were added than removed.
fn edits_between(old: &[&str], new: &[&str]) -> Option<usize> {
    let limit = old.len().saturating_add(new.len()).min(COUNTED_EDITS);
    let middle = limit.saturating_add(1);
    let mut reached = vec![0_usize; middle.saturating_mul(2).saturating_add(1)];
    for edits in 0..=limit {
        for step in 0..=edits {
            // From most removed to most added.
            let diagonal = middle
                .saturating_add(step.saturating_mul(2))
                .saturating_sub(edits);
            let (removed, added) = (
                reached[diagonal.saturating_add(1)].saturating_add(1),
                reached[diagonal.saturating_sub(1)],
            );
            let mut from = if edits == 0 {
                0
            } else if step == 0 {
                removed
            } else if step == edits {
                added
            } else {
                removed.max(added)
            };
            let at = |from: usize| from.saturating_add(diagonal).checked_sub(middle);
            while let Some(to) = at(from)
                && from < old.len()
                && to < new.len()
                && old[from] == new[to]
            {
                from = from.saturating_add(1);
            }
            reached[diagonal] = from;
            if from >= old.len() && at(from).is_some_and(|to| to >= new.len()) {
                return Some(edits);
            }
        }
    }
    None
}

/// Returns a preview as the lines shown under a call's row, or nothing when
/// the change has no textual difference. A cut preview ends with `...`.
pub fn shown_diff(preview: &Preview) -> Option<String> {
    if preview.text.is_empty() {
        return None;
    }
    let mut shown = preview.text.clone();
    if preview.truncated {
        shown.push_str("\n...");
    }
    Some(shown)
}

/// Describes an applied mutation in one bounded phrase.
pub(crate) fn detail(applied: &Applied) -> String {
    let lines = applied.lines();
    let size = if applied.created() {
        let noun = if lines.added == 1 { "line" } else { "lines" };
        format!("new file, {} {noun}", lines.added)
    } else {
        format!("+{} -{}", lines.added, lines.removed)
    };
    match applied.span() {
        None => format!("{size}, no textual change"),
        Some(span) if span.first_line == span.last_line => {
            format!("{size}, line {}", span.first_line)
        }
        Some(span) => format!("{size}, lines {}-{}", span.first_line, span.last_line),
    }
}

/// Reads a required string argument.
pub(crate) fn required_string<'a>(
    tool: &str,
    arguments: &'a serde_json::Value,
    name: &str,
) -> Result<&'a str> {
    let field = format!("{tool} arguments.{name}");
    let value = arguments
        .get(name)
        .ok_or_else(|| RuneError::missing_field(field.clone()))?;
    value
        .as_str()
        .ok_or_else(|| RuneError::invalid_field(field, "expected a string"))
}

/// Prepares a whole-file write.
///
/// `path` is expected to be resolved already. A missing file is not an error:
/// the mutation then requires the path to stay missing until it is applied.
pub fn prepare(path: &Utf8Path, desired: &str) -> Result<Prepared> {
    prepare_as(path, desired, false)
}

/// [`prepare`] for text whose author was not shown how the file ends its lines.
/// A file that ends every line with a carriage return and a line feed keeps
/// doing so when `desired` has only line feeds.
pub(crate) fn prepare_rewrite(path: &Utf8Path, desired: &str) -> Result<Prepared> {
    prepare_as(path, desired, true)
}

fn prepare_as(path: &Utf8Path, desired: &str, keep_line_ends: bool) -> Result<Prepared> {
    if desired.len() > MAX_WRITE_BYTES {
        return Err(RuneError::too_large(
            "content",
            desired.len(),
            MAX_WRITE_BYTES,
        ));
    }
    let current = read_preimage(path)?;
    let identity = current.as_ref().map(|snapshot| snapshot.identity);
    let hash = current
        .as_ref()
        .map_or_else(|| hash_of(&[]), |snapshot| snapshot.hash);
    let permissions = current
        .as_ref()
        .map(|snapshot| snapshot.permissions.clone());
    let bytes: &[u8] = current
        .as_ref()
        .map_or(&[][..], |snapshot| snapshot.bytes.as_slice());
    let total = bytes.len().saturating_add(desired.len());
    if total > MAX_TOTAL_BYTES {
        return Err(RuneError::too_large("content", total, MAX_TOTAL_BYTES));
    }
    let (before, encoding) = decode(bytes).ok_or_else(|| not_text(path))?;
    let before = before.as_ref();
    let restored = secrets::restore(path, before, desired)?;
    let desired = restored.as_ref();
    let lines = before.matches('\n').count();
    let kept_ends;
    let desired = if keep_line_ends
        && lines > 0
        && before.matches("\r\n").count() == lines
        && !desired.contains('\r')
    {
        kept_ends = desired.replace('\n', "\r\n");
        let total = bytes.len().saturating_add(kept_ends.len());
        if kept_ends.len() > MAX_WRITE_BYTES || total > MAX_TOTAL_BYTES {
            return Err(RuneError::too_large(
                "content",
                kept_ends.len(),
                MAX_WRITE_BYTES,
            ));
        }
        kept_ends.as_str()
    } else {
        desired
    };
    // A file that starts with a byte order mark keeps it.
    let kept_mark;
    let desired = if before.starts_with('\u{FEFF}') && !desired.starts_with('\u{FEFF}') {
        kept_mark = format!("\u{FEFF}{desired}");
        if kept_mark.len() > MAX_WRITE_BYTES {
            return Err(RuneError::too_large(
                "content",
                kept_mark.len(),
                MAX_WRITE_BYTES,
            ));
        }
        let total = bytes.len().saturating_add(kept_mark.len());
        if total > MAX_TOTAL_BYTES {
            return Err(RuneError::too_large("content", total, MAX_TOTAL_BYTES));
        }
        kept_mark.as_str()
    } else {
        desired
    };
    let region = changed_region(before, desired);
    Ok(Prepared {
        resolved: path.to_owned(),
        identity,
        hash,
        preimage_len: bytes.len(),
        postimage: encoding.encode(desired)?,
        permissions,
        preview: preview_of(before, desired, region.as_ref()),
        span: region.as_ref().map(|region| region.span),
        lines: line_changes(before, desired),
        replacements: 1,
        relaxed: Vec::new(),
        preimage: current.map_or_else(Vec::new, |snapshot| snapshot.bytes),
    })
}

/// Prepares a replacement of `old` with `new`.
///
/// Matching is byte exact and non-overlapping. `occurrence` decides what
/// happens when the text appears more than once.
pub fn prepare_edit(
    path: &Utf8Path,
    old: &str,
    new: &str,
    occurrence: Occurrence,
) -> Result<Prepared> {
    prepare_edits(
        path,
        &[LiteralEdit {
            old,
            new,
            occurrence,
        }],
    )
}

/// Prepares ordered literal hunks against one snapshot without writing the file.
///
/// Each hunk matches the preceding hunk's in-memory result. All hunks must
/// succeed before the single postimage can be applied. Intermediate content
/// obeys the same size limits as the final postimage.
pub fn prepare_edits(path: &Utf8Path, edits: &[LiteralEdit<'_>]) -> Result<Prepared> {
    prepare_edits_with(path, edits, true)
}

/// [`prepare_edits`], with whether a missed edit may quote the file's lines.
///
/// `quote` is false when reading the file would need an approval, so an
/// error then names no file content.
pub fn prepare_edits_with(
    path: &Utf8Path,
    edits: &[LiteralEdit<'_>],
    quote: bool,
) -> Result<Prepared> {
    if edits.is_empty() {
        return Err(RuneError::invalid_field("edits", "must not be empty"));
    }
    if edits.len() > MAX_EDIT_HUNKS {
        return Err(RuneError::too_many(
            "edits",
            edits.len(),
            MAX_EDIT_HUNKS,
            "edits",
        ));
    }
    // One that leaves its text as it is does not stop the others.
    let idle = |edit: &LiteralEdit<'_>| edit.old == edit.new && !edit.old.is_empty();
    let changes = edits.iter().any(|edit| !idle(edit));
    for (index, edit) in edits.iter().enumerate() {
        if !(changes && idle(edit)) {
            validate_edit(edit.old, edit.new).map_err(|err| hunk_error(err, index, edits.len()))?;
        }
    }
    let Some(snapshot) = read_preimage(path)? else {
        return Err(
            RuneError::new(ErrorCode::NotFound, format!("`{path}` does not exist"))
                .with_hint("create the file with `write_file` first"),
        );
    };
    let (before, encoding) = decode(&snapshot.bytes).ok_or_else(|| not_text(path))?;
    let before = before.as_ref();
    let mut postimage = before.to_owned();
    let mut replacements = 0usize;
    let mut relaxed = Vec::new();
    for (index, edit) in edits.iter().enumerate() {
        if idle(edit) {
            continue;
        }
        let replaced = secrets::restore(path, before, edit.old).and_then(|old| {
            let new = secrets::restore(path, before, edit.new)?;
            let edit = LiteralEdit {
                old: &old,
                new: &new,
                occurrence: edit.occurrence,
            };
            replace_literal(path, &postimage, &edit, before.len(), quote)
        });
        let (next, count, tier) = replaced.map_err(|err| hunk_error(err, index, edits.len()))?;
        postimage = next;
        replacements = replacements.saturating_add(count);
        if tier != crate::matching::Tier::Exact && !relaxed.contains(&tier) {
            relaxed.push(tier);
        }
    }
    rune_core::sort::by(&mut relaxed, Ord::cmp);
    let region = changed_region(before, &postimage);
    let preview = preview_of(before, &postimage, region.as_ref());
    let lines = line_changes(before, &postimage);
    Ok(Prepared {
        resolved: path.to_owned(),
        identity: Some(snapshot.identity),
        hash: snapshot.hash,
        preimage_len: snapshot.bytes.len(),
        preimage: snapshot.bytes,
        postimage: encoding.encode(&postimage)?,
        permissions: Some(snapshot.permissions),
        preview,
        span: region.as_ref().map(|region| region.span),
        lines,
        replacements,
        relaxed,
    })
}

/// Rejects empty searches and identical replacements before reading the file.
fn validate_edit(old: &str, new: &str) -> Result<()> {
    if old.is_empty() {
        return Err(RuneError::invalid_field("old_string", "must not be empty"));
    }
    if old == new {
        return Err(RuneError::invalid_field(
            "new_string",
            "is identical to `old_string`, so the edit would change nothing",
        )
        .with_hint("pass different text, or leave the file alone"));
    }
    Ok(())
}

/// Adds the failing hunk to the repair hint without changing its error code.
fn hunk_error(err: RuneError, index: usize, hunks: usize) -> RuneError {
    if hunks == 1 {
        return err;
    }
    let repair = err
        .detail()
        .hint
        .as_deref()
        .unwrap_or("check this hunk's text and selector");
    let hint = format!(
        "repair edits[{index}] (hunk {}): {repair}; hunks run in order against earlier results; no edits were written",
        index.saturating_add(1)
    );
    err.with_hint(hint)
}

/// Builds one replacement after validating its matches and allocation size.
fn replace_literal(
    path: &Utf8Path,
    before: &str,
    edit: &LiteralEdit<'_>,
    preimage_len: usize,
    quote: bool,
) -> Result<(String, usize, crate::matching::Tier)> {
    use crate::matching::{Tier, Tiers, View, changes, replacement, search};
    let LiteralEdit {
        old,
        new,
        occurrence,
    } = *edit;
    // An edit that changes only carriage returns is about the bytes, so it
    // must match them exactly and is written as given.
    let endings_only = old != new && old.replace('\r', "") == new.replace('\r', "");
    let tiers = if endings_only {
        Tiers::Exact
    } else if occurrence == Occurrence::Unique {
        Tiers::Unique
    } else {
        Tiers::Selectable
    };
    let Some(matches) = search(before, old, tiers) else {
        return Err(not_found(path, before, old, new, quote));
    };
    let count = matches.spans.len();
    let chosen: Vec<Range<usize>> = match occurrence {
        Occurrence::Unique => {
            if count != 1 {
                return Err(ambiguous(path, before, &matches.spans, quote));
            }
            matches.spans
        }
        Occurrence::All => matches.spans,
        Occurrence::Index(index) => {
            if index == 0 || index > count {
                return Err(index_out_of_range(path, index, count));
            }
            vec![matches.spans[index.saturating_sub(1)].clone()]
        }
    };
    // Text that brings no `\r` of its own takes the ending of the line it
    // lands in, span by span.
    let crlf = |span: &Range<usize>| region_ending(before, span.start) == Ending::Crlf;
    let inserted: Vec<Cow<'_, str>> = if matches.tier == Tier::Exact {
        let keeps_its_endings = endings_only || new.contains('\r');
        chosen
            .iter()
            .map(|span| {
                if !keeps_its_endings && crlf(span) {
                    Cow::Owned(new.replace('\n', "\r\n"))
                } else {
                    Cow::Borrowed(new)
                }
            })
            .collect()
    } else {
        // What the search was forgiven the new text is forgiven too, and gets
        // the file's spelling. One that cannot be indented does not match.
        let (old_lines, new_lines) = (View::line_endings(old).text, View::line_endings(new).text);
        let lines = changes(
            &old_lines.split('\n').collect::<Vec<_>>(),
            &new_lines.split('\n').collect::<Vec<_>>(),
        );
        chosen
            .iter()
            .map(|span| {
                let ending = if crlf(span) { "\r\n" } else { "\n" };
                replacement(before, span, &lines, ending).map(Cow::Owned)
            })
            .collect::<Option<_>>()
            .ok_or_else(|| not_found(path, before, old, new, quote))?
    };
    let removed: usize = chosen.iter().map(ExactSizeIterator::len).sum();
    let added: usize = inserted.iter().map(|text| text.len()).sum();
    let postimage_len = before.len().saturating_sub(removed).saturating_add(added);
    if postimage_len > MAX_WRITE_BYTES {
        return Err(RuneError::too_large(
            "content",
            postimage_len,
            MAX_WRITE_BYTES,
        ));
    }
    let total = preimage_len.saturating_add(postimage_len);
    if total > MAX_TOTAL_BYTES {
        return Err(RuneError::too_large("content", total, MAX_TOTAL_BYTES));
    }
    Ok((
        splice(before, &chosen, &inserted, postimage_len),
        chosen.len(),
        matches.tier,
    ))
}

/// A line terminator.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Ending {
    Lf,
    Crlf,
}

/// The terminator of the line that holds byte `start`; for a last line
/// without one, the terminator of the line before it; `Lf` when the source
/// has no newline at all.
fn region_ending(source: &str, start: usize) -> Ending {
    let bytes = source.as_bytes();
    let start = start.min(bytes.len());
    let newline = bytes[start..]
        .iter()
        .position(|&byte| byte == b'\n')
        .map(|at| start.saturating_add(at))
        .or_else(|| bytes[..start].iter().rposition(|&byte| byte == b'\n'));
    match newline {
        Some(at) if at > 0 && bytes[at.saturating_sub(1)] == b'\r' => Ending::Crlf,
        _ => Ending::Lf,
    }
}

/// Builds the postimage: `source` with each range replaced by the text at the
/// same index of `replacements`.
///
/// The ranges are non-overlapping and in order; everything between them is
/// copied as it was.
fn splice(
    source: &str,
    spans: &[Range<usize>],
    replacements: &[Cow<'_, str>],
    capacity: usize,
) -> String {
    let mut out = String::with_capacity(capacity);
    let mut copied = 0usize;
    for (span, replacement) in spans.iter().zip(replacements) {
        out.push_str(&source[copied..span.start]);
        out.push_str(replacement);
        copied = span.end;
    }
    out.push_str(&source[copied..]);
    out
}

/// Applies a prepared mutation.
///
/// The postimage is staged next to the target, flushed, revalidated against the
/// preimage, and renamed into place. Every failure path removes the staged file
/// and leaves the target untouched.
pub fn apply(prepared: Prepared) -> Result<Applied> {
    let Prepared {
        resolved,
        identity,
        hash,
        preimage_len,
        preimage,
        postimage,
        permissions,
        span,
        lines,
        replacements,
        relaxed,
        ..
    } = prepared;
    let Some(directory) = resolved
        .parent()
        .filter(|parent| !parent.as_str().is_empty())
    else {
        return Err(RuneError::invalid_field(
            "path",
            format!("`{resolved}` has no parent directory"),
        ));
    };
    let directory = directory.to_owned();
    if !directory.exists() {
        std::fs::create_dir_all(directory.as_std_path())
            .map_err(|err| io_error(&directory, err))?;
    }
    let (staged, mut file) = create_stage(&directory)?;
    let mut guard = StageGuard::new(staged.clone());
    if let Some(permissions) = permissions {
        // A filesystem with no permission bits, such as WASI's, has nothing to
        // carry over, and refusing the write for that would refuse every one.
        match file.set_permissions(permissions) {
            Err(err) if err.kind() != ErrorKind::Unsupported => {
                return Err(io_error(&staged, err));
            }
            _ => {}
        }
    }
    file.write_all(&postimage)
        .map_err(|err| io_error(&staged, err))?;
    file.sync_all().map_err(|err| io_error(&staged, err))?;
    drop(file);
    revalidate(&resolved, identity.as_ref(), &hash)?;
    let target = if identity.is_some() {
        existing_spelling(&resolved)
    } else {
        resolved.clone()
    };
    std::fs::rename(staged.as_std_path(), target.as_std_path())
        .map_err(|err| io_error(&resolved, err))?;
    guard.disarm();
    sync_directory(&directory);
    Ok(Applied {
        path: resolved,
        bytes_before: preimage_len,
        bytes_after: postimage.len(),
        span,
        lines,
        replacements,
        created: identity.is_none(),
        relaxed,
        before: preimage,
        after: postimage,
    })
}

/// Returns the path of an existing file with its name as the directory holds
/// it.
///
/// A file system that ignores case finds `a.txt` when asked for `A.TXT`, and a
/// rename over it as `A.TXT` replaces the file and renames it in one step, so
/// an edit would change the name the project uses. Only the last component is
/// taken from the file system, and only when it differs from the spelled name
/// in case alone; the file itself is never a link, because a mutation refuses
/// one.
fn existing_spelling(resolved: &Utf8Path) -> Utf8PathBuf {
    let held = resolved
        .canonicalize_utf8()
        .ok()
        .and_then(|real| real.file_name().map(str::to_owned));
    match (resolved.parent(), resolved.file_name(), held) {
        (Some(parent), Some(spelled), Some(held))
            if held != spelled && held.to_lowercase() == spelled.to_lowercase() =>
        {
            parent.join(held)
        }
        _ => resolved.to_owned(),
    }
}

/// Reads a file as text with the hash of its bytes, or `None` when it does
/// not exist. Refuses what `prepare` refuses: symlinks, multiply-linked and
/// oversized files, and bytes that are not text.
///
/// # Errors
///
/// Returns the refusal or the I/O failure.
pub fn read_text(path: &Utf8Path) -> Result<Option<(String, [u8; 32])>> {
    let Some(snapshot) = read_preimage(path)? else {
        return Ok(None);
    };
    let (text, _) = decode(&snapshot.bytes).ok_or_else(|| not_text(path))?;
    Ok(Some((text.into_owned(), snapshot.hash)))
}

/// Checks that a prepared write starts from the state that was read:
/// the file with `expected` hash, or no file when `expected` is `None`.
///
/// # Errors
///
/// Returns `stale` when the file changed since.
pub fn check_preimage(prepared: &Prepared, expected: Option<&[u8; 32]>) -> Result<()> {
    let unchanged = match expected {
        Some(hash) => !prepared.creates_file() && prepared.preimage_hash() == hash,
        None => prepared.creates_file(),
    };
    if unchanged {
        Ok(())
    } else {
        Err(stale(prepared.path()))
    }
}

/// Removes a file that still has the bytes hashed as `expected_hash`.
///
/// # Errors
///
/// Returns `stale` when the file changed or is gone, and refuses symlinks,
/// directories and multiply-linked files.
pub fn remove(path: &Utf8Path, expected_hash: &[u8; 32]) -> Result<()> {
    match read_preimage(path)? {
        Some(snapshot) if &snapshot.hash == expected_hash => {}
        _ => return Err(stale(path)),
    }
    std::fs::remove_file(path.as_std_path()).map_err(|err| io_error(path, err))?;
    if let Some(directory) = path.parent() {
        sync_directory(directory);
    }
    Ok(())
}

/// The bounded preview of replacing `before` with `after`.
#[must_use]
pub fn preview_between(before: &str, after: &str) -> Preview {
    preview_of(before, after, changed_region(before, after).as_ref())
}

/// Maps an I/O failure to a typed error that names the path involved.
///
/// The generic conversion cannot know which path failed. Keep the filesystem
/// context and retain the original cause rather than just its display text.
fn io_error(path: &Utf8Path, err: std::io::Error) -> RuneError {
    let code = match err.kind() {
        ErrorKind::NotFound => ErrorCode::NotFound,
        ErrorKind::PermissionDenied => ErrorCode::PermissionDenied,
        ErrorKind::AlreadyExists => ErrorCode::AlreadyExists,
        ErrorKind::Unsupported => ErrorCode::Unsupported,
        ErrorKind::IsADirectory | ErrorKind::NotADirectory | ErrorKind::InvalidInput => {
            ErrorCode::InvalidField
        }
        _ => ErrorCode::IoFailure,
    };
    RuneError::new(code, format!("`{path}`: {err}"))
        .with_observed(err.to_string())
        .with_io_source(err)
}

/// Reads the current bytes of a file, or `None` when it does not exist.
///
/// A symlink or a multiply-linked file is refused: the first hides what is
/// actually being replaced, and the second would leave the other link pointing
/// at the old content.
fn read_preimage(path: &Utf8Path) -> Result<Option<Snapshot>> {
    let metadata = match std::fs::symlink_metadata(path.as_std_path()) {
        Ok(metadata) => metadata,
        // A path whose parent is not a directory names no file, which is the
        // same starting state as a path that does not exist yet.
        Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None);
        }
        Err(err) => return Err(io_error(path, err)),
    };
    if metadata.file_type().is_symlink() {
        return Err(
            RuneError::new(ErrorCode::UnsafePath, format!("`{path}` is a symlink"))
                .with_invariant("target_is_not_a_symlink"),
        );
    }
    if !metadata.is_file() {
        return Err(RuneError::invalid_field(
            "path",
            format!("`{path}` is not a regular file"),
        ));
    }
    if is_multilinked(&metadata) {
        return Err(RuneError::new(
            ErrorCode::UnsafePath,
            format!("`{path}` has more than one hard link"),
        )
        .with_invariant("link_count_is_one"));
    }
    let observed = usize::try_from(metadata.len()).unwrap_or(usize::MAX);
    if observed > MAX_TOTAL_BYTES {
        return Err(RuneError::too_large(
            path.as_str(),
            observed,
            MAX_TOTAL_BYTES,
        ));
    }
    let file = File::open(path.as_std_path()).map_err(|err| io_error(path, err))?;
    let metadata = file.metadata().map_err(|err| io_error(path, err))?;
    let identity = FileIdentity::of(&file);
    let permissions = metadata.permissions();
    let limit = u64::try_from(MAX_TOTAL_BYTES.saturating_add(1)).unwrap_or(u64::MAX);
    let mut bytes = Vec::with_capacity(observed.min(MAX_TOTAL_BYTES));
    file.take(limit)
        .read_to_end(&mut bytes)
        .map_err(|err| io_error(path, err))?;
    if bytes.len() > MAX_TOTAL_BYTES {
        return Err(RuneError::too_large(
            path.as_str(),
            bytes.len(),
            MAX_TOTAL_BYTES,
        ));
    }
    let hash = hash_of(&bytes);
    Ok(Some(Snapshot {
        identity,
        hash,
        permissions,
        bytes,
    }))
}

/// Returns the current identity and content hash, or `None` when the file is
/// gone. The bytes are streamed rather than collected, so a file that grew
/// after being read is still reported as stale instead of oversized.
fn identity_and_hash(path: &Utf8Path) -> Result<Option<(FileIdentity, [u8; 32])>> {
    let mut file = match File::open(path.as_std_path()) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(io_error(path, err)),
    };
    let identity = FileIdentity::of(&file);
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; HASH_BUFFER_BYTES].into_boxed_slice();
    loop {
        let read = file.read(&mut buffer).map_err(|err| io_error(path, err))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(Some((identity, hasher.finalize().into())))
}

/// Refuses a mutation whose target is no longer the file that was read.
fn revalidate(path: &Utf8Path, identity: Option<&FileIdentity>, hash: &[u8; 32]) -> Result<()> {
    let current = identity_and_hash(path)?;
    let unchanged = match (&current, identity) {
        (None, None) => true,
        (Some((current_identity, current_hash)), Some(expected)) => {
            current_identity == expected && current_hash == hash
        }
        _ => false,
    };
    if unchanged { Ok(()) } else { Err(stale(path)) }
}

#[cfg(unix)]
fn is_multilinked(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;

    metadata.nlink() > 1
}

#[cfg(not(unix))]
const fn is_multilinked(_metadata: &std::fs::Metadata) -> bool {
    false
}

/// Creates a staging file with a unique name in the target directory.
fn create_stage(directory: &Utf8Path) -> Result<(Utf8PathBuf, File)> {
    for _ in 0..STAGE_ATTEMPTS {
        let candidate = stage_name(directory);
        let opened = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(candidate.as_std_path());
        match opened {
            Ok(file) => return Ok((candidate, file)),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
            Err(err) => return Err(io_error(&candidate, err)),
        }
    }
    Err(RuneError::new(
        ErrorCode::AlreadyExists,
        format!("could not allocate a staging file in `{directory}`"),
    ))
}

/// Builds a staging name that no other mutation in this process will pick.
fn stage_name(directory: &Utf8Path) -> Utf8PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let name = format!("{STAGE_PREFIX}{:x}-{nanos:x}-{sequence:x}", process_id());
    directory.join(name)
}

/// Removes what a process that is gone had staged in a folder and never put in its
/// place. `git add -A` would take it along.
pub fn clear_staged(directory: &Utf8Path, process: u32) {
    let left = format!("{STAGE_PREFIX}{process:x}-");
    for entry in std::fs::read_dir(directory).into_iter().flatten().flatten() {
        if entry.file_name().to_string_lossy().starts_with(&left) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Returns this process's identifier, or zero where there are no processes.
///
/// WebAssembly has no process to name and the standard library panics when
/// asked for one. The counter and the clock still keep names apart there, and
/// only one module writes to its filesystem.
fn process_id() -> u32 {
    #[cfg(target_family = "wasm")]
    {
        0
    }
    #[cfg(not(target_family = "wasm"))]
    {
        std::process::id()
    }
}

/// Flushes the directory entry so the rename survives a crash.
fn sync_directory(directory: &Utf8Path) {
    // The rename is already committed, so a failed flush would only widen the
    // crash window and must not be reported as a failed mutation.
    #[cfg(unix)]
    if let Ok(handle) = File::open(directory.as_std_path()) {
        let _ = handle.sync_all();
    }
    #[cfg(not(unix))]
    let _ = directory;
}

/// The changed region of two texts, in bytes and in lines.
struct ChangedRegion {
    before: Range<usize>,
    after: Range<usize>,
    span: ChangeSpan,
}

/// Locates the changed region of two texts.
///
/// The comparison is over raw bytes, terminator included, so a line that only
/// changed its terminator counts as changed. The span is taken from the
/// resulting text because that is what the caller shows.
fn changed_region(before: &str, after: &str) -> Option<ChangedRegion> {
    if before == after {
        return None;
    }
    let max = before.len().min(after.len());
    let mut prefix = 0usize;
    while prefix < max && before.as_bytes().get(prefix) == after.as_bytes().get(prefix) {
        prefix = prefix.saturating_add(1);
    }
    let mut suffix = 0usize;
    while suffix < max.saturating_sub(prefix) {
        let left = before
            .as_bytes()
            .get(before.len().saturating_sub(1).saturating_sub(suffix));
        let right = after
            .as_bytes()
            .get(after.len().saturating_sub(1).saturating_sub(suffix));
        if left != right || left.is_none() {
            break;
        }
        suffix = suffix.saturating_add(1);
    }
    let before_range =
        floor_boundary(before, prefix)..ceil_boundary(before, before.len().saturating_sub(suffix));
    let after_range =
        floor_boundary(after, prefix)..ceil_boundary(after, after.len().saturating_sub(suffix));
    let start_line = terminators_in(&after[..after_range.start]).saturating_add(1);
    let after_lines = fragment_lines(&after[after_range.clone()]);
    let last_line = if after_lines == 0 {
        start_line
    } else {
        start_line.saturating_add(after_lines).saturating_sub(1)
    };
    Some(ChangedRegion {
        before: before_range,
        after: after_range,
        span: ChangeSpan {
            first_line: start_line,
            last_line,
        },
    })
}

/// Renders a bounded preview of the changed region.
fn preview_of(before: &str, after: &str, region: Option<&ChangedRegion>) -> Preview {
    let Some(region) = region else {
        return Preview::default();
    };
    let removed = &before[region.before.clone()];
    let added = &after[region.after.clone()];
    let (removed_cap, added_cap) = if removed.is_empty() {
        (0, PREVIEW_LINES)
    } else if added.is_empty() {
        (PREVIEW_LINES, 0)
    } else {
        (PREVIEW_HALF, PREVIEW_LINES.saturating_sub(PREVIEW_HALF))
    };
    let mut text = String::new();
    // A cut line is as much of an omission as a dropped one, so both mark the
    // preview truncated.
    let mut truncated = false;
    let complete = render_side(&mut text, '-', removed, removed_cap, &mut truncated)
        && render_side(&mut text, '+', added, added_cap, &mut truncated);
    if complete {
        return Preview { text, truncated };
    }
    let cut = floor_boundary(&text, PREVIEW_BYTES);
    text.truncate(cut);
    Preview {
        text,
        truncated: true,
    }
}

/// Appends up to `cap` lines, reporting whether every line fit.
fn render_side(
    text: &mut String,
    marker: char,
    body: &str,
    cap: usize,
    truncated: &mut bool,
) -> bool {
    if body.is_empty() {
        return true;
    }
    let mut lines = body.split_inclusive('\n');
    let mut kept = 0usize;
    while kept < cap {
        let Some(line) = lines.next() else {
            return true;
        };
        if !push_line(text, marker, line, truncated) {
            return false;
        }
        kept = kept.saturating_add(1);
    }
    lines.next().is_none()
}

/// Appends one marked line, reporting false once the byte budget is spent.
fn push_line(text: &mut String, marker: char, line: &str, truncated: &mut bool) -> bool {
    if text.len() >= PREVIEW_BYTES {
        return false;
    }
    let body = line.strip_suffix('\n').unwrap_or(line);
    let body = body.strip_suffix('\r').unwrap_or(body);
    if !text.is_empty() {
        text.push('\n');
    }
    text.push(marker);
    text.push(' ');
    let clipped = truncate_chars(body, PREVIEW_LINE_CHARS);
    if clipped.len() < body.len() {
        *truncated = true;
    }
    text.push_str(clipped);
    true
}

/// Moves an offset back to a character boundary.
///
/// Two texts can differ inside one multi-byte character, and every offset used
/// for slicing has to fall on a boundary.
fn floor_boundary(text: &str, offset: usize) -> usize {
    let mut index = offset.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index = index.saturating_sub(1);
    }
    index
}

/// Moves an offset forward to a character boundary.
fn ceil_boundary(text: &str, offset: usize) -> usize {
    let mut index = offset.min(text.len());
    while index < text.len() && !text.is_char_boundary(index) {
        index = index.saturating_add(1);
    }
    index
}

/// Counts the line terminators in a fragment.
///
/// A line ends at a line feed, or at a carriage return that does not begin a
/// CRLF pair. Counting lone carriage returns is what makes the reported range
/// honest for a file that uses them as its line ending.
fn terminators_in(text: &str) -> usize {
    let bytes = text.as_bytes();
    let mut count = 0usize;
    for (index, byte) in bytes.iter().enumerate() {
        match byte {
            b'\n' => count = count.saturating_add(1),
            b'\r' if bytes.get(index.saturating_add(1)) != Some(&b'\n') => {
                count = count.saturating_add(1);
            }
            _ => {}
        }
    }
    count
}

/// Returns true when the fragment ends on a line terminator.
fn ends_with_terminator(text: &str) -> bool {
    text.ends_with('\n') || text.ends_with('\r')
}

/// Counts the lines a fragment covers, terminator included.
///
/// A fragment that ends on a terminator closes a line rather than opening an
/// empty one, which is what makes a replaced line report one line.
fn fragment_lines(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let closed = terminators_in(text);
    if ends_with_terminator(text) {
        closed
    } else {
        closed.saturating_add(1)
    }
}

/// Keeps at most `max` characters.
fn truncate_chars(text: &str, max: usize) -> &str {
    match text.char_indices().nth(max) {
        Some((index, _)) => &text[..index],
        None => text,
    }
}

/// Hashes bytes with SHA-256.
fn hash_of(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

/// A mutation whose target is no longer the file that was read.
fn stale(path: &Utf8Path) -> RuneError {
    RuneError::new(
        ErrorCode::StalePreimage,
        format!("`{path}` changed after it was read"),
    )
    .with_invariant("preimage_unchanged")
    .with_hint("read the file again and retry the change")
}

/// The error for an `old_string` no tier matched.
///
/// The first rule that applies decides: `new_string` already in the file
/// says the change is applied; otherwise, when quoting is allowed, the
/// closest lines are shown numbered so the next attempt can copy them;
/// otherwise the advice is to read the file again.
fn not_found(path: &Utf8Path, content: &str, old: &str, new: &str, quote: bool) -> RuneError {
    const APPLIED: &str = "if the change is already applied, do not retry this edit";
    let missing = format!("`old_string` was not found in `{path}`");
    if let Some((first, last)) = crate::matching::already_applied(content, new) {
        let lines = if first == last {
            format!("at line {first}")
        } else {
            format!("at lines {first}-{last}")
        };
        return RuneError::new(
            ErrorCode::NotFound,
            format!("{missing}, and `new_string` is already there {lines}"),
        )
        .with_hint(APPLIED);
    }
    if quote && let Some(closest) = crate::matching::closest_lines(content, old) {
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
            .with_hint(format!("copy the exact text from these lines; {APPLIED}"));
    }
    RuneError::new(ErrorCode::NotFound, missing).with_hint(format!(
        "read the file again to see its current contents; {APPLIED}"
    ))
}

/// The text to replace appears more than once and no selector was given.
fn ambiguous(path: &Utf8Path, content: &str, spans: &[Range<usize>], quote: bool) -> RuneError {
    const LISTED: usize = 5;
    let count = spans.len();
    let places: Vec<String> = spans
        .iter()
        .take(LISTED)
        .map(|span| {
            let before = &content[..span.start.min(content.len())];
            let line = before.matches('\n').count().saturating_add(1);
            if !quote {
                return format!("line {line}");
            }
            if line == 1 {
                return format!("line {line} (first line)");
            }
            // The text before the start of the match's line, without the one
            // newline that ends the previous line.
            let line_start = before.rfind('\n').map_or(0, |at| at.saturating_add(1));
            let earlier = &before[..line_start];
            let previous = earlier
                .strip_suffix('\n')
                .unwrap_or(earlier)
                .rsplit('\n')
                .next()
                .unwrap_or("")
                .trim();
            if previous.is_empty() {
                return format!("line {line} (after a blank line)");
            }
            let shown = if previous.chars().count() > 80 {
                format!("{}...", previous.chars().take(80).collect::<String>())
            } else {
                previous.to_owned()
            };
            format!("line {line} (after `{shown}`)")
        })
        .collect();
    let mut message = format!(
        "the requested text occurs {count} times in `{path}`: {}",
        places.join(", ")
    );
    if count > LISTED {
        let _ = write!(message, ", and {} more", count.saturating_sub(LISTED));
    }
    RuneError::new(ErrorCode::AmbiguousMatch, message)
        .with_observed(count.to_string())
        .with_hint(
            "pass `occurrence` to pick one, add more surrounding text, or pass `replace_all`",
        )
}

/// The requested occurrence does not exist in the target.
fn index_out_of_range(path: &Utf8Path, index: usize, count: usize) -> RuneError {
    RuneError::invalid_field(
        "occurrence",
        format!("{index} is outside the {count} occurrences in `{path}`"),
    )
    .with_observed(count.to_string())
    .with_hint("pass an index of 1 or more and at most the occurrence count")
}

/// The target is not a text file, so a text mutation cannot describe it.
fn not_text(path: &Utf8Path) -> RuneError {
    RuneError::new(
        ErrorCode::InvalidState,
        format!("`{path}` is not a text file"),
    )
    .with_invariant("preimage_is_text")
    .with_hint("this tool changes text files; use a command for binary content")
}

/// The bytes that were read before a mutation.
struct Snapshot {
    identity: FileIdentity,
    hash: [u8; 32],
    permissions: Permissions,
    bytes: Vec<u8>,
}

/// Removes a staging file whose rename never happened.
struct StageGuard {
    path: Option<Utf8PathBuf>,
}

impl StageGuard {
    fn new(path: Utf8PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for StageGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            // The mutation already failed, so a failed cleanup must not replace
            // the error the caller needs to see.
            let _ = std::fs::remove_file(path.as_std_path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_changes_count_only_the_lines_that_differ() {
        let before = "a\nb\nc\nd\n";
        assert_eq!(
            line_changes(before, "a\nB\nc\nd\n"),
            LineChanges {
                removed: 1,
                added: 1
            }
        );
        assert_eq!(
            line_changes(before, "a\nb\nx\ny\nc\nd\n"),
            LineChanges {
                removed: 0,
                added: 2
            }
        );
        assert_eq!(
            line_changes(before, "a\nd\n"),
            LineChanges {
                removed: 2,
                added: 0
            }
        );
        assert_eq!(
            line_changes("", "one\ntwo"),
            LineChanges {
                removed: 0,
                added: 2
            }
        );
        assert_eq!(line_changes(before, before), LineChanges::default());
    }

    #[test]
    fn lines_between_two_changes_are_not_changed() {
        let numbered = |change: &dyn Fn(usize) -> Option<String>| -> String {
            (0..3_000).filter_map(change).collect()
        };
        let line = |n: usize| Some(format!("line {n}\n"));
        let before = numbered(&line);
        for (after, removed, added) in [
            (
                numbered(&|n| match n {
                    10 | 2_900 => Some(format!("new {n}\n")),
                    n => line(n),
                }),
                2,
                2,
            ),
            (
                numbered(&|n| line(n).filter(|_| n != 5 && n != 2_000)),
                2,
                0,
            ),
            (
                numbered(&|n| match n {
                    5 | 2_000 => Some(format!("one\ntwo\nline {n}\n")),
                    n => line(n),
                }),
                0,
                4,
            ),
            // So little in common that nobody reads it as single changes.
            (numbered(&|n| Some(format!("other {n}\n"))), 3_000, 3_000),
        ] {
            assert_eq!(
                line_changes(&before, &after),
                LineChanges { removed, added }
            );
            let back = line_changes(&after, &before);
            assert_eq!((back.removed, back.added), (added, removed));
        }
        // Against the slow way, on every small pair.
        let texts: Vec<Vec<&str>> = (0..3_usize.pow(5))
            .map(|number| {
                (0..5)
                    .map(|place| ["a\n", "b\n", ""][number / 3_usize.pow(place) % 3])
                    .filter(|line| !line.is_empty())
                    .collect()
            })
            .collect();
        for old in texts.iter().step_by(3) {
            for new in &texts {
                let mut common = vec![vec![0_usize; new.len() + 1]; old.len() + 1];
                for (i, left) in old.iter().enumerate() {
                    for (j, right) in new.iter().enumerate() {
                        common[i + 1][j + 1] = if left == right {
                            common[i][j] + 1
                        } else {
                            common[i][j + 1].max(common[i + 1][j])
                        };
                    }
                }
                let kept = common[old.len()][new.len()];
                let expected = LineChanges {
                    removed: old.len() - kept,
                    added: new.len() - kept,
                };
                assert_eq!(
                    line_changes(&old.concat(), &new.concat()),
                    expected,
                    "{old:?} {new:?}"
                );
            }
        }
    }

    fn dir() -> tempfile::TempDir {
        tempfile::TempDir::new().expect("temp dir")
    }

    fn file_in(dir: &tempfile::TempDir, name: &str) -> Utf8PathBuf {
        Utf8PathBuf::from_path_buf(dir.path().join(name)).expect("utf8 path")
    }

    fn staging_files(dir: &tempfile::TempDir) -> Vec<String> {
        std::fs::read_dir(dir.path())
            .expect("read dir")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .filter(|name| name.starts_with(STAGE_PREFIX))
            .collect()
    }

    #[test]
    fn an_unsupported_filesystem_operation_is_a_refusal_with_its_cause_and_path() {
        use std::error::Error as _;

        let path = Utf8Path::new("fixture.txt");
        let err = io_error(
            path,
            std::io::Error::new(ErrorKind::Unsupported, "unavailable"),
        );
        assert_eq!(err.code(), ErrorCode::Unsupported);
        assert!(err.message().contains(path.as_str()));
        assert_eq!(err.detail().observed.as_deref(), Some("unavailable"));
        let source = err
            .source()
            .expect("filesystem cause")
            .downcast_ref::<std::io::Error>()
            .expect("typed filesystem cause");
        assert_eq!(source.kind(), ErrorKind::Unsupported);
    }

    #[test]
    fn a_filesystem_io_failure_retains_its_cause_and_path() {
        use std::error::Error as _;

        let path = Utf8Path::new("fixture.txt");
        let err = io_error(path, std::io::Error::other("fixture disk failure"));
        assert_eq!(err.code(), ErrorCode::IoFailure);
        assert_eq!(err.code().as_str(), "io_failure");
        assert!(err.message().contains(path.as_str()));
        assert_eq!(
            err.detail().observed.as_deref(),
            Some("fixture disk failure")
        );
        let source = err
            .source()
            .expect("filesystem cause")
            .downcast_ref::<std::io::Error>()
            .expect("typed filesystem cause");
        assert_eq!(source.kind(), ErrorKind::Other);
        assert_eq!(source.to_string(), "fixture disk failure");
    }

    #[test]
    fn a_write_creates_a_missing_file() {
        let dir = dir();
        let path = file_in(&dir, "new.txt");
        let prepared = prepare(&path, "hello\n").expect("prepare");
        assert!(prepared.creates_file());
        assert_eq!(prepared.preimage_len(), 0);
        assert_eq!(
            prepared.span(),
            Some(ChangeSpan {
                first_line: 1,
                last_line: 1
            })
        );
        let applied = apply(prepared).expect("apply");
        assert!(applied.created());
        assert_eq!(applied.byte_delta(), 6);
        assert_eq!(std::fs::read(&path).expect("read"), b"hello\n");
        assert!(staging_files(&dir).is_empty());
    }

    #[test]
    fn a_write_creates_missing_parent_directories() {
        let dir = dir();
        let path = file_in(&dir, "nested/deeper/new.txt");
        let applied = apply(prepare(&path, "x").expect("prepare")).expect("apply");
        assert!(applied.created());
        assert_eq!(std::fs::read(&path).expect("read"), b"x");
    }

    #[test]
    fn a_write_replaces_an_existing_file_and_reports_the_delta() {
        let dir = dir();
        let path = file_in(&dir, "note.txt");
        std::fs::write(&path, "one\ntwo\n").expect("seed");
        let prepared = prepare(&path, "one\ntwo\nthree\n").expect("prepare");
        assert!(!prepared.creates_file());
        assert_eq!(prepared.preimage_len(), 8);
        assert_eq!(
            prepared.span(),
            Some(ChangeSpan {
                first_line: 3,
                last_line: 3
            })
        );
        let applied = apply(prepared).expect("apply");
        assert_eq!(applied.byte_delta(), 6);
        assert_eq!(applied.bytes_before(), 8);
        assert_eq!(applied.bytes_after(), 14);
        assert!(staging_files(&dir).is_empty());
    }

    #[test]
    fn a_changed_file_is_refused_and_left_alone() {
        let dir = dir();
        let path = file_in(&dir, "note.txt");
        std::fs::write(&path, "one\n").expect("seed");
        let prepared = prepare(&path, "two\n").expect("prepare");
        std::fs::write(&path, "changed elsewhere\n").expect("interfere");

        let err = apply(prepared).expect_err("stale");
        assert_eq!(err.code(), ErrorCode::StalePreimage);
        assert!(err.message().contains("note.txt"), "{}", err.message());
        assert_eq!(std::fs::read(&path).expect("read"), b"changed elsewhere\n");
        assert!(staging_files(&dir).is_empty());
    }

    #[test]
    fn a_replacement_carrying_identical_bytes_is_refused() {
        let dir = dir();
        let path = file_in(&dir, "swap.txt");
        std::fs::write(&path, "same\n").expect("seed");
        let prepared = prepare(&path, "same\n").expect("prepare");

        let other = file_in(&dir, "other.txt");
        std::fs::write(&other, "same\n").expect("seed");
        std::fs::rename(&other, &path).expect("swap");

        let err = apply(prepared).expect_err("stale");
        assert_eq!(err.code(), ErrorCode::StalePreimage);
        assert_eq!(std::fs::read(&path).expect("read"), b"same\n");
        assert!(staging_files(&dir).is_empty());
    }

    #[test]
    fn a_prepared_creation_is_refused_when_the_file_appears() {
        let dir = dir();
        let path = file_in(&dir, "race.txt");
        let prepared = prepare(&path, "mine\n").expect("prepare");
        std::fs::write(&path, "theirs\n").expect("interfere");
        let err = apply(prepared).expect_err("stale");
        assert_eq!(err.code(), ErrorCode::StalePreimage);
        assert_eq!(std::fs::read(&path).expect("read"), b"theirs\n");
        assert!(staging_files(&dir).is_empty());
    }

    #[test]
    fn crlf_content_round_trips_without_normalization() {
        let dir = dir();
        let path = file_in(&dir, "crlf.txt");
        std::fs::write(&path, "alpha\r\nbeta\r\n").expect("seed");
        let prepared = prepare(&path, "alpha\r\nBETA\r\ngamma\r\n").expect("prepare");
        apply(prepared).expect("apply");
        assert_eq!(
            std::fs::read(&path).expect("read"),
            b"alpha\r\nBETA\r\ngamma\r\n"
        );
    }

    #[test]
    fn a_lone_carriage_return_survives_a_write() {
        let dir = dir();
        let path = file_in(&dir, "cr.txt");
        std::fs::write(&path, "alpha\rbeta\rgamma").expect("seed");
        let prepared = prepare(&path, "alpha\rBETA\rgamma").expect("prepare");
        apply(prepared).expect("apply");
        assert_eq!(std::fs::read(&path).expect("read"), b"alpha\rBETA\rgamma");
    }

    #[test]
    fn an_edit_preserves_every_byte_it_did_not_match() {
        let dir = dir();
        let path = file_in(&dir, "crlf.txt");
        std::fs::write(&path, "alpha\r\nbeta\r\ngamma\r\n").expect("seed");
        let prepared = prepare_edit(&path, "beta", "BETA", Occurrence::Unique).expect("prepare");
        assert_eq!(
            prepared.span(),
            Some(ChangeSpan {
                first_line: 2,
                last_line: 2
            })
        );
        let applied = apply(prepared).expect("apply");
        assert_eq!(applied.replacements(), 1);
        assert_eq!(
            std::fs::read(&path).expect("read"),
            b"alpha\r\nBETA\r\ngamma\r\n"
        );
    }

    /// Seeds a file, runs one unique edit and returns the result and the tiers.
    fn edited(body: &str, old: &str, new: &str) -> (String, Vec<crate::matching::Tier>) {
        let dir = dir();
        let path = file_in(&dir, "file.txt");
        std::fs::write(&path, body).expect("seed");
        let applied = apply(prepare_edit(&path, old, new, Occurrence::Unique).expect("prepare"))
            .expect("apply");
        (
            std::fs::read_to_string(&path).expect("read"),
            applied.relaxed().to_vec(),
        )
    }

    #[test]
    fn a_crlf_file_matches_an_lf_search_at_the_line_endings_tier() {
        let (after, relaxed) = edited("one\r\ntwo\r\nthree\r\n", "one\ntwo", "ONE\nTWO");
        assert_eq!(after, "ONE\r\nTWO\r\nthree\r\n");
        assert_eq!(relaxed, [crate::matching::Tier::LineEndings]);
    }

    #[test]
    fn untouched_lines_keep_their_own_terminators_in_a_mixed_file() {
        let (after, _) = edited("one\ntwo\r\nthree\rfour\n", "two", "TWO");
        assert_eq!(after, "one\nTWO\r\nthree\rfour\n");
    }

    #[test]
    fn an_lf_edit_of_a_crlf_file_writes_crlf_lines() {
        let (after, relaxed) = edited("a\r\nb\r\nc\r\nd\r\n", "b\nc", "b\nx\nc");
        assert_eq!(after, "a\r\nb\r\nx\r\nc\r\nd\r\n");
        assert_eq!(relaxed, [crate::matching::Tier::LineEndings]);
        let (after, relaxed) = edited("foo\r\nend\r\n", "foo", "foo\nbar");
        assert_eq!(after, "foo\r\nbar\r\nend\r\n");
        assert!(relaxed.is_empty());
    }

    #[test]
    fn inserted_lines_take_the_terminator_of_the_first_matched_line() {
        let body = "first\nsecond\r\n";
        let (after, _) = edited(body, "second", "second\nmore");
        assert_eq!(after, "first\nsecond\r\nmore\r\n");
        let (after, _) = edited(body, "first", "first\nmore");
        assert_eq!(after, "first\nmore\nsecond\r\n");
        // A last line without a terminator takes the one before it.
        let (after, _) = edited("one\r\ntail", "tail", "tail\nend");
        assert_eq!(after, "one\r\ntail\r\nend");
    }

    #[test]
    fn every_replaced_occurrence_takes_its_own_line_ending() {
        let dir = dir();
        let path = file_in(&dir, "file.txt");
        std::fs::write(&path, "x\nx\r\n").expect("seed");
        apply(prepare_edit(&path, "x", "y\nz", Occurrence::All).expect("prepare")).expect("apply");
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            "y\nz\ny\r\nz\r\n"
        );
    }

    #[test]
    fn a_replacement_carrying_carriage_returns_is_written_verbatim() {
        let (after, _) = edited("one\ntwo\n", "one", "one\r\nhalf");
        assert_eq!(after, "one\r\nhalf\ntwo\n");
        let (after, _) = edited("one\r\ntwo\r\n", "one", "one\nhalf\r\nmore");
        assert_eq!(after, "one\nhalf\r\nmore\r\ntwo\r\n");
    }

    #[test]
    fn an_edit_that_changes_only_carriage_returns_applies_exactly() {
        let (after, relaxed) = edited("x\r\na\r\nb\r\ny\r\n", "a\r\nb", "a\nb");
        assert_eq!(after, "x\r\na\nb\r\ny\r\n");
        assert!(relaxed.is_empty());
        // Without an exact match it is a miss, not a line-endings match.
        let dir = dir();
        let path = file_in(&dir, "file.txt");
        std::fs::write(&path, "a\r\nb\r\n").expect("seed");
        let err =
            prepare_edit(&path, "a\nb", "a\r\nb", Occurrence::Unique).expect_err("no exact match");
        assert_eq!(err.code(), ErrorCode::NotFound);
    }

    #[test]
    fn a_bom_survives_an_edit_of_the_first_line() {
        let body = "\u{FEFF}fn main() {   \n    run();\n}\n";
        let (after, relaxed) = edited(body, "fn main() {\n    run();", "fn main() {\n    go();");
        // The first line is not one the edit changes, so it keeps its spaces.
        assert_eq!(after, "\u{FEFF}fn main() {   \n    go();\n}\n");
        assert_eq!(relaxed, [crate::matching::Tier::TrailingWhitespace]);
        let (after, relaxed) = edited(
            body,
            "  fn main() {\n      run();",
            "  fn start() {\n      go();",
        );
        assert_eq!(after, "\u{FEFF}fn start() {\n    go();\n}\n");
        assert_eq!(relaxed, [crate::matching::Tier::Indentation]);
    }

    #[test]
    fn curly_quotes_dashes_and_no_break_spaces_match_at_the_punctuation_tier() {
        let body = "say \u{201C}don\u{2019}t\u{201D} \u{2014} now\u{00A0}please\n";
        let (after, relaxed) = edited(body, "\"don't\" - now please", "quiet");
        assert_eq!(after, "say quiet\n");
        assert_eq!(relaxed, [crate::matching::Tier::Punctuation]);
    }

    #[test]
    fn text_outside_a_folded_match_keeps_its_original_characters() {
        let body = "\u{2018}a\u{2019} it\u{2019}s \u{201C}b\u{201D}";
        let (after, _) = edited(body, "it's", "it is");
        assert_eq!(after, "\u{2018}a\u{2019} it is \u{201C}b\u{201D}");
    }

    #[test]
    fn an_edit_in_another_spelling_changes_the_file_as_one_in_its_own() {
        type Spelled<'a> = &'a dyn Fn(&str) -> String;
        const LF: &str = "def f(x):\n\tif x:\n\t\ty = \"one\"\n\t\tw = 'it'\n\treturn y\n";
        let curl = |text: &str| {
            let mut open = false;
            text.chars()
                .map(|character| match character {
                    '"' | '\'' => {
                        open = !open;
                        match (character, open) {
                            ('"', true) => '\u{201C}',
                            ('"', false) => '\u{201D}',
                            (_, true) => '\u{2018}',
                            (_, false) => '\u{2019}',
                        }
                    }
                    other => other,
                })
                .collect::<String>()
        };
        let same = |text: &str| text.to_owned();
        let crlf = |text: &str| text.replace('\n', "\r\n");
        let spaces = |text: &str| text.replace('\t', "    ");
        let narrow = |text: &str| text.replace('\t', "  ");
        let all = |text: &str| crlf(&spaces(&curl(text)));
        // How the file is spelled, and how the edit spells the same text.
        let spellings: [(Spelled<'_>, Spelled<'_>); 9] = [
            (&same, &curl),
            (&same, &crlf),
            (&same, &spaces),
            (&same, &narrow),
            (&same, &all),
            (&curl, &same),
            (&crlf, &same),
            (&spaces, &same),
            (&all, &same),
        ];
        let block = "\tif x:\n\t\ty = \"one\"\n\t\tw = 'it'\n";
        for (at, (file, edit)) in spellings.iter().enumerate() {
            for new in [
                // A word, a line more, one less, a level further in, and out.
                block.replace("one", "two"),
                block.replace("\t\tw", "\t\tv = \"new\"\n\t\tw"),
                block.replace("\t\tw = 'it'\n", ""),
                block.replace("\t\tw = 'it'\n", "\t\tif y:\n\t\t\tw = 'at'\n\tv = 'z'\n"),
            ] {
                let (after, relaxed) = edited(&file(LF), &edit(block), &edit(&new));
                // A line that takes nobody's place keeps the plain quotes it came with:
                // it may be code beside a comment with curly ones.
                let expected: String = file(&LF.replace(block, &new))
                    .split_inclusive('\n')
                    .map(|line| {
                        if ["new", "at\u{2019}", "z\u{2019}"]
                            .iter()
                            .any(|word| line.contains(word))
                        {
                            line.replace(['\u{201C}', '\u{201D}'], "\"")
                                .replace(['\u{2018}', '\u{2019}'], "'")
                        } else {
                            line.to_owned()
                        }
                    })
                    .collect();
                assert_eq!(after, expected, "spelling {at}");
                assert_eq!(relaxed.len(), 1, "spelling {at}");
                // Found as it stands, the text is written as it was given.
                let (after, relaxed) = edited(LF, block, &edit(&new));
                assert_eq!(after, LF.replace(block, &edit(&new)), "spelling {at}");
                assert!(relaxed.is_empty());
            }
        }
    }

    #[test]
    fn a_line_of_a_mixed_file_keeps_its_own_terminator_in_a_levelled_edit() {
        let (after, _) = edited("a\nb\r\nc\nd\r\n", "a\nb\nc\nd", "a\nB\nc\nD");
        assert_eq!(after, "a\nB\r\nc\nD\r\n");
    }

    #[test]
    fn the_replacement_is_written_without_folding() {
        let (after, _) = edited("it\u{2019}s\n", "it's", "it\u{2019}s fine");
        assert_eq!(after, "it\u{2019}s fine\n");
    }

    #[test]
    fn replace_all_and_occurrence_use_only_the_first_three_tiers() {
        let dir = dir();
        let path = file_in(&dir, "quotes.txt");
        std::fs::write(&path, "\u{201C}a\u{201D} \u{201C}b\u{201D}\n").expect("seed");
        let applied = apply(prepare_edit(&path, "\"", "'", Occurrence::All).expect("prepare"))
            .expect("apply");
        assert_eq!(applied.replacements(), 4);
        assert_eq!(applied.relaxed(), [crate::matching::Tier::Punctuation]);
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "'a' 'b'\n");
        let applied = apply(prepare_edit(&path, "b", "c", Occurrence::Index(1)).expect("prepare"))
            .expect("apply");
        assert!(applied.relaxed().is_empty());
    }

    #[test]
    fn a_trailing_whitespace_match_replaces_the_spaces_on_the_line() {
        // Without the newline the search is an exact substring of the line
        // and matches at the exact tier; with it, only the line tier matches.
        let (after, relaxed) = edited(
            "fn f() {\n    let x = 1;   \n}\n",
            "    let x = 1;\n",
            "    let x = 2;\n",
        );
        assert_eq!(after, "fn f() {\n    let x = 2;\n}\n");
        assert_eq!(relaxed, [crate::matching::Tier::TrailingWhitespace]);
    }

    #[test]
    fn tabs_in_the_file_replace_spaces_in_the_replacement() {
        let (after, relaxed) = edited(
            "fn f() {\n\tlet x = 1;\n}\n",
            "    let x = 1;\n",
            "    let x = 2;\n    let y = 3;\n",
        );
        assert_eq!(after, "fn f() {\n\tlet x = 2;\n\tlet y = 3;\n}\n");
        assert_eq!(relaxed, [crate::matching::Tier::Indentation]);
    }

    #[test]
    fn an_outdented_replacement_is_not_matched_by_indentation() {
        let dir = dir();
        let path = file_in(&dir, "outdent.txt");
        std::fs::write(
            &path,
            "fn f() {\n        let x = 1;\n        let y = 2;\n}\n",
        )
        .expect("seed");
        let err = prepare_edit(
            &path,
            "    let x = 1;\n    let y = 2;\n",
            "    let x = 3;\n}\n",
            Occurrence::Unique,
        )
        .expect_err("gives up");
        assert_eq!(err.code(), ErrorCode::NotFound, "{}", err.message());
    }

    /// The error a unique edit of `body` with `old` and `new` reports.
    fn missed(body: &str, old: &str, new: &str, quote: bool) -> RuneError {
        let dir = dir();
        let path = file_in(&dir, "miss.rs");
        std::fs::write(&path, body).expect("seed");
        prepare_edits_with(
            &path,
            &[LiteralEdit {
                old,
                new,
                occurrence: Occurrence::Unique,
            }],
            quote,
        )
        .expect_err("a miss")
    }

    #[test]
    fn a_miss_on_an_applied_change_says_so() {
        let body = "fn main() {\n    let total = compute(a, b);\n}\n";
        let err = missed(
            body,
            "    let sum = add(a, b);\n",
            "    let total = compute(a, b);\n",
            false,
        );
        assert_eq!(err.code(), ErrorCode::NotFound);
        assert!(
            err.message()
                .ends_with("and `new_string` is already there at line 2"),
            "{}",
            err.message()
        );
        assert_eq!(
            err.hint(),
            Some("if the change is already applied, do not retry this edit")
        );
    }

    #[test]
    fn a_miss_quotes_the_closest_lines() {
        let body = "fn main() {\n    let x = compute(1);\n    println!(\"{x}\");\n}\n";
        let err = missed(
            body,
            "    let x = compute(2);\n    println!(\"{x}\");\n",
            "    let x = 3;\n",
            true,
        );
        assert!(
            err.message()
                .contains("The closest text is lines 2-3:\n     2\t    let x = compute(1);"),
            "{}",
            err.message()
        );
        assert!(
            err.hint()
                .is_some_and(|hint| hint.starts_with("copy the exact text"))
        );
    }

    #[test]
    fn a_miss_without_quote_permission_quotes_nothing() {
        let body = "fn main() {\n    let secret = compute(1);\n    println!(\"{secret}\");\n}\n";
        let err = missed(
            body,
            "    let secret = compute(2);\n    println!(\"{secret}\");\n",
            "    let x = 3;\n",
            false,
        );
        let text = format!("{} {}", err.message(), err.hint().unwrap_or(""));
        for line in body.lines().filter(|line| !line.trim().is_empty()) {
            assert!(!text.contains(line.trim()), "quoted {line:?}: {text}");
        }
        assert!(
            err.hint()
                .is_some_and(|hint| hint.starts_with("read the file again"))
        );
    }

    #[test]
    fn an_ambiguous_match_lists_the_first_five_lines() {
        let mut body = String::from("x();\n");
        for index in 0..6 {
            let _ = write!(body, "fn f{index}() {{\nx();\n\nx();\n");
        }
        let err = missed(&body, "x();", "y();", true);
        assert_eq!(err.code(), ErrorCode::AmbiguousMatch);
        assert_eq!(err.detail().observed.as_deref(), Some("13"));
        assert!(
            err.message()
                .starts_with("the requested text occurs 13 times in `"),
            "{}",
            err.message()
        );
        assert!(
            err.message().ends_with(
                ": line 1 (first line), line 3 (after `fn f0() {`), line 5 (after a blank line), line 7 (after `fn f1() {`), line 9 (after a blank line), and 8 more"
            ),
            "{}",
            err.message()
        );
        let quiet = missed(&body, "x();", "y();", false);
        assert!(
            quiet.message().contains(": line 1, line 3, line 5"),
            "{}",
            quiet.message()
        );
    }

    #[test]
    fn a_folded_match_found_twice_is_ambiguous() {
        let dir = dir();
        let path = file_in(&dir, "twice.txt");
        std::fs::write(&path, "it\u{2019}s and it\u{2019}s\n").expect("seed");
        let err = prepare_edit(&path, "it's", "it is", Occurrence::Unique).expect_err("ambiguous");
        assert!(err.message().contains('2'), "{}", err.message());
    }

    fn literal<'a>(old: &'a str, new: &'a str) -> LiteralEdit<'a> {
        LiteralEdit {
            old,
            new,
            occurrence: Occurrence::Unique,
        }
    }

    #[test]
    fn multiple_hunks_prepare_one_postimage_without_writing_any_intermediate_content() {
        let dir = dir();
        let path = file_in(&dir, "two.txt");
        let original = "alpha\r\nbeta\rgamma\n";
        std::fs::write(&path, original).expect("seed");
        let prepared = prepare_edits(
            &path,
            &[literal("alpha", "ALPHA!"), literal("gamma", "GAMMA!")],
        )
        .expect("prepare");
        assert_eq!(prepared.preimage_hash(), &hash_of(original.as_bytes()));
        assert_eq!(prepared.replacements(), 2);
        assert_eq!(
            prepared.span(),
            Some(ChangeSpan {
                first_line: 1,
                last_line: 3
            })
        );
        assert!(prepared.preview().text.contains("ALPHA!"));
        assert!(prepared.preview().text.contains("GAMMA!"));
        assert_eq!(std::fs::read(&path).expect("read"), original.as_bytes());
        assert!(staging_files(&dir).is_empty());
        let applied = apply(prepared).expect("apply");
        assert_eq!(applied.replacements(), 2);
        assert_eq!(applied.byte_delta(), 2);
        assert_eq!(
            std::fs::read(&path).expect("read"),
            b"ALPHA!\r\nbeta\rGAMMA!\n"
        );
        assert!(staging_files(&dir).is_empty());
    }

    #[test]
    fn a_stale_batch_is_refused_without_overwriting_the_changed_file() {
        let dir = dir();
        let path = file_in(&dir, "two.txt");
        std::fs::write(&path, "alpha beta\n").expect("seed");
        let prepared = prepare_edits(&path, &[literal("alpha", "ALPHA"), literal("beta", "BETA")])
            .expect("prepare");
        std::fs::write(&path, "external change\n").expect("concurrent change");
        let err = apply(prepared).expect_err("stale snapshot");
        assert_eq!(err.code(), ErrorCode::StalePreimage);
        assert!(
            err.detail()
                .hint
                .as_deref()
                .expect("hint")
                .contains("read the file again")
        );
        assert_eq!(std::fs::read(&path).expect("read"), b"external change\n");
        assert!(staging_files(&dir).is_empty());
    }

    #[test]
    fn a_later_hunk_over_the_size_cap_leaves_the_preimage_untouched() {
        let dir = dir();
        let path = file_in(&dir, "two.txt");
        std::fs::write(&path, "alpha beta\n").expect("seed");
        let growth = "x".repeat(MAX_WRITE_BYTES);
        let err = prepare_edits(
            &path,
            &[literal("alpha", "ALPHA"), literal("beta", &growth)],
        )
        .expect_err("oversized batch");
        assert_eq!(err.code(), ErrorCode::TooLarge);
        assert!(
            err.detail()
                .hint
                .as_deref()
                .expect("hint")
                .contains("edits[1]")
        );
        assert_eq!(std::fs::read(&path).expect("read"), b"alpha beta\n");
        assert!(staging_files(&dir).is_empty());
    }

    #[test]
    fn batches_keep_the_combined_preimage_and_postimage_cap() {
        let dir = dir();
        let path = file_in(&dir, "large.txt");
        let original = format!("alpha beta {}", "x".repeat(MAX_WRITE_BYTES));
        std::fs::write(&path, &original).expect("seed");
        let err = prepare_edits(
            &path,
            &[
                literal(&original, "beta"),
                literal("beta", &"x".repeat(MAX_WRITE_BYTES)),
            ],
        )
        .expect_err("combined size");
        assert_eq!(err.code(), ErrorCode::TooLarge);
        assert!(
            err.detail()
                .hint
                .as_deref()
                .expect("hint")
                .contains("edits[1]")
        );
        assert_eq!(std::fs::read(&path).expect("read"), original.as_bytes());
        assert!(staging_files(&dir).is_empty());
    }

    #[test]
    fn batches_refuse_empty_and_excessive_hunk_lists() {
        let dir = dir();
        let path = file_in(&dir, "two.txt");
        std::fs::write(&path, "alpha beta\n").expect("seed");
        assert_eq!(
            prepare_edits(&path, &[]).expect_err("empty").code(),
            ErrorCode::InvalidField
        );
        let edits = vec![literal("alpha", "ALPHA"); MAX_EDIT_HUNKS + 1];
        assert_eq!(
            prepare_edits(&path, &edits).expect_err("too many").code(),
            ErrorCode::TooLarge
        );
        assert_eq!(std::fs::read(&path).expect("read"), b"alpha beta\n");
        assert!(staging_files(&dir).is_empty());
    }

    #[test]
    fn a_lone_carriage_return_file_keeps_its_ending() {
        let dir = dir();
        let path = file_in(&dir, "cr.txt");
        std::fs::write(&path, "alpha\rbeta\rgamma").expect("seed");
        let prepared = prepare_edit(&path, "beta", "BETA", Occurrence::Unique).expect("prepare");
        apply(prepared).expect("apply");
        assert_eq!(std::fs::read(&path).expect("read"), b"alpha\rBETA\rgamma");
    }

    #[test]
    fn replace_all_counts_every_occurrence() {
        let dir = dir();
        let path = file_in(&dir, "many.txt");
        std::fs::write(&path, "a b a b a\n").expect("seed");
        let prepared = prepare_edit(&path, "a", "x", Occurrence::All).expect("prepare");
        assert_eq!(prepared.replacements(), 3);
        let applied = apply(prepared).expect("apply");
        assert_eq!(applied.replacements(), 3);
        assert_eq!(std::fs::read(&path).expect("read"), b"x b x b x\n");
    }

    #[test]
    fn an_ambiguous_match_names_the_count() {
        let dir = dir();
        let path = file_in(&dir, "many.txt");
        std::fs::write(&path, "a b a b a\n").expect("seed");
        let err = prepare_edit(&path, "a", "x", Occurrence::Unique).expect_err("ambiguous");
        assert_eq!(err.code(), ErrorCode::AmbiguousMatch);
        assert!(err.message().contains('3'), "{}", err.message());
        assert_eq!(std::fs::read(&path).expect("read"), b"a b a b a\n");
    }

    #[test]
    fn a_single_match_needs_no_selector() {
        let dir = dir();
        let path = file_in(&dir, "one.txt");
        std::fs::write(&path, "a b c\n").expect("seed");
        let prepared = prepare_edit(&path, "b", "B", Occurrence::Unique).expect("prepare");
        apply(prepared).expect("apply");
        assert_eq!(std::fs::read(&path).expect("read"), b"a B c\n");
    }

    #[test]
    fn an_occurrence_outside_the_range_names_the_count() {
        let dir = dir();
        let path = file_in(&dir, "many.txt");
        std::fs::write(&path, "a b a\n").expect("seed");
        let err = prepare_edit(&path, "a", "x", Occurrence::Index(5)).expect_err("range");
        assert_eq!(err.code(), ErrorCode::InvalidField);
        assert!(err.message().contains('2'), "{}", err.message());
        assert_eq!(err.field(), Some("occurrence"));
        assert_eq!(std::fs::read(&path).expect("read"), b"a b a\n");
    }

    #[test]
    fn a_named_occurrence_replaces_only_that_one() {
        let dir = dir();
        let path = file_in(&dir, "many.txt");
        std::fs::write(&path, "a b a\n").expect("seed");
        let prepared = prepare_edit(&path, "a", "x", Occurrence::Index(2)).expect("prepare");
        apply(prepared).expect("apply");
        assert_eq!(std::fs::read(&path).expect("read"), b"a b x\n");
    }

    #[test]
    fn a_missing_match_is_refused() {
        let dir = dir();
        let path = file_in(&dir, "one.txt");
        std::fs::write(&path, "a b c\n").expect("seed");
        let err = prepare_edit(&path, "zzz", "x", Occurrence::Unique).expect_err("missing");
        assert_eq!(err.code(), ErrorCode::NotFound);
    }

    #[test]
    fn a_no_op_edit_is_refused() {
        let dir = dir();
        let path = file_in(&dir, "one.txt");
        std::fs::write(&path, "a b c\n").expect("seed");
        let err = prepare_edit(&path, "b", "b", Occurrence::Unique).expect_err("no op");
        assert_eq!(err.code(), ErrorCode::InvalidField);
        assert_eq!(err.field(), Some("new_string"));
    }

    #[test]
    fn an_empty_search_string_is_refused() {
        let dir = dir();
        let path = file_in(&dir, "one.txt");
        std::fs::write(&path, "a\n").expect("seed");
        let err = prepare_edit(&path, "", "x", Occurrence::All).expect_err("empty");
        assert_eq!(err.code(), ErrorCode::InvalidField);
        assert_eq!(err.field(), Some("old_string"));
    }

    #[test]
    fn editing_a_missing_file_is_refused() {
        let dir = dir();
        let path = file_in(&dir, "absent.txt");
        let err = prepare_edit(&path, "a", "b", Occurrence::Unique).expect_err("missing");
        assert_eq!(err.code(), ErrorCode::NotFound);
    }

    #[test]
    fn a_directory_target_is_refused() {
        let dir = dir();
        let path = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8");
        let err = prepare(&path, "x").expect_err("directory");
        assert_eq!(err.code(), ErrorCode::InvalidField);
    }

    #[test]
    fn content_over_the_per_write_cap_is_refused() {
        let dir = dir();
        let path = file_in(&dir, "big.txt");
        let content = "x".repeat(MAX_WRITE_BYTES.saturating_add(1));
        let err = prepare(&path, &content).expect_err("too large");
        assert_eq!(err.code(), ErrorCode::TooLarge);
        assert_eq!(err.field(), Some("content"));
        assert!(!path.exists());
    }

    #[test]
    fn a_write_pair_over_the_total_cap_is_refused() {
        let dir = dir();
        let path = file_in(&dir, "big.txt");
        std::fs::write(&path, "y".repeat(7 * 1024 * 1024)).expect("seed");
        let content = "x".repeat(2 * 1024 * 1024);
        let err = prepare(&path, &content).expect_err("too large");
        assert_eq!(err.code(), ErrorCode::TooLarge);
        assert_eq!(
            std::fs::metadata(&path).expect("meta").len(),
            7 * 1024 * 1024
        );
    }

    #[test]
    fn a_preimage_over_the_total_cap_is_refused() {
        let dir = dir();
        let path = file_in(&dir, "big.txt");
        std::fs::write(&path, "y".repeat(MAX_TOTAL_BYTES.saturating_add(1))).expect("seed");
        let err = prepare(&path, "x").expect_err("too large");
        assert_eq!(err.code(), ErrorCode::TooLarge);
    }

    #[test]
    fn the_preview_is_bounded_to_a_few_lines() {
        let dir = dir();
        let path = file_in(&dir, "big.txt");
        std::fs::write(&path, "a\nb\nc\n").expect("seed");
        let content = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n";
        let prepared = prepare(&path, content).expect("prepare");
        let preview = prepared.preview();
        assert!(preview.truncated, "{}", preview.text);
        assert!(
            preview.text.lines().count() <= PREVIEW_LINES,
            "{}",
            preview.text
        );
        assert!(preview.text.len() <= PREVIEW_BYTES);
    }

    #[test]
    fn a_preview_that_fits_is_not_marked_truncated() {
        let dir = dir();
        let path = file_in(&dir, "small.txt");
        std::fs::write(&path, "a\nb\n").expect("seed");
        let prepared = prepare(&path, "a\nB\n").expect("prepare");
        assert!(!prepared.preview().truncated);
        assert_eq!(prepared.preview().text, "- b\n+ B");
    }

    #[test]
    fn an_unchanged_write_reports_no_span() {
        let dir = dir();
        let path = file_in(&dir, "same.txt");
        std::fs::write(&path, "a\n").expect("seed");
        let prepared = prepare(&path, "a\n").expect("prepare");
        assert_eq!(prepared.span(), None);
        assert_eq!(prepared.preview().text, "");
    }

    #[test]
    fn a_deletion_collapses_the_span_onto_the_remaining_line() {
        let dir = dir();
        let path = file_in(&dir, "del.txt");
        std::fs::write(&path, "a\nb\nc\n").expect("seed");
        let prepared = prepare(&path, "a\nc\n").expect("prepare");
        assert_eq!(
            prepared.span(),
            Some(ChangeSpan {
                first_line: 2,
                last_line: 2
            })
        );
    }

    #[test]
    fn a_binary_preimage_is_refused() {
        let dir = dir();
        let path = file_in(&dir, "blob.bin");
        std::fs::write(&path, [0x00u8, 0xff, 0xfe, 0x01]).expect("seed");
        let err = prepare(&path, "text\n").expect_err("binary");
        assert_eq!(err.code(), ErrorCode::InvalidState);
        assert_eq!(
            std::fs::read(&path).expect("read"),
            [0x00u8, 0xff, 0xfe, 0x01]
        );
    }

    #[test]
    fn a_missing_argument_names_the_tool_and_field() {
        let err =
            required_string("write_file", &serde_json::json!({}), "path").expect_err("missing");
        assert_eq!(err.code(), ErrorCode::MissingField);
        assert!(err.message().contains("write_file arguments.path"));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_target_is_refused() {
        let dir = dir();
        let real = file_in(&dir, "real.txt");
        std::fs::write(&real, "content\n").expect("seed");
        let link = file_in(&dir, "link.txt");
        std::os::unix::fs::symlink(real.as_std_path(), link.as_std_path()).expect("symlink");
        let err = prepare(&link, "x").expect_err("symlink");
        assert_eq!(err.code(), ErrorCode::UnsafePath);
        assert_eq!(std::fs::read(&real).expect("read"), b"content\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_hard_linked_target_is_refused() {
        let dir = dir();
        let first = file_in(&dir, "first.txt");
        std::fs::write(&first, "content\n").expect("seed");
        let second = file_in(&dir, "second.txt");
        std::fs::hard_link(first.as_std_path(), second.as_std_path()).expect("link");
        let err = prepare(&first, "x").expect_err("hard link");
        assert_eq!(err.code(), ErrorCode::UnsafePath);
        assert_eq!(std::fs::read(&first).expect("read"), b"content\n");
    }

    #[test]
    fn the_staging_file_sits_beside_its_target() {
        // A staging file on another filesystem could not be renamed into place,
        // so the same-directory property is what makes the apply atomic.
        let dir = dir();
        let path = file_in(&dir, "note.txt");
        let staged = stage_name(path.parent().expect("parent"));
        assert_eq!(staged.parent(), path.parent());
        assert!(staged.file_name().expect("name").starts_with(STAGE_PREFIX));
        assert_ne!(stage_name(path.parent().expect("parent")), staged);
    }

    #[test]
    fn a_failed_apply_leaves_no_staging_file_and_leaves_the_target_alone() {
        // The staging directory cannot be created because a file already holds
        // that name, so apply fails before it can rename anything.
        let dir = dir();
        let blocker = file_in(&dir, "blocker");
        std::fs::write(&blocker, "original\n").expect("seed");
        let target = file_in(&dir, "blocker/note.txt");
        let prepared = prepare(&target, "replacement\n").expect("prepare");

        let err = apply(prepared).expect_err("unwritable parent");
        // A path whose parent is a file is refused either as a field error or as
        // a missing directory: one platform answers that the component is not a
        // directory, the other that the file it would be inside does not exist.
        // What the test is about is that nothing was written, which is asserted
        // below.
        assert!(
            matches!(err.code(), ErrorCode::InvalidField | ErrorCode::NotFound),
            "{err}"
        );
        assert!(err.message().contains("blocker"), "{}", err.message());
        assert_eq!(std::fs::read(&blocker).expect("read"), b"original\n");
        assert!(!target.exists());
        assert!(staging_files(&dir).is_empty());
    }

    #[test]
    fn an_edit_over_the_per_write_cap_is_refused() {
        let dir = dir();
        let path = file_in(&dir, "note.txt");
        std::fs::write(&path, "seed\n").expect("seed");
        let growth = "x".repeat(MAX_WRITE_BYTES.saturating_add(1));
        let err = prepare_edit(&path, "seed", &growth, Occurrence::Unique).expect_err("too large");
        assert_eq!(err.code(), ErrorCode::TooLarge);
        assert_eq!(std::fs::read(&path).expect("read"), b"seed\n");
        assert!(staging_files(&dir).is_empty());
    }

    #[test]
    fn what_a_dead_process_staged_is_removed_and_nothing_else() {
        let dir = dir();
        let mine = stage_name(&file_in(&dir, ""));
        // Any fixed number is the one of this process some day.
        let dead = std::process::id() ^ 1;
        let theirs = file_in(&dir, &format!("{STAGE_PREFIX}{dead:x}-18f476739302f320-0"));
        let other = file_in(&dir, &format!("{STAGE_PREFIX}{dead:x}1-18f476739302f320-0"));
        for file in [&mine, &theirs, &other] {
            std::fs::write(file, "x").expect("seed");
        }
        clear_staged(&file_in(&dir, ""), dead);
        assert!(!theirs.exists());
        assert!(mine.exists() && other.exists());
    }

    #[test]
    fn residue_from_a_crashed_apply_is_left_alone_by_the_next_apply() {
        // A staging file abandoned by a killed process must not be reused or
        // renamed over the target: staging names are unique per attempt.
        let dir = dir();
        let residue = file_in(&dir, ".rune-stage-deadbeef");
        std::fs::write(&residue, "abandoned\n").expect("seed");
        let target = file_in(&dir, "note.txt");
        std::fs::write(&target, "original\n").expect("seed");

        let applied = apply(prepare(&target, "replacement\n").expect("prepare")).expect("apply");

        assert_eq!(applied.bytes_after(), 12);
        assert_eq!(std::fs::read(&target).expect("read"), b"replacement\n");
        assert_eq!(
            std::fs::read(&residue).expect("read"),
            b"abandoned\n",
            "the pre-existing staging-named file was disturbed"
        );
    }

    #[test]
    fn a_single_enormous_line_is_truncated_in_the_preview() {
        let dir = dir();
        let path = file_in(&dir, "long.txt");
        std::fs::write(&path, "seed\n").expect("seed");
        let content = "y".repeat(8 * 1024);
        let prepared = prepare(&path, &content).expect("prepare");
        let preview = prepared.preview();
        assert!(
            preview.text.len() <= PREVIEW_BYTES,
            "{}",
            preview.text.len()
        );
        assert!(preview.truncated);
    }

    #[test]
    fn a_cr_only_file_reports_the_line_of_the_change() {
        let dir = dir();
        let path = file_in(&dir, "cr.txt");
        std::fs::write(&path, "alpha\rbeta\rgamma").expect("seed");
        let prepared = prepare_edit(&path, "beta", "BETA", Occurrence::Unique).expect("prepare");
        assert_eq!(
            prepared.span(),
            Some(ChangeSpan {
                first_line: 2,
                last_line: 2
            })
        );
    }

    #[test]
    fn a_crlf_insertion_reports_the_line_it_lands_on() {
        let dir = dir();
        let path = file_in(&dir, "dos.txt");
        std::fs::write(&path, "alpha\r\nbeta\r\ngamma\r\n").expect("seed");
        let prepared =
            prepare_edit(&path, "beta", "beta\r\nbeta", Occurrence::Unique).expect("prepare");
        // The added line is the third one; `gamma` shifts to the fourth.
        assert_eq!(
            prepared.span(),
            Some(ChangeSpan {
                first_line: 3,
                last_line: 3
            })
        );
        apply(prepared).expect("apply");
        assert_eq!(
            std::fs::read(&path).expect("read"),
            b"alpha\r\nbeta\r\nbeta\r\ngamma\r\n"
        );
    }

    #[test]
    fn a_repeated_edit_reports_the_new_span_after_the_first_change() {
        let dir = dir();
        let path = file_in(&dir, "note.txt");
        std::fs::write(&path, "one\ntwo\n").expect("seed");
        apply(prepare_edit(&path, "two", "TWO", Occurrence::Unique).expect("prepare"))
            .expect("apply");
        let second = prepare_edit(&path, "TWO", "two\nthree", Occurrence::Unique).expect("prepare");
        assert_eq!(
            second.span(),
            Some(ChangeSpan {
                first_line: 2,
                last_line: 3
            })
        );
        apply(second).expect("apply");
        assert_eq!(std::fs::read(&path).expect("read"), b"one\ntwo\nthree\n");
    }
}

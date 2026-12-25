//! Lossless matching of an edit's search text against a file.
//!
//! An exact byte match is tried first. When there is none, the text is
//! compared through normalised views (line endings, then typographic
//! punctuation and spaces), and a match found there is mapped back to the
//! original bytes. Only the matched ranges are replaced, so every byte outside
//! them is written as it was, and inside them the new text is levelled to the
//! file the way the old one was. No tier is fuzzy: a needle either matches a
//! normalised view exactly or it does not match.

use std::ops::Range;

use crate::apply_patch::LineKind;

/// A rule that decides whether a search string matches text in a file.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Tier {
    /// The bytes are the same (T0).
    Exact,
    /// The same once `\r\n` reads as `\n` (T1).
    LineEndings,
    /// The same once typographic quotes, dashes and spaces read as ASCII (T2).
    Punctuation,
    /// The same once trailing whitespace is ignored (T3).
    TrailingWhitespace,
    /// The same once indentation is ignored (T4).
    Indentation,
}

impl Tier {
    /// The phrase used in a result: "matched after normalising {clause}".
    #[must_use]
    pub const fn clause(self) -> &'static str {
        match self {
            Self::Exact => "",
            Self::LineEndings => "line endings",
            Self::Punctuation => "punctuation",
            Self::TrailingWhitespace => "trailing whitespace",
            Self::Indentation => "indentation",
        }
    }
}

/// Which tiers a search may use.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tiers {
    /// T0 to T4, for a hunk that must match once.
    Unique,
    /// T0 to T2, for `occurrence` and `replace_all`.
    Selectable,
    /// T0 only, for an edit that changes nothing but carriage returns.
    Exact,
}

/// The matches of the first tier that found any.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Matches {
    /// The tier that decided.
    pub tier: Tier,
    /// Non-overlapping byte ranges in the source, in order.
    pub spans: Vec<Range<usize>>,
}

/// Runs the tiers in order and stops at the first that finds at least one match.
#[must_use]
pub fn search(source: &str, needle: &str, tiers: Tiers) -> Option<Matches> {
    let exact = spans_of(source, needle);
    if !exact.is_empty() {
        return Some(found(Tier::Exact, exact));
    }
    if tiers == Tiers::Exact {
        return None;
    }
    let source_lines = View::file(source, false);
    let needle_lines = View::line_endings(needle);
    // A view that changes neither text would only repeat the exact search.
    let lines_changed = source_lines.text != source || needle_lines.text != needle;
    if lines_changed {
        let spans = view_spans(&source_lines, &needle_lines.text);
        if !spans.is_empty() {
            return Some(found(Tier::LineEndings, spans));
        }
    }
    let source_folded = View::file(source, true);
    let needle_folded = View::folded(needle);
    if source_folded.text != source_lines.text || needle_folded.text != needle_lines.text {
        let spans = view_spans(&source_folded, &needle_folded.text);
        if !spans.is_empty() {
            return Some(found(Tier::Punctuation, spans));
        }
    }
    // The line tiers can widen a match, so only a hunk that must match once
    // may use them.
    if tiers == Tiers::Selectable {
        return None;
    }
    let spans = line_windows(&source_folded, &needle_folded.text, |file, wanted| {
        file.trim_end_matches([' ', '\t']) == wanted.trim_end_matches([' ', '\t'])
    });
    if !spans.is_empty() {
        return Some(found(Tier::TrailingWhitespace, spans));
    }
    let spans = line_windows(&source_folded, &needle_folded.text, |file, wanted| {
        file.trim_matches([' ', '\t']) == wanted.trim_matches([' ', '\t'])
    });
    (!spans.is_empty()).then(|| found(Tier::Indentation, spans))
}

/// The spaces and tabs a line starts with.
fn leading_indent(line: &str) -> &str {
    let content = line.trim_start_matches([' ', '\t']);
    &line[..line.len().saturating_sub(content.len())]
}

/// Cells of the table [`changes`] compares lines in. Longer texts count as
/// changed between the first and the last line that differ.
const MAX_COMPARED: usize = 1_000_000;

/// What makes `new` of `old`, line by line: the lines both have, the ones only
/// `old` has and the ones only `new` has.
#[must_use]
pub fn changes<'a>(old: &[&'a str], new: &[&'a str]) -> Vec<(LineKind, &'a str)> {
    let shared = |left: &mut dyn Iterator<Item = &&'a str>,
                  right: &mut dyn Iterator<Item = &&'a str>| {
        left.zip(right).take_while(|(l, r)| l == r).count()
    };
    let start = shared(&mut old.iter(), &mut new.iter());
    let end = shared(
        &mut old[start..].iter().rev(),
        &mut new[start..].iter().rev(),
    );
    let (gone, tail) = old[start..].split_at(old.len().saturating_sub(start.saturating_add(end)));
    let come = &new[start..new.len().saturating_sub(end)];
    let mut out: Vec<_> = old[..start]
        .iter()
        .map(|t| (LineKind::Context, *t))
        .collect();
    // The most lines that `gone[i..]` and `come[j..]` have in common.
    let width = come.len().saturating_add(1);
    let cells = gone.len().saturating_add(1).saturating_mul(width);
    let mut common = vec![0_u32; if cells > MAX_COMPARED { 0 } else { cells }];
    let cell = |i: usize, j: usize| i.saturating_mul(width).saturating_add(j);
    if !common.is_empty() {
        for i in (0..gone.len()).rev() {
            for j in (0..come.len()).rev() {
                let below = common[cell(i.saturating_add(1), j)];
                let right = common[cell(i, j.saturating_add(1))];
                common[cell(i, j)] = if gone[i] == come[j] {
                    common[cell(i.saturating_add(1), j.saturating_add(1))].saturating_add(1)
                } else {
                    below.max(right)
                };
            }
        }
    }
    let (mut i, mut j) = (0_usize, 0_usize);
    let left = |i: usize, j: usize| common.get(cell(i, j)).copied().unwrap_or(0);
    while i < gone.len() || j < come.len() {
        if i < gone.len() && j < come.len() && left(i, j) > 0 && gone[i] == come[j] {
            out.push((LineKind::Context, gone[i]));
            i = i.saturating_add(1);
            j = j.saturating_add(1);
        } else if i < gone.len()
            && (j == come.len() || left(i.saturating_add(1), j) >= left(i, j.saturating_add(1)))
        {
            out.push((LineKind::Old, gone[i]));
            i = i.saturating_add(1);
        } else {
            out.push((LineKind::New, come[j]));
            j = j.saturating_add(1);
        }
    }
    out.extend(tail.iter().map(|text| (LineKind::Context, *text)));
    out
}

/// A new line spelled as the file is, and the old line whose place it takes.
pub type Leveled = (String, Option<usize>);

/// The new lines of a change whose old lines matched the lines `file` only
/// after levelling, levelled the same way: with the quotes and the indentation
/// the file has where the old lines had others.
///
/// What a new line shares with the old line it replaces is taken from the file
/// as it is. `tabs` says whether the file indents with tabs, for a change whose
/// own lines do not show it. `None` when a new line is indented less than every
/// old one, so that its place in the file is not clear.
#[must_use]
pub fn level(file: &[&str], lines: &[(LineKind, &str)], tabs: bool) -> Option<Vec<Leveled>> {
    let old: Vec<&str> = lines
        .iter()
        .filter(|(kind, _)| *kind != LineKind::New)
        .map(|(_, text)| *text)
        .collect();
    let spelling = Spelling::learn(&old, file);
    let news = lines.iter().filter(|(kind, _)| *kind == LineKind::New);
    let indentation = Indentation::learn(&old, file, news.map(|(_, text)| *text), tabs);
    let mut out = Vec::new();
    let mut at = 0_usize;
    for run in lines.chunk_by(|(left, _), (right, _)| {
        (*left == LineKind::Context) == (*right == LineKind::Context)
    }) {
        let kept = run
            .iter()
            .filter(|(kind, _)| *kind != LineKind::New)
            .count();
        let next = at.saturating_add(kept);
        let news = run.iter().filter(|(kind, _)| *kind == LineKind::New);
        for (index, (_, text)) in news.enumerate() {
            let near = at.saturating_add(index);
            let replaced = (near < next).then_some(near);
            let body = body_of(text);
            if body.is_empty() {
                out.push(((*text).to_owned(), replaced));
                continue;
            }
            let (indent, _) = text.split_at(indent_len(text));
            let mut line = indentation.of(indent, near)?;
            let pair = replaced.and_then(|at| Some((*old.get(at)?, *file.get(at)?)));
            spelling.write(&mut line, body, pair);
            line.push_str(&text[indent.len().saturating_add(body.len())..]);
            out.push((line, replaced));
        }
        at = next;
    }
    Some(out)
}

/// The text to write over `span` of `source` for a change of the lines
/// [`changes`] found, when the old text matched only after levelling.
///
/// Lines the change leaves alone come back as the file has them, and the others
/// levelled, each with the terminator of the line it replaces or else `ending`.
/// `None` when [`level`] cannot place a line.
#[must_use]
pub fn replacement(
    source: &str,
    span: &Range<usize>,
    lines: &[(LineKind, &str)],
    ending: &str,
) -> Option<String> {
    let mut ends = Vec::new();
    let mut file: Vec<&str> = source[span.clone()].split('\n').collect();
    for line in file.iter_mut().rev().skip(1) {
        let text = line.strip_suffix('\r').unwrap_or(line);
        ends.push(if text.len() < line.len() {
            "\r\n"
        } else {
            "\n"
        });
        *line = text;
    }
    ends.reverse();
    let mut leveled = level(&file, lines, indents_with_tabs(source))?.into_iter();
    let last = lines.iter().rposition(|(kind, _)| *kind != LineKind::Old);
    let mut out = String::new();
    let mut at = 0_usize;
    for (index, (kind, _)) in lines.iter().enumerate() {
        let place = match kind {
            LineKind::Context => {
                out.push_str(file.get(at).copied().unwrap_or_default());
                Some(at)
            }
            LineKind::Old => None,
            LineKind::New => {
                let (text, replaced) = leveled.next()?;
                out.push_str(&text);
                replaced
            }
        };
        if *kind != LineKind::Old && Some(index) != last {
            let own = place.and_then(|place| ends.get(place));
            out.push_str(own.copied().unwrap_or(ending));
        }
        if *kind != LineKind::New {
            at = at.saturating_add(1);
        }
    }
    Some(out)
}

/// Whether the first indented line of a text begins with a tab.
#[must_use]
pub fn indents_with_tabs(source: &str) -> bool {
    source
        .split('\n')
        .find(|line| line.starts_with([' ', '\t']))
        .is_some_and(|line| line.starts_with('\t'))
}

/// Whether a character is one of indentation, a wide or no-break space included.
const fn blank(character: char) -> bool {
    matches!(fold(character), ' ' | '\t')
}

/// The bytes of indentation a line starts with.
fn indent_len(line: &str) -> usize {
    line.len()
        .saturating_sub(line.trim_start_matches(blank).len())
}

/// A line without the blanks around it.
fn body_of(line: &str) -> &str {
    line.trim_matches(blank)
}

/// How the file spells the quotes, dashes and spaces that the old text spelled
/// in another way.
#[derive(Default)]
struct Spelling {
    /// Whether the file has a plain `'`, `"`, `-` or space where the old text
    /// had a typographic one.
    plain: [bool; 4],
    /// What the file has for a plain `'` or `"`, by its [`place`]. The plain
    /// character itself where the file has both.
    curly: [[Option<char>; 3]; 2],
}

/// The characters [`fold`] folds to.
const PLAIN: [char; 4] = ['\'', '"', '-', ' '];

/// Where a quote stands: 0 before a word, 1 inside one, 2 after one.
fn place(text: &[char], at: usize) -> usize {
    let before = at.checked_sub(1).and_then(|at| text.get(at)).copied();
    let after = text.get(at.saturating_add(1)).copied();
    let word = |side: Option<char>| side.is_some_and(char::is_alphanumeric);
    let opens = |side: char| matches!(fold(side), '(' | '[' | '{' | '<' | '=' | '-' | '\'' | '"');
    let closes = |side: char| matches!(side, ',' | '.' | ';' | ':' | '!' | '?' | ')' | ']' | '}');
    if word(before) && word(after) {
        1
    } else if before.is_none_or(|side| side.is_whitespace() || opens(side))
        && after.is_some_and(|side| !side.is_whitespace() && !closes(side))
    {
        0
    } else {
        2
    }
}

impl Spelling {
    fn learn(old: &[&str], file: &[&str]) -> Self {
        let mut found = Self::default();
        for (old, file) in old.iter().zip(file) {
            let written: Vec<char> = body_of(old).chars().collect();
            for (at, held) in body_of(file).chars().enumerate() {
                let Some(&given) = written.get(at) else { break };
                let Some(kind) = PLAIN.iter().position(|plain| *plain == fold(given)) else {
                    continue;
                };
                if given != PLAIN[kind] {
                    found.plain[kind] |= held == PLAIN[kind];
                } else if let Some(places) = found.curly.get_mut(kind) {
                    let known = &mut places[place(&written, at)];
                    *known = match *known {
                        Some(other) if other != held => Some(given),
                        _ => Some(held),
                    };
                }
            }
        }
        // One of a pair of double quotes tells the other.
        match &mut found.curly[1] {
            [Some('\u{201C}'), _, after @ None] => *after = Some('\u{201D}'),
            [before @ None, _, Some('\u{201D}')] => *before = Some('\u{201C}'),
            _ => {}
        }
        found
    }

    /// Appends `body` to `line` as the file would spell it. `pair` is the line
    /// it replaces, as the edit gave it and as the file has it: what the two
    /// bodies begin and end with alike is taken from the file.
    fn write(&self, line: &mut String, body: &str, pair: Option<(&str, &str)>) {
        let text: Vec<char> = body.chars().collect();
        let (old, file) = pair.unwrap_or_default();
        let old: Vec<char> = body_of(old).chars().collect();
        let file: Vec<char> = body_of(file).chars().collect();
        let same = |(left, right): &(&char, &char)| left == right;
        let (start, end) = if old.len() == file.len() {
            let start = old.iter().zip(&text).take_while(same).count();
            let rest = old[start..].iter().rev().zip(text[start..].iter().rev());
            (start, rest.take_while(same).count())
        } else {
            (0, 0)
        };
        line.extend(&file[..start]);
        for at in start..text.len().saturating_sub(end) {
            let given = text[at];
            let plain = fold(given);
            let kind = PLAIN.iter().position(|known| *known == plain);
            line.push(match kind {
                Some(kind) if given != plain && self.plain[kind] => plain,
                // Only in a line that takes the place of one that had them. A line that
                // is new may be code beside a comment, where they are a mistake.
                Some(kind @ (0 | 1))
                    if given == plain
                        && file
                            .iter()
                            .any(|held| *held != plain && fold(*held) == plain) =>
                {
                    self.curly[kind][place(&text, at)].unwrap_or(given)
                }
                _ => given,
            });
        }
        line.extend(&file[file.len().saturating_sub(end)..]);
    }
}

/// How the file indents the lines the old text indented in another way.
struct Indentation<'a> {
    /// The indentation of each line that is not blank: its number, what the old
    /// text had and what the file has.
    lines: Vec<(usize, &'a str, &'a str)>,
    /// So much of the old text's indentation stands for so much of the file's:
    /// tabs where the side indents with them, spaces where it does not.
    given: usize,
    held: usize,
    /// Whether the file indents with tabs.
    tabs: bool,
}

/// How deep an indentation is: its tabs, or its spaces when it has no tab.
fn depth(indent: &str) -> usize {
    match indent.matches('\t').count() {
        0 => indent.chars().count(),
        tabs => tabs,
    }
}

impl<'a> Indentation<'a> {
    fn learn(
        old: &[&'a str],
        file: &[&'a str],
        new: impl Iterator<Item = &'a str>,
        tabs: bool,
    ) -> Self {
        let indent = |line: &'a str| &line[..indent_len(line)];
        let lines: Vec<_> = (0_usize..)
            .zip(old.iter().zip(file))
            .filter(|(_, (old, _))| !body_of(old).is_empty())
            .map(|(at, (old, file))| (at, indent(old), indent(file)))
            .collect();
        let tabs = if lines.iter().all(|(_, _, held)| held.is_empty()) {
            tabs
        } else {
            lines.iter().any(|(_, _, held)| held.contains('\t'))
        };
        let least = lines.iter().min_by_key(|(_, given, _)| depth(given));
        let most = lines.iter().max_by_key(|(_, given, _)| depth(given));
        let depths = |line: Option<&(usize, &str, &str)>| {
            line.map_or((0, 0), |(_, given, held)| (depth(given), depth(held)))
        };
        let (least, most) = (depths(least), depths(most));
        let grown = (
            most.0.saturating_sub(least.0),
            most.1.saturating_sub(least.1),
        );
        let given: Vec<&str> = lines
            .iter()
            .map(|(_, given, _)| *given)
            .chain(new.filter(|line| !body_of(line).is_empty()).map(indent))
            .collect();
        let gives_tabs = given.iter().any(|indent| indent.contains('\t'));
        let (given, held) = if grown.0 > 0 && grown.1 > 0 {
            grown
        } else if gives_tabs == tabs {
            (1, 1)
        } else if gives_tabs {
            let step = most.1.checked_div(most.0).filter(|step| *step > 0);
            (1, step.unwrap_or(4))
        } else if most.1.saturating_mul(4) == most.0 {
            (4, 1)
        } else {
            // The step the given indentation is made of. A line that is off by
            // one space is lined up with something.
            let step = given.iter().fold(0_usize, |step, indent| {
                let (mut shared, mut rest) = (step, depth(indent));
                while rest > 0 {
                    (shared, rest) = (rest, shared.checked_rem(rest).unwrap_or(0));
                }
                if shared == 1 { step } else { shared }
            });
            (if step < 2 { 4 } else { step }, 1)
        };
        Self {
            lines,
            given,
            held,
            tabs,
        }
    }

    /// The file's indentation for a new line the edit indented with `indent`,
    /// which stands near the old line `near`.
    fn of(&self, indent: &str, near: usize) -> Option<String> {
        if self.lines.iter().all(|(_, given, held)| given == held) {
            return Some(indent.to_owned());
        }
        // The deepest old line the new one is indented like or below, and the
        // nearest of those.
        let (_, given, held) = self
            .lines
            .iter()
            .filter(|(_, given, _)| indent.starts_with(given))
            .min_by_key(|(at, given, _)| (std::cmp::Reverse(given.len()), at.abs_diff(near)))?;
        let rest = &indent[given.len()..];
        let deeper = depth(rest).saturating_mul(self.held);
        let whole = deeper.checked_div(self.given).unwrap_or(0);
        let over = deeper.checked_rem(self.given).unwrap_or(0);
        let mut out = (*held).to_owned();
        if self.tabs {
            out.push_str(&"\t".repeat(whole));
            out.push_str(&" ".repeat(over.checked_div(self.held).unwrap_or(0)));
        } else {
            let spaces = if over == 0 { whole } else { depth(rest) };
            out.push_str(&" ".repeat(spaces));
        }
        // Spaces after the tabs line something up.
        if rest.contains('\t') {
            out.extend(rest.chars().filter(|character| *character != '\t'));
        }
        Some(out)
    }
}

/// Whole-line windows of `view` whose lines match the needle's, line by line.
///
/// The needle is compared with whole file lines, never a fragment of one, so
/// `foo(` inside `let x = foo(1);` cannot match. A needle ending in a newline
/// takes the last line's terminator with it; one without leaves the file's
/// terminator in place. A needle of only blank lines matches nothing.
fn line_windows(view: &View, needle: &str, same: impl Fn(&str, &str) -> bool) -> Vec<Range<usize>> {
    let (body, ends_with_newline) = match needle.strip_suffix('\n') {
        Some(body) => (body, true),
        None => (needle, false),
    };
    let wanted: Vec<&str> = body.split('\n').collect();
    if wanted
        .iter()
        .all(|line| line.trim_matches([' ', '\t']).is_empty())
    {
        return Vec::new();
    }
    // Each file line as (start, end of content, start of the next line).
    let text = &view.text;
    let mut lines = Vec::new();
    let mut start = 0usize;
    for (at, byte) in text.bytes().enumerate() {
        if byte == b'\n' {
            lines.push((start, at, at.saturating_add(1)));
            start = at.saturating_add(1);
        }
    }
    if start < text.len() {
        lines.push((start, text.len(), text.len()));
    }
    let count = wanted.len();
    let mut spans = Vec::new();
    let mut index = 0usize;
    while index.saturating_add(count) <= lines.len() {
        let matched = wanted.iter().enumerate().all(|(offset, line)| {
            let (from, to, _) = lines[index.saturating_add(offset)];
            same(&text[from..to], line)
        });
        if matched {
            let last = lines[index.saturating_add(count).saturating_sub(1)];
            let end = if ends_with_newline { last.2 } else { last.1 };
            spans.push(view.to_source(lines[index].0)..view.to_source(end));
            index = index.saturating_add(count);
        } else {
            index = index.saturating_add(1);
        }
    }
    spans
}

fn found(tier: Tier, spans: Vec<Range<usize>>) -> Matches {
    Matches { tier, spans }
}

/// Non-overlapping occurrences of `needle` in `text`, in order.
fn spans_of(text: &str, needle: &str) -> Vec<Range<usize>> {
    if needle.is_empty() {
        return Vec::new();
    }
    text.match_indices(needle)
        .map(|(start, matched)| start..start.saturating_add(matched.len()))
        .collect()
}

/// Matches in a view, mapped back to the source's byte ranges.
fn view_spans(view: &View, needle: &str) -> Vec<Range<usize>> {
    spans_of(&view.text, needle)
        .into_iter()
        .map(|span| view.to_source(span.start)..view.to_source(span.end))
        .collect()
}

/// A normalised copy of a text and a map from its byte offsets back to the original's.
#[derive(Clone, Debug)]
pub struct View {
    /// The normalised text.
    pub text: String,
    /// Source bytes before the view's first byte, such as a byte order mark.
    base: usize,
    /// `(view offset, extra source bytes up to and including this shift)`,
    /// sorted by view offset.
    shifts: Vec<(usize, usize)>,
}

impl View {
    /// Line-ending view: every `\r` directly followed by `\n` is removed.
    #[must_use]
    pub fn line_endings(source: &str) -> Self {
        Self::build(source, false)
    }

    /// Line-ending view plus the punctuation fold.
    #[must_use]
    pub fn folded(source: &str) -> Self {
        Self::build(source, true)
    }

    /// A view of a file: like [`View::line_endings`] or [`View::folded`], but
    /// a leading byte order mark is left out, so line tiers see the first
    /// line as written and every offset lands after the mark.
    fn file(source: &str, fold_punctuation: bool) -> Self {
        match source.strip_prefix('\u{FEFF}') {
            Some(rest) => {
                let mut view = Self::build(rest, fold_punctuation);
                view.base = source.len().saturating_sub(rest.len());
                view
            }
            None => Self::build(source, fold_punctuation),
        }
    }

    fn build(source: &str, fold_punctuation: bool) -> Self {
        let mut text = String::with_capacity(source.len());
        let mut shifts = Vec::new();
        let mut extra = 0usize;
        let mut characters = source.chars().peekable();
        while let Some(character) = characters.next() {
            if character == '\r' && characters.peek() == Some(&'\n') {
                // Recorded at the `\n`, so a span starting there starts at the
                // `\r` and the pair is replaced whole.
                extra = extra.saturating_add(1);
                shifts.push((text.len(), extra));
                continue;
            }
            let shown = if fold_punctuation {
                fold(character)
            } else {
                character
            };
            let lost = character.len_utf8().saturating_sub(shown.len_utf8());
            if lost > 0 {
                extra = extra.saturating_add(lost);
                shifts.push((text.len(), extra));
            }
            text.push(shown);
        }
        Self {
            text,
            base: 0,
            shifts,
        }
    }

    /// Maps a byte offset in `text` to the byte offset in the source.
    ///
    /// Adds the extra bytes of every shift recorded at a view offset strictly
    /// before `offset`.
    #[must_use]
    pub fn to_source(&self, offset: usize) -> usize {
        let before = self.shifts.partition_point(|&(at, _)| at < offset);
        let extra = before
            .checked_sub(1)
            .and_then(|index| self.shifts.get(index))
            .map_or(0, |&(_, extra)| extra);
        self.base.saturating_add(offset).saturating_add(extra)
    }
}

/// Lines `first..=last` (1-based) where `new` already occurs, when it has at least
/// 20 non-whitespace characters. Compared on the folded views.
#[must_use]
pub fn already_applied(source: &str, new: &str) -> Option<(usize, usize)> {
    if new.chars().filter(|c| !c.is_whitespace()).count() < 20 {
        return None;
    }
    let source_view = View::file(source, true);
    let needle = View::folded(new);
    let start = source_view.text.find(needle.text.as_str())?;
    let end = start.saturating_add(needle.text.len());
    let from = source_view.to_source(start);
    let to = source_view.to_source(end);
    let first = line_of(source, from);
    // A match that ends with a newline ends on the line before the next one.
    let last = line_of(source, to.saturating_sub(1).max(from));
    Some((first, last))
}

/// The 1-based line holding byte `offset`.
fn line_of(source: &str, offset: usize) -> usize {
    let offset = offset.min(source.len());
    source[..offset].matches('\n').count().saturating_add(1)
}

/// The file lines closest to a missed search, numbered as `read_file` shows them.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Closest {
    /// First line shown, 1-based.
    pub first: usize,
    /// Last line shown, 1-based, at most `first + 11`.
    pub last: usize,
    /// The lines in `read_file` format, one per file line.
    pub numbered: String,
    /// A note when the only difference looks like tabs against spaces.
    pub indent_note: Option<&'static str>,
}

/// Lines in a file too long to search for the closest text.
const MAX_CLOSEST_SOURCE_LINES: usize = 100_000;

/// Most lines quoted, and most characters of one line.
const MAX_CLOSEST_LINES: usize = 12;
const MAX_CLOSEST_LINE_CHARS: usize = 200;
const MAX_CLOSEST_BYTES: usize = 4096;

/// A line's comparison key: folded, whitespace runs collapsed, trimmed.
fn line_key(line: &str) -> String {
    let folded: String = line.chars().map(fold).collect();
    folded.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The file lines most of the needle's distinctive lines agree on.
///
/// Each needle line with a letter or digit votes for the start position its
/// equal file lines imply; the start with the most votes wins when at least
/// half of those lines agree on it.
#[must_use]
pub fn closest_lines(source: &str, needle: &str) -> Option<Closest> {
    let file: Vec<&str> = source
        .strip_prefix('\u{FEFF}')
        .unwrap_or(source)
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    if file.len() > MAX_CLOSEST_SOURCE_LINES {
        return None;
    }
    let wanted: Vec<(usize, &str)> = needle
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .enumerate()
        .filter(|(_, line)| line.chars().any(char::is_alphanumeric))
        .collect();
    if wanted.is_empty() {
        return None;
    }
    let mut by_key: std::collections::HashMap<String, Vec<usize>> =
        std::collections::HashMap::new();
    for (index, line) in file.iter().enumerate() {
        by_key.entry(line_key(line)).or_default().push(index);
    }
    // start -> (votes, file lines that voted for it)
    let mut tally: std::collections::BTreeMap<usize, (usize, Vec<(usize, usize)>)> =
        std::collections::BTreeMap::new();
    for &(offset, line) in &wanted {
        let Some(lines) = by_key.get(&line_key(line)) else {
            continue;
        };
        let mut voted = std::collections::BTreeSet::new();
        for &index in lines {
            let Some(start) = index.checked_sub(offset) else {
                continue;
            };
            if voted.insert(start) {
                let entry = tally.entry(start).or_default();
                entry.0 = entry.0.saturating_add(1);
                entry.1.push((offset, index));
            }
        }
    }
    let (&start, (votes, voters)) =
        tally
            .iter()
            .max_by(|(left_start, left), (right_start, right)| {
                left.0.cmp(&right.0).then(right_start.cmp(left_start))
            })?;
    if votes.saturating_mul(2) < wanted.len() {
        return None;
    }
    // The whole window the winning start implies, so the lines that differ
    // are shown beside the ones that agree.
    let body = needle.strip_suffix('\n').unwrap_or(needle);
    let window = body.split('\n').count().max(1);
    let first = start.saturating_add(1);
    let last = start
        .saturating_add(window)
        .min(file.len())
        .min(first.saturating_add(MAX_CLOSEST_LINES.saturating_sub(1)))
        .max(first);
    let mut numbered = String::new();
    for number in first..=last {
        let text = file[number.saturating_sub(1)];
        let shown = if text.chars().count() > MAX_CLOSEST_LINE_CHARS {
            let cut: String = text.chars().take(MAX_CLOSEST_LINE_CHARS).collect();
            format!("{cut}...")
        } else {
            text.to_owned()
        };
        let row = format!("{number:>6}\t{shown}");
        let separator = usize::from(!numbered.is_empty());
        if numbered
            .len()
            .saturating_add(separator)
            .saturating_add(row.len())
            > MAX_CLOSEST_BYTES
        {
            break;
        }
        if !numbered.is_empty() {
            numbered.push('\n');
        }
        numbered.push_str(&row);
    }
    let needle_lines: Vec<&str> = needle
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    let pairs: Vec<(&str, &str)> = voters
        .iter()
        .filter(|&&(_, index)| index.saturating_add(1) >= first && index < last)
        .map(|&(offset, index)| (file[index], needle_lines[offset]))
        .filter(|(file_line, needle_line)| file_line != needle_line)
        .collect();
    Some(Closest {
        first,
        last,
        numbered,
        indent_note: indent_note(&pairs),
    })
}

/// The note for a closest match whose lines differ only in tabs against spaces.
fn indent_note(pairs: &[(&str, &str)]) -> Option<&'static str> {
    if pairs.is_empty()
        || !pairs.iter().all(|(file, needle)| {
            file.trim_start_matches([' ', '\t']) == needle.trim_start_matches([' ', '\t'])
        })
    {
        return None;
    }
    let has_tab = |line: &str| leading_indent(line).contains('\t');
    if pairs
        .iter()
        .all(|(file, needle)| has_tab(file) && !has_tab(needle))
    {
        return Some("The file indents with tabs; old_string uses spaces.");
    }
    if pairs
        .iter()
        .all(|(file, needle)| has_tab(needle) && !has_tab(file))
    {
        return Some("The file indents with spaces; old_string uses tabs.");
    }
    None
}

/// The punctuation fold for one character.
///
/// Typographic quotes, dashes and the minus sign read as their ASCII form,
/// and the no-break and fixed-width spaces as a plain space.
#[must_use]
pub const fn fold(c: char) -> char {
    match c {
        '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
        '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
        '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;

    #[test]
    fn a_view_maps_offsets_back_across_removed_carriage_returns() {
        let view = View::line_endings("a\r\nb\r\nc");
        assert_eq!(view.text, "a\nb\nc");
        let mapped: Vec<usize> = (0..=5).map(|offset| view.to_source(offset)).collect();
        assert_eq!(mapped, [0, 1, 3, 4, 6, 7]);
    }

    #[test]
    fn a_folded_view_maps_offsets_back_across_wide_characters() {
        // U+2019 is three bytes and folds to one.
        let source = "it\u{2019}s \u{201C}x\u{201D}";
        let view = View::folded(source);
        assert_eq!(view.text, "it's \"x\"");
        assert_eq!(
            view.to_source(2),
            2,
            "the folded character starts where it did"
        );
        assert_eq!(view.to_source(3), 5, "and ends after its three bytes");
        assert_eq!(view.to_source(view.text.len()), source.len());
    }

    #[test]
    fn the_fold_covers_every_listed_character() {
        let quotes = ['\u{2018}', '\u{2019}', '\u{201A}', '\u{201B}'];
        let doubles = ['\u{201C}', '\u{201D}', '\u{201E}', '\u{201F}'];
        let dashes = [
            '\u{2010}', '\u{2011}', '\u{2012}', '\u{2013}', '\u{2014}', '\u{2015}', '\u{2212}',
        ];
        let spaces = [
            '\u{00A0}', '\u{2002}', '\u{2003}', '\u{2004}', '\u{2005}', '\u{2006}', '\u{2007}',
            '\u{2008}', '\u{2009}', '\u{200A}', '\u{202F}', '\u{205F}', '\u{3000}',
        ];
        for c in quotes {
            assert_eq!(fold(c), '\'', "{c:?}");
        }
        for c in doubles {
            assert_eq!(fold(c), '"', "{c:?}");
        }
        for c in dashes {
            assert_eq!(fold(c), '-', "{c:?}");
        }
        for c in spaces {
            assert_eq!(fold(c), ' ', "{c:?}");
        }
        for c in ['a', '\'', '-', ' ', '\u{2016}', '\u{200B}', 'é'] {
            assert_eq!(fold(c), c, "{c:?}");
        }
    }

    #[test]
    fn an_exact_match_stops_the_search_before_the_folded_tiers() {
        let source = "it's and it\u{2019}s";
        let matches = search(source, "it's", Tiers::Unique).expect("a match");
        assert_eq!(matches.tier, Tier::Exact);
        assert_eq!(matches.spans.len(), 1);
        assert_eq!(matches.spans[0], 0..4);
    }

    #[test]
    fn a_folded_tier_reports_every_match_it_found() {
        let source = "it\u{2019}s, it\u{2019}s";
        let matches = search(source, "it's", Tiers::Unique).expect("a match");
        assert_eq!(matches.tier, Tier::Punctuation);
        assert_eq!(matches.spans.len(), 2);
        for span in &matches.spans {
            assert_eq!(&source[span.clone()], "it\u{2019}s");
        }
    }

    #[test]
    fn trailing_spaces_in_the_file_match_at_the_trailing_whitespace_tier() {
        let source = "fn main() {\n    let x = 1;   \n}\n";
        let matches = search(source, "    let x = 1;\n", Tiers::Unique).expect("a match");
        assert_eq!(matches.tier, Tier::TrailingWhitespace);
        assert_eq!(&source[matches.spans[0].clone()], "    let x = 1;   \n");
        assert!(search(source, "    let x = 1;\n", Tiers::Selectable).is_none());
    }

    #[test]
    fn trailing_tabs_in_the_search_match_at_the_trailing_whitespace_tier() {
        let source = "a\nb\nc\n";
        let matches = search(source, "a\t\nb\t\t", Tiers::Unique).expect("a match");
        assert_eq!(matches.tier, Tier::TrailingWhitespace);
        assert_eq!(&source[matches.spans[0].clone()], "a\nb");
    }

    #[test]
    fn a_window_keeps_the_file_terminator_when_the_search_has_none() {
        let source = "one  \ntwo\n";
        let without = search(source, "one", Tiers::Unique).expect("a match");
        assert_eq!(
            without.tier,
            Tier::Exact,
            "a plain fragment matches exactly first"
        );
        let matches = search(source, "one \t", Tiers::Unique).expect("a match");
        assert_eq!(matches.tier, Tier::TrailingWhitespace);
        assert_eq!(&source[matches.spans[0].clone()], "one  ");
        // A final line with no terminator: a search ending in a newline still
        // reaches the end of the text.
        let last = "x\nend  ";
        let matches = search(last, "end\n", Tiers::Unique).expect("a match");
        assert_eq!(&last[matches.spans[0].clone()], "end  ");
    }

    #[test]
    fn a_fragment_of_a_line_never_matches_a_line_tier() {
        let source = "let x = foo(1);  \n";
        assert!(search(source, "foo(  ", Tiers::Unique).is_none());
        assert!(
            search(" \n\t\n", "  \n", Tiers::Unique).is_none(),
            "blank needles never match"
        );
    }

    #[test]
    fn two_trailing_whitespace_windows_are_ambiguous() {
        let source = "x = 1 \ny\nx = 1\t\n";
        let matches = search(source, "x = 1  ", Tiers::Unique).expect("matches");
        assert_eq!(matches.tier, Tier::TrailingWhitespace);
        assert_eq!(matches.spans.len(), 2);
    }

    #[test]
    fn a_crlf_window_ends_before_the_carriage_return() {
        let source = "one  \r\ntwo\r\n";
        let matches = search(source, "one", Tiers::Unique).expect("a match");
        assert_eq!(matches.tier, Tier::Exact);
        let matches = search(source, "one\t", Tiers::Unique).expect("a match");
        assert_eq!(matches.tier, Tier::TrailingWhitespace);
        assert_eq!(&source[matches.spans[0].clone()], "one  ");
    }

    #[test]
    fn a_search_indented_differently_matches_at_the_indentation_tier() {
        let source = "fn f() {\n        let x = 1;\n        let y = 2;\n}\n";
        let matches =
            search(source, "    let x = 1;\n    let y = 2;\n", Tiers::Unique).expect("a match");
        assert_eq!(matches.tier, Tier::Indentation);
        assert_eq!(
            &source[matches.spans[0].clone()],
            "        let x = 1;\n        let y = 2;\n"
        );
        assert!(
            search(
                source,
                "    let x = 1;\n    let y = 2;\n",
                Tiers::Selectable
            )
            .is_none()
        );
    }

    /// What is written over the lines `held` of a file for an edit of `old` to
    /// `new`, line by line.
    fn leveled(held: &str, old: &str, new: &str) -> Option<String> {
        let lines = changes(
            &old.split('\n').collect::<Vec<_>>(),
            &new.split('\n').collect::<Vec<_>>(),
        );
        replacement(held, &(0..held.len()), &lines, "\n")
    }

    #[test]
    fn the_replacement_is_indented_like_the_file() {
        for (held, old, new, wanted) in [
            (
                "        x",
                "    x",
                "    a\n        b\n",
                "        a\n            b\n",
            ),
            ("    x", "x", "a\nb", "    a\n    b"),
            // A line further in, on tabs, on wider steps and in a file that shows
            // its tabs only elsewhere in the edit.
            ("\tx", "    x", "    if y:\n        x", "\tif y:\n\t\tx"),
            (
                "\tif x:\n\t\ty",
                "    if x:\n        y",
                "    if x:\n        z",
                "\tif x:\n\t\tz",
            ),
            ("\t\tx", "    x", "    y\n        z", "\t\ty\n\t\t\tz"),
            ("\tx", "  x", "  y\n    z\n     w", "\ty\n\t\tz\n\t\t w"),
            ("    x", "\tx", "\ty\n\t\tz", "    y\n        z"),
            (
                "  a\n    b",
                "    a\n        b",
                "    a\n        c\n            d",
                "  a\n    c\n      d",
            ),
            // Indentation the edit lost comes back for the line it replaces.
            (
                "\tif x:\n\t\ty = 1",
                "if x:\ny = 1",
                "if x:\ny = 3",
                "\tif x:\n\t\ty = 3",
            ),
        ] {
            assert_eq!(
                leveled(held, old, new).as_deref(),
                Some(wanted),
                "{held:?} {new:?}"
            );
        }
    }

    #[test]
    fn blank_replacement_lines_stay_blank() {
        assert_eq!(
            leveled("\tx", "  x", "  a\n\n  b\n").as_deref(),
            Some("\ta\n\n\tb\n")
        );
    }

    #[test]
    fn a_replacement_outdented_past_the_search_gives_up() {
        assert_eq!(leveled("        a", "    a", "    a\n}\n"), None);
        // Unless the search shows where such a line belongs.
        assert_eq!(
            leveled("        a\n    }", "    a\n}", "    b\n} else {").as_deref(),
            Some("        b\n    } else {")
        );
    }

    #[test]
    fn quotes_are_written_as_the_file_has_them() {
        for (held, old, new, wanted) in [
            (
                "a = \"hi\"",
                "a = \u{201C}hi\u{201D}",
                "a = \u{201C}bye\u{201D}",
                "a = \"bye\"",
            ),
            (
                "f('a')",
                "f(\u{2018}a\u{2019})",
                "f(\u{2018}a\u{2019}, \u{2018}b\u{2019})",
                "f('a', 'b')",
            ),
            (
                "say \u{201C}hi\u{201D}",
                "say \"hi\"",
                "say \"hi\" and (\"bye\")",
                "say \u{201C}hi\u{201D} and (\u{201C}bye\u{201D})",
            ),
            // A curly apostrophe inside a string says nothing about the quotes
            // of the code around it.
            (
                "f(\"it\u{2019}s\")",
                "f(\"it's\")",
                "f(\"it's\", 'x', \"y\")",
                "f(\"it\u{2019}s\", 'x', \"y\")",
            ),
            // A comment with curly quotes says nothing about the code after it.
            (
                "# the \u{201C}old\u{201D} way",
                "# the \"old\" way",
                "# the \"old\" way\nx = \"a\"",
                "# the \u{201C}old\u{201D} way\nx = \"a\"",
            ),
            // A dash the new text brings is not one that was levelled.
            ("a \u{2013} b", "a - b", "a - b --all", "a \u{2013} b --all"),
            (
                "\"a\" - b",
                "\u{201C}a\u{201D} - b",
                "\u{201C}a\u{201D} \u{2014} b",
                "\"a\" \u{2014} b",
            ),
        ] {
            assert_eq!(leveled(held, old, new).as_deref(), Some(wanted));
        }
    }

    #[test]
    fn lines_an_edit_leaves_alone_are_told_from_those_it_changes() {
        use LineKind::{Context, New, Old};
        assert_eq!(
            changes(&["a", "b", "c", "d", "e"], &["a", "x", "c", "y", "z", "e"]),
            [
                (Context, "a"),
                (Old, "b"),
                (New, "x"),
                (Context, "c"),
                (Old, "d"),
                (New, "y"),
                (New, "z"),
                (Context, "e"),
            ]
        );
        assert_eq!(changes(&["a"], &["a", "a"]), [(Context, "a"), (New, "a")]);
        // Too long to compare: everything between counts as changed.
        let long = vec!["x"; 2_000];
        let mut other = long.clone();
        other[0] = "y";
        other[1_999] = "y";
        let kept = changes(&long, &other);
        assert!(kept.iter().all(|(kind, _)| *kind != Context));
        assert_eq!(kept.len(), 4_000);
    }

    #[test]
    fn two_indentation_windows_are_ambiguous() {
        let source = "  x = 1\n    x = 1\n";
        let matches = search(source, "x = 1\n", Tiers::Unique).expect("matches");
        assert_eq!(matches.tier, Tier::Exact);
        let matches = search(source, "\tx = 1\n", Tiers::Unique).expect("matches");
        assert_eq!(matches.tier, Tier::Indentation);
        assert_eq!(matches.spans.len(), 2);
    }

    #[test]
    fn already_applied_needs_twenty_visible_characters() {
        let source = "one\nlet total = compute(a, b);\nthree\n";
        assert_eq!(
            already_applied(source, "let total = compute(a, b);\n"),
            Some((2, 2))
        );
        assert_eq!(
            already_applied(source, "one\nlet total = compute(a, b);"),
            Some((1, 2))
        );
        // Nineteen non-whitespace characters are not enough.
        assert_eq!(
            already_applied("abcdefghij klmnopqrs", "abcdefghij klmnopqrs"),
            None
        );
        assert_eq!(
            already_applied(source, "nothing like this appears here at all"),
            None
        );
    }

    #[test]
    fn closest_lines_need_half_of_the_distinctive_lines() {
        let source = "fn a() {\n    first();\n    second();\n}\n";
        let closest = closest_lines(source, "    first();\n    changed();\n").expect("half agree");
        // The window the agreeing line implies, including the line that differs.
        assert_eq!((closest.first, closest.last), (2, 3));
        let none = closest_lines(source, "    first();\n    x();\n    y();\n    z();\n");
        assert_eq!(none, None, "one of four distinctive lines is not enough");
        assert_eq!(
            closest_lines(source, "  }\n  ;\n"),
            None,
            "no distinctive lines"
        );
    }

    #[test]
    fn closest_lines_are_numbered_like_read_file() {
        let source = "a\nfn b() {\n    call();\n}\n";
        let closest = closest_lines(source, "fn b() {\n    call(1);\n}\n").expect("closest");
        assert_eq!((closest.first, closest.last), (2, 4));
        assert_eq!(
            closest.numbered,
            "     2\tfn b() {\n     3\t    call();\n     4\t}"
        );
    }

    #[test]
    fn closest_lines_are_capped_at_twelve_lines_and_two_hundred_characters() {
        let mut source = String::new();
        let long = "x".repeat(5000);
        for index in 0..20 {
            let _ = writeln!(source, "line {index} {long}");
        }
        let needle = format!("line 0 {long}\nline 19 {long}\n");
        let closest = closest_lines(
            &source,
            &format!("line 0 {long}\n{}line 19 {long}\n", "\n".repeat(18)),
        )
        .expect("closest");
        let _ = needle;
        assert_eq!((closest.first, closest.last), (1, 12));
        let first = closest.numbered.lines().next().expect("a line");
        assert!(first.ends_with("..."), "{first}");
        assert_eq!(
            first.split('\t').nth(1).map(|text| text.chars().count()),
            Some(203)
        );
        assert!(closest.numbered.len() <= 4096);
    }

    #[test]
    fn closest_lines_skip_files_over_one_hundred_thousand_lines() {
        let source = "x\n".repeat(100_001);
        assert_eq!(closest_lines(&source, "x\n"), None);
    }

    #[test]
    fn a_tab_indented_file_gets_the_tab_note() {
        let source = "fn f() {\n\tlet x = 1;\n\tlet y = 2;\n}\n";
        let closest = closest_lines(source, "    let x = 1;\n    let y = 2;\n").expect("closest");
        assert_eq!(
            closest.indent_note,
            Some("The file indents with tabs; old_string uses spaces.")
        );
        let spaces = "fn f() {\n    let x = 1;\n}\n";
        let closest = closest_lines(spaces, "\tlet x = 1;\n").expect("closest");
        assert_eq!(
            closest.indent_note,
            Some("The file indents with spaces; old_string uses tabs.")
        );
    }

    #[test]
    fn a_crlf_search_matches_an_lf_file_and_the_reverse() {
        let crlf = "one\r\ntwo\r\nthree";
        let matches = search(crlf, "one\ntwo", Tiers::Unique).expect("a match");
        assert_eq!(matches.tier, Tier::LineEndings);
        assert_eq!(&crlf[matches.spans[0].clone()], "one\r\ntwo");
        let lf = "one\ntwo\nthree";
        let matches = search(lf, "one\r\ntwo", Tiers::Unique).expect("a match");
        assert_eq!(matches.tier, Tier::LineEndings);
        assert_eq!(&lf[matches.spans[0].clone()], "one\ntwo");
        // A lone carriage return is never removed.
        assert!(search("a\rb", "ab", Tiers::Unique).is_none());
    }
}

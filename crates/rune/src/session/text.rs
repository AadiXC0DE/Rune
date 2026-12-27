//! Small changes to text that is shown: cutting, counting, and taking out what a
//! terminal would act on.

use std::fmt::Write as _;

use rune_core::error::RuneError;
use rune_term::transcript;

/// Returns true for characters that are not seen, or not told from a space, and for those
/// that change the direction: they can make text read differently from what it is, and a
/// text can be hidden in them. These are the classes "format" and "separator" but for the
/// space, and what fills or varies a letter.
const fn is_invisible_format(ch: char) -> bool {
    matches!(
        ch,
        '\u{a0}' | '\u{ad}' | '\u{34f}' | '\u{600}'..='\u{605}' | '\u{61c}' | '\u{6dd}'
            | '\u{70f}' | '\u{890}'..='\u{891}' | '\u{8e2}' | '\u{115f}'..='\u{1160}'
            | '\u{1680}' | '\u{17b4}'..='\u{17b5}' | '\u{180b}'..='\u{180f}'
            | '\u{2000}'..='\u{200f}' | '\u{2028}'..='\u{202f}' | '\u{205f}'..='\u{206f}'
            | '\u{2800}' | '\u{3000}' | '\u{3164}' | '\u{fe00}'..='\u{fe0f}' | '\u{feff}'
            | '\u{ffa0}' | '\u{fff0}'..='\u{fffb}' | '\u{110bd}' | '\u{110cd}'
            | '\u{13430}'..='\u{1345f}' | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}' | '\u{e0000}'..='\u{e0fff}'
    )
}

/// The longest run of spaces that is shown as it is. A longer one could push what
/// follows it out of sight.
const SPACES_SHOWN: usize = 40;

/// Shows control characters and invisible format characters by their number, as
/// in `<1b>`, and a long run of spaces by its length, as in `<200 spaces>`, so a line
/// cannot hide what follows it.
///
/// Text that already reads like such a number has its bracket shown the same
/// way, `<3c>1b>`, so what is written out can never pass for a hidden character.
/// Everything else, a backslash too, stands as it is.
pub(super) fn show_hidden(text: &str) -> String {
    let number = |ch: char| format!("<{:02x}>", u32::from(ch));
    let mut out = String::with_capacity(text.len());
    let mut spaces = 0_usize;
    for (at, ch) in text.char_indices() {
        if ch == ' ' {
            spaces = spaces.saturating_add(1);
            continue;
        }
        push_spaces(&mut out, std::mem::take(&mut spaces));
        let reads_as_number = || {
            let rest = text.get(at.saturating_add(1)..).unwrap_or_default();
            rest.split_once('>').is_some_and(|(digits, _)| {
                digits.len() >= 2 && digits.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
        };
        if ch.is_control() || is_invisible_format(ch) || ch == '<' && reads_as_number() {
            out.push_str(&number(ch));
        } else {
            out.push(ch);
        }
    }
    push_spaces(&mut out, spaces);
    out
}

/// Adds a run of spaces, or its length.
fn push_spaces(out: &mut String, count: usize) {
    if count > SPACES_SHOWN {
        let _ = write!(out, "<{count} spaces>");
    } else {
        out.extend(std::iter::repeat_n(' ', count));
    }
}

/// Closes a styled row.
pub(super) const RESET: &str = "\u{1b}[0m";

/// Wraps `text` in `open`, closing it again.
///
/// A theme without color yields an empty sequence, and a row surrounded by two
/// empty strings would carry escapes the terminal has nothing to do with.
pub(super) fn styled(open: &str, text: &str) -> String {
    if open.is_empty() {
        return text.to_owned();
    }
    format!("{open}{text}{RESET}")
}

/// Splits captured command output into logical lines for [`flush_lines`].
///
/// A trailing newline produces an empty final line, which would commit a blank
/// row and move the prompt down for no reason, so it is dropped.
pub(super) fn output_lines(bytes: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(bytes);
    let trimmed = text.strip_suffix('\n').unwrap_or(&text);
    if trimmed.is_empty() {
        return Vec::new();
    }
    trimmed.lines().map(str::to_owned).collect()
}

/// The first line of `text`, at most `limit` characters, `…` when cut.
pub(super) fn first_line_cut(text: &str, limit: usize) -> String {
    let first = text.lines().next().unwrap_or("").trim();
    if first.chars().count() <= limit {
        return first.to_owned();
    }
    let mut cut: String = first.chars().take(limit).collect();
    cut.push('…');
    cut
}

/// Formats an error as a note: its message, then its hint.
pub(super) fn error_note(err: &RuneError) -> String {
    match err.hint().and_then(rune_net::error::hint_in_session) {
        Some(hint) => format!("{}\n{hint}", err.message()),
        None => err.message().to_owned(),
    }
}

/// Returns the first non-empty line of a failed call's result, sanitized.
///
/// A structured error is a JSON object; its message is the line shown.
pub(super) fn error_line(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    let message = serde_json::from_str::<serde_json::Value>(line)
        .ok()
        .and_then(|value| {
            value
                .get("message")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        });
    let message = message.unwrap_or_else(|| line.to_owned());
    transcript::sanitize(message.lines().next().unwrap_or_default())
}

/// Counts something, in the singular when there is one.
pub(super) fn plural(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

/// Renders a duration the way a person reads it.
pub(super) fn format_elapsed(elapsed: std::time::Duration) -> String {
    let millis = elapsed.as_millis();
    if millis < 1000 {
        format!("{millis}ms")
    } else if millis < 60_000 {
        format!("{:.1}s", elapsed.as_secs_f64())
    } else {
        format!("{}m{:02}s", millis / 60_000, (millis / 1000) % 60)
    }
}

/// Cuts text to `width` columns, marking the cut.
pub(super) fn shorten(text: &str, width: usize, ascii: bool) -> String {
    let marker = if ascii { "..." } else { "\u{2026}" };
    if rune_term::width::str_width(text) <= width {
        return text.to_owned();
    }
    let mut out = String::new();
    let mut used: usize = 0;
    let room = width.saturating_sub(rune_term::width::str_width(marker));
    for ch in text.chars() {
        let cell = rune_term::width::str_width(ch.encode_utf8(&mut [0; 4]));
        if used.saturating_add(cell) > room {
            break;
        }
        used = used.saturating_add(cell);
        out.push(ch);
    }
    out.push_str(marker);
    out
}

/// Cuts text to `width` columns in the middle, keeping its start and its end
/// around the mark; the end keeps the larger half.
pub(super) fn shorten_middle(text: &str, width: usize, ascii: bool) -> String {
    let marker = if ascii { "..." } else { "\u{2026}" };
    if rune_term::width::str_width(text) <= width {
        return text.to_owned();
    }
    let room = width.saturating_sub(rune_term::width::str_width(marker));
    let head_room = room / 2;
    let tail_room = room.saturating_sub(head_room);
    let graphemes: Vec<&str> = rune_term::width::graphemes(text).collect();
    let mut head = String::new();
    let mut used = 0usize;
    for grapheme in &graphemes {
        let cell = rune_term::width::grapheme_width(grapheme);
        if used.saturating_add(cell) > head_room {
            break;
        }
        used = used.saturating_add(cell);
        head.push_str(grapheme);
    }
    let mut tail: Vec<&str> = Vec::new();
    let mut used = 0usize;
    for grapheme in graphemes.iter().rev() {
        let cell = rune_term::width::grapheme_width(grapheme);
        if used.saturating_add(cell) > tail_room {
            break;
        }
        used = used.saturating_add(cell);
        tail.push(grapheme);
    }
    tail.reverse();
    format!("{head}{marker}{}", tail.concat())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_characters_are_shown_and_cannot_be_written_out() {
        for (text, shown) in [
            (r"C:\Users\me\app", r"C:\Users\me\app"),
            ("a\u{1b}[2J\nb", "a<1b>[2J<0a>b"),
            ("x\u{202e}y\u{200b}", "x<202e>y<200b>"),
            // The same letters typed out are not the character.
            ("echo <1b>[2J", "echo <3c>1b>[2J"),
            (r"echo \x1b[2J", r"echo \x1b[2J"),
            (&format!("a{}b", " ".repeat(41)), "a<41 spaces>b"),
            ("  a  b ", "  a  b "),
            // Letters of other scripts are letters.
            (
                "\u{e9}\u{4e2d}\u{645}\u{1f600}",
                "\u{e9}\u{4e2d}\u{645}\u{1f600}",
            ),
            ("<\u{1b}>", "<<1b>>"),
            // An ordinary redirection stays readable.
            (
                "sort <in >out; cat <a>b <<EOF",
                "sort <in >out; cat <a>b <<EOF",
            ),
        ] {
            assert_eq!(show_hidden(text), shown, "{text:?}");
        }
        for ch in [
            '\u{2060}',
            '\u{61c}',
            '\u{e0072}',
            '\u{3164}',
            '\u{2028}',
            '\u{ad}',
            '\u{34f}',
            '\u{180e}',
            '\u{2800}',
            '\u{fe0f}',
            '\u{a0}',
            '\u{3000}',
        ] {
            let shown = show_hidden(&format!("make A{ch}B ok"));
            assert_eq!(shown, format!("make A<{:02x}>B ok", u32::from(ch)));
        }
    }
}

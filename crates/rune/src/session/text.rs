//! Small changes to text that is shown: cutting, counting, and taking out what a
//! terminal would act on.

use rune_core::error::RuneError;
use rune_term::transcript;

/// Returns true for the zero-width and direction-changing characters that
/// can make text read differently from what it is.
const fn is_invisible_format(ch: char) -> bool {
    matches!(
        ch,
        '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}'
    )
}

/// Shows control characters, invisible format characters and backslashes
/// escaped, so a line cannot hide what follows it or pass for another.
pub(super) fn escape_controls(text: &str) -> String {
    text.chars()
        .map(|ch| {
            let hidden = ch == '\\' || ch.is_control() || is_invisible_format(ch);
            if hidden {
                ch.escape_debug().to_string()
            } else {
                ch.to_string()
            }
        })
        .collect()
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

//! Reads `key = value` settings lines.

/// One setting from a line, or None for a blank line or a comment.
///
/// The key is everything before the first `=`, trimmed. The value is everything after it,
/// trimmed; a `#` starts a comment unless it is inside double quotes, and surrounding double
/// quotes are removed from the value.
pub fn parse_line(line: &str) -> Option<(String, String)> {
    let mut in_quotes = false;
    let mut end = line.len();
    for (i, c) in line.char_indices() {
        match c {
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => {
                end = i;
                break;
            }
            _ => {}
        }
    }
    let line = &line[..end];
    let (key, value) = line.split_once('=')?;
    let key = key.trim();
    if key.is_empty() {
        return None;
    }
    let mut value = value.trim();
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        value = &value[1..value.len() - 1];
    }
    Some((key.to_string(), value.to_string()))
}

//! Changing values in a TOML file without rewriting the rest of it.
//!
//! Parsing a file and writing it back drops its comments and reorders its
//! keys. Here a value is replaced where it stands, a new key is put with the
//! ones it belongs to, and every other byte is left alone. The edited text is
//! then parsed and compared with what the change should have produced, so a
//! layout this module does not understand is refused rather than damaged.

use std::ops::Range;

use rune_core::error::{ErrorCode, Result, RuneError};
use toml::{Table, Value};

/// One change to a file. A path names a key from the top of the document, so
/// `["models", "anthropic"]` is `anthropic` under `[models]`.
#[derive(Clone, PartialEq, Debug)]
pub enum Edit {
    /// Gives the key this value, replacing whatever it held.
    Set(Vec<String>, Value),
    /// Removes the key and everything under it.
    Remove(Vec<String>),
}

impl Edit {
    /// Sets the key at `path`.
    pub fn set(path: &[&str], value: Value) -> Self {
        Self::Set(path.iter().map(|part| (*part).to_owned()).collect(), value)
    }

    /// Removes the key at `path`.
    pub fn remove(path: &[&str]) -> Self {
        Self::Remove(path.iter().map(|part| (*part).to_owned()).collect())
    }
}

/// Reads a file's text as a table, or says what is wrong with it.
pub fn parse(text: &str) -> Result<Table> {
    toml::from_str(text).map_err(|err| {
        RuneError::new(
            ErrorCode::CorruptRecord,
            format!("the config file could not be parsed: {err}"),
        )
        .with_hint("repair the file, or move it aside")
    })
}

/// Applies `edits` to `text` in order and returns the new text.
///
/// A key that already holds the value is left as it is written.
pub fn apply(text: &str, edits: &[Edit]) -> Result<String> {
    let mut expected = parse(text)?;
    let mut edited = text.to_owned();
    for edit in edits {
        match edit {
            Edit::Set(path, value) => {
                let old = lookup(&expected, path).cloned();
                if old.as_ref() == Some(value) {
                    continue;
                }
                edited = set(&edited, path, old.as_ref(), value);
                insert(&mut expected, path, value);
            }
            Edit::Remove(path) => {
                if lookup(&expected, path).is_none() {
                    continue;
                }
                edited = remove(&edited, path);
                take(&mut expected, path);
            }
        }
    }
    if let Ok(mut written) = toml::from_str::<Table>(&edited) {
        // Taking `[servers.a]` out takes `servers` with it when nothing else
        // names it, and a table with nothing in it says the same as none.
        drop_empty(&mut written);
        drop_empty(&mut expected);
        if written == expected {
            return Ok(edited);
        }
    }
    Err(RuneError::new(
        ErrorCode::InvalidConfiguration,
        "the config file is laid out in a way that cannot be changed line by line",
    )
    .with_hint("make the change by hand with `rune config edit`"))
}

/// Removes the tables that hold nothing, at any depth.
fn drop_empty(table: &mut Table) {
    table.retain(|_, value| match value {
        Value::Table(inner) => {
            drop_empty(inner);
            !inner.is_empty()
        }
        _ => true,
    });
}

fn lookup<'a>(table: &'a Table, path: &[String]) -> Option<&'a Value> {
    let (last, parents) = path.split_last()?;
    let mut table = table;
    for part in parents {
        table = table.get(part)?.as_table()?;
    }
    table.get(last)
}

fn insert(table: &mut Table, path: &[String], value: &Value) {
    let Some((last, parents)) = path.split_last() else {
        return;
    };
    let mut table = table;
    for part in parents {
        let next = table
            .entry(part.clone())
            .or_insert_with(|| Value::Table(Table::new()));
        let Some(next) = next.as_table_mut() else {
            return;
        };
        table = next;
    }
    table.insert(last.clone(), value.clone());
}

fn take(table: &mut Table, path: &[String]) {
    let Some((last, parents)) = path.split_last() else {
        return;
    };
    let mut table = table;
    for part in parents {
        let Some(next) = table.get_mut(part).and_then(Value::as_table_mut) else {
            return;
        };
        table = next;
    }
    table.remove(last);
}

/// A header or a key with its value, and the lines it takes up.
struct Statement {
    /// The whole key, table included. For a header, the table's own path.
    path: Vec<String>,
    /// The value's bytes. `None` for a header.
    value: Option<Range<usize>>,
    /// First byte of its first line to the byte after its last line break.
    lines: Range<usize>,
    /// How many leading parts of `path` the header above it gives.
    under: usize,
    /// Whether it is an array of tables, or inside one.
    repeated: bool,
}

/// Splits a valid document into its statements.
fn scan(text: &str) -> Vec<Statement> {
    let bytes = text.as_bytes();
    let mut found: Vec<Statement> = Vec::new();
    let mut table: Vec<String> = Vec::new();
    let mut arrays: Vec<Vec<String>> = Vec::new();
    let mut repeated = false;
    let mut at = 0;
    while at < bytes.len() {
        let start = at;
        let content = skip_blanks(bytes, at);
        match bytes.get(content) {
            None => break,
            Some(b'\n' | b'\r' | b'#') => at = next_line(bytes, content),
            Some(b'[') => {
                let array = bytes.get(content.saturating_add(1)) == Some(&b'[');
                let open = content.saturating_add(if array { 2 } else { 1 });
                let close = find_outside_strings(bytes, open, b']');
                table = key_path(text.get(open..close).unwrap_or_default());
                if array {
                    arrays.push(table.clone());
                }
                repeated = arrays.iter().any(|array| table.starts_with(array));
                at = next_line(bytes, close);
                found.push(Statement {
                    path: table.clone(),
                    value: None,
                    lines: start..at,
                    under: table.len(),
                    repeated,
                });
            }
            Some(_) => {
                let equals = find_outside_strings(bytes, content, b'=');
                let mut path = table.clone();
                path.extend(key_path(text.get(content..equals).unwrap_or_default()));
                let from = skip_blanks(bytes, equals.saturating_add(1));
                let to = value_end(bytes, from);
                at = next_line(bytes, to);
                found.push(Statement {
                    path,
                    value: Some(from..to),
                    lines: start..at,
                    under: table.len(),
                    repeated,
                });
            }
        }
    }
    found
}

fn skip_blanks(bytes: &[u8], mut at: usize) -> usize {
    while matches!(bytes.get(at), Some(b' ' | b'\t')) {
        at = at.saturating_add(1);
    }
    at
}

/// Returns the byte after the line break that ends the line holding `at`.
fn next_line(bytes: &[u8], at: usize) -> usize {
    bytes
        .iter()
        .skip(at)
        .position(|byte| *byte == b'\n')
        .map_or(bytes.len(), |offset| {
            at.saturating_add(offset).saturating_add(1)
        })
}

/// Returns the byte after the string that starts at `at`, of any of the four
/// kinds.
fn skip_string(bytes: &[u8], at: usize) -> usize {
    let Some(quote) = bytes.get(at).copied() else {
        return bytes.len();
    };
    let fence =
        |at: usize| (0..3).all(|offset| bytes.get(at.saturating_add(offset)) == Some(&quote));
    let long = fence(at);
    let mut at = at.saturating_add(if long { 3 } else { 1 });
    while let Some(byte) = bytes.get(at) {
        if *byte == b'\\' && quote == b'"' {
            at = at.saturating_add(2);
        } else if *byte != quote || (long && !fence(at)) {
            at = at.saturating_add(1);
        } else if long {
            at = at.saturating_add(3);
            // The text may itself end in up to two quotes.
            while bytes.get(at) == Some(&quote) {
                at = at.saturating_add(1);
            }
            return at;
        } else {
            return at.saturating_add(1);
        }
    }
    bytes.len()
}

fn find_outside_strings(bytes: &[u8], mut at: usize, wanted: u8) -> usize {
    while let Some(byte) = bytes.get(at) {
        if *byte == wanted {
            return at;
        }
        at = if matches!(byte, b'"' | b'\'') {
            skip_string(bytes, at)
        } else {
            at.saturating_add(1)
        };
    }
    bytes.len()
}

/// Returns the byte after the value that starts at `from`, without the blanks
/// and the comment that may follow it.
fn value_end(bytes: &[u8], from: usize) -> usize {
    let mut at = from;
    let mut end = from;
    let mut depth = 0_usize;
    while let Some(byte) = bytes.get(at) {
        match byte {
            b'"' | b'\'' => {
                at = skip_string(bytes, at);
                end = at;
                continue;
            }
            b'#' if depth == 0 => break,
            b'#' => {
                at = next_line(bytes, at);
                continue;
            }
            b'\n' if depth == 0 => break,
            b'[' | b'{' => depth = depth.saturating_add(1),
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        at = at.saturating_add(1);
        if !byte.is_ascii_whitespace() {
            end = at;
        }
    }
    end
}

/// Reads a dotted key, quoted or not.
fn key_path(text: &str) -> Vec<String> {
    let mut path = Vec::new();
    let mut table = toml::from_str::<Table>(&format!("{} = 0", text.trim())).unwrap_or_default();
    while let Some((key, value)) = table.into_iter().next() {
        path.push(key);
        table = match value {
            Value::Table(inner) => inner,
            _ => break,
        };
    }
    path
}

/// Writes a dotted key, quoting the parts that need it.
fn key_text(path: &[String]) -> String {
    let parts: Vec<String> = path
        .iter()
        .map(|part| {
            let bare = !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
            if bare {
                part.clone()
            } else {
                Value::String(part.clone()).to_string()
            }
        })
        .collect();
    parts.join(".")
}

/// The line break the document uses.
fn line_break(text: &str) -> &'static str {
    if text.contains("\r\n") { "\r\n" } else { "\n" }
}

fn replaced(text: &str, range: &Range<usize>, with: &str) -> String {
    format!(
        "{}{with}{}",
        text.get(..range.start).unwrap_or_default(),
        text.get(range.end..).unwrap_or_default()
    )
}

/// Inserts whole lines at `at`, which is the start of a line or the end of a
/// document whose last line may lack its line break.
fn insert_lines(text: &str, at: usize, lines: &str) -> String {
    let before = text.get(..at).unwrap_or_default();
    let missing = if before.is_empty() || before.ends_with('\n') {
        ""
    } else {
        line_break(text)
    };
    replaced(text, &(at..at), &format!("{missing}{lines}"))
}

fn set(text: &str, path: &[String], old: Option<&Value>, value: &Value) -> String {
    let statements = scan(text);
    let written = statements
        .iter()
        .filter(|statement| !statement.repeated)
        .filter_map(|statement| Some((statement, statement.value.clone()?)));
    for (statement, range) in written {
        if statement.path == path {
            let source = text.get(range.clone()).unwrap_or_default();
            let new = match (old, value) {
                (Some(Value::Array(old)), Value::Array(new)) => array(source, old, new),
                _ => value.to_string(),
            };
            return replaced(text, &range, &new);
        }
        // `models = { anthropic = "x" }` holds the key inside its value.
        if let Some(inner) = path.strip_prefix(statement.path.as_slice()) {
            let source = text.get(range.clone()).unwrap_or_default();
            if let Some(Value::Table(mut table)) = toml::from_str::<Table>(&format!("v = {source}"))
                .ok()
                .and_then(|mut table| table.remove("v"))
            {
                insert(&mut table, inner, value);
                return replaced(text, &range, &Value::Table(table).to_string());
            }
        }
    }
    // A table that stands where the value belongs goes first.
    let cleared = if old.is_some() {
        remove(text, path)
    } else {
        text.to_owned()
    };
    add(&cleared, path, value)
}

/// Puts a key that is not in the document with the ones it belongs to.
fn add(text: &str, path: &[String], value: &Value) -> String {
    let Some((key, parents)) = path.split_last() else {
        return text.to_owned();
    };
    let end = line_break(text);
    let statements = scan(text);
    let indent = |statement: &Statement| {
        let line = text.get(statement.lines.clone()).unwrap_or_default();
        line.get(..skip_blanks(line.as_bytes(), 0))
            .unwrap_or_default()
            .to_owned()
    };
    let short = key_text(std::slice::from_ref(key));

    if parents.is_empty() {
        let last = statements
            .iter()
            .take_while(|statement| statement.value.is_some())
            .last();
        let (at, indent) = last.map_or((0, String::new()), |last| (last.lines.end, indent(last)));
        return insert_lines(text, at, &format!("{indent}{short} = {value}{end}"));
    }

    let header = statements.iter().position(|statement| {
        statement.value.is_none() && !statement.repeated && statement.path == parents
    });
    if let Some(header) = header {
        let last = statements
            .iter()
            .skip(header.saturating_add(1))
            .take_while(|statement| statement.value.is_some())
            .last()
            .or_else(|| statements.get(header));
        if let Some(last) = last {
            let line = format!("{}{short} = {value}{end}", indent(last));
            return insert_lines(text, last.lines.end, &line);
        }
    }
    // `models.openai = "x"` at the top is joined by another of its kind.
    let dotted = statements.iter().rfind(|statement| {
        statement.under == 0
            && statement.value.is_some()
            && statement.path.len() > parents.len()
            && statement.path.starts_with(parents)
    });
    if let Some(dotted) = dotted {
        let line = format!("{}{} = {value}{end}", indent(dotted), key_text(path));
        return insert_lines(text, dotted.lines.end, &line);
    }
    let gap = if text.trim().is_empty() || text.ends_with(&format!("{end}{end}")) {
        ""
    } else {
        end
    };
    insert_lines(
        text,
        text.len(),
        &format!("{gap}[{}]{end}{short} = {value}{end}", key_text(parents)),
    )
}

/// Drops every line that defines the key or something under it.
fn remove(text: &str, path: &[String]) -> String {
    let mut out = text.to_owned();
    for statement in scan(text).iter().rev() {
        if statement.path.starts_with(path) {
            out = replaced(&out, &statement.lines, "");
        }
    }
    out
}

/// Turns the array written as `source` from `old` into `new`.
///
/// Items put in or taken out leave the others, and the comments beside them,
/// as they are written. Any other change writes the array anew.
fn array(source: &str, old: &[Value], new: &[Value]) -> String {
    let items = array_items(source);
    if items.len() != old.len() || old.is_empty() || new.is_empty() {
        return Value::Array(new.to_vec()).to_string();
    }
    let mut held = old.iter().peekable();
    let added: Vec<(usize, &Value)> = new
        .iter()
        .enumerate()
        .filter(|(_, item)| held.next_if(|next| next == item).is_none())
        .collect();
    if held.peek().is_none() {
        return added
            .into_iter()
            .fold(source.to_owned(), |text, (index, item)| {
                insert_item(&text, index, item)
            });
    }
    let mut kept = new.iter().peekable();
    let gone: Vec<usize> = old
        .iter()
        .enumerate()
        .filter(|(_, item)| kept.next_if(|next| next == item).is_none())
        .map(|(index, _)| index)
        .collect();
    if kept.peek().is_some() {
        return Value::Array(new.to_vec()).to_string();
    }
    gone.iter()
        .rev()
        .fold(source.to_owned(), |text, index| remove_item(&text, *index))
}

/// Returns where each item of an array stands in its source.
fn array_items(source: &str) -> Vec<Range<usize>> {
    let bytes = source.as_bytes();
    let mut items = Vec::new();
    let mut at = 1;
    while let Some(byte) = bytes.get(at) {
        match byte {
            b']' => break,
            b'#' => at = next_line(bytes, at),
            b',' => at = at.saturating_add(1),
            byte if byte.is_ascii_whitespace() => at = at.saturating_add(1),
            _ => {
                let end = item_end(bytes, at);
                items.push(at..end);
                at = end.max(at.saturating_add(1));
            }
        }
    }
    items
}

fn item_end(bytes: &[u8], from: usize) -> usize {
    let mut at = from;
    let mut depth = 0_usize;
    while let Some(byte) = bytes.get(at) {
        match byte {
            b'"' | b'\'' => {
                at = skip_string(bytes, at);
                continue;
            }
            b',' | b']' | b'#' if depth == 0 => break,
            b'#' => {
                at = next_line(bytes, at);
                continue;
            }
            b'[' | b'{' => depth = depth.saturating_add(1),
            b']' | b'}' => depth = depth.saturating_sub(1),
            byte if depth == 0 && byte.is_ascii_whitespace() => break,
            _ => {}
        }
        at = at.saturating_add(1);
    }
    at
}

/// Returns where the comma after an item is, when it has one.
fn comma_after(bytes: &[u8], mut at: usize) -> Option<usize> {
    loop {
        match bytes.get(at)? {
            b',' => return Some(at),
            b'#' => at = next_line(bytes, at),
            byte if byte.is_ascii_whitespace() => at = at.saturating_add(1),
            _ => return None,
        }
    }
}

/// Returns the start of the line holding `at`.
fn line_start(text: &str, at: usize) -> usize {
    text.get(..at)
        .and_then(|before| before.rfind('\n'))
        .map_or(0, |found| found.saturating_add(1))
}

fn is_blank(text: &str, range: Range<usize>) -> bool {
    text.get(range).is_some_and(|part| part.trim().is_empty())
}

/// Puts an item at `index`, after the line of the item before it.
fn insert_item(source: &str, index: usize, item: &Value) -> String {
    let bytes = source.as_bytes();
    let items = array_items(source);
    let Some(following) = items.get(index) else {
        return append_item(source, item);
    };
    let before = index
        .checked_sub(1)
        .and_then(|index| items.get(index))
        .and_then(|item| comma_after(bytes, item.end));
    let anchor = before.map_or(1, |comma| comma.saturating_add(1));
    let line = next_line(bytes, anchor);
    let rest = source.get(anchor..line).unwrap_or_default().trim();
    if line <= following.start && (rest.is_empty() || rest.starts_with('#')) {
        let first = line_start(source, following.start);
        let indent = if is_blank(source, first..following.start) {
            source.get(first..following.start).unwrap_or_default()
        } else {
            "  "
        };
        let added = format!("{indent}{item},{}", line_break(source));
        return replaced(source, &(line..line), &added);
    }
    replaced(
        source,
        &(following.start..following.start),
        &format!("{item}, "),
    )
}

/// Puts an item after the last one.
fn append_item(source: &str, item: &Value) -> String {
    let bytes = source.as_bytes();
    let (Some(last), Some(close)) = (array_items(source).pop(), source.rfind(']')) else {
        return format!("[{item}]");
    };
    let comma = comma_after(bytes, last.end);
    let closing_line = line_start(source, close);
    if closing_line > last.end && is_blank(source, closing_line..close) {
        // The bracket has a line of its own, so the item gets one too.
        let first = line_start(source, last.start);
        let indent = if is_blank(source, first..last.start) {
            source.get(first..last.start).unwrap_or_default()
        } else {
            "  "
        };
        let end = line_break(source);
        let trailing = if comma.is_some() { "," } else { "" };
        let line = format!("{indent}{item}{trailing}{end}");
        let added = replaced(source, &(closing_line..closing_line), &line);
        return match comma {
            Some(_) => added,
            None => replaced(&added, &(last.end..last.end), ","),
        };
    }
    match comma {
        Some(comma) => {
            let after = comma.saturating_add(1);
            replaced(source, &(after..after), &format!(" {item}"))
        }
        None => replaced(source, &(last.end..last.end), &format!(", {item}")),
    }
}

fn remove_item(source: &str, index: usize) -> String {
    let bytes = source.as_bytes();
    let items = array_items(source);
    let Some(item) = items.get(index) else {
        return source.to_owned();
    };
    let comma = comma_after(bytes, item.end);
    let end = comma.map_or(item.end, |comma| comma.saturating_add(1));
    let first = line_start(source, item.start);
    let line = next_line(bytes, end);
    let rest = source.get(end..line).unwrap_or_default().trim();
    if first > 0
        && is_blank(source, first..item.start)
        && (rest.is_empty() || rest.starts_with('#'))
    {
        return replaced(source, &(first..line), "");
    }
    match (
        comma,
        index.checked_sub(1).and_then(|index| items.get(index)),
    ) {
        // The last item takes the comma before it along.
        (None, Some(previous)) => replaced(source, &(previous.end..item.end), ""),
        _ => replaced(source, &(item.start..skip_blanks(bytes, end)), ""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn string(value: &str) -> Value {
        Value::String(value.to_owned())
    }

    fn strings(values: &[&str]) -> Value {
        Value::Array(values.iter().map(|value| string(value)).collect())
    }

    fn set_one(text: &str, path: &[&str], value: Value) -> String {
        apply(text, &[Edit::set(path, value)]).expect("edited")
    }

    #[test]
    fn a_value_is_replaced_where_it_stands() {
        assert_eq!(
            set_one(
                "# mine\n  provider   = 'openai' # work account\r\n\n[models]\n",
                &["provider"],
                string("ollama")
            ),
            "# mine\n  provider   = \"ollama\" # work account\r\n\n[models]\n"
        );
    }

    #[test]
    fn a_value_already_held_changes_nothing() {
        let text = "provider = 'openai'\n[models]\n  openai = 'a' # why\n";
        assert_eq!(set_one(text, &["provider"], string("openai")), text);
        assert_eq!(set_one(text, &["models", "openai"], string("a")), text);
    }

    #[test]
    fn a_new_key_joins_the_table_it_belongs_to() {
        assert_eq!(
            set_one(
                "[models] # per provider\n  openai = \"a\"\n\n# about the theme\n[theme]\nx = 1\n",
                &["models", "anthropic"],
                string("b")
            ),
            "[models] # per provider\n  openai = \"a\"\n  anthropic = \"b\"\n\n# about the theme\n[theme]\nx = 1\n"
        );
        assert_eq!(
            set_one("[models]\n[x]\ny = 1\n", &["models", "a.b"], string("b")),
            "[models]\n\"a.b\" = \"b\"\n[x]\ny = 1\n"
        );
    }

    #[test]
    fn a_missing_table_is_added_at_the_end() {
        assert_eq!(
            set_one("a = 1", &["models", "x"], string("b")),
            "a = 1\n\n[models]\nx = \"b\"\n"
        );
        assert_eq!(
            set_one("", &["models", "x"], string("b")),
            "[models]\nx = \"b\"\n"
        );
        assert_eq!(
            set_one(
                "[models.openai]\r\nid = \"a\"\r\n",
                &["models", "x"],
                string("b")
            ),
            "[models.openai]\r\nid = \"a\"\r\n\r\n[models]\r\nx = \"b\"\r\n"
        );
    }

    #[test]
    fn dotted_and_inline_tables_are_changed_in_their_own_form() {
        assert_eq!(
            set_one(
                "models.openai = \"a\" # one\nz = 1\n",
                &["models", "x"],
                string("b")
            ),
            "models.openai = \"a\" # one\nmodels.x = \"b\"\nz = 1\n"
        );
        assert_eq!(
            set_one(
                "models = { openai = \"a\" } # one\n",
                &["models", "x"],
                string("b")
            ),
            "models = { openai = \"a\", x = \"b\" } # one\n"
        );
    }

    #[test]
    fn a_table_gives_way_to_a_value() {
        assert_eq!(
            set_one(
                "[models]\nopenai = \"a\"\n\n[models.x]\nid = \"old\"\ncontext_window = 9\n\n[z]\nk = 1\n",
                &["models", "x"],
                string("new")
            ),
            "[models]\nopenai = \"a\"\nx = \"new\"\n\n\n[z]\nk = 1\n"
        );
    }

    #[test]
    fn a_key_inside_strings_and_arrays_is_not_mistaken_for_one() {
        let text = "note = \"\"\"\nprovider = 'no'\n[models]\"\"\"\nlist = [\n  \"[x]\", # ]\n  'provider = 1',\n]\n[[permission.rules]]\nprovider = 'neither'\n";
        assert_eq!(
            set_one(text, &["provider"], string("p")),
            text.replace("]\n[[perm", "]\nprovider = \"p\"\n[[perm")
        );
    }

    #[test]
    fn a_removed_key_takes_only_its_own_lines() {
        assert_eq!(
            apply(
                "# a\nanonymous = true # local\n# b\nlist = [\n 1,\n]\n",
                &[Edit::remove(&["anonymous"]), Edit::remove(&["list"])]
            )
            .expect("edited"),
            "# a\n# b\n"
        );
    }

    #[test]
    fn an_array_grows_and_shrinks_around_its_comments() {
        let text = "dirs = [ # extra\n    \"a\", # main\n    \"b\" # lib\n] # end\n";
        let grown = set_one(text, &["dirs"], strings(&["a", "b", "c"]));
        assert_eq!(
            grown,
            "dirs = [ # extra\n    \"a\", # main\n    \"b\", # lib\n    \"c\"\n] # end\n"
        );
        assert_eq!(
            set_one(&grown, &["dirs"], strings(&["b", "c"])),
            "dirs = [ # extra\n    \"b\", # lib\n    \"c\"\n] # end\n"
        );
        assert_eq!(
            set_one(text, &["dirs"], strings(&["0", "a", "ab", "b"])),
            "dirs = [ # extra\n    \"0\",\n    \"a\", # main\n    \"ab\",\n    \"b\" # lib\n] # end\n"
        );
        assert_eq!(
            set_one(
                "dirs = ['a', 'b']\n",
                &["dirs"],
                strings(&["0", "a", "ab", "b"])
            ),
            "dirs = [\"0\", 'a', \"ab\", 'b']\n"
        );
        let trailing = "dirs = [\n\t\"a\",\n]\n";
        assert_eq!(
            set_one(trailing, &["dirs"], strings(&["a", "c"])),
            "dirs = [\n\t\"a\",\n\t\"c\",\n]\n"
        );
        assert_eq!(
            set_one("dirs = ['a', 'b']\n", &["dirs"], strings(&["a", "b", "c"])),
            "dirs = ['a', 'b', \"c\"]\n"
        );
        assert_eq!(
            set_one("dirs = ['a', 'b']\n", &["dirs"], strings(&["a"])),
            "dirs = ['a']\n"
        );
        assert_eq!(
            set_one("dirs = ['a', 'b']\n", &["dirs"], strings(&["b"])),
            "dirs = ['b']\n"
        );
        assert_eq!(
            set_one("dirs = []\n", &["dirs"], strings(&["a"])),
            "dirs = [\"a\"]\n"
        );
        assert_eq!(
            set_one("dirs = ['a', 'b']\n", &["dirs"], strings(&["b", "a"])),
            "dirs = [\"b\", \"a\"]\n"
        );
    }

    #[test]
    fn a_file_that_does_not_parse_is_refused() {
        let err = apply("not = = toml", &[Edit::set(&["a"], string("b"))]).expect_err("refused");
        assert_eq!(err.code(), ErrorCode::CorruptRecord);
    }
}

//! The `key: value` frontmatter block at the top of a markdown file.
//!
//! Command files and agent profiles share this reader, so one file format
//! means the same thing wherever it is read. Each reader decides which keys it
//! understands; this module only splits the block from the body.

/// Splits a file into its frontmatter pairs and its body.
///
/// A file that does not open with `---` has no frontmatter and is returned
/// whole as the body. A leading byte order mark is dropped. Blank lines and
/// lines starting with `#` inside the block are skipped. Values lose one layer
/// of surrounding quotes. A block that is opened but never closed, or a line
/// that is not a `key: value` pair, is refused with the reason.
pub fn split(text: &str) -> Result<(Vec<(String, String)>, String), String> {
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some(rest) = trimmed.strip_prefix("---") else {
        return Ok((Vec::new(), trimmed.to_owned()));
    };
    let rest = rest.strip_prefix('\n').unwrap_or(rest);

    let Some(end) = rest.find("\n---") else {
        return Err(String::from(
            "the frontmatter block is opened but never closed",
        ));
    };
    let header = &rest[..end];
    let body = rest[end..]
        .trim_start_matches("\n---")
        .trim_start_matches('\n')
        .to_owned();

    let mut pairs = Vec::new();
    for line in header.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            return Err(format!("`{line}` is not a `key: value` pair"));
        };
        let value = value.trim().trim_matches(['"', '\'']).to_owned();
        pairs.push((key.trim().to_owned(), value));
    }
    Ok((pairs, body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_block_yields_pairs_and_the_body() {
        let (pairs, body) =
            split("\u{feff}---\n# note\ndescription: \"Review\"\n\nmodel: m\n---\nBody\n")
                .expect("split");
        assert_eq!(
            pairs,
            [
                ("description".to_owned(), "Review".to_owned()),
                ("model".to_owned(), "m".to_owned()),
            ]
        );
        assert_eq!(body, "Body\n");
    }

    #[test]
    fn a_file_without_a_block_is_all_body() {
        let (pairs, body) = split("Just text\n").expect("split");
        assert!(pairs.is_empty());
        assert_eq!(body, "Just text\n");
    }

    #[test]
    fn unclosed_blocks_and_bare_lines_are_refused() {
        assert!(split("---\ndescription: x\n").is_err());
        assert!(split("---\nnot a pair\n---\n").is_err());
    }
}

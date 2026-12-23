//! What a command printed, without what only a terminal needs.
//!
//! A result is sent again with every later request of the conversation, so bytes
//! that tell the model nothing are paid for many times. Two kinds are common:
//! the carriage return before each line feed on Windows, and a progress line
//! that is redrawn a hundred times over itself.

/// Ends every line with a line feed alone and keeps only the last state of a
/// progress line, which is what a person at a terminal is left with.
///
/// Text between carriage returns that is not recognisably one line drawn again
/// is kept as it is: a file may use them to end its lines.
pub(crate) fn plain(output: String) -> String {
    if !output.contains('\r') {
        return output;
    }
    let mut out = String::with_capacity(output.len());
    for line in output.split_inclusive('\n') {
        let (text, end) = match line.strip_suffix('\n') {
            Some(text) => (text.trim_end_matches('\r'), "\n"),
            None => (line, ""),
        };
        let mut states = text.split('\r').peekable();
        let mut kept = false;
        while let Some(state) = states.next() {
            if states.peek().is_some_and(|next| redraws(state, next)) {
                continue;
            }
            if kept {
                out.push('\r');
            }
            kept = true;
            out.push_str(state);
        }
        out.push_str(end);
    }
    out
}

/// Whether `next` is the progress line `state` drawn again: the same words, and
/// a measure of progress or nothing but the symbols of a spinner to tell them
/// apart.
fn redraws(state: &str, next: &str) -> bool {
    if state.is_empty() {
        return true;
    }
    if next.is_empty() || !letters(state).eq(letters(next)) {
        return false;
    }
    let named = letters(state).next().is_some();
    let measured = |text: &str| {
        text.contains('%')
            || text.contains("--:--")
            || named
                && text.as_bytes().windows(3).any(|three| {
                    three[1] == b'/' && three[0].is_ascii_digit() && three[2].is_ascii_digit()
                })
    };
    (measured(state) && measured(next)) || (named && digits(state).eq(digits(next)))
}

fn letters(text: &str) -> impl Iterator<Item = char> + '_ {
    text.chars().filter(|c| c.is_alphabetic())
}

fn digits(text: &str) -> impl Iterator<Item = char> + '_ {
    text.chars().filter(char::is_ascii_digit)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(output: &str) -> String {
        plain(output.to_owned())
    }

    #[test]
    fn windows_line_ends_become_line_feeds() {
        assert_eq!(shown("one\r\ntwo\r\r\n\r\nlast"), "one\ntwo\n\nlast");
        assert_eq!(shown("no change\n"), "no change\n");
    }

    #[test]
    fn a_progress_line_keeps_its_last_state() {
        let bar: Vec<String> = (0..=100)
            .map(|percent| format!("downloading {percent:3}% [{}]", "#".repeat(percent / 4)))
            .collect();
        let bar = format!("\r{}", bar.join("\r"));
        assert_eq!(
            shown(&format!("start\n{bar}\ndone\n")),
            format!("start\ndownloading 100% [{}]\ndone\n", "#".repeat(25))
        );
        // Bars that measure in counts, in times, and by turning.
        assert_eq!(shown("tests 1/3\rtests 2/3\rtests 3/3\n"), "tests 3/3\n");
        assert_eq!(
            shown("  0  0 --:--:-- --:--:-- 0\r 50  9 --:--:-- --:--:-- 7\n"),
            " 50  9 --:--:-- --:--:-- 7\n"
        );
        assert_eq!(shown("| Building\r/ Building\r- Building"), "- Building");
    }

    #[test]
    fn text_that_is_not_one_line_drawn_again_is_kept() {
        for text in [
            // A file whose lines end with carriage returns.
            "alpha\rbeta\rgamma",
            "1,2\r3,4\r5,6",
            "01/02\r03/04\n",
            "item 1\ritem 2\n",
            // Each state names something the last one does not.
            "10% compiling core\r20% compiling net\n",
            "warning: low disk\r100% done\n",
        ] {
            assert_eq!(shown(text), text);
        }
        // An unfinished line may still be drawn over.
        assert_eq!(shown("working\r"), "working\r");
    }
}

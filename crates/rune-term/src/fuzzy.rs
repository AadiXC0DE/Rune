//! Scoring a typed query against candidate names.
//!
//! One scorer serves command names, picker entries and workspace paths, so
//! `/mdl`, `gpt5` and `srcmain` rank by the same rules everywhere: matched
//! characters count, a match at the start of a word counts more, runs of
//! adjacent matches count more, and the gaps between matches cost.

/// Starts tried per candidate, so a name full of one letter stays cheap.
const MAX_STARTS: usize = 16;
/// The most the gaps in one match can cost, so a long name with a clean match
/// is not buried under a short one with a poor match.
const MAX_GAP_PENALTY: i64 = 15;

/// Folds a character for comparison, ignoring case.
#[must_use]
pub fn fold(ch: char) -> char {
    ch.to_lowercase().next().unwrap_or(ch)
}

/// Returns whether position `at` begins a word: the start of the text, after a
/// separator, or a capital letter after a lowercase one.
fn word_start(original: &[char], at: usize) -> bool {
    let Some(previous) = at.checked_sub(1).and_then(|before| original.get(before)) else {
        return true;
    };
    matches!(previous, '/' | '\\' | '_' | '-' | '.' | ' ' | ':')
        || (previous.is_lowercase() && original.get(at).is_some_and(|ch| ch.is_uppercase()))
}

/// Scores `query` against one candidate, or `None` when the candidate does not
/// hold the query's characters in order.
///
/// `original` is the candidate as written and `folded` the same characters
/// passed through [`fold`]; `query` must already be folded. Matches at or
/// after `focus` score a little more, which lets a path favour its file name
/// over its directories. An empty query scores zero.
#[must_use]
pub fn score(original: &[char], folded: &[char], query: &[char], focus: usize) -> Option<i64> {
    let Some(&first) = query.first() else {
        return Some(0);
    };
    let mut best = None;
    let starts = folded
        .iter()
        .enumerate()
        .filter(|(_, ch)| **ch == first)
        .map(|(at, _)| at)
        .take(MAX_STARTS);
    for start in starts {
        let mut total: i64 = 0;
        let mut previous: Option<usize> = None;
        let mut from = start;
        let mut complete = true;
        for &wanted in query {
            let Some(at) = folded
                .get(from..)
                .and_then(|rest| rest.iter().position(|&ch| ch == wanted))
                .map(|offset| from.saturating_add(offset))
            else {
                complete = false;
                break;
            };
            total = total.saturating_add(1);
            if word_start(original, at) {
                total = total.saturating_add(5);
            }
            if previous.is_some_and(|before| before.saturating_add(1) == at) {
                total = total.saturating_add(3);
            }
            if at >= focus {
                total = total.saturating_add(2);
            }
            previous = Some(at);
            from = at.saturating_add(1);
        }
        if !complete {
            // A later start only has less text to match in.
            break;
        }
        let span = previous.map_or(0, |last| last.saturating_sub(start).saturating_add(1));
        let gaps = span.saturating_sub(query.len());
        let penalty = i64::try_from(gaps).unwrap_or(i64::MAX).min(MAX_GAP_PENALTY);
        let total = total.saturating_sub(penalty);
        if best.is_none_or(|known| total > known) {
            best = Some(total);
        }
    }
    best
}

/// Scores `query` against `name`, folding both.
#[must_use]
pub fn score_str(query: &str, name: &str) -> Option<i64> {
    let query: Vec<char> = query.chars().map(fold).collect();
    let original: Vec<char> = name.chars().collect();
    let folded: Vec<char> = original.iter().copied().map(fold).collect();
    score(&original, &folded, &query, 0)
}

/// Returns the indexes of `names` that match `word`, best first.
///
/// Names that start with the word come first, in table order, so the name
/// being typed stays above a longer one that merely contains it. Names that
/// hold the word's characters in order follow, best scored first and in table
/// order among equals. Both comparisons ignore case; an empty word matches
/// every name in table order.
#[must_use]
pub fn rank(word: &str, names: &[&str]) -> Vec<usize> {
    let query: Vec<char> = word.chars().map(fold).collect();
    let mut prefixed = Vec::new();
    let mut scored: Vec<(i64, usize)> = Vec::new();
    for (index, name) in names.iter().enumerate() {
        let original: Vec<char> = name.chars().collect();
        let folded: Vec<char> = original.iter().copied().map(fold).collect();
        if folded.starts_with(&query) {
            prefixed.push(index);
        } else if let Some(points) = score(&original, &folded, &query, 0) {
            scored.push((points, index));
        }
    }
    rune_core::sort::by(&mut scored, |(left, left_index), (right, right_index)| {
        right.cmp(left).then(left_index.cmp(right_index))
    });
    prefixed.extend(scored.into_iter().map(|(_, index)| index));
    prefixed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefixes_lead_and_keep_table_order() {
        let names = ["models", "model", "budget"];
        assert_eq!(rank("mod", &names), [0, 1]);
        assert_eq!(rank("", &names), [0, 1, 2]);
    }

    #[test]
    fn subsequences_rank_by_word_starts_not_table_order() {
        let names = ["status", "statusline", "tasks", "terminal-setup"];
        // `t` opens `tasks` and `terminal-setup`; the others only contain the
        // letters, which is why table order alone listed them first.
        assert_eq!(rank("ts", &names), [2, 3, 0, 1]);
    }

    #[test]
    fn a_skipped_letter_still_finds_the_name() {
        let names = ["help", "model", "export"];
        assert_eq!(rank("mdl", &names), [1]);
        assert!(rank("ldm", &names).is_empty());
    }

    #[test]
    fn punctuation_in_a_name_does_not_block_a_match() {
        assert!(score_str("gpt5", "gpt-5.1-codex").is_some());
        assert!(score_str("sonnet45", "claude-sonnet-4-5").is_some());
        assert!(score_str("gpt6", "gpt-5.1-codex").is_none());
    }

    #[test]
    fn adjacent_matches_beat_scattered_ones() {
        let tight = score_str("ctx", "ctx-tool");
        let loose = score_str("ctx", "cutbox");
        assert!(tight > loose, "{tight:?} {loose:?}");
    }

    #[test]
    fn case_is_ignored_and_camel_case_starts_a_word() {
        assert!(score_str("MDL", "model").is_some());
        let camel = score_str("fb", "FooBar");
        let flat = score_str("fb", "foobar");
        assert!(camel > flat, "{camel:?} {flat:?}");
    }
}

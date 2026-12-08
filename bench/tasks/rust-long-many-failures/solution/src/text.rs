pub fn word_count(text: &str) -> usize {
    text.split_whitespace().count()
}

/// The words in reverse order, separated by single spaces.
pub fn reverse_words(text: &str) -> String {
    text.split_whitespace().rev().collect::<Vec<_>>().join(" ")
}

/// Ignores case and anything that is not a letter or digit.
pub fn is_palindrome(text: &str) -> bool {
    let clean: Vec<char> = text.chars().filter(|c| c.is_alphanumeric()).flat_map(|c| c.to_lowercase()).collect();
    clean.iter().eq(clean.iter().rev())
}

//! How many tokens a text takes, before anybody has counted them.

/// Divisor applied to a byte count to estimate tokens.
///
/// Four bytes per token is the long-standing working figure for English text and
/// source code in the byte-pair vocabularies the current models use. It applies
/// to whatever the provider has not yet counted.
pub const DEFAULT_BYTES_PER_TOKEN: u64 = 4;

/// Estimates tokens from a byte count, rounding up.
#[must_use]
pub fn estimate_tokens(bytes: u64) -> u64 {
    bytes.div_ceil(DEFAULT_BYTES_PER_TOKEN)
}

/// Estimates the tokens of a text by what it is made of.
///
/// Four bytes a token holds for prose. A table of numbers has less than one and a half:
/// models read two or three digits at a time, and most signs and line ends on their own.
/// So those are counted, and the larger of the two is taken.
#[must_use]
pub fn text_tokens(text: &[u8]) -> u64 {
    let mut tokens = 0_u64;
    let (mut digits, mut letters) = (0_u64, 0_u64);
    for byte in text {
        if byte.is_ascii_digit() {
            // One for each two of a row of digits.
            tokens = tokens.saturating_add(u64::from(digits % 2 == 0));
            digits = digits.saturating_add(1);
            letters = 0;
            continue;
        }
        digits = 0;
        if byte.is_ascii_alphabetic() || !byte.is_ascii() {
            // One for each word, and more for a long one.
            tokens = tokens.saturating_add(u64::from(letters % 6 == 0));
            letters = letters.saturating_add(1);
        } else {
            letters = 0;
            let alone = !byte.is_ascii_whitespace() || *byte == b'\n';
            tokens = tokens.saturating_add(u64::from(alone));
        }
    }
    tokens.max(estimate_tokens(text.len() as u64))
}

use toolbox::{base64, case, luhn, num, stats, text};

#[test]
fn luhn_accepts_a_valid_number() {
    assert!(luhn::valid("4539 3195 0343 6467"));
    assert!(!luhn::valid("4539 3195 0343 6468"));
}

#[test]
fn base64_encodes_whole_and_partial_groups() {
    assert_eq!(base64::encode(b"Man"), "TWFu");
    assert_eq!(base64::encode(b"Ma"), "TWE=");
    assert_eq!(base64::encode(b"M"), "TQ==");
}

#[test]
fn base64_round_trip() {
    assert_eq!(base64::decode("TWFu").as_deref(), Some(&b"Man"[..]));
}

#[test]
fn snake_case_keeps_acronyms_together() {
    assert_eq!(case::snake("HTTPServerError"), "http_server_error");
}

#[test]
fn mean_of_nothing_is_none() {
    assert_eq!(stats::mean(&[]), None);
}

#[test]
fn variance_is_the_sample_variance() {
    assert_eq!(stats::variance(&[2.0, 4.0, 4.0, 4.0, 5.0, 5.0, 7.0, 9.0]), Some(32.0 / 7.0));
}

#[test]
fn mode_prefers_the_smallest_tie() {
    assert_eq!(stats::mode(&[3, 1, 3, 1, 2]), Some(1));
}

#[test]
fn words_are_counted_across_any_whitespace() {
    assert_eq!(text::word_count("  one two\tthree\n"), 3);
}

#[test]
fn reversed_words_have_single_spaces() {
    assert_eq!(text::reverse_words(" a  b c "), "c b a");
}

#[test]
fn palindromes_ignore_punctuation() {
    assert!(text::is_palindrome("A man, a plan, a canal: Panama"));
}

#[test]
fn gcd_is_never_negative() {
    assert_eq!(num::gcd(12, -18), 6);
}

#[test]
fn hex_prefix_in_either_case() {
    assert_eq!(num::parse_hex("0XfF"), Some(255));
}

#[test]
fn digit_sums() {
    assert_eq!(num::digit_sum(-905), 14);
}

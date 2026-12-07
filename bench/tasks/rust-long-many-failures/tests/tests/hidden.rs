use toolbox::{base64, case, luhn, num, stats, text};

#[test]
fn luhn_more() {
    assert!(luhn::valid("79927398713"));
    assert!(!luhn::valid("79927398710"));
    assert!(!luhn::valid("0"));
    assert!(!luhn::valid("4539-3195"));
    assert!(luhn::valid("059"));
}

#[test]
fn base64_more() {
    for (raw, enc) in [(&b""[..], ""), (b"f", "Zg=="), (b"fo", "Zm8="), (b"foo", "Zm9v"), (b"foob", "Zm9vYg=="), (b"fooba", "Zm9vYmE="), (b"foobar", "Zm9vYmFy")] {
        assert_eq!(base64::encode(raw), enc);
        assert_eq!(base64::decode(enc).as_deref(), Some(raw));
    }
    assert_eq!(base64::decode("Zg="), None);
    assert_eq!(base64::decode("Zg==Zg=="), None);
    assert_eq!(base64::decode("Z!=="), None);
    let all: Vec<u8> = (0..=255).collect();
    assert_eq!(base64::decode(&base64::encode(&all)), Some(all));
}

#[test]
fn snake_more() {
    assert_eq!(case::snake("helloWorld"), "hello_world");
    assert_eq!(case::snake("XMLHttpRequest"), "xml_http_request");
    assert_eq!(case::snake("already_snake"), "already_snake");
    assert_eq!(case::snake("Version2Update"), "version2_update");
    assert_eq!(case::snake("kebab-case words"), "kebab_case_words");
    assert_eq!(case::snake("ID"), "id");
}

#[test]
fn stats_more() {
    assert_eq!(stats::mean(&[1.0, 2.0]), Some(1.5));
    assert_eq!(stats::variance(&[5.0]), None);
    assert_eq!(stats::variance(&[1.0, 3.0]), Some(2.0));
    assert_eq!(stats::mode(&[]), None);
    assert_eq!(stats::mode(&[7, -2, 7, -2, 9]), Some(-2));
    assert_eq!(stats::mode(&[4, 4, 4, 1]), Some(4));
}

#[test]
fn text_more() {
    assert_eq!(text::word_count(""), 0);
    assert_eq!(text::word_count("   "), 0);
    assert_eq!(text::reverse_words("one"), "one");
    assert_eq!(text::reverse_words("\tx\ny "), "y x");
    assert!(text::is_palindrome("No 'x' in Nixon"));
    assert!(!text::is_palindrome("ab, c"));
    assert!(text::is_palindrome(""));
}

#[test]
fn numbers_more() {
    assert_eq!(num::gcd(0, 0), 0);
    assert_eq!(num::gcd(0, -5), 5);
    assert_eq!(num::gcd(-4, -6), 2);
    assert_eq!(num::gcd(i64::MIN, 6), 2);
    assert_eq!(num::parse_hex("ff"), Some(255));
    assert_eq!(num::parse_hex("0x"), None);
    assert_eq!(num::parse_hex("0xG1"), None);
    assert_eq!(num::digit_sum(i64::MIN), 89);
}

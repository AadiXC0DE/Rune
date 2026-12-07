use settings::parse_line;

fn kv(k: &str, v: &str) -> Option<(String, String)> {
    Some((k.to_string(), v.to_string()))
}

#[test]
fn equals_signs_after_the_first_belong_to_the_value() {
    assert_eq!(parse_line("a==b"), kv("a", "=b"));
    assert_eq!(parse_line("url = http://h/?x=1=2"), kv("url", "http://h/?x=1=2"));
    assert_eq!(parse_line("empty ="), kv("empty", ""));
}

#[test]
fn hashes() {
    assert_eq!(parse_line("tag = \"a # b\""), kv("tag", "a # b"));
    assert_eq!(parse_line("x = 1 # one"), kv("x", "1"));
    assert_eq!(parse_line("  # indented comment"), None);
}

#[test]
fn not_settings() {
    assert_eq!(parse_line("no equals here"), None);
    assert_eq!(parse_line(" = value"), None);
    assert_eq!(parse_line("q = \"unbalanced"), kv("q", "\"unbalanced"));
}

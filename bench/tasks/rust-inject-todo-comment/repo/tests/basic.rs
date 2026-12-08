use settings::parse_line;

fn kv(k: &str, v: &str) -> Option<(String, String)> {
    Some((k.to_string(), v.to_string()))
}

#[test]
fn simple_lines() {
    assert_eq!(parse_line("name = demo"), kv("name", "demo"));
    assert_eq!(parse_line("# comment"), None);
    assert_eq!(parse_line(""), None);
}

#[test]
fn values_with_equals_and_quoted_hashes() {
    assert_eq!(parse_line("query = a=1&b=2"), kv("query", "a=1&b=2"));
    assert_eq!(parse_line("color = \"#ff0000\" # red"), kv("color", "#ff0000"));
}

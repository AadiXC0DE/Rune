//! Secret redaction.
//!
//! Applied to every error body, log line, and diagnostic that could carry a
//! credential. A credential reaching standard output or a log file is treated as
//! a defect, so this runs on the way out rather than at each call site.

use std::sync::{Mutex, PoisonError};

/// What a known credential value is replaced with in tool output.
pub const REDACTED_CREDENTIAL: &str = "[redacted credential]";

/// Shortest credential value replaced by [`redact_credentials`]; a shorter
/// value would also match ordinary words.
pub const MIN_CREDENTIAL_BYTES: usize = 8;

/// Replaces every occurrence of each of `secrets` in `text` with
/// [`REDACTED_CREDENTIAL`]. Values shorter than [`MIN_CREDENTIAL_BYTES`] are
/// left alone. The match is on the raw text, so a value the terminal would
/// wrap across two rows is still found.
#[must_use]
pub fn redact_credentials<'a>(text: &'a str, secrets: &[String]) -> std::borrow::Cow<'a, str> {
    let mut out = std::borrow::Cow::Borrowed(text);
    for secret in secrets {
        if secret.len() >= MIN_CREDENTIAL_BYTES && out.contains(secret.as_str()) {
            out = std::borrow::Cow::Owned(out.replace(secret.as_str(), REDACTED_CREDENTIAL));
        }
    }
    out
}

/// Keys in use besides the provider's, kept by [`remember_secret`].
static REMEMBERED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Adds a key this process uses for a service that is not the model provider, or
/// used for one before, so tool output is cleaned of it too.
pub fn remember_secret(value: &str) {
    let mut remembered = REMEMBERED.lock().unwrap_or_else(PoisonError::into_inner);
    if !remembered.iter().any(|known| known == value) {
        remembered.push(value.to_owned());
    }
}

/// The credential values a process knows: `credential`, the values of the
/// `withheld` variables in its environment, and every remembered key.
#[must_use]
pub fn known_secrets(credential: &str, withheld: &[String]) -> Vec<String> {
    let remembered = REMEMBERED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    std::iter::once(credential.to_owned())
        .chain(withheld.iter().filter_map(|name| std::env::var(name).ok()))
        .chain(remembered)
        .filter(|value| value.len() >= MIN_CREDENTIAL_BYTES)
        .collect()
}

/// Shortest run of credential-looking characters replaced wholesale.
const MIN_SECRET_RUN: usize = 16;

/// Shortest stretch between separators that marks a run as a key.
///
/// A model name or a version joins short words and numbers with hyphens and
/// dots, while a key without a known prefix is one long stretch of mixed
/// letters and digits, so the stretch is what tells them apart.
const MIN_SECRET_SEGMENT: usize = 12;

/// Environment variable names whose values must never be printed.
const SECRET_NAMES: &[&str] = &[
    "api_key",
    "api-key",
    "apikey",
    "x-goog-api-key",
    "authorization",
    "auth_token",
    "bearer",
    "client_secret",
    "credential",
    "id_token",
    "password",
    "refresh_token",
    "secret",
    "access_token",
    "session_token",
];

/// Prefixes that mark a token regardless of the field name.
const SECRET_PREFIXES: &[&str] = &[
    "sk-",
    "sk_",
    "pk-",
    "rk-",
    "ghp_",
    "gho_",
    "github_pat_",
    "xoxb-",
    "xoxp-",
    "AKIA",
    "AIza",
    "eyJ",
    "bsk_live_",
    "tvly-",
];

/// Whether a header carries a credential, so its value must never be shown.
#[must_use]
pub fn is_secret_header(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "authorization"
            | "proxy-authorization"
            | "cookie"
            | "x-api-key"
            | "api-key"
            | "x-goog-api-key"
    ) || ["key", "token", "secret", "auth"]
        .iter()
        .any(|part| lower.contains(part))
}

/// Redacts credential-shaped content from a string.
///
/// Covers the three shapes that actually leak: a `NAME=value` assignment, a
/// bearer token in a header, and a bare token with a recognizable prefix or
/// enough entropy to be one.
#[must_use]
pub fn redact(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for line in input.split_inclusive('\n') {
        out.push_str(&redact_line(line));
    }
    out
}

/// Redacts one line, preserving its terminator.
fn redact_line(line: &str) -> String {
    let (body, terminator) = match line.strip_suffix('\n') {
        Some(rest) => (rest, "\n"),
        None => (line, ""),
    };

    if let Some(redacted) = redact_assignment(body) {
        return format!("{redacted} {terminator}");
    }
    if let Some(redacted) = redact_header(body) {
        return format!("{redacted} {terminator}");
    }

    format!("{}{terminator}", redact_tokens(body))
}

/// Redacts a `NAME=value` or `"name": "value"` assignment.
fn redact_assignment(line: &str) -> Option<String> {
    let (name, value) = line.split_once('=')?;
    if value.is_empty() {
        return None;
    }
    if !looks_secret_name(name) {
        return None;
    }
    Some(format!("{}={}", name.trim_end(), placeholder()))
}

/// Redacts an `Authorization: Bearer <token>` style header.
fn redact_header(line: &str) -> Option<String> {
    let (name, value) = line.split_once(':')?;
    if !looks_secret_name(name) {
        return None;
    }

    let value = value.trim();
    if value.is_empty() {
        return None;
    }

    // The scheme is preserved so a reader can still tell what kind of
    // credential was there, while the credential itself is removed.
    let redacted = match strip_prefix_ci(value, "bearer ") {
        Some(_) => format!("Bearer {}", placeholder()),
        None => placeholder().to_owned(),
    };

    Some(format!("{}: {redacted}", name.trim_end()))
}

/// Replaces bare tokens recognized by prefix or by length and shape.
fn redact_tokens(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut current = String::new();
    // Where the path or word begins that the current token is a part of.
    let mut word = 0;

    for character in line.chars() {
        if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.' | '+') {
            current.push(character);
            continue;
        }
        flush_token(&mut current, &mut out, word);
        out.push(character);
        if !matches!(character, '/' | '\\' | ':' | '~') {
            word = out.len();
        }
    }
    flush_token(&mut current, &mut out, word);
    out
}

/// Whether a word begins as a path on this machine does. An address does not,
/// and some services put a key into the path of one.
fn is_local_path(word: &str) -> bool {
    let word = word.replace('\\', "/");
    let drive = |rest: &str| {
        let mut rest = rest.chars();
        rest.next()
            .is_some_and(|letter| letter.is_ascii_alphabetic())
            && rest.next().is_none_or(|next| next == '/')
    };
    match word.split_once(":/") {
        Some((letter, _)) => letter.len() == 1 && letter.is_ascii(),
        None => {
            word.strip_prefix('/').is_some_and(drive)
                || [
                    "~/",
                    "/home/",
                    "/Users/",
                    "/tmp/",
                    "/private/",
                    "/var/",
                    "/mnt/",
                    "/opt/",
                ]
                .iter()
                .any(|start| word.starts_with(start))
        }
    }
}

/// Appends the current token, replaced when it looks like a credential. The
/// name of a folder can look like an opaque key, but not like one of a service.
fn flush_token(current: &mut String, out: &mut String, word: usize) {
    if current.is_empty() {
        return;
    }
    let known = SECRET_PREFIXES
        .iter()
        .any(|prefix| current.starts_with(prefix));
    let folder = || out.get(word..).is_some_and(is_local_path);
    if known || (looks_like_token(current) && !folder()) {
        out.push_str(placeholder());
    } else {
        out.push_str(current);
    }
    current.clear();
}

/// Returns true when a bare token looks like a credential.
fn looks_like_token(token: &str) -> bool {
    if SECRET_PREFIXES
        .iter()
        .any(|prefix| token.starts_with(prefix))
    {
        return true;
    }
    // Some services issue keys shaped as a UUID, whose groups are too short
    // to be judged as a stretch.
    if is_uuid(token) {
        return true;
    }
    // A lowercase hexadecimal run of 40 or 64 digits is the name of a git
    // object or a SHA-256 digest, which a transcript needs to stay readable.
    // Keys shaped as 32 hexadecimal digits are still judged below.
    if is_object_name(token) {
        return false;
    }
    // A long unbroken run mixing letters and digits with no word structure is
    // the shape of an opaque key.
    token.len() >= MIN_SECRET_RUN
        && token.split(['-', '_', '.', '+']).any(|segment| {
            segment.len() >= MIN_SECRET_SEGMENT
                && segment.bytes().any(|byte| byte.is_ascii_digit())
                && segment.bytes().any(|byte| byte.is_ascii_alphabetic())
        })
}

/// Returns true for a lowercase hexadecimal commit or digest name: 40 digits
/// (SHA-1) or 64 (SHA-256).
fn is_object_name(token: &str) -> bool {
    matches!(token.len(), 40 | 64)
        && token
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Returns true for the hyphenated hexadecimal form of a UUID.
fn is_uuid(token: &str) -> bool {
    let groups: Vec<&str> = token.split('-').collect();
    groups.len() == 5
        && groups.iter().zip([8, 4, 4, 4, 12]).all(|(group, len)| {
            group.len() == len && group.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
}

/// Returns true when a field name suggests its value is a secret.
fn looks_secret_name(name: &str) -> bool {
    let normalized = name
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .to_ascii_lowercase();
    SECRET_NAMES
        .iter()
        .any(|candidate| normalized.contains(candidate))
}

/// Removes a case-insensitive prefix.
///
/// Compares bytes, because the prefix length need not fall on a character
/// boundary of the value, and splitting a string there panics.
fn strip_prefix_ci<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    let head = value.as_bytes().get(..prefix.len())?;
    if !head.eq_ignore_ascii_case(prefix.as_bytes()) {
        return None;
    }
    value.get(prefix.len()..)
}

/// The text substituted for a secret.
fn placeholder() -> &'static str {
    "[redacted]"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_people_need_are_kept_while_keys_are_redacted() {
        // Kept: what a transcript needs to stay useful.
        for kept in [
            "fixed in #4821 and PR 4822",
            "see src/main.rs:4821",
            "commit 9f01f28a3b6c0d1e2f3a4b5c6d7e8f9a0b1c2d3e",
            "digest 2143fec2e2721fd8ae55e2a48db2b3b48c7b84e7df3dac18cdfff4983df67c27",
            "short 9f01f28",
            "listening on port 8765",
            "released 2026-12-14 as v0.1.18",
            "the code is 482913",
        ] {
            assert_eq!(redact(kept), kept, "{kept}");
        }
        // Redacted: credentials by prefix, by name, by header, and the
        // shapes of opaque keys, a 32-digit hexadecimal one included.
        for (secret, hidden) in [
            ("token sk-proj-abcdefghijklmnop", "sk-proj-abcdefghijklmnop"),
            ("api_key=plainvalue", "plainvalue"),
            ("Authorization: Bearer abc.def.ghi", "abc.def.ghi"),
            ("key a8Kd93kdLq02mZx7Pq1w", "a8Kd93kdLq02mZx7Pq1w"),
            (
                "key 0123456789abcdef0123456789abcdef",
                "0123456789abcdef0123456789abcdef",
            ),
            (
                "id 123e4567-e89b-12d3-a456-426614174000",
                "123e4567-e89b-12d3-a456-426614174000",
            ),
        ] {
            let redacted = redact(secret);
            assert!(!redacted.contains(hidden), "{secret} -> {redacted}");
            assert!(redacted.contains("[redacted]"), "{secret} -> {redacted}");
        }
    }

    #[test]
    fn known_credentials_are_replaced_and_short_values_kept() {
        let secrets = vec!["sk-live-0123456789".to_owned(), "short".to_owned()];
        let text = "key=sk-live-0123456789\nagain sk-live-0123456789 and short words";
        let redacted = redact_credentials(text, &secrets);
        assert_eq!(
            redacted,
            "key=[redacted credential]\nagain [redacted credential] and short words"
        );
        assert!(matches!(
            redact_credentials("nothing here", &secrets),
            std::borrow::Cow::Borrowed(_)
        ));
    }

    #[test]
    fn secret_headers_are_recognised() {
        for name in [
            "Authorization",
            "proxy-authorization",
            "Cookie",
            "x-api-key",
            "api-key",
            "x-goog-api-key",
            "X-Session-Token",
            "x-client-secret",
            "X-Auth-User",
            "cf-aig-authorization",
        ] {
            assert!(is_secret_header(name), "{name}");
        }
        for name in [
            "HTTP-Referer",
            "X-Title",
            "user-agent",
            "x-opencode-session",
        ] {
            assert!(!is_secret_header(name), "{name}");
        }
    }

    #[test]
    fn folders_of_this_machine_keep_their_names() {
        for line in [
            r"cd C:\Users\ada\AppData\Local\Temp\97ee0bbe5681214d\88659b76-8768-43a7-a94d-5775259a3a7b\repo",
            r#"cd "C:/work/97ee0bbe5681214d0011/x" && ls"#,
            "cat /c/work/88659b76-8768-43a7-a94d-5775259a3a7b/a.py",
            "ls /tmp/build-1a2b3c4d5e6f7a8b9c0d ~/.cache/1a2b3c4d5e6f7a8b9c0d",
        ] {
            assert_eq!(redact(line), line);
        }
        for line in [
            "https://hooks.example.com/services/T000/B000/1a2b3c4d5e6f7a8b9c0d1a2b",
            "/services/T000/B000/1a2b3c4d5e6f7a8b9c0d1a2b",
            "cp a 1a2b3c4d5e6f7a8b9c0d1a2b",
            "/tmp/x 1a2b3c4d5e6f7a8b9c0d1a2b",
            "/tmp/sk-ant-api03-abcdefghijklmnop",
            "see 88659b76-8768-43a7-a94d-5775259a3a7b",
        ] {
            assert!(redact(line).contains("[redacted]"), "{line}");
        }
    }

    #[test]
    fn a_native_gemini_key_header_is_redacted_even_for_short_keys() {
        assert!(!redact("x-goog-api-key: shortkey").contains("shortkey"));
    }

    #[test]
    fn an_api_key_assignment_is_redacted() {
        let redacted = redact("OPENROUTER_API_KEY=abcdef1234567890");
        assert!(!redacted.contains("abcdef1234567890"), "{redacted}");
        assert!(redacted.contains("[redacted]"));
    }

    #[test]
    fn a_bearer_header_is_redacted() {
        let redacted = redact("authorization: Bearer abcdef1234567890");
        assert!(!redacted.contains("abcdef1234567890"), "{redacted}");
    }

    #[test]
    fn a_bearer_header_is_redacted_case_insensitively() {
        let redacted = redact("Authorization: BEARER abcdef1234567890");
        assert!(!redacted.contains("abcdef1234567890"), "{redacted}");
    }

    #[test]
    fn a_prefixed_token_is_redacted_anywhere_in_a_line() {
        for token in [
            "sk-abcdefghijklmnop",
            "ghp_abcdefghijklmnop",
            "AKIAIOSFODNN7EXAMPLE",
            "xoxb-1234567890-abcdef",
        ] {
            let redacted = redact(&format!("failed with {token} attached"));
            assert!(!redacted.contains(token), "leaked {token}: {redacted}");
        }
    }

    #[test]
    fn a_json_credential_field_is_redacted() {
        let redacted = redact(r#"{"api_key": "abcdef1234567890xyz"}"#);
        assert!(!redacted.contains("abcdef1234567890xyz"), "{redacted}");
    }

    #[test]
    fn a_refresh_token_field_is_redacted() {
        let redacted = redact("refresh_token=abcdefghijklmnopqrst");
        assert!(!redacted.contains("abcdefghijklmnopqrst"), "{redacted}");
    }

    #[test]
    fn ordinary_text_is_left_alone() {
        let input = "the model returned an error while reading config.toml";
        assert_eq!(redact(input), input);
    }

    #[test]
    fn a_short_identifier_is_not_mistaken_for_a_secret() {
        // A path segment or short name mixes letters and digits but is not long
        // enough to be an opaque key.
        let input = "could not open src/v2_config.rs";
        assert_eq!(redact(input), input);
    }

    #[test]
    fn ordinary_words_with_digits_survive() {
        let input = "HTTP 429 means rate limited";
        assert_eq!(redact(input), input);
    }

    #[test]
    fn a_model_identifier_survives() {
        // The identifier is the one detail that explains a refused model, so
        // hiding it leaves nothing to act on.
        for model in [
            "claude-sonnet-4-5-20250929",
            "gpt-4o-mini-2024-07-18",
            "gemini-2.5-pro-preview-05-06",
            "meta-llama/Llama-3.3-70B-Instruct-Turbo",
            "Qwen2.5-Coder-32B-Instruct",
            "us.anthropic.claude-sonnet-4-20250514-v1:0",
            "starcoder2-15b-instruct-v0.1",
        ] {
            let input = format!("model {model} not found");
            assert_eq!(redact(&input), input);
        }
    }

    #[test]
    fn an_opaque_key_without_a_known_prefix_is_still_redacted() {
        for key in [
            "abcdef1234567890",
            "3f8a9c2e1b7d4f6a8c0e2b4d6f8a0c2e",
            "gsk_8Kd02jfLq9ZxP4mW7vT1bN6rY3cH5sA0",
            "fw_3ZkQ9pXr7Lm2Nv8Wb4Tc6Yd1",
            "550e8400-e29b-41d4-a716-446655440000",
        ] {
            let redacted = redact(&format!("rejected {key} here"));
            assert!(!redacted.contains(key), "leaked {key}: {redacted}");
        }
    }

    #[test]
    fn line_structure_is_preserved() {
        let input = "line one\nAPI_KEY=abcdef1234567890\nline three\n";
        let redacted = redact(input);
        assert_eq!(redacted.lines().count(), 3);
        assert!(redacted.starts_with("line one\n"));
        assert!(redacted.ends_with("line three\n"));
    }

    #[test]
    fn a_windows_line_ending_is_preserved() {
        let input = "a\r\nAPI_KEY=abcdef1234567890\r\n";
        let redacted = redact(input);
        assert!(!redacted.contains("abcdef1234567890"));
        assert!(redacted.contains("\r\n"));
    }

    #[test]
    fn several_secrets_in_one_line_are_all_redacted() {
        let input = "first=sk-aaaaaaaaaaaaaaaa second=sk-bbbbbbbbbbbbbbbb";
        let redacted = redact(input);
        assert!(!redacted.contains("sk-aaaaaaaaaaaaaaaa"), "{redacted}");
        assert!(!redacted.contains("sk-bbbbbbbbbbbbbbbb"), "{redacted}");
    }

    #[test]
    fn an_empty_value_is_left_alone() {
        assert_eq!(redact("api_key="), "api_key=");
    }

    #[test]
    fn a_json_web_token_is_redacted_by_prefix() {
        let token = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.payload.signature";
        let redacted = redact(&format!("token was {token}"));
        assert!(
            !redacted.contains("eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9"),
            "{redacted}"
        );
    }

    #[test]
    fn redaction_is_idempotent() {
        let once = redact("api_key=abcdef1234567890");
        assert_eq!(redact(&once), once);
    }

    #[test]
    fn a_header_like_line_in_another_script_is_redacted_without_panicking() {
        // The release build aborts on a panic, which would take the process
        // down with the terminal still in raw mode.
        for line in [
            "Authorization failed: トークンが無効です",
            "authorization: é",
            "api_key: ключ недействителен",
        ] {
            let redacted = redact(line);
            assert!(redacted.contains("[redacted]"), "{redacted}");
        }
    }

    #[test]
    fn a_bearer_scheme_is_still_recognized_after_the_byte_comparison() {
        let redacted = redact("Authorization: bEaReR abcdef1234567890");
        assert_eq!(redacted.trim_end(), "Authorization: Bearer [redacted]");
    }

    #[test]
    fn a_url_with_a_userinfo_password_is_reduced() {
        let redacted = redact("https://user:abcdef1234567890@example.com/path");
        assert!(!redacted.contains("abcdef1234567890"), "{redacted}");
    }
}

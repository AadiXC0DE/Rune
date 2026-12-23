//! Who wrote the answers of a log that do not say it.
//!
//! Reasoning goes back to its author alone, so an answer is saved with the model
//! that wrote it. Earlier versions did not save that, but a terminal session of
//! theirs has the provider and the model it was on beside its log.

use camino::Utf8Path;
use rune_core::config::parse_provider;

/// The file beside a log with what the session's requests open with.
pub const PREFIX_FILE: &str = "prefix.json";

/// Largest such file read back.
pub const MAX_PREFIX_BYTES: u64 = 8 * 1024 * 1024;

/// What that file says of who the session was with.
#[derive(serde::Deserialize)]
struct With {
    provider: String,
    model: String,
    /// Written by every version that replaces the file, which may do so for
    /// another provider.
    #[serde(default)]
    unnamed_by: Option<String>,
}

/// The `dialect:model` that wrote the answers without one in the log in `dir`,
/// empty when that is not known.
#[must_use]
pub fn of_unnamed(dir: &Utf8Path) -> String {
    let saved = rune_core::paths::read_private(&dir.join(PREFIX_FILE), MAX_PREFIX_BYTES);
    let Some(with) = saved
        .ok()
        .flatten()
        .and_then(|text| serde_json::from_str::<With>(&text).ok())
    else {
        return String::new();
    };
    with.unnamed_by.unwrap_or_else(|| {
        let dialect = rune_net::providers::dialect_for(&parse_provider(&with.provider));
        format!("{}:{}", dialect.reasoning_source(), with.model)
    })
}

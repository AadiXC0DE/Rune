//! Moments as text, in UTC.
//!
//! These use the one form a timestamp prints itself in. The time library also
//! takes a pattern for a moment, but everything a pattern may hold is then part
//! of the program.

use jiff::Timestamp;

/// Writes milliseconds since the epoch as `2026-12-24T06:34:00Z`.
#[must_use]
pub fn second(millis: u64) -> Option<String> {
    let seconds = i64::try_from(millis / 1000).ok()?;
    Some(Timestamp::from_second(seconds).ok()?.to_string())
}

/// Writes the day of milliseconds since the epoch as `2026-12-24`.
#[must_use]
pub fn day(millis: u64) -> Option<String> {
    let mut text = second(millis)?;
    text.truncate(text.find('T')?);
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_moment_is_written_to_the_second_and_to_the_day() {
        for (millis, written) in [
            (0, "1970-01-01T00:00:00Z"),
            (1_798_093_799_999, "2026-12-24T06:29:59Z"),
            (253_402_207_200_000, "9999-12-30T22:00:00Z"),
        ] {
            assert_eq!(second(millis).as_deref(), Some(written));
            assert_eq!(day(millis).as_deref(), written.split('T').next());
        }
        assert_eq!(second(u64::MAX), None);
        assert_eq!(day(u64::MAX), None);
    }
}

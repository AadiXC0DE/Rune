//! Moments and lengths of time as a person reads them.

use std::time::{Duration, SystemTime};

/// The wall clock.
///
/// A debug build adds the seconds in the file `RUNE_DEBUG_CLOCK` names, so that a
/// test can let hours pass.
#[must_use]
pub fn now() -> SystemTime {
    let now = SystemTime::now();
    #[cfg(debug_assertions)]
    if let Some(path) = std::env::var_os("RUNE_DEBUG_CLOCK")
        && let Ok(text) = std::fs::read_to_string(path)
        && let Ok(seconds) = text.trim().parse()
    {
        return now.checked_add(Duration::from_secs(seconds)).unwrap_or(now);
    }
    now
}

const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// The time of day where the user is, `06:34`, with the day when it is not
/// today: `Fri 25 Dec 06:34`.
#[must_use]
pub fn clock(at: SystemTime) -> String {
    let offset = rune_exec::local_time::utc_offset(at);
    match in_zone(at, now(), offset.unwrap_or_default()) {
        Some(text) if offset.is_none() => format!("{text} UTC"),
        Some(text) => text,
        None => "an unknown time".to_owned(),
    }
}

/// The day a moment in milliseconds since the epoch falls on where the user is,
/// `2026-12-25`.
#[must_use]
pub fn day(at_ms: u64) -> Option<String> {
    let at = SystemTime::UNIX_EPOCH.checked_add(Duration::from_millis(at_ms))?;
    let offset = rune_exec::local_time::utc_offset(at).unwrap_or_default();
    let there = i64::try_from(at_ms / 1000).ok()?.checked_add(offset)?;
    rune_core::time::day(u64::try_from(there).ok()?.checked_mul(1000)?)
}

/// [`clock`] for a place `offset` seconds ahead of UTC.
fn in_zone(at: SystemTime, now: SystemTime, offset: i64) -> Option<String> {
    // Moved by the offset, the moment reads in UTC as it does there.
    let there = |moment: SystemTime| {
        let seconds = moment
            .duration_since(SystemTime::UNIX_EPOCH)
            .ok()?
            .as_secs();
        let seconds = i64::try_from(seconds).ok()?.checked_add(offset)?;
        let moment = jiff::Timestamp::from_second(seconds).ok()?;
        Some(jiff::tz::Offset::UTC.to_datetime(moment))
    };
    let (at, now) = (there(at)?, there(now)?);
    let clock = format!("{:02}:{:02}", at.hour(), at.minute());
    if at.date() == now.date() {
        return Some(clock);
    }
    let weekday = usize::try_from(at.weekday().to_monday_zero_offset()).ok()?;
    let month = usize::try_from(at.month()).ok()?.checked_sub(1)?;
    let (weekday, month) = (WEEKDAYS.get(weekday)?, MONTHS.get(month)?);
    Some(format!("{weekday} {} {month} {clock}", at.day()))
}

/// How long it is until `at`: `2 h 10 min`, and seconds in the last minute.
#[must_use]
pub fn left_until(at: SystemTime) -> String {
    let left = at.duration_since(now()).unwrap_or_default();
    if left < Duration::from_mins(1) {
        return format!("{} s", left.as_millis().div_ceil(1000));
    }
    rune_net::error::in_words(u64::try_from(left.as_millis()).unwrap_or(u64::MAX))
}

/// Milliseconds since the epoch.
#[must_use]
pub fn millis(at: SystemTime) -> u64 {
    at.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

/// The moment so many milliseconds after the epoch.
#[must_use]
pub fn from_millis(millis: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH
        .checked_add(Duration::from_millis(millis))
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

/// Reads a length of time such as `90`, in seconds, `45m`, `6h` or `1d12h`.
#[must_use]
pub fn length(text: &str) -> Option<Duration> {
    if let Ok(seconds) = text.parse() {
        return Some(Duration::from_secs(seconds)).filter(|length| !length.is_zero());
    }
    let mut total = 0_u64;
    let mut rest = text;
    while !rest.is_empty() {
        let digits = rest.find(|ch: char| !ch.is_ascii_digit())?;
        let (number, after) = rest.split_at(digits);
        let unit = after.chars().next()?;
        let seconds = match unit {
            's' => 1,
            'm' => 60,
            'h' => 3_600,
            'd' => 86_400,
            _ => return None,
        };
        let part = number.parse::<u64>().ok()?.checked_mul(seconds)?;
        total = total.checked_add(part)?;
        rest = after.get(unit.len_utf8()..)?;
    }
    Some(Duration::from_secs(total)).filter(|length| !length.is_zero())
}

#[cfg(test)]
#[allow(clippy::arithmetic_side_effects)]
mod tests {
    use super::*;

    #[test]
    fn the_day_is_named_when_it_is_not_today() {
        // 2026-12-24 23:30 UTC.
        let now = SystemTime::UNIX_EPOCH + Duration::from_mins(29_969_250);
        let at = |hours: u64, offset: i64| {
            in_zone(now + Duration::from_hours(hours), now, offset * 3600).expect("a time")
        };
        assert_eq!(at(0, 0), "23:30");
        assert_eq!(at(1, 0), "Fri 25 Dec 00:30");
        // The same moments are one day in another place.
        assert_eq!(at(1, 5), "05:30");
        assert_eq!(at(24, -8), "Fri 25 Dec 15:30");
        assert_eq!(at(24 * 9, 0), "Sat 2 Jan 23:30");
    }

    #[test]
    fn a_length_is_seconds_or_has_units() {
        let seconds = |text: &str| length(text).map(|length| length.as_secs());
        assert_eq!(seconds("90"), Some(90));
        assert_eq!(seconds("45m"), Some(2_700));
        assert_eq!(seconds("6h"), Some(21_600));
        assert_eq!(seconds("1d12h"), Some(129_600));
        for wrong in [
            "",
            "0",
            "0h",
            "h",
            "6 h",
            "6x",
            "-1",
            "1.5h",
            "6h3",
            "999999999999999999999d",
        ] {
            assert_eq!(seconds(wrong), None, "{wrong:?}");
        }
    }
}

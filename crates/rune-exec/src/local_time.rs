//! How far the clock on the user's wall is from UTC, asked of the system.

use std::time::SystemTime;

/// Seconds the local time is ahead of UTC at `at`, or `None` when the system
/// does not say.
#[cfg(unix)]
#[must_use]
pub fn utc_offset(at: SystemTime) -> Option<i64> {
    let at = jiff::Timestamp::try_from(at).ok()?;
    let zone = jiff::tz::TimeZone::try_system().ok()?;
    Some(i64::from(zone.to_offset(at).seconds()))
}

/// Seconds the local time is ahead of UTC at `at`, or `None` when the system
/// does not say.
#[cfg(windows)]
#[must_use]
pub fn utc_offset(at: SystemTime) -> Option<i64> {
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::{
        FileTimeToSystemTime, SystemTimeToFileTime, SystemTimeToTzSpecificLocalTime,
    };
    /// The ticks of a file time in a second, and those before 1970.
    const TICKS: u64 = 10_000_000;
    const BEFORE_1970: u64 = 116_444_736_000_000_000;

    let seconds = at.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_secs();
    let ticks = seconds.checked_mul(TICKS)?.checked_add(BEFORE_1970)?;
    let utc = FILETIME {
        dwLowDateTime: u32::try_from(ticks & u64::from(u32::MAX)).ok()?,
        dwHighDateTime: u32::try_from(ticks >> 32).ok()?,
    };
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut local = zero;
    let empty = SYSTEMTIME {
        wYear: 0,
        wMonth: 0,
        wDayOfWeek: 0,
        wDay: 0,
        wHour: 0,
        wMinute: 0,
        wSecond: 0,
        wMilliseconds: 0,
    };
    let (mut there, mut here) = (empty, empty);
    // SAFETY: every pointer is to a value of its type on this stack that lives
    // past the calls, and a null time zone asks for the one that is set.
    #[allow(unsafe_code)]
    let converted = unsafe {
        FileTimeToSystemTime(&raw const utc, &raw mut there) != 0
            && SystemTimeToTzSpecificLocalTime(std::ptr::null(), &raw const there, &raw mut here)
                != 0
            && SystemTimeToFileTime(&raw const here, &raw mut local) != 0
    };
    let local = (u64::from(local.dwHighDateTime) << 32) | u64::from(local.dwLowDateTime);
    let ahead = i64::try_from(local)
        .ok()?
        .checked_sub(i64::try_from(ticks).ok()?)?;
    converted.then(|| ahead.div_euclid(10_000_000))
}

/// No system that could be asked.
#[cfg(not(any(unix, windows)))]
#[must_use]
pub fn utc_offset(_at: SystemTime) -> Option<i64> {
    None
}

#[cfg(test)]
#[allow(clippy::arithmetic_side_effects)]
mod tests {
    use super::*;

    #[test]
    fn the_offset_is_one_a_place_on_earth_has() {
        for at in [
            SystemTime::now(),
            SystemTime::UNIX_EPOCH + std::time::Duration::from_hours(24 * 365 * 40),
        ] {
            let offset = utc_offset(at).expect("the system knows its time zone");
            assert!((-12 * 3600..=14 * 3600).contains(&offset), "{offset}");
            assert_eq!(offset % 60, 0, "{offset}");
        }
    }
}

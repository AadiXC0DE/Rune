//! Times as the dumps write them, `2026-03-01T00:15:00Z`, as seconds since 1970 and back.

/// Days from 1970-01-01 to a day of the Gregorian calendar.
fn days_from_date(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let of_era = year.rem_euclid(400);
    let of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468
}

fn date_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let of_era = days.rem_euclid(146_097);
    let year = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year + year / 4 - year / 100);
    let shifted = (5 * of_year + 2) / 153;
    let day = of_year - (153 * shifted + 2) / 5 + 1;
    let month = if shifted < 10 { shifted + 3 } else { shifted - 9 };
    (year + era * 400 + i64::from(month <= 2), month, day)
}

/// The number in some digits, when it is at most `most`.
fn number(digits: &str, most: i64) -> Option<i64> {
    if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok().filter(|value| *value <= most)
}

/// Seconds since 1970 of a time in UTC, or `None` when it is not one.
pub fn parse(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    if !text.is_ascii() || bytes.len() != 20 || bytes[19] != b'Z' {
        return None;
    }
    if [bytes[4], bytes[7], bytes[10], bytes[13], bytes[16]] != *b"--T::" {
        return None;
    }
    let year = number(&text[0..4], 9999)?;
    let month = number(&text[5..7], 12).filter(|month| *month > 0)?;
    let day = number(&text[8..10], 31).filter(|day| *day > 0)?;
    let hour = number(&text[11..13], 23)?;
    let minute = number(&text[14..16], 59)?;
    let second = number(&text[17..19], 59)?;
    let days = days_from_date(year, month, day);
    if date_from_days(days) != (year, month, day) {
        return None;
    }
    Some(days * 86_400 + hour * 3600 + minute * 60 + second)
}

/// The way a dump writes a time.
pub fn format(time: i64) -> String {
    let (year, month, day) = date_from_days(time.div_euclid(86_400));
    let rest = time.rem_euclid(86_400);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        rest / 60 % 60,
        rest % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_there_and_back() {
        for text in ["1970-01-01T00:00:00Z", "2024-02-29T23:59:59Z", "2026-03-01T00:15:00Z"] {
            assert_eq!(format(parse(text).unwrap()), text);
        }
        assert_eq!(parse("2026-03-01T00:15:00Z"), Some(1_772_324_100));
    }

    #[test]
    fn what_is_not_a_time() {
        for text in ["2026-02-30T00:00:00Z", "2026-03-01T24:00:00Z", "2026-03-01 00:15:00Z", "", "2026-03-01T00:15Z"] {
            assert_eq!(parse(text), None, "{text}");
        }
    }
}

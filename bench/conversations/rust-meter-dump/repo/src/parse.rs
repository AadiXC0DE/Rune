//! From the text of a dump to its readings.

use crate::reading::{Reading, Status};
use crate::time;

/// A line that could not be read.
#[derive(Debug, PartialEq, Eq)]
pub struct Rejected {
    /// Counted from one.
    pub line: usize,
    pub reason: String,
}

#[derive(Debug, Default)]
pub struct Dump {
    pub readings: Vec<Reading>,
    pub rejected: Vec<Rejected>,
}

/// A counter with three decimals, such as `001234.567`, in thousandths.
fn parse_counter(text: &str) -> Option<u64> {
    let (whole, part) = text.split_once('.')?;
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    if part.len() != 3 || !digits(whole) || !digits(part) {
        return None;
    }
    let whole: u64 = whole.parse().ok()?;
    whole.checked_mul(1000)?.checked_add(part.parse().ok()?)
}

fn parse_line(line: &str) -> Result<Reading, String> {
    let fields: Vec<&str> = line.split(';').map(str::trim).collect();
    let [time_text, meter, counter, _unit, status, _digest] = fields[..] else {
        return Err(format!("it has {} fields, not 6", fields.len()));
    };
    if meter.is_empty() {
        return Err("it names no meter".to_string());
    }
    Ok(Reading {
        time: time::parse(time_text).ok_or_else(|| format!("{time_text} is not a time"))?,
        meter: meter.to_string(),
        counter: parse_counter(counter).ok_or_else(|| format!("{counter} is not a counter"))?,
        status: Status::from_text(status).ok_or_else(|| format!("there is no status {status}"))?,
    })
}

/// Reads a whole dump. What cannot be read does not stop it.
pub fn parse_dump(text: &str) -> Dump {
    let mut dump = Dump::default();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        match parse_line(line) {
            Ok(reading) => dump.readings.push(reading),
            Err(reason) => dump.rejected.push(Rejected { line: index + 1, reason }),
        }
    }
    dump
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_becomes_a_reading() {
        let dump = parse_dump("# north\n\n2026-03-01T00:15:00Z;NV-1;001234.567;kWh;E;00ff\n");
        assert!(dump.rejected.is_empty());
        assert_eq!(dump.readings.len(), 1);
        let reading = &dump.readings[0];
        assert_eq!((reading.meter.as_str(), reading.counter, reading.status), ("NV-1", 1_234_567, Status::Estimated));
    }

    #[test]
    fn what_cannot_be_read_is_rejected_with_its_line() {
        let text = "2026-03-01T00:15:00Z;NV-1;1.5;kWh;OK;00\nhello\n2026-03-01T00:15:00Z;NV-1;1.500;kWh;??;00\n";
        let dump = parse_dump(text);
        assert!(dump.readings.is_empty());
        let lines: Vec<usize> = dump.rejected.iter().map(|rejected| rejected.line).collect();
        assert_eq!(lines, [1, 2, 3]);
        assert_eq!(dump.rejected[2].reason, "there is no status ??");
    }
}

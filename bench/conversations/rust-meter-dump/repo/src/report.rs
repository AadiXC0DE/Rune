//! What is printed.

use std::fmt::Write;

use crate::reading::Reading;
use crate::summary::{by_meter, Total};
use crate::time;

/// Watt hours as kilowatt hours with three decimals.
pub fn kwh(watt_hours: u64) -> String {
    format!("{}.{:03}", watt_hours / 1000, watt_hours % 1000)
}

/// One line for each meter, and how many lines were rejected when there were any.
pub fn totals(totals: &[Total], rejected: usize) -> String {
    let mut out = String::new();
    for total in totals {
        let _ = writeln!(
            out,
            "{} {} kWh {} readings {} estimated",
            total.meter,
            kwh(total.used),
            total.readings,
            total.estimated
        );
    }
    if rejected > 0 {
        let _ = writeln!(out, "rejected {rejected} lines");
    }
    out
}

/// Every reading that is not a fault, by meter and time.
pub fn list(readings: &[Reading]) -> String {
    let mut out = String::new();
    for (meter, list) in by_meter(readings) {
        for reading in list {
            let _ = writeln!(out, "{} {} {}", meter, time::format(reading.time), kwh(reading.counter));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn totals_are_one_line_each() {
        let total = Total { meter: "A".into(), used: 1500, readings: 3, estimated: 1 };
        assert_eq!(totals(&[total], 2), "A 1.500 kWh 3 readings 1 estimated\nrejected 2 lines\n");
        assert_eq!(totals(&[], 0), "");
    }
}

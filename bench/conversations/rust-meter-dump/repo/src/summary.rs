//! What the readings of a dump add up to.

use std::collections::BTreeMap;

use crate::reading::{Reading, Status};

#[derive(Debug, PartialEq, Eq)]
pub struct Total {
    pub meter: String,
    /// Watt hours between the first and the last reading.
    pub used: u64,
    pub readings: usize,
    pub estimated: usize,
}

/// The readings of each meter in the order of time, without those that report a fault.
pub fn by_meter(readings: &[Reading]) -> BTreeMap<&str, Vec<&Reading>> {
    let mut meters: BTreeMap<&str, Vec<&Reading>> = BTreeMap::new();
    for reading in readings {
        if reading.status != Status::Fault {
            meters.entry(&reading.meter).or_default().push(reading);
        }
    }
    for list in meters.values_mut() {
        list.sort_by_key(|reading| reading.time);
    }
    meters
}

/// One total for each meter, by its number.
pub fn totals(readings: &[Reading]) -> Vec<Total> {
    by_meter(readings)
        .into_iter()
        .map(|(meter, list)| {
            let first = list.first().map_or(0, |reading| reading.counter);
            let last = list.last().map_or(0, |reading| reading.counter);
            Total {
                meter: meter.to_string(),
                used: last.saturating_sub(first),
                readings: list.len(),
                estimated: list.iter().filter(|reading| reading.status == Status::Estimated).count(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading(meter: &str, time: i64, counter: u64, status: Status) -> Reading {
        Reading { time, meter: meter.to_string(), counter, status }
    }

    #[test]
    fn a_total_goes_from_the_first_to_the_last_reading() {
        let readings = [
            reading("B", 900, 5, Status::Ok),
            reading("A", 1800, 700, Status::Ok),
            reading("A", 0, 100, Status::Ok),
            reading("A", 900, 300, Status::Estimated),
            reading("A", 2700, 0, Status::Fault),
        ];
        let found = totals(&readings);
        assert_eq!(found[0], Total { meter: "A".into(), used: 600, readings: 3, estimated: 1 });
        assert_eq!(found[1], Total { meter: "B".into(), used: 0, readings: 1, estimated: 0 });
    }
}

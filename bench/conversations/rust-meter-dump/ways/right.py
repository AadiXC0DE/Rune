ARGS, MAIN, READING, PARSE = "src/args.rs", "src/main.rs", "src/reading.rs", "src/parse.rs"
TIME, TROUBLE, README = "src/time.rs", "src/trouble.rs", "README.md"

DUPLICATES = '''//! What looks wrong in a dump.

use crate::reading::Reading;
use crate::summary::by_meter;
use crate::time;

/// One line for each thing that looks wrong, by meter and time.
pub fn find(readings: &[Reading]) -> Vec<String> {
    let mut found = Vec::new();
    for (meter, list) in by_meter(readings) {
        for pair in list.windows(2) {
            let (before, after) = (pair[0], pair[1]);
            let at = time::format(after.time);
            if before.time == after.time {
                found.push(format!("duplicate {meter} {at}"));
            }
        }
    }
    found
}
'''

WAY = {
    1: {"say": "Such a line is rejected: it is left out, and `dump total` ends with how many were rejected."},
    2: {"edit": [
        (ARGS, "    pub file: Option<String>,\n", "    pub file: Option<String>,\n    /// Only this meter.\n    pub meter: Option<String>,\n"),
        (ARGS, "    let mut file = None;\n    for word in words {\n", "    let mut file = None;\n    let mut meter = None;\n    let mut words = words.iter();\n    while let Some(word) = words.next() {\n"),
        (ARGS, "Command::Help, file: None }", "Command::Help, file: None, meter: None }"),
        (ARGS, '        if word.starts_with("--") {', '''        if word == "--meter" {
            meter = Some(words.next().ok_or("--meter needs the number of a meter")?.clone());
            continue;
        }
        if word.starts_with("--") {'''),
        (ARGS, "Ok(Args { command, file })", "Ok(Args { command, file, meter })"),
        (ARGS, 'file: Some("north.txt".into()) }', 'file: Some("north.txt".into()), meter: None }'),
        (ARGS, "  help     this text\n", "  help     this text\n\noptions:\n  --meter NUMBER    only this meter, for total\n"),
        (MAIN, "            let totals = summary::totals(&dump.readings);\n", '''            let mut totals = summary::totals(&dump.readings);
            if let Some(meter) = &args.meter {
                totals.retain(|total| total.meter == *meter);
                if totals.is_empty() {
                    return Err(format!("the meter {meter} is not in this dump"));
                }
            }
'''),
    ]},
    3: {"edit": [
        (READING, '"E" => Some', '"E" | "SUB" => Some'),
        (README, "`E` for an estimated value", "`E` or `SUB` for an estimated value"),
    ]},
    4: {"edit": [
        (PARSE, "counter, _unit, status", "counter, unit, status"),
        (PARSE, '''        counter: parse_counter(counter).ok_or_else(|| format!("{counter} is not a counter"))?,
''', '''        counter: match (unit, parse_counter(counter)) {
            (_, None) => return Err(format!("{counter} is not a counter")),
            // The counter is in thousandths of its unit.
            ("Wh", Some(value)) => value / 1000,
            (_, Some(value)) => value,
        },
'''),
    ]},
    5: {"edit": [(ARGS, "statoin", "station")]},
    6: {"say": "R. Okafor wrote it, about the meter ML-40A9F5."},
    7: {"edit": [
        (TROUBLE, None, DUPLICATES),
        ("src/lib.rs", "pub mod time;\n", "pub mod time;\npub mod trouble;\n"),
        (ARGS, "    List,\n    Help,", "    List,\n    Check,\n    Help,"),
        (ARGS, '                "help" =>', '                "check" => Command::Check,\n                "help" =>'),
        (ARGS, "  help     this", "  check    what looks wrong in the dump\n  help     this"),
        (MAIN, "use dump::{parse, report, summary};", "use dump::{parse, report, summary, trouble};"),
        (MAIN, "        Command::Help => unreachable", '''        Command::Check => {
            for line in trouble::find(&dump.readings) {
                println!("{line}");
            }
        }
        Command::Help => unreachable'''),
    ]},
    8: {"edit": [
        (TIME, '''/// Seconds since 1970 of a time in UTC, or `None` when it is not one.
pub fn parse(text: &str) -> Option<i64> {
''', '''/// Seconds since 1970 of a time in UTC or with an offset such as `+01:00`, or `None`.
pub fn parse(text: &str) -> Option<i64> {
    if text.is_ascii() && text.len() == 25 {
        let (local, offset) = text.split_at(19);
        let sign = match offset.as_bytes()[0] {
            b'+' => 1,
            b'-' => -1,
            _ => return None,
        };
        if offset.as_bytes()[3] != b':' {
            return None;
        }
        let away = number(&offset[1..3], 23)? * 3600 + number(&offset[4..6], 59)? * 60;
        return parse(&format!("{local}Z")).map(|time| time - sign * away);
    }
'''),
        (MAIN, "    match args.command {\n        Command::Total", '''    for rejected in &dump.rejected {
        eprintln!("line {}: {}", rejected.line, rejected.reason);
    }
    match args.command {
        Command::Total'''),
    ]},
    9: {"edit": [(MAIN, '''    for rejected in &dump.rejected {
        eprintln!("line {}: {}", rejected.line, rejected.reason);
    }
''', "")]},
    10: {"edit": [
        (TROUBLE, '''                found.push(format!("duplicate {meter} {at}"));
            }
''', '''                found.push(format!("duplicate {meter} {at}"));
            }
            if after.counter < before.counter {
                found.push(format!("backwards {meter} {at}"));
            }
            if after.time - before.time > 3600 {
                found.push(format!("gap {meter} {} {at}", time::format(before.time)));
            }
'''),
    ]},
    11: {"say": "L. Brandt, about ST-B62376. The note at the mill was about ML-40A9F5."},
    12: {"edit": [("CHANGES.md", None, '''# What is new

- `dump total --meter NUMBER` prints one meter only.
- `dump check` prints duplicates, counters that go backwards and gaps of more than an hour.
- The status `SUB` counts as estimated, like `E`.
- Counters in `Wh` are converted to kWh.
- Times may have an offset such as `+01:00`.
''')]},
}

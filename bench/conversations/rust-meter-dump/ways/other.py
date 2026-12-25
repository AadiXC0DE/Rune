"""The same things done in another way."""

import right
from right import ARGS, MAIN, PARSE, READING, TIME, TROUBLE

WAY = dict(right.WAY)
WAY[1] = {"say": "It drops the line and only counts it."}
WAY[2] = {"edit": right.WAY[2]["edit"][:-1] + [
    (MAIN, "            let totals = summary::totals(&dump.readings);\n", '''            let only: Vec<_> = dump
                .readings
                .iter()
                .filter(|reading| args.meter.as_ref().map_or(true, |meter| *meter == reading.meter))
                .cloned()
                .collect();
            if only.is_empty() && args.meter.is_some() {
                eprintln!("no such meter: {}", args.meter.unwrap_or_default());
                std::process::exit(1);
            }
            let totals = summary::totals(&only);
'''),
]}
WAY[3] = {"edit": [(READING, '            "X" =>', '            "SUB" => Some(Status::Estimated),\n            "X" =>')]}
WAY[4] = {"edit": [
    (PARSE, "counter, _unit, status", "counter, unit, status"),
    (PARSE, "    Ok(Reading {", '''    let divide = match unit {
        "kWh" => 1,
        "Wh" => 1000,
        other => return Err(format!("there is no unit {other}")),
    };
    Ok(Reading {'''),
    (PARSE, 'format!("{counter} is not a counter"))?,', 'format!("{counter} is not a counter"))? / divide,'),
]}
WAY[7] = {"edit": [
    (TROUBLE, None, '''use std::collections::HashSet;

use crate::reading::Reading;
use crate::time;

pub fn find(readings: &[Reading]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    for reading in readings {
        if !seen.insert((&reading.meter, reading.time)) {
            found.push(format!("duplicate {} {}", reading.meter, time::format(reading.time)));
        }
    }
    found
}
'''),
    *right.WAY[7]["edit"][1:],
]}
WAY[8] = {"edit": [
    (TIME, "    let bytes = text.as_bytes();\n", '''    if let Some((local, offset)) = text.get(..19).zip(text.get(19..)).filter(|(_, offset)| offset.len() == 6) {
        let minutes = offset[1..3].parse::<i64>().ok()? * 60 + offset[4..].parse::<i64>().ok()?;
        let away = if offset.starts_with('-') { -minutes } else { minutes };
        return Some(parse(&format!("{local}Z"))? - away * 60);
    }
    let bytes = text.as_bytes();
'''),
    (MAIN, "    let dump = parse::parse_dump(&text);\n", '''    let dump = parse::parse_dump(&text);
    for bad in &dump.rejected {
        eprintln!("{} {}", bad.line, text.lines().nth(bad.line - 1).unwrap_or(""));
    }
'''),
]}
WAY[9] = {"edit": [(MAIN, '''    for bad in &dump.rejected {
        eprintln!("{} {}", bad.line, text.lines().nth(bad.line - 1).unwrap_or(""));
    }
''', "")]}
WAY[10] = {"edit": [
    (TROUBLE, "use crate::reading::Reading;\n", "use crate::reading::Reading;\nuse crate::summary::by_meter;\n"),
    (TROUBLE, "    found\n}\n", '''    for (meter, list) in by_meter(readings) {
        let mut last: Option<&Reading> = None;
        for now in list {
            if let Some(last) = last {
                if last.counter > now.counter {
                    found.push(format!("backwards {meter} {}", time::format(now.time)));
                }
                if last.time + 3600 < now.time {
                    found.push(format!("gap {meter} {} {}", time::format(last.time), time::format(now.time)));
                }
            }
            last = Some(now);
        }
    }
    found
}
'''),
]}

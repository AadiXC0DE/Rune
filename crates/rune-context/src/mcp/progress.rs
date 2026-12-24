//! What a server says of a call while it runs: its progress reports, and the
//! state of a call it answered with a job.
//!
//! The text is the server's, so it is reduced to one short printable line, and
//! it is for the person watching. The model is given results only.

use std::time::{Duration, Instant};

use rune_core::error::Result;
use serde_json::Value;

/// Shortest time between two lines passed on.
const EVERY: Duration = Duration::from_millis(250);

/// Characters of a line that are passed on.
const SHOWN: usize = 160;

/// Longest and shortest time between two looks at a job, whatever its server
/// asks for, and the time when it asks for none.
const SLOWEST: u64 = 60_000;
const FASTEST: u64 = 500;
const UNSAID: u64 = 1_000;

/// Passes on what a server says of one call, the newest line at most every
/// [`EVERY`].
pub(super) struct Reporter<'a> {
    /// The token the call's progress reports carry.
    pub(super) token: u64,
    tell: &'a dyn Fn(&str),
    told: Option<(Instant, String)>,
    held: Option<String>,
}

impl<'a> Reporter<'a> {
    pub(super) fn new(tell: &'a dyn Fn(&str)) -> Self {
        Self {
            token: 0,
            tell,
            told: None,
            held: None,
        }
    }

    /// Takes a progress report. False when it is about another call.
    pub(super) fn progress(&mut self, report: &Value) -> bool {
        let ours = report.get("progressToken").and_then(Value::as_u64) == Some(self.token);
        if ours {
            self.say(line(report));
        }
        ours
    }

    /// Takes a line to pass on as soon as it may be.
    pub(super) fn say(&mut self, line: String) {
        if !line.is_empty() {
            self.held = Some(line);
            self.tick();
        }
    }

    /// Passes on the newest line once the last is old enough.
    pub(super) fn tick(&mut self) {
        if let Some((at, _)) = &self.told
            && at.elapsed() < EVERY
        {
            return;
        }
        let Some(line) = self.held.take() else {
            return;
        };
        if self.told.as_ref().is_none_or(|(_, told)| *told != line) {
            (self.tell)(&line);
            self.told = Some((Instant::now(), line));
        }
    }
}

/// A progress report as a line: how far the work is when its end is known, and
/// what the server says of it.
fn line(report: &Value) -> String {
    let number = |field| {
        report
            .get(field)
            .and_then(Value::as_f64)
            .filter(|number| (0.0..1e15).contains(number))
    };
    let message = clean(field(report, "message"));
    let rounded = |number: f64| (number * 100.0).round() / 100.0;
    let far = match (number("progress"), number("total")) {
        // A share of one is a percentage.
        (Some(done), Some(1.0)) => format!("{}%", (done * 100.0).round()),
        (Some(done), Some(total)) if total > 0.0 => {
            format!("{} of {}", rounded(done), rounded(total))
        }
        (Some(done), _) if message.is_empty() => format!("progress {}", rounded(done)),
        _ => return message,
    };
    if message.is_empty() {
        far
    } else {
        format!("{far}: {message}")
    }
}

/// The text in a field of a server's object, or nothing.
pub(super) fn field<'v>(object: &'v Value, name: &str) -> &'v str {
    object.get(name).and_then(Value::as_str).unwrap_or_default()
}

/// Untrusted text as one line of at most [`SHOWN`] characters, without control
/// characters and those that hide text or turn its direction.
pub(super) fn clean(text: &str) -> String {
    let mut out = String::new();
    let mut length = 0_usize;
    // No more is read than could be shown, however long the text is.
    for character in text.chars().take(SHOWN.saturating_mul(4)) {
        let character = match character {
            '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
            | '\u{feff}' => continue,
            blank if blank.is_whitespace() || blank.is_control() => ' ',
            other => other,
        };
        if character == ' ' && (out.is_empty() || out.ends_with(' ')) {
            continue;
        }
        if length == SHOWN {
            out.push_str("...");
            break;
        }
        out.push(character);
        length = length.saturating_add(1);
    }
    out.trim_end().to_owned()
}

/// The job a server answered a tool call with, if that is what the answer is.
pub(super) fn job(answer: &Value) -> Option<&Value> {
    let job = answer.get("task")?;
    (answer.get("content").is_none() && !field(job, "taskId").is_empty()).then_some(job)
}

/// How a job ended, where its state says that itself: with the result the call
/// would have had, or with what it failed with.
pub(super) fn ending(state: &Value) -> Option<Result<Value>> {
    match field(state, "status") {
        "completed" => state
            .get("result")
            .filter(|result| result.is_object())
            .map(|result| Ok(result.clone())),
        "failed" => state
            .get("error")
            .filter(|error| error.is_object())
            .map(|error| Err(super::protocol::rpc_error(error).to_rune())),
        _ => None,
    }
}

/// Time until the next look at a job, as its server asks within our bounds.
pub(super) fn interval(job: &Value) -> Duration {
    let asked = (["pollInterval", "pollIntervalMs"].iter())
        .find_map(|name| job.get(name))
        .and_then(Value::as_u64);
    Duration::from_millis(asked.unwrap_or(UNSAID).clamp(FASTEST, SLOWEST))
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use serde_json::json;

    #[test]
    fn a_report_says_how_far_the_work_is_and_what_it_does() {
        for (report, shown) in [
            (
                json!({"progress": 3, "total": 10, "message": "Reading"}),
                "3 of 10: Reading",
            ),
            (json!({"progress": 3, "total": 10}), "3 of 10"),
            (
                json!({"progress": 0.256, "total": 1.0, "message": "Up"}),
                "26%: Up",
            ),
            (json!({"progress": 2.5, "total": 7.25}), "2.5 of 7.25"),
            (json!({"progress": 3, "message": "Reading"}), "Reading"),
            (json!({"progress": 3}), "progress 3"),
            (json!({"progress": 1e300, "total": 1e301}), ""),
            (
                json!({"progress": 3, "total": 0, "message": "Reading"}),
                "Reading",
            ),
            (json!({"progress": "3", "message": 4}), ""),
        ] {
            assert_eq!(line(&report), shown, "{report}");
        }
    }

    #[test]
    fn a_servers_text_is_one_short_printable_line() {
        assert_eq!(
            clean("one\r\n\ttwo\u{1b}[2J \u{202e}three\u{200b}\u{7} "),
            "one two [2J three"
        );
        let long = clean(&"\u{e9}".repeat(1_000_000));
        assert_eq!(long.chars().count(), SHOWN + 3);
        assert!(long.ends_with("..."));
        assert_eq!(clean(&"a".repeat(SHOWN)).len(), SHOWN);
    }

    #[test]
    fn reports_of_other_calls_are_passed_over_and_a_flood_is_thinned() {
        let told = RefCell::new(Vec::new());
        let tell = |line: &str| told.borrow_mut().push(line.to_owned());
        let mut reporter = Reporter::new(&tell);
        reporter.token = 7;
        let started = Instant::now();
        for token in [json!(8), json!("7"), json!(null)] {
            assert!(!reporter.progress(&json!({"progressToken": token, "message": "other"})));
        }
        assert!(told.borrow().is_empty());
        for count in 1..=50_000 {
            assert!(reporter.progress(&json!({"progressToken": 7, "progress": count})));
        }
        let most = started.elapsed().as_millis() / EVERY.as_millis() + 1;
        let lines = told.borrow().len();
        assert!(lines >= 1 && lines as u128 <= most, "{lines} of {most}");
        // The newest line is not lost, only late.
        while told.borrow().last().map(String::as_str) != Some("progress 50000") {
            assert!(started.elapsed() < Duration::from_secs(60));
            std::thread::sleep(Duration::from_millis(5));
            reporter.tick();
        }
    }

    #[test]
    fn a_job_is_told_from_a_result_and_looked_at_within_bounds() {
        let answer = json!({"task": {"taskId": "a", "status": "working"}});
        assert!(job(&answer).is_some());
        for result in [
            json!({"content": []}),
            json!({"content": [], "task": {"taskId": "a"}}),
            json!({"task": {"taskId": ""}}),
            json!({"task": "a"}),
        ] {
            assert!(job(&result).is_none(), "{result}");
        }
        for (asked, waited) in [
            (json!(5_000), 5_000),
            (json!(0), FASTEST),
            (json!(u64::MAX), SLOWEST),
            (json!(-1), UNSAID),
            (json!(null), UNSAID),
        ] {
            let job = json!({ "pollInterval": asked });
            assert_eq!(interval(&job), Duration::from_millis(waited), "{asked}");
        }
    }
}

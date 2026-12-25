//! What requests used: those made outside the main loop, and the ledger every
//! host writes to.
//!
//! The reviewer and the image client run inside tool calls, so they leave what
//! they used here and the host collects it when it next updates its totals.
//! [`append_to_ledger`] is the one way a request, whoever made it, gets into
//! what `rune usage` counts.

use std::sync::{Arc, Mutex, PoisonError};

use rune_core::config::Provider;
use rune_core::error::Result;
use rune_core::paths::Paths;
use rune_net::stream::{ProviderEvent, Usage};
use rune_session::usage::{HelperKind, Ledger, Place, UsageRecord, now_ms};

/// Model and usage of each finished helper request, oldest first.
#[derive(Clone, Debug, Default)]
pub struct HelperUsage(Arc<Mutex<Vec<(HelperKind, String, Usage)>>>);

impl HelperUsage {
    /// Records one request.
    pub fn record(&self, kind: HelperKind, model: &str, usage: Usage) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((kind, model.to_owned(), usage));
    }

    /// Records a request from how it ended.
    ///
    /// `completed` is the usage of a request that finished. One that failed
    /// counts only when the provider had already reported usage for it.
    pub fn record_ended(
        &self,
        kind: HelperKind,
        model: &str,
        completed: Option<Usage>,
        reported: Usage,
    ) {
        match completed {
            Some(usage) => self.record(kind, model, usage),
            None if !reported.is_empty() => self.record(kind, model, reported),
            None => {}
        }
    }

    /// Removes and returns everything recorded so far.
    pub fn drain(&self) -> Vec<(HelperKind, String, Usage)> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// Keeps the usage a stream reports, so a request that later fails still counts.
pub fn note_usage(reported: &mut Usage, event: &ProviderEvent) {
    if let ProviderEvent::Usage(usage) = event {
        *reported = reported.merge_max(*usage);
    }
}

/// Returns the name a helper is reported under; a request made for the user has none.
#[must_use]
pub const fn label(kind: HelperKind) -> Option<&'static str> {
    match kind {
        HelperKind::Main => None,
        HelperKind::PermissionReview => Some("permission review"),
        HelperKind::Vision => Some("image analysis"),
        HelperKind::Compaction => Some("compaction"),
        HelperKind::CacheWarming => Some("cache warming"),
    }
}

/// Appends what `requests` requests to one model used to the usage ledger.
/// Nothing is written for none.
#[allow(clippy::too_many_arguments)]
pub fn append_to_ledger(
    paths: &Paths,
    place: Place<'_>,
    provider: &Provider,
    kind: HelperKind,
    model: &str,
    usage: &Usage,
    requests: u64,
    cost: Option<u64>,
) -> Result<()> {
    if requests == 0 {
        return Ok(());
    }
    let mut record = UsageRecord::new(now_ms(), model, kind);
    record.request_count = requests;
    record.provider = Some(provider.to_string());
    record.total_cost = cost.map(rune_net::models_dev::dollars);
    record.input_tokens = usage.input_tokens;
    record.output_tokens = usage.output_tokens;
    record.cache_read_tokens = usage.cache_read_tokens;
    record.cache_write_tokens = usage.cache_write_tokens;
    record.reasoning_tokens = usage.reasoning_tokens;
    if !place.folder.is_empty() {
        // One folder has one name here, however it was reached.
        let folder = rune_policy::trust::canonical_workspace(place.folder.into());
        record.folder = Some(crate::undoable::without_verbatim(&folder).into_string());
    }
    record.session = Some(place.session.to_owned()).filter(|session| !session.is_empty());
    Ledger::from_paths(paths).append(&record).map(|_| ())
}

/// Returns what the ledger has of these sessions, oldest first. A line that cannot be
/// read says nothing, as in a report.
#[must_use]
pub fn of_sessions(paths: &Paths, sessions: &[String]) -> Vec<UsageRecord> {
    let ledger = Ledger::from_paths(paths);
    let limit = rune_core::budget::EMERGENCY_CEILING_BYTES;
    let Ok(Some(text)) = rune_core::paths::read_private(ledger.path(), limit) else {
        return Vec::new();
    };
    // Only the lines that name one of them are worth reading as records.
    let named = |line: &&str| sessions.iter().any(|session| line.contains(&**session));
    text.lines()
        .filter(named)
        .filter_map(|line| UsageRecord::decode(line).ok())
        .filter(|record| {
            let session = record.session.as_ref();
            session.is_some_and(|session| sessions.contains(session))
        })
        .collect()
}

/// Returns the usage a record of the ledger holds.
#[must_use]
pub fn usage_of(record: &UsageRecord) -> Usage {
    Usage {
        input_tokens: record.input_tokens,
        output_tokens: record.output_tokens,
        cache_read_tokens: record.cache_read_tokens,
        cache_write_tokens: record.cache_write_tokens,
        reasoning_tokens: record.reasoning_tokens,
        // Of a summary, two requests can be counted as one.
        summed: record.request_count != 1 || record.helper == HelperKind::Compaction,
        ..Usage::default()
    }
}

/// Requests that share a record of the ledger at most. Each on its own would fill it
/// ten times as fast.
const REQUESTS_TOGETHER: u64 = 10;

/// What the main model used since it was last written to the ledger.
///
/// Requests are added as they finish and written together, [`REQUESTS_TOGETHER`] at a
/// time and the rest when the turn ends, however it ends. So a turn that fails or is
/// stopped still counts, and one that is killed nearly whole.
#[derive(Debug, Default)]
pub struct MainUsage(Mutex<(Usage, u64)>);

impl MainUsage {
    /// Adds one finished request, and says whether there are enough to be written.
    pub fn add(&self, usage: Usage) -> bool {
        let mut pending = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        pending.0 = pending.0.merge_sum(usage);
        pending.1 = pending.1.saturating_add(1);
        pending.1 >= REQUESTS_TOGETHER
    }

    /// Returns the sum so far, leaving it to be written later.
    pub fn pending(&self) -> Usage {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).0
    }

    /// Removes and returns the sum and how many requests it is of.
    pub fn take(&self) -> (Usage, u64) {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// A provider stand-in for tests that need the exact request body.
#[cfg(test)]
pub mod fixture {
    use std::io::{BufRead as _, Read as _, Write as _};

    /// Answers one POST with `reply` as an event stream and returns its body.
    pub fn answer_one(reply: String) -> (u16, std::thread::JoinHandle<String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                .expect("timeout");
            let mut reader = std::io::BufReader::new(stream.try_clone().expect("clone"));
            let mut length = 0_usize;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).expect("header");
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().expect("length");
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).expect("body");
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            )
            .expect("reply");
            String::from_utf8(body).expect("utf8 body")
        });
        (port, handle)
    }

    /// An Anthropic event stream with these counts, ending the way `stop` names.
    pub fn anthropic_reply(text: &str, stop: &str) -> String {
        use std::fmt::Write as _;

        let events = [
            serde_json::json!({"type": "message_start", "message": {"usage": {"input_tokens": 11, "output_tokens": 1}}}),
            serde_json::json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            serde_json::json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
            serde_json::json!({"type": "content_block_stop", "index": 0}),
            serde_json::json!({"type": "message_delta", "delta": {"stop_reason": stop}, "usage": {"output_tokens": 7}}),
            serde_json::json!({"type": "message_stop"}),
        ];
        let mut reply = String::new();
        for event in events {
            let name = event["type"].as_str().unwrap_or("");
            let _ = write!(reply, "event: {name}\ndata: {event}\n\n");
        }
        reply
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_helper_has_a_label_and_a_user_request_has_none() {
        assert_eq!(label(HelperKind::Main), None);
        assert_eq!(
            HelperKind::all()
                .iter()
                .filter_map(|kind| label(*kind))
                .collect::<Vec<_>>(),
            [
                "permission review",
                "image analysis",
                "compaction",
                "cache warming"
            ]
        );
    }

    #[test]
    fn draining_empties_what_a_clone_recorded() {
        let usage = HelperUsage::default();
        usage
            .clone()
            .record(HelperKind::Vision, "m", Usage::default());
        assert_eq!(usage.drain().len(), 1);
        assert!(usage.drain().is_empty());
    }

    #[test]
    fn a_failed_request_counts_only_when_usage_was_reported() {
        let usage = HelperUsage::default();
        usage.record_ended(HelperKind::Vision, "m", None, Usage::default());
        assert!(usage.drain().is_empty());

        let reported = Usage {
            input_tokens: Some(9),
            ..Usage::default()
        };
        usage.record_ended(HelperKind::Vision, "m", None, reported);
        let drained = usage.drain();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].2.input_tokens, Some(9));
    }

    #[test]
    fn a_completed_request_counts_even_without_usage() {
        let usage = HelperUsage::default();
        usage.record_ended(
            HelperKind::Vision,
            "m",
            Some(Usage::default()),
            Usage::default(),
        );
        assert_eq!(usage.drain().len(), 1);
    }

    #[test]
    fn a_ledger_record_carries_its_helper_kind() {
        let dir = tempfile::tempdir().expect("temp");
        let paths = Paths::resolve(
            Some(dir.path().to_str().expect("utf8")),
            None,
            None,
            None,
            None,
        );
        let place = Place {
            folder: "",
            session: "s1",
        };
        append_to_ledger(
            &paths,
            place,
            &Provider::Anthropic,
            HelperKind::Compaction,
            "m",
            &Usage {
                output_tokens: Some(3),
                ..Usage::default()
            },
            4,
            Some(1_500_000),
        )
        .expect("append");
        append_to_ledger(
            &paths,
            place,
            &Provider::Anthropic,
            HelperKind::Main,
            "m",
            &Usage::default(),
            0,
            None,
        )
        .expect("nothing to write");
        let read = Ledger::from_paths(&paths).read().expect("read");
        assert_eq!(read.records.len(), 1);
        assert_eq!(read.records[0].request_count, 4);
        assert_eq!(read.records[0].helper, HelperKind::Compaction);
        assert_eq!(read.records[0].provider.as_deref(), Some("anthropic"));
        assert_eq!(read.records[0].output_tokens, Some(3));
        assert_eq!(read.records[0].folder, None);
        assert_eq!(read.records[0].session.as_deref(), Some("s1"));
        assert!(read.records[0].total_cost.is_some());
    }
}

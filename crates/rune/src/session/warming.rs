//! Keeping the provider's cache of the last request warm while nobody types.

use std::sync::{Arc, Mutex};

use rune_agent::turn::Host;

use super::commands::Handled;
use super::{SessionHost, lock_value};

/// The request to repeat, and the thread that repeats it.
pub(super) struct Warming {
    /// The last request as it was sent, which a cache warming ping repeats.
    pub(super) last_plan: Mutex<Option<rune_net::provider::RequestPlan>>,
    /// Ends cache warming when the session is no longer idle.
    pub(super) state: Arc<crate::cache_warming::WarmState>,
    /// Time between cache warming pings.
    interval: std::time::Duration,
}

impl Warming {
    /// Nothing to repeat yet; later, one ping each `interval`.
    pub(super) fn new(interval: std::time::Duration) -> Self {
        Self {
            last_plan: Mutex::new(None),
            state: Arc::default(),
            interval,
        }
    }
}

impl SessionHost {
    /// Whether the prompt cache is kept warm while idle: the setting is on,
    /// the dialect is Anthropic and the session is online.
    fn warming_allowed(&self) -> bool {
        self.permission_settings.cache_warming
            && self.dialect.name() == rune_net::anthropic::NAME
            && !lock_value(&self.endpoint).offline
    }

    /// Keeps the request about to be sent, for a cache warming ping to repeat.
    pub(super) fn remember_plan(&self, plan: &rune_net::provider::RequestPlan) {
        if self.warming_allowed() {
            *self
                .warming
                .last_plan
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(plan.clone());
        }
    }

    /// Starts keeping the prompt cache warm after a completed turn.
    pub(super) fn start_warming(&self) -> Option<std::thread::JoinHandle<u32>> {
        if !self.warming_allowed() {
            return None;
        }
        let plan = self
            .warming
            .last_plan
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()?;
        Some(crate::cache_warming::start(
            &self.warming.state,
            crate::cache_warming::Warmer {
                plan,
                endpoint: lock_value(&self.endpoint).clone(),
                dialect: Box::new(rune_net::anthropic::Anthropic),
                timeouts: rune_net::transport::RequestTimeouts::from_settings(
                    &self.limits,
                    self.provider_head_timeout_ms(),
                ),
                usage: self.helper_usage.clone(),
                interval: self.warming.interval,
            },
        ))
    }

    /// Ends cache warming; the session is no longer idle on the same prefix.
    pub(super) fn stop_warming(&self) {
        self.warming.state.stop();
    }
}

/// Returns whether a command changes what the next request starts with, or
/// ends the session, so warming the last request's cache is no longer useful.
pub(super) fn ends_warming(handled: &Handled) -> bool {
    matches!(
        handled,
        Handled::Exit
            | Handled::NewSession
            | Handled::Resume(_)
            | Handled::Rewind(_)
            | Handled::SetModel(_)
            | Handled::PickModel
            | Handled::Compact
            | Handled::Reload
    )
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use rune_agent::history::History;
    use rune_core::config::Settings;
    use rune_net::Provider;
    use rune_net::transport::Endpoint;
    use rune_session::usage::HelperKind;

    use super::*;
    use crate::session::costs::render_cost;
    use crate::session::test_support::{prepare_next, test_host};

    /// Answers every POST with a short Anthropic stream and keeps each body.
    fn warming_listener() -> (
        u16,
        Arc<Mutex<Vec<serde_json::Value>>>,
        Arc<std::sync::atomic::AtomicBool>,
    ) {
        use std::io::{BufRead as _, Read as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let port = listener.local_addr().expect("addr").port();
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (kept, stop) = (Arc::clone(&bodies), Arc::clone(&done));
        std::thread::spawn(move || {
            let reply = crate::helper_usage::fixture::anthropic_reply("", "max_tokens");
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                let Ok((mut stream, _)) = listener.accept() else {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    continue;
                };
                stream.set_nonblocking(false).expect("blocking");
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
                kept.lock()
                    .expect("bodies")
                    .push(serde_json::from_slice(&body).expect("json body"));
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
            }
        });
        (port, bodies, done)
    }

    /// A Claude session with warming on, whose last request is already sent.
    fn warming_host(port: u16) -> (SessionHost, History) {
        let mut host = test_host();
        host.permission_settings.cache_warming = true;
        host.dialect = Box::new(rune_net::anthropic::Anthropic);
        *lock_value(&host.endpoint) = Endpoint::new(format!("http://127.0.0.1:{port}"), "k");
        let mut history = History::new();
        history.push_user("first question");
        prepare_next(&host, &mut history);
        (host, history)
    }

    #[test]
    fn warming_pings_at_most_six_times() {
        let (port, bodies, done) = warming_listener();
        let (host, _history) = warming_host(port);
        let sent = host.start_warming().expect("warming starts").join();
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(sent.expect("thread"), 6);
        let bodies = bodies.lock().expect("bodies");
        assert_eq!(bodies.len(), 6);
        let plan = host
            .warming
            .last_plan
            .lock()
            .expect("plan")
            .clone()
            .expect("kept");
        let mut sent_body = rune_net::anthropic::Anthropic
            .build_request(&plan)
            .expect("body");
        sent_body["max_tokens"] = serde_json::json!(1);
        for body in bodies.iter() {
            assert_eq!(body["max_tokens"], 1);
            assert_eq!(body, &sent_body, "only the output ceiling changes");
        }
        let recorded = host.helper_usage.drain();
        assert_eq!(recorded.len(), 6);
        assert!(
            recorded
                .iter()
                .all(|(kind, model, _)| *kind == HelperKind::CacheWarming && model == "test")
        );
    }

    #[test]
    fn a_real_request_stops_warming() {
        let (port, bodies, done) = warming_listener();
        let (mut host, mut history) = warming_host(port);
        host.warming.interval = std::time::Duration::from_millis(300);
        let warming = host.start_warming().expect("warming starts");
        let started = std::time::Instant::now();
        while bodies.lock().expect("bodies").is_empty() {
            assert!(started.elapsed().as_secs() < 10, "no ping arrived");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        history.push_user("second question");
        prepare_next(&host, &mut history);
        assert_eq!(warming.join().expect("thread"), 1);
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(bodies.lock().expect("bodies").len(), 1);

        // Each ending command and quitting stop it too.
        let warming = host.start_warming().expect("warming starts");
        host.stop_warming();
        assert_eq!(warming.join().expect("thread"), 0);
        for handled in [
            Handled::Exit,
            Handled::NewSession,
            Handled::Resume(None),
            Handled::SetModel("other".to_owned()),
            Handled::PickModel,
            Handled::Compact,
            Handled::Reload,
        ] {
            assert!(ends_warming(&handled));
        }
        assert!(!ends_warming(&Handled::Continue));
    }

    #[test]
    fn warming_is_off_by_default_and_for_other_dialects() {
        let (port, bodies, done) = warming_listener();
        let (mut host, mut history) = warming_host(port);
        host.permission_settings.cache_warming = Settings::default().cache_warming;
        *host.warming.last_plan.lock().expect("plan") = None;
        prepare_next(&host, &mut history);
        assert!(host.warming.last_plan.lock().expect("plan").is_none());
        assert!(host.start_warming().is_none());

        host.permission_settings.cache_warming = true;
        host.dialect = Box::new(rune_net::chat_completions::ChatCompletions);
        prepare_next(&host, &mut history);
        assert!(host.warming.last_plan.lock().expect("plan").is_none());
        assert!(host.start_warming().is_none());

        host.dialect = Box::new(rune_net::anthropic::Anthropic);
        lock_value(&host.endpoint).offline = true;
        prepare_next(&host, &mut history);
        assert!(host.start_warming().is_none());

        std::thread::sleep(std::time::Duration::from_millis(200));
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(bodies.lock().expect("bodies").is_empty());
        assert!(host.helper_usage.drain().is_empty());
    }

    #[test]
    fn warming_cost_has_its_own_line() {
        let (port, _bodies, done) = warming_listener();
        let (host, _history) = warming_host(port);
        assert_eq!(
            render_cost(&host.info("p", "e")),
            "no requests have been made in this session yet"
        );
        let sent = host.start_warming().expect("warming starts").join();
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(sent.expect("thread"), 6);
        host.absorb_helper_usage();
        let rendered = render_cost(&host.info("p", "e"));
        assert!(
            rendered
                .starts_with("cost unknown this session (6 requests, 66 in, 42 out)\nhelpers\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains("(cache warming)   6 req   in 66  cached 0 (0%)  out 42"),
            "{rendered}"
        );
    }
}

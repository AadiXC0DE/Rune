//! The window a server of the user's own loaded the model with, asked for once
//! and remembered.
//!
//! Asked just before a request rather than at the start, so nothing waits for
//! it until there is something to send. By then a model that is not loaded has
//! to be loaded anyway, and the question loads it.

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use rune_agent::compaction::ServedWindow;
use rune_agent::turn::{Event, Host};
use rune_core::SortedMap;
use rune_core::config::Settings;
use rune_core::paths::Paths;
use rune_net::error::FailureKind;
use rune_net::fetch::Fetch;
use rune_net::provider::RequestPlan;
use rune_net::served::{Patience, Served, Server};
use rune_net::transport::RequestTimeouts;

use crate::model_limits::LimitSource;

/// How long a server has to answer a question about itself.
const QUICK: Duration = Duration::from_secs(2);

/// How long an answer about a server on this machine or network holds. The local servers
/// unload an idle model after about this long, and may load it differently.
const LOCAL_ANSWER_HOLDS: Duration = Duration::from_mins(5);

/// How long an answer from another machine holds, over several runs.
const REMOTE_ANSWER_HOLDS: Duration = Duration::from_hours(24);

/// The shortest window work with tools is comfortable in. Below it the user is
/// told how to get a longer one.
const COMFORTABLE_WINDOW: u64 = 32_000;

/// A request this small, in estimated tokens, fits the shortest window any of
/// these servers starts with, 4,096 tokens. Until one is larger, a server that
/// may be any kind is left alone.
const FITS_ANYWHERE: u64 = 3_200;

/// File under the state root holding what other machines answered.
const ANSWERS_FILE: &str = "served-windows.json";

/// Answers the file holds; past this, the oldest is dropped.
const MAX_ANSWERS: usize = 64;

/// What a server answered, and when.
#[derive(Clone)]
struct Answer {
    at: Instant,
    served: Option<Served>,
}

/// The answers of this process, by endpoint and model. Shared by the main loop
/// and the children it starts, which send to the same server.
static ANSWERS: Mutex<SortedMap<(String, String), Answer>> = Mutex::new(SortedMap::new());

/// Finds the window the next request of `host` has to fit, when its server is
/// one that has to be asked.
///
/// `None` for a vendor or gateway the published catalog describes, and for a
/// server that does not say; the host's own window then stands. The user hears
/// once when the window is short or smaller than the one they configured.
pub fn before_request(
    host: &dyn Host,
    settings: &Settings,
    paths: &Paths,
    client: &dyn Fetch,
    plan: &RequestPlan,
) -> Option<ServedWindow> {
    let provider = rune_net::compat::canonical_preset(settings.provider.as_str());
    if rune_net::models_dev::catalog_key(&provider).is_some() || !settings.provider.is_configured()
    {
        return None;
    }
    let endpoint = host.endpoint();
    let model = host.model();
    let local = rune_net::transport::is_own_network_url(&endpoint.base_url);
    let configured = configured_window(settings, paths, &model);
    // A server that refuses what is too long needs no second opinion.
    if configured.is_some() && (!local || provider == "llamacpp") {
        return None;
    }

    let key = (endpoint.base_url.clone(), model.clone());
    let known = lock().get(&key).cloned();
    if known.is_none()
        && !matches!(provider.as_str(), "ollama" | "lmstudio")
        && rune_agent::tokens::measure(host.dialect(), plan).is_ok_and(|measure| {
            measure.images == 0
                && rune_agent::tokens::estimate_tokens(measure.text_bytes) < FITS_ANYWHERE
        })
    {
        return None;
    }
    let first = known.is_none();
    let served = match known {
        Some(answer) if !local || answer.at.elapsed() < LOCAL_ANSWER_HOLDS => answer.served,
        _ => {
            let remembered = (!local).then(|| recall(paths, &key)).flatten();
            let served = if let Some(kept) = remembered {
                kept.tokens.map(|tokens| Served {
                    server: Server::Strict,
                    tokens,
                    source: "endpoint:models".to_owned(),
                })
            } else {
                let cancellation = host.cancellation();
                let patience = Patience {
                    quick: QUICK,
                    load: RequestTimeouts::from_settings(
                        &host.limits(),
                        host.provider_head_timeout_ms(),
                    )
                    .head,
                };
                let answer =
                    rune_net::served::ask(client, &endpoint, &provider, &model, patience, &|| {
                        cancellation.is_cancelled()
                    });
                if cancellation.is_cancelled() {
                    return None;
                }
                // A server that was down says nothing about its window.
                let answered = match &answer {
                    Ok(_) => true,
                    Err(err) => matches!(err.status(), Some(404 | 405)),
                };
                let served = answer.unwrap_or_else(|err| {
                    // A server that refused the question refuses the request
                    // too, and says why there.
                    let unclear = matches!(
                        err.kind(),
                        FailureKind::Timeout | FailureKind::ProtocolViolation | FailureKind::Decode
                    );
                    if first && unclear && matches!(provider.as_str(), "ollama" | "lmstudio") {
                        host.emit(Event::Notice {
                            text: format!(
                                "could not find out which window {model} was loaded with ({}); a longer conversation may be cut without a word",
                                err.message()
                            ),
                        });
                    }
                    None
                });
                if !local && answered {
                    remember(paths, &key, served.as_ref().map(|served| served.tokens));
                }
                served
            };
            lock().insert(
                key,
                Answer {
                    at: Instant::now(),
                    served: served.clone(),
                },
            );
            served
        }
    }?;
    if configured.is_some() && !served.server.cuts_silently() {
        return None;
    }

    let notice = notice(&served, configured, &model).filter(|_| first);
    let window = ServedWindow {
        server: served.server,
        tokens: configured.map_or(served.tokens, |own| own.min(served.tokens)),
        told: notice.is_some(),
    };
    if let Some(text) = notice {
        host.emit(Event::Notice { text });
    }
    Some(window)
}

/// Whether a model of a server on this computer or network is known to have less room than
/// Rune needs.
#[must_use]
pub fn is_tight(settings: &Settings, model: &rune_net::catalog::ModelMetadata) -> bool {
    crate::provider_setup::configured_base_url(settings)
        .is_some_and(|url| rune_net::transport::is_own_network_url(&url))
        && model
            .context_window
            .is_some_and(|window| window < COMFORTABLE_WINDOW)
}

/// The window the user configured for `model`, whatever the server says.
fn configured_window(settings: &Settings, paths: &Paths, model: &str) -> Option<u64> {
    let limits = crate::model_limits::resolve(settings, paths, model, None);
    matches!(
        limits.context_source,
        LimitSource::Setting | LimitSource::ConfiguredModel
    )
    .then_some(limits.context_window)
    .flatten()
}

/// What to tell the user about the window, if anything.
fn notice(served: &Served, configured: Option<u64>, model: &str) -> Option<String> {
    let label = served.server.label();
    let raise = served.server.how_to_raise();
    let tokens = served.tokens;
    if let Some(own) = configured.filter(|own| *own > tokens) {
        return Some(format!(
            "context_window is {own} for {model}, but {label} loaded it with {tokens} tokens, so {tokens} is used; {raise}"
        ));
    }
    (configured.is_none() && tokens < COMFORTABLE_WINDOW).then(|| {
        format!("{label} loaded {model} with a window of {tokens} tokens, which is short for work with tools; {raise}")
    })
}

fn lock() -> std::sync::MutexGuard<'static, SortedMap<(String, String), Answer>> {
    ANSWERS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What another machine answered, as kept between runs.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Kept {
    base_url: String,
    model: String,
    /// Absent when the server does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tokens: Option<u64>,
    asked_at_s: u64,
}

fn now_s() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

fn kept(paths: &Paths) -> Vec<Kept> {
    std::fs::read_to_string(paths.state_root.join(ANSWERS_FILE))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// Returns the answer an earlier run got, when it still holds.
fn recall(paths: &Paths, key: &(String, String)) -> Option<Kept> {
    let now = now_s();
    kept(paths)
        .into_iter()
        .find(|kept| kept.base_url == key.0 && kept.model == key.1)
        .filter(|kept| {
            now.checked_sub(kept.asked_at_s)
                .is_some_and(|age| age < REMOTE_ANSWER_HOLDS.as_secs())
        })
}

/// Keeps an answer for later runs. A failure to write is ignored: the next run
/// asks again.
fn remember(paths: &Paths, key: &(String, String), tokens: Option<u64>) {
    let mut all = kept(paths);
    all.retain(|kept| kept.base_url != key.0 || kept.model != key.1);
    all.push(Kept {
        base_url: key.0.clone(),
        model: key.1.clone(),
        tokens,
        asked_at_s: now_s(),
    });
    let extra = all.len().saturating_sub(MAX_ANSWERS);
    all.drain(..extra);
    let Ok(text) = serde_json::to_string(&all) else {
        return;
    };
    let _ = rune_core::paths::create_dir_private(&paths.state_root);
    let _ = rune_core::paths::write_private_atomic(&paths.state_root.join(ANSWERS_FILE), &text);
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;

    fn served(server: Server, tokens: u64) -> Served {
        Served {
            server,
            tokens,
            source: String::new(),
        }
    }

    #[test]
    fn the_user_hears_about_a_short_window_and_one_smaller_than_configured() {
        let short = notice(&served(Server::Ollama, 4096), None, "m").expect("short");
        assert!(short.contains("4096 tokens"), "{short}");
        assert!(short.contains("OLLAMA_CONTEXT_LENGTH"), "{short}");
        assert_eq!(notice(&served(Server::Ollama, 64_000), None, "m"), None);

        let smaller = notice(&served(Server::Ollama, 64_000), Some(128_000), "m").expect("told");
        assert!(smaller.contains("so 64000 is used"), "{smaller}");
        // One the user chose to be short is not remarked on.
        assert_eq!(
            notice(&served(Server::Ollama, 64_000), Some(8000), "m"),
            None
        );
    }

    #[test]
    fn an_answer_from_another_machine_is_kept_for_a_day() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = camino::Utf8Path::from_path(dir.path()).expect("utf8");
        let paths = Paths::resolve(Some(root.as_str()), None, None, None, Some(root.as_str()));
        let key = ("https://a.example/v1".to_owned(), "m".to_owned());
        let other = ("https://a.example/v1".to_owned(), "n".to_owned());
        assert!(recall(&paths, &key).is_none());
        remember(&paths, &key, Some(4096));
        remember(&paths, &other, None);
        assert_eq!(recall(&paths, &key).expect("kept").tokens, Some(4096));
        assert_eq!(
            recall(&paths, &other).expect("silence is an answer").tokens,
            None
        );

        let stale: Vec<Kept> = kept(&paths)
            .into_iter()
            .map(|kept| Kept {
                asked_at_s: now_s() - REMOTE_ANSWER_HOLDS.as_secs() - 1,
                ..kept
            })
            .collect();
        rune_core::paths::write_private_atomic(
            &paths.state_root.join(ANSWERS_FILE),
            &serde_json::to_string(&stale).expect("json"),
        )
        .expect("write");
        assert!(recall(&paths, &key).is_none());
    }
}

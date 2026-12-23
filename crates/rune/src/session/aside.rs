//! `/btw`: a question on the side, answered from the conversation as it is.
//!
//! The question is the last message of one request that otherwise repeats what
//! the session sent, so the provider reads the conversation from its cache.
//! Neither the question nor the answer enters the history or the session log.
//! With a keyboard to serve, the request runs on a thread of its own, during a
//! turn too, and the answer is printed when it lands.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use rune_agent::history::History;
use rune_agent::turn::{self, Host};
use rune_core::config::Effort;
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_net::compat::{Sampling, accepts_sampling, clamp_effort};
use rune_net::message::Message;
use rune_net::provider::{MarkerPolicy, Provider, RequestPlan, ToolChoice};
use rune_net::stream::Usage;
use rune_net::transport::Endpoint;
use rune_session::usage::HelperKind;
use rune_term::transcript::{self, Entry};

use super::compaction::request_estimate;
use super::line::{Conversation, Keys};
use super::screen::RowKind;
use super::text::error_note;
use super::{SessionHost, lock_value};

/// Room for an answer of a few sentences, and for a model that thinks first.
const ANSWER_TOKENS: u64 = 4_096;

/// Said for `/btw` alone.
pub(super) const USAGE: &str = "usage: /btw <question>";

/// Said once a question is on its way.
pub(super) const ASKING: &str = "asking on the side; the answer appears here";

/// The questions of a session that are not answered yet, and the answers not
/// shown yet.
#[derive(Default)]
pub(super) struct Asides {
    /// The last request of the running turn, which a question joins: the turn
    /// holds the conversation itself.
    latest: Mutex<Option<RequestPlan>>,
    waiting: AtomicUsize,
    answers: Mutex<Vec<Answer>>,
}

impl Asides {
    /// Whether an answer is still to come or to be shown.
    pub(super) fn pending(&self) -> bool {
        self.waiting.load(Ordering::SeqCst) > 0 || !lock_value(&self.answers).is_empty()
    }

    /// Keeps the request a turn is about to send.
    pub(super) fn remember(&self, plan: &RequestPlan) {
        *lock_value(&self.latest) = Some(plan.clone());
    }

    /// Forgets the last request, which was of another conversation or turn.
    pub(super) fn forget(&self) {
        lock_value(&self.latest).take();
    }
}

/// What came of a question.
pub(super) struct Answer {
    question: String,
    /// The provider that was asked: the session may have moved on since.
    provider: rune_core::config::Provider,
    model: String,
    usage: Usage,
    text: Result<String>,
}

/// A question ready to be sent, holding nothing of the session.
pub(super) struct Aside {
    question: String,
    provider: rune_core::config::Provider,
    plan: RequestPlan,
    endpoint: Endpoint,
    dialect: Box<dyn Provider>,
    timeouts: rune_net::transport::RequestTimeouts,
}

impl Conversation<'_> {
    /// Asks `question` on the side; without keys to serve, its answer is waited
    /// for.
    pub(super) fn aside(&self, question: &str, keys: &mut Keys<'_>, note: &mut dyn FnMut(String)) {
        let host = self.host;
        match prepare(host, Some(self.history), question) {
            Err(err) => note(error_note(&err)),
            Ok(asked) if keys.reader.is_active() => {
                asked.send(&host.asides);
                note(ASKING.to_owned());
            }
            Ok(asked) => {
                for entry in host.aside_entries(asked.ask()) {
                    note(format!("{}\n", entry.text));
                }
            }
        }
    }
}

/// Prepares a question on `history`, or on the running turn's last request.
pub(super) fn prepare(
    host: &SessionHost,
    history: Option<&History>,
    question: &str,
) -> Result<Aside> {
    host.check_spend()?;
    let mut plan = match history {
        Some(history) => {
            let mut plan = turn::request_plan(host, &mut history.clone());
            // As every request of a turn asks, or the cached part would differ.
            plan.show_reasoning = true;
            host.tool_images.hydrate(&mut plan);
            plan
        }
        None => lock_value(&host.asides.latest).clone().ok_or_else(|| {
            RuneError::new(
                ErrorCode::InvalidState,
                "the turn has not sent anything yet; ask again in a moment",
            )
        })?,
    };
    plan.messages.push(Message::user(format!(
        "<side_question>The user asks something on the side. Answer in a few sentences from \
         what is above. Do not call tools and do not go on with the work: neither this question \
         nor your answer stays in the conversation.\n\n{}</side_question>",
        rune_core::secrets::mask_typed(question)
    )));
    // The cache is read and nothing is written to it.
    plan.cache_markers = MarkerPolicy::SharedPrefix;
    plan.max_output_tokens = Some(ANSWER_TOKENS);
    if host.dialect.name() == rune_net::anthropic::NAME {
        // Another tool choice or thinking budget would discard the cached
        // messages, so both stay, and the budget comes on top.
        let thinking = rune_net::anthropic::thinking_budget(plan.effort).unwrap_or(0);
        plan.max_output_tokens = Some(ANSWER_TOKENS.saturating_add(thinking));
    } else {
        plan.tool_choice = ToolChoice::None;
        if !matches!(plan.effort, Effort::None | Effort::Minimal | Effort::Low) {
            plan.effort = clamp_effort(Effort::Low, plan.traits.efforts);
        }
        if !accepts_sampling(&plan.traits, plan.effort, &plan.compat) {
            plan.sampling = Sampling::default();
        }
    }
    let window = host.meter.limit.load(Ordering::Relaxed);
    let needed = request_estimate(host, &plan, None)?
        .input_tokens
        .saturating_add(ANSWER_TOKENS);
    if window > 0 && needed > window {
        return Err(RuneError::new(
            ErrorCode::TooLarge,
            "the conversation leaves no room for a question on the side",
        )
        .with_hint("run /compact first"));
    }
    Ok(Aside {
        question: question.to_owned(),
        provider: host.permission_settings.provider.clone(),
        plan,
        endpoint: lock_value(&host.endpoint).clone(),
        dialect: Box::new(crate::attachments::SharedImages {
            dialect: crate::provider_setup::dialect_for(&host.permission_settings.provider),
            data: Arc::clone(&host.images),
        }),
        timeouts: rune_net::transport::RequestTimeouts::from_settings(
            &host.limits,
            host.provider_head_timeout_ms(),
        ),
    })
}

impl Aside {
    /// Sends the question and waits for the answer.
    pub(super) fn ask(self) -> Answer {
        let mut reported = Usage::default();
        let outcome = rune_net::transport::stream_completion_observed(
            &rune_net::transport::agent(),
            &self.endpoint,
            self.dialect.as_ref(),
            &self.plan,
            self.timeouts,
            &|| false,
            &mut |event| crate::helper_usage::note_usage(&mut reported, event),
        );
        let text = match &outcome {
            Ok(outcome) if outcome.text().trim().is_empty() => Err(RuneError::new(
                ErrorCode::ProtocolViolation,
                "the model gave no answer to the question on the side",
            )),
            Ok(outcome) => Ok(outcome.text().trim().to_owned()),
            Err(err) => Err(err.to_rune_error()),
        };
        Answer {
            question: self.question,
            provider: self.provider,
            model: self.plan.model,
            usage: outcome.map_or(reported, |outcome| outcome.usage),
            text,
        }
    }

    /// Sends the question on a thread of its own; [`SessionHost::show_asides`]
    /// prints the answer.
    pub(super) fn send(self, asides: &Arc<Asides>) {
        asides.waiting.fetch_add(1, Ordering::SeqCst);
        let asides = Arc::clone(asides);
        std::thread::spawn(move || {
            let answer = self.ask();
            lock_value(&asides.answers).push(answer);
            asides.waiting.fetch_sub(1, Ordering::SeqCst);
        });
    }
}

impl SessionHost {
    /// Counts what an answer cost and returns the entries that show it.
    pub(super) fn aside_entries(&self, answer: Answer) -> Vec<Entry> {
        if !answer.usage.is_empty() {
            let (provider, model) = (&answer.provider, &answer.model);
            self.charge_at(provider, HelperKind::Main, model, &answer.usage, 1);
        }
        let shown = match answer.text {
            Ok(text) => Entry::assistant(transcript::sanitize(&text)),
            Err(err) => Entry::notice(error_note(&err)),
        };
        vec![Entry::notice(format!("btw: {}", answer.question)), shown]
    }

    /// Prints the answers that landed. Returns whether there were any.
    pub(super) fn show_asides(&self) -> bool {
        let answers = std::mem::take(&mut *lock_value(&self.asides.answers));
        let landed = !answers.is_empty();
        for answer in answers {
            let entries = self.aside_entries(answer);
            self.commit_lines(&self.entry_rows(&entries));
        }
        if landed {
            // Sets it apart from what the turn says next.
            *lock_value(&self.screen.last_kind) = RowKind::Notice;
        }
        landed
    }
}

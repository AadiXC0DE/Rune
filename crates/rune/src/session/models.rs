//! The model a session sends to, its reasoning effort and its window.

use std::sync::{Arc, Mutex};

use rune_agent::turn::Host;
use rune_context::prompt;
use rune_core::config::{Effort, Settings};
use rune_core::error::{Result, RuneError};
use rune_core::paths::Paths;

use super::plan_model::NextImage;
use super::screen::{LockedSink, flush_lines};
use super::{SessionHost, lock_value, setup};
pub(super) use crate::other_provider::known_vision;

/// Runs one turn on a model other than the session's, restoring it on drop.
///
/// A guard rather than a reset after the turn, because a turn can end through
/// an error on any of several paths and each must leave the session model.
pub(super) struct TurnModel<'a> {
    host: &'a SessionHost,
    previous: String,
}

impl<'a> TurnModel<'a> {
    pub(super) fn apply(host: &'a SessionHost, model: &str) -> Self {
        let previous = std::mem::replace(&mut *lock_model(&host.model), model.to_owned());
        Self { host, previous }
    }
}

impl Drop for TurnModel<'_> {
    fn drop(&mut self) {
        std::mem::take(&mut self.previous).clone_into(&mut lock_model(&self.host.model));
    }
}

/// Locks the model, recovering from a poisoned lock.
///
/// A panic elsewhere must not make the session unable to name its own model,
/// so the value is taken as it stands.
pub(super) fn lock_model(model: &Mutex<String>) -> std::sync::MutexGuard<'_, String> {
    model
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl SessionHost {
    /// The endpoint's credential, for hooks that may present it.
    pub(super) fn credential(&self) -> String {
        lock_value(&self.endpoint).credential.clone()
    }

    /// Points the session at another model.
    ///
    /// The next request uses it. A turn already running keeps the model it
    /// started with, because its request has already been sent.
    ///
    /// The context window moves with the model only when it is known: a window
    /// left over from a larger model would understate how full the smaller one
    /// is, and a window invented for a model nothing describes would be a guess
    /// presented as a fact.
    pub(super) fn set_model(&self, model: &str, context_window: Option<u64>, output: Option<u64>) {
        self.leave_model();
        let overlay = self.overlay_id();
        {
            let mut current = lock_model(&self.model);
            model.clone_into(&mut current);
        }
        {
            let mut recent = lock_value(&self.recent_models);
            recent.retain(|used| used != model);
            recent.insert(0, model.to_owned());
            recent.truncate(RECENT_MODELS);
        }
        // Another family's notes change the prefix; the same family keeps it.
        let switch = self.permission_settings.experiments.overlay;
        let next = self.overlay_id();
        if next != overlay
            && (prompt::overlay_active(overlay, switch) || prompt::overlay_active(next, switch))
        {
            self.rebuild_prefix();
        }
        self.effort_noticed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        // What the previous model could see says nothing about this one; the
        // cache is asked for the new model instead.
        self.vision
            .store(false, std::sync::atomic::Ordering::Relaxed);
        if let Some(window) = context_window.filter(|window| *window > 0) {
            self.meter
                .limit
                .store(window, std::sync::atomic::Ordering::Relaxed);
        }
        // Unlike the window, an unknown ceiling is reset: a ceiling left over
        // from a larger model would be refused by a smaller one.
        self.output_limit.store(
            output.unwrap_or_default(),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// Remembers the model in use, which another is about to replace. Of several
    /// chosen in a row, the one that held the conversation is kept.
    pub(super) fn leave_model(&self) {
        let model = self.model_name();
        // Nothing was sent yet, so nothing has to fit.
        if model.is_empty() || self.meter.used.load(std::sync::atomic::Ordering::Relaxed) == 0 {
            return;
        }
        lock_value(&self.earlier).get_or_insert_with(|| rune_agent::earlier::Earlier {
            provider: Some(self.provider_name().to_owned()),
            dialect: Box::new(crate::attachments::SharedImages {
                dialect: crate::provider_setup::dialect_for(&self.permission_settings.provider),
                data: Arc::clone(&self.images),
            }),
            endpoint: lock_value(&self.endpoint).clone(),
            effort: self.effective_effort().1,
            compat: self.compat.resolve(&model),
            context_window: self.context_window().filter(|window| *window > 0),
            max_output: self.max_output_tokens(),
            routing: (self.provider_order.clone(), self.provider_strict),
            head_timeout_ms: self.provider_head_timeout_ms(),
            model,
        });
    }

    pub(super) fn model_name(&self) -> String {
        lock_model(&self.model).clone()
    }

    /// The model as the banner and the status line name it, or what is missing.
    pub(super) fn shown_model(&self) -> String {
        if !self.setup.is_connected() {
            return setup::NOT_CONNECTED.to_owned();
        }
        let model = self.model_name();
        if model.trim().is_empty() {
            return setup::NO_MODEL.to_owned();
        }
        // Whose it is matters where there is more than one account.
        match lock_value(&self.endpoint).account.as_str() {
            "" => model,
            account => format!("{model} {account}"),
        }
    }

    /// The requested effort and the level sent for the current model, after
    /// its default and clamping.
    pub(super) fn effective_effort(&self) -> (Effort, Effort) {
        let requested = *self
            .effort
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (_, traits) = self.compat.resolve(&self.model_name());
        let user_set = self.effort_set.load(std::sync::atomic::Ordering::Relaxed);
        (
            requested,
            rune_net::compat::effective_effort(requested, user_set, &traits),
        )
    }

    /// Whether another effort starts with the next message, inside the conversation,
    /// rather than with the next request.
    pub(super) fn effort_starts_with_a_message(&self) -> bool {
        let (compat, traits) = self.compat.resolve(&self.model_name());
        let (_, effort) = self.effective_effort();
        traits.effort_inside(&compat, effort).is_some()
    }

    /// What going on at `after` instead of `before` costs, said for a model that then
    /// reads what was already said from the start.
    fn effort_cost(&self, before: Effort, after: Effort) -> &'static str {
        let (compat, traits) = self.compat.resolve(&self.model_name());
        let kept = |effort| traits.effort_inside(&compat, effort).is_some();
        let sent = self.meter.used.load(std::sync::atomic::Ordering::Relaxed) > 0;
        if !traits.effort_heads_prompt(&compat)
            || !sent
            || before == after
            || (kept(before) && kept(after))
        {
            return "";
        }
        "; the next one pays for the whole conversation again, as nothing cached for the old level counts"
    }

    /// Returns whether a model has been chosen.
    fn has_model(&self) -> bool {
        !lock_model(&self.model).trim().is_empty()
    }

    /// Returns whether a message has somewhere to go.
    pub(super) fn can_send(&self) -> bool {
        self.setup.is_connected() && self.has_model()
    }

    /// Adopts a model's real context window, when the endpoint reports one.
    ///
    /// The configured window wins, because a user who declared one is describing
    /// the model they selected and the endpoint may advertise a number that
    /// counts only part of the conversation. When nothing is configured the
    /// endpoint's figure is far better than the compiled default, which
    /// understates a large model so badly that a session looks nearly full
    /// before it has said anything.
    pub(super) fn adopt_context_window(&self, reported: Option<u64>, configured: bool) {
        if configured {
            return;
        }
        if let Some(window) = reported.filter(|window| *window > 0) {
            self.meter
                .limit
                .store(window, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// The provider requests go to now.
    pub(super) fn provider_name(&self) -> &str {
        self.permission_settings.provider.as_str()
    }

    /// Why an image cannot be attached now, when it cannot.
    pub(super) fn image_refusal(&self) -> Option<String> {
        match self.next_image() {
            NextImage::ForTheModelInUse => self.image_refusal_here(),
            NextImage::Taken => None,
            NextImage::Refused(why) => Some(why),
        }
    }

    /// Why the model in use takes no image, when it takes none.
    pub(super) fn image_refusal_here(&self) -> Option<String> {
        let refused =
            !self.dialect.capabilities().images || *lock_value(&self.model_vision) == Some(false);
        refused.then(|| no_images(&self.model_name()))
    }
}

/// Said when an image is attached for a model that takes none.
pub(super) fn no_images(model: &str) -> String {
    format!("{model} does not accept images; /model switches to one that does")
}

/// Reports a model choice through the renderer.
///
/// The picker runs with the terminal in raw mode, where a line written straight
/// to the stream lands at the caret inside the live region: the next frame
/// paints over it, and the status block it pushed down is left behind as a
/// second copy.
pub(super) fn report_model_choice(
    host: &SessionHost,
    sink: &mut LockedSink,
    chosen: &str,
    lasts: &str,
    unsaved: Option<&RuneError>,
) -> Result<()> {
    let line = match unsaved {
        None => format!("model set to {chosen}{lasts}"),
        Some(err) => format!(
            "model set to {chosen} for this session; it could not be saved: {}",
            err.message()
        ),
    };
    flush_lines(host, sink, &[line])
}

/// Returns the efforts the current model accepts: its own list when the
/// compatibility table names one, else the dialect's.
pub(super) fn accepted_efforts(host: &SessionHost) -> &'static [Effort] {
    let (_, traits) = host.compat.resolve(&host.model_name());
    if traits.efforts.is_empty() {
        host.dialect.capabilities().efforts
    } else {
        traits.efforts
    }
}

/// Moves the effort to the next level the current model accepts, wrapping
/// after the last, and names the level now in force.
pub(super) fn cycle_effort(host: &SessionHost) -> String {
    let accepted = accepted_efforts(host);
    let Some(&first) = accepted.first() else {
        return format!("{} takes no effort setting", host.model_name());
    };
    let (_, current) = host.effective_effort();
    let next = accepted
        .iter()
        .position(|effort| *effort == current)
        .and_then(|at| accepted.get(at.saturating_add(1)))
        .copied()
        .unwrap_or(first);
    set_effort(host, Some(next.as_str()));
    format!("effort: {next}")
}

/// The models the model key steps through: the `model_cycle` setting, or the
/// models this session has used, newest first.
fn model_cycle_list(host: &SessionHost) -> Vec<String> {
    let configured = &host.permission_settings.model_cycle;
    if configured.is_empty() {
        lock_value(&host.recent_models).clone()
    } else {
        configured.clone()
    }
}

/// Switches to the model after the current one in the cycle list, wrapping
/// after the last, and names it. With the recent models as the list, the one
/// after the current is the model used before it, so the key toggles between
/// the two newest.
pub(super) fn cycle_model(host: &SessionHost) -> String {
    let list = model_cycle_list(host);
    let current = host.model_name();
    let next = list
        .iter()
        .position(|model| *model == current)
        .and_then(|at| at.saturating_add(1).checked_rem(list.len()))
        .unwrap_or(0);
    let Some(chosen) = list.get(next).filter(|model| **model != current).cloned() else {
        return NO_MODEL_TO_CYCLE.to_owned();
    };
    let resolved = host
        .usage_paths
        .as_ref()
        .map(|paths| crate::model_limits::resolve(&host.permission_settings, paths, &chosen, None));
    host.set_model(
        &chosen,
        resolved.as_ref().and_then(|limits| limits.context_window),
        resolved.as_ref().and_then(|limits| limits.max_output),
    );
    lock_value(&host.model_vision).take();
    host.chose_model();
    format!("model: {chosen}")
}

/// Shown when the model key has nothing to switch to.
const NO_MODEL_TO_CYCLE: &str =
    "no other model to switch to; pick one with /model, or list some in model_cycle";

pub(super) fn set_effort(host: &SessionHost, requested: Option<&str>) -> String {
    let model = host.model_name();
    let accepted = accepted_efforts(host);
    let names = accepted
        .iter()
        .map(|effort| effort.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let Some(requested) = requested else {
        let (_, current) = host.effective_effort();
        return format!("effort is {current}; {model} accepts {names}");
    };
    let Some(level) = rune_net::provider::ALL_EFFORTS
        .iter()
        .copied()
        .find(|effort| effort.as_str() == requested)
    else {
        return format!("`{requested}` is not an effort this provider accepts; choose {names}");
    };
    let (_, before) = host.effective_effort();
    *host
        .effort
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = level;
    host.effort_set
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let effective = rune_net::compat::clamp_effort(level, accepted);
    let cost = host.effort_cost(before, effective);
    if effective == level {
        return format!("effort set to {level} for the requests that follow{cost}");
    }
    // The answer says it, so the next turn does not say it again.
    host.effort_noticed
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert((model.clone(), level.as_str()));
    format!(
        "effort set to {effective} for the requests that follow ({level} is not accepted by {model}){cost}"
    )
}

/// Adopts the selected model's real context window.
///
/// The endpoint is asked what it serves and the published catalog fills in the
/// capacity it does not state. A failure is not reported and does not stop the
/// session: the window already in force, from the configuration or the compiled
/// default, is what applies, and reminding a user of a lookup they cannot act
/// on would only be noise at startup.
pub(super) fn resolve_context_window(host: &SessionHost, settings: &Settings, paths: &Paths) {
    let Ok(catalog) = crate::provider_setup::fetch_catalog(settings, paths, CONTEXT_LOOKUP_TIMEOUT)
    else {
        return;
    };
    crate::connections::remember_models(paths, settings, &catalog.models);
    *lock_value(&host.model_ids) = catalog
        .models
        .iter()
        .map(|model| model.id.clone())
        .collect();
    let current = host.model_name();
    let model = catalog.models.iter().find(|model| model.id == current);
    let resolved = crate::model_limits::resolve(settings, paths, &current, model);
    host.adopt_context_window(
        resolved.context_window,
        stated_before_listing(resolved.context_source),
    );
    host.vision.store(
        model.is_some_and(|model| model.capabilities.vision),
        std::sync::atomic::Ordering::Relaxed,
    );
    *lock_value(&host.model_vision) = known_vision(model);
    if !stated_before_listing(resolved.output_source)
        && let Some(output) = resolved.max_output
    {
        host.output_limit
            .store(output, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Returns whether a limit came from a source the session already applied at
/// startup and a listing must not replace.
const fn stated_before_listing(source: crate::model_limits::LimitSource) -> bool {
    matches!(
        source,
        crate::model_limits::LimitSource::Setting
            | crate::model_limits::LimitSource::ConfiguredModel
    )
}

/// How long the session waits for the endpoint's model list at startup.
///
/// Short, because a user is waiting for a prompt: the figure is an improvement
/// on the compiled default rather than something the session cannot run without.
const CONTEXT_LOOKUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Models the session remembers for the model key when no list is configured.
const RECENT_MODELS: usize = 3;

/// How long the model picker waits for a provider's list before it says that
/// the provider did not answer.
///
/// Shorter than the command line's wait, because a user is watching the list.
pub(super) const MODEL_PICKER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

#[cfg(test)]
mod tests {
    use camino::{Utf8Path, Utf8PathBuf};
    use rune_agent::turn::Host;
    use rune_core::error::ErrorCode;
    use rune_net::transport::Endpoint;
    use rune_term::transcript;

    use super::*;
    use crate::session::assemble;
    use crate::session::opening::run;
    use crate::session::screen::LiveSink;
    use crate::session::test_support::{SharedBuffer, SharedSink, compaction_fixture, test_host};

    #[test]
    fn vision_is_known_only_from_a_described_model() {
        let named = rune_net::catalog::ModelMetadata::new("listed-only");
        assert_eq!(known_vision(Some(&named)), None);
        let mut described = rune_net::catalog::ModelMetadata::new("described");
        described.capabilities.vision = true;
        assert_eq!(known_vision(Some(&described)), Some(true));
        described.capabilities.vision = false;
        described.capabilities.reasoning = true;
        assert_eq!(known_vision(Some(&described)), Some(false));
        assert_eq!(known_vision(None), None);
        let host = test_host();
        assert_eq!(host.image_refusal(), None);
        *lock_value(&host.model_vision) = Some(false);
        assert_eq!(
            host.image_refusal().as_deref(),
            Some("test does not accept images; /model switches to one that does")
        );
    }

    #[test]
    fn a_model_choice_is_reported_above_the_input_and_stays_there() {
        // The picker runs in raw mode, where a line written straight to the
        // stream lands at the caret inside the live region. The next frame
        // paints over it and leaves a second status block behind.
        let bytes: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let out: LiveSink = Arc::new(Mutex::new(SharedSink(Arc::clone(&bytes))));
        let host = test_host();
        let (prompt_row, caret) = host.idle_prompt();
        let draw = |host: &SessionHost| {
            let painted = host
                .paint(&[], None, &prompt_row, &[], caret)
                .expect("painted");
            out.lock()
                .expect("lock")
                .write_all(&painted)
                .expect("wrote");
        };

        draw(&host);
        let mut sink = LockedSink {
            stream: Arc::clone(&out),
        };
        report_model_choice(&host, &mut sink, "next-model", "", None).expect("reported");
        // The prompt the session draws next, as the loop does after the picker,
        // then the frame that commits the next prompt the user sends.
        draw(&host);
        let echo = transcript::render_prompt(rune_term::shell::prompt(), "hi", 80);
        let sent = host
            .paint(std::slice::from_ref(&echo), None, &prompt_row, &[], caret)
            .expect("painted");
        out.lock().expect("lock").write_all(&sent).expect("wrote");

        let mut grid = rune_term::Grid::new(80, 24).expect("grid");
        grid.feed(&bytes.lock().expect("lock")).expect("feed");
        let screen = grid.text();
        assert_eq!(
            screen.matches("model set to next-model").count(),
            1,
            "the report was not kept on screen:\n{screen}"
        );
        for row in ["/ commands", "auto \u{b7} "] {
            assert_eq!(
                screen.matches(row).count(),
                1,
                "a second status block was left behind:\n{screen}"
            );
        }
        let report = screen.find("model set to").expect("the report");
        let sent = screen.find("> hi").expect("the sent prompt");
        assert!(
            report < sent,
            "the report is not above the prompt:\n{screen}"
        );
    }

    #[test]
    fn a_declared_model_window_is_used_and_an_undeclared_one_is_unknown() {
        // A model that accepts a million tokens must not be budgeted against a
        // hundred and twenty-eight thousand, which reports a nearly empty
        // window as a fifth full.
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).expect("utf8");
        let paths = Paths::resolve(Some(root.as_str()), None, None, None, Some(root.as_str()));
        let settings = Settings {
            context_window: Some(1_000_000),
            ..Settings::default()
        };
        let limits = crate::model_limits::resolve(&settings, &paths, &settings.model, None);
        assert_eq!(limits.context_window, Some(1_000_000));

        // Without a declaration the window is unknown rather than a guess,
        // because guessing high would let a conversation grow past what the
        // model accepts and guessing low truncates it.
        let undeclared = Settings::default();
        let limits = crate::model_limits::resolve(&undeclared, &paths, &undeclared.model, None);
        assert_eq!(limits.context_window, None);
    }

    #[test]
    fn a_loaded_zero_context_window_cannot_create_a_zero_capacity_session() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = Utf8PathBuf::from_path_buf(dir.path().join("config.toml")).expect("utf8");
        std::fs::write(
            &path,
            "provider = 'anthropic'\n[models.anthropic]\nid = 'small'\ncontext_window = 0\n",
        )
        .expect("write");
        let settings = rune_core::config::load(
            None,
            Some(&path),
            &rune_core::config::EnvironmentOverrides::default(),
        );
        assert!(settings.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == ErrorCode::InvalidField
                && diagnostic.key.as_deref() == Some("models.anthropic.context_window")
        }));
        // The zero is dropped, so the window is unknown rather than empty.
        let limits = crate::model_limits::resolve(
            &settings,
            &Paths::resolve(
                Some(dir.path().to_str().expect("utf8")),
                None,
                None,
                None,
                Some(dir.path().to_str().expect("utf8")),
            ),
            &settings.model,
            None,
        );
        assert_eq!(limits.context_window, None);
    }

    #[test]
    fn switching_the_model_changes_what_the_session_sends() {
        let host = test_host();
        assert_eq!(host.model(), "test");
        host.set_model("other/model", None, None);
        assert_eq!(host.model(), "other/model");
    }

    #[test]
    fn a_reported_window_is_adopted_when_none_was_configured() {
        // Without this the session budgets against the compiled default, which
        // understates a large model so badly that it looks nearly full before
        // anything has been said.
        let host = test_host();
        assert_eq!(
            host.meter.limit.load(std::sync::atomic::Ordering::Relaxed),
            rune_net::catalog::DEFAULT_CONTEXT_WINDOW
        );
        host.adopt_context_window(Some(1_000_000), false);
        assert_eq!(
            host.meter.limit.load(std::sync::atomic::Ordering::Relaxed),
            1_000_000
        );
    }

    #[test]
    fn a_configured_window_is_not_overridden_by_the_endpoint() {
        // A user who declared a window is describing the model they selected,
        // and an endpoint may advertise a figure that counts only part of the
        // conversation, so their choice wins.
        let host = test_host();
        let before = host.meter.limit.load(std::sync::atomic::Ordering::Relaxed);
        host.adopt_context_window(Some(9_999_999), true);
        assert_eq!(
            host.meter.limit.load(std::sync::atomic::Ordering::Relaxed),
            before
        );
    }

    #[test]
    fn an_absent_or_zero_reported_window_leaves_the_limit_alone() {
        let host = test_host();
        let before = host.meter.limit.load(std::sync::atomic::Ordering::Relaxed);
        host.adopt_context_window(None, false);
        host.adopt_context_window(Some(0), false);
        assert_eq!(
            host.meter.limit.load(std::sync::atomic::Ordering::Relaxed),
            before
        );
    }

    #[test]
    fn switching_the_model_moves_the_context_window_only_when_one_is_known() {
        // A window carried over from a larger model understates how full a
        // smaller one is, but inventing one is worse, so an unknown window is
        // left as it stands.
        let host = test_host();
        let before = host.meter.limit.load(std::sync::atomic::Ordering::Relaxed);
        host.set_model("small", None, None);
        assert_eq!(
            host.meter.limit.load(std::sync::atomic::Ordering::Relaxed),
            before
        );
        host.set_model("large", Some(1_000_000), None);
        assert_eq!(
            host.meter.limit.load(std::sync::atomic::Ordering::Relaxed),
            1_000_000
        );
        // A zero means nothing is known, not a window of nothing.
        host.set_model("zero", Some(0), None);
        assert_eq!(
            host.meter.limit.load(std::sync::atomic::Ordering::Relaxed),
            1_000_000
        );
    }

    #[test]
    fn a_session_adopts_the_window_ollama_loaded_before_it_sends_anything() {
        use rune_testkit::routes::{Reply, RouteServer};
        let server = RouteServer::start(|asked| {
            Reply::json(&if asked.path == "/api/ps" {
                serde_json::json!({"models":[{"name":"m:latest","context_length":4096}]})
            } else {
                serde_json::json!({"done": true})
            })
        });
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Utf8Path::from_path(dir.path()).expect("utf8");
        let (mut host, mut history, mut plan) = compaction_fixture();
        host.usage_paths = Some(Paths::resolve(
            Some(root.as_str()),
            None,
            None,
            None,
            Some(root.as_str()),
        ));
        host.permission_settings.provider = rune_core::config::parse_provider("ollama");
        *lock_value(&host.endpoint) =
            Endpoint::anonymous(format!("{}/v1", server.address())).expect("endpoint");
        *host.model.lock().expect("model") = "m".to_owned();
        plan.model = "m".to_owned();
        plan.instructions = "stay on the task ".repeat(2_000);

        let err = host
            .prepare_request(
                &mut history,
                &mut plan,
                &rune_net::transport::UreqFetch::new(),
            )
            .expect_err("a request the server would cut");
        assert!(err.message().contains("4096-token window Ollama"), "{err}");
        assert_eq!(host.context_window(), Some(4096));
        assert_eq!(server.lines(), ["POST /api/chat", "GET /api/ps"]);
    }

    #[test]
    fn a_command_model_applies_to_one_turn() {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        let address = listener.local_addr().expect("address");
        let requests: Arc<Mutex<Vec<serde_json::Value>>> = Arc::default();
        let seen = Arc::clone(&requests);
        // Not joined: a session that sent fewer requests than expected leaves
        // this thread waiting, and the assertions below report it instead.
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.expect("accept");
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .expect("timeout");
                let mut reader = BufReader::new(&mut stream);
                let mut line = String::new();
                let mut length = 0;
                loop {
                    line.clear();
                    reader.read_line(&mut line).expect("header");
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().expect("length");
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).expect("request body");
                seen.lock()
                    .expect("requests")
                    .push(serde_json::from_slice::<serde_json::Value>(&body).expect("JSON"));
                let response = concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"answer\"},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}\n\n",
                    "data: [DONE]\n\n"
                );
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).expect("response");
            }
        });

        let temp = tempfile::tempdir().expect("root");
        let root = Utf8PathBuf::from_path_buf(temp.path().to_owned()).expect("utf8");
        let workspace = root.join("work");
        std::fs::create_dir_all(workspace.join(".claude/commands")).expect("commands");
        std::fs::write(
            workspace.join(".claude/commands/quick.md"),
            "---\ndescription: Quick answer\nmodel: claude-haiku-4-5\nallowed-tools: Bash(git *)\n---\nAnswer briefly: $ARGUMENTS\n",
        )
        .expect("command file");

        let paths = Paths {
            config_root: root.join("config"),
            state_root: root.join("state"),
            data_root: root.join("data"),
        };
        let settings = Settings {
            model: "session-model".to_owned(),
            offline: true,
            ..Settings::default()
        };
        let endpoint = Endpoint::new(format!("http://{address}/v1"), "k").offline(true);
        let mut config = assemble(&settings, &paths, &workspace, endpoint, None).expect("session");
        config.accessible = true;

        let output: Arc<Mutex<Vec<u8>>> = Arc::default();
        let input = "/quick \"two words\"\nfirst\n/quick again\n/status\nsecond\n/quit\n";
        let code = run(
            config,
            std::io::Cursor::new(input),
            SharedBuffer(Arc::clone(&output)),
        )
        .expect("session");
        assert_eq!(code, 0);

        let text = String::from_utf8_lossy(&output.lock().expect("output")).into_owned();
        assert!(
            text.contains("the turn uses model claude-haiku-4-5"),
            "{text}"
        );
        assert!(text.contains("Answer briefly: two words"), "{text}");
        assert_eq!(
            text.matches("/quick: ignored frontmatter key allowed-tools")
                .count(),
            1,
            "{text}"
        );
        let requests = requests.lock().expect("requests");
        let models: Vec<&str> = requests
            .iter()
            .map(|body| body["model"].as_str().expect("model"))
            .collect();
        // The second command's model was dropped by the command after it.
        assert_eq!(models, ["claude-haiku-4-5", "session-model"], "{text}");
    }

    #[test]
    fn effort_lists_the_models_levels() {
        let host = test_host();
        "claude-sonnet-4-6".clone_into(&mut lock_model(&host.model));
        assert_eq!(
            set_effort(&host, None),
            "effort is auto; claude-sonnet-4-6 accepts auto, none, low, medium, high, max"
        );
        assert_eq!(
            set_effort(&host, Some("xhigh")),
            "effort set to max for the requests that follow (xhigh is not accepted by claude-sonnet-4-6)"
        );
        assert_eq!(Host::effort(&host), Effort::Max);
        assert!(
            host.effort_noticed
                .lock()
                .expect("noticed")
                .contains(&("claude-sonnet-4-6".to_owned(), "xhigh"))
        );
    }

    #[test]
    fn effort_says_when_a_change_pays_for_the_conversation_again() {
        let mut host = test_host();
        host.compat = crate::provider_setup::CompatSource::from_settings(&claude_settings());
        let costs = |host: &SessionHost, model: &str, level: &str| {
            model.clone_into(&mut lock_model(&host.model));
            set_effort(host, Some(level)).contains("pays for the whole conversation again")
        };
        // Nothing was sent yet.
        assert!(!costs(&host, "claude-sonnet-5", "low"));
        host.meter
            .used
            .store(50_000, std::sync::atomic::Ordering::Relaxed);
        assert!(costs(&host, "claude-sonnet-5", "high"));
        assert!(!costs(&host, "claude-sonnet-5", "high"));
        // It takes the new level inside the conversation, but not without thinking.
        assert!(!costs(&host, "claude-haiku-5-5", "low"));
        assert!(!costs(&host, "claude-haiku-5-5", "auto"));
        assert!(costs(&host, "claude-haiku-5-5", "none"));
        assert!(costs(&host, "claude-haiku-5-5", "high"));
        // So say OpenAI, Google and Moonshot of theirs.
        assert!(costs(&host, "gpt-6.2-sol", "low"));
        assert!(costs(&host, "kimi-k3.1-pro", "high"));
        // Nothing is known of what this vendor's cache does.
        assert!(!costs(&host, "grok-4.7", "low"));
    }

    fn claude_settings() -> Settings {
        let env = rune_core::config::EnvironmentOverrides::from_lookup(|name| {
            (name == "RUNE_PROVIDER").then(|| "anthropic".to_owned())
        });
        rune_core::config::load(None, None, &env)
    }

    #[test]
    fn the_effort_key_steps_through_the_models_levels_and_wraps() {
        let host = test_host();
        "claude-sonnet-4-6".clone_into(&mut lock_model(&host.model));
        let mut seen = Vec::new();
        for _ in 0..7 {
            seen.push(cycle_effort(&host));
        }
        assert_eq!(
            seen,
            [
                "effort: none",
                "effort: low",
                "effort: medium",
                "effort: high",
                "effort: max",
                "effort: auto",
                "effort: none",
            ]
        );
        assert_eq!(Host::effort(&host), Effort::None);
    }

    #[test]
    fn the_model_key_toggles_between_the_two_newest_models() {
        let host = test_host();
        assert_eq!(cycle_model(&host), NO_MODEL_TO_CYCLE);
        assert_eq!(host.model_name(), "test");
        host.set_model("deepseek-v4.1-flash", None, None);
        host.set_model("glm-4.6", None, None);
        // Newest first: glm-4.6, deepseek-v4.1-flash, test.
        assert_eq!(cycle_model(&host), "model: deepseek-v4.1-flash");
        // Switching made it the newest, so the key goes back.
        assert_eq!(cycle_model(&host), "model: glm-4.6");
        assert_eq!(
            *lock_value(&host.recent_models),
            ["glm-4.6", "deepseek-v4.1-flash", "test"]
        );
        host.set_model("a", None, None);
        assert_eq!(
            lock_value(&host.recent_models).len(),
            RECENT_MODELS,
            "the list stays short"
        );
    }

    #[test]
    fn the_model_key_follows_the_configured_list_in_order() {
        let mut host = test_host();
        host.permission_settings.model_cycle =
            vec!["small".to_owned(), "medium".to_owned(), "large".to_owned()];
        // The current model is not listed, so the key starts at the top.
        assert_eq!(cycle_model(&host), "model: small");
        assert_eq!(cycle_model(&host), "model: medium");
        assert_eq!(cycle_model(&host), "model: large");
        assert_eq!(cycle_model(&host), "model: small");
        host.permission_settings.model_cycle = vec!["small".to_owned()];
        assert_eq!(cycle_model(&host), NO_MODEL_TO_CYCLE);
    }

    #[test]
    fn effort_is_shown_and_set_only_to_a_level_the_dialect_accepts() {
        let host = test_host();
        assert!(set_effort(&host, None).starts_with("effort is auto"));
        // The test host speaks Chat Completions, which accepts the named levels.
        assert_eq!(
            set_effort(&host, Some("high")),
            "effort set to high for the requests that follow"
        );
        assert_eq!(Host::effort(&host), Effort::High);
        assert!(set_effort(&host, Some("extreme")).contains("is not an effort"));
        assert_eq!(Host::effort(&host), Effort::High);
    }
}

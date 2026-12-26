//! One list of the models of every connected provider.
//!
//! The list opens at once on what is known: the models used last, and what each
//! provider listed the last time it answered. Every provider is asked again
//! meanwhile, each on its own thread, so one that is slow or down holds up
//! nothing and is only named under the list.
//!
//! A model of the provider in use is chosen as before. One of another provider
//! moves the session there through [`super::reconnect`].

use std::fmt::Write as _;
use std::sync::Arc;

use rune_core::channel;
use rune_core::config::{Effort, Settings, provider_key};
use rune_core::error::Result;
use rune_core::paths::Paths;
use rune_net::catalog::ModelMetadata;
use rune_net::models_dev::ProviderLimits;
use rune_term::input::{KeyAction, Side};
use rune_term::picker::Picker;
use rune_term::theme::Slot;
use rune_term::{footer, transcript};

use super::composer::{draw_prompt, next_key, suspend_session};
use super::local_models::with_room;
use super::models::{MODEL_PICKER_TIMEOUT, known_vision, report_model_choice, set_effort};
use super::pickers::picker_menu;
use super::reconnect::{After, move_to};
use super::screen::{LiveSink, LockedSink, flush_lines};
use super::setup::{Keys, decide, fitted, key_rows};
use super::text::styled;
use super::viewer::view_transcript;
use super::{SessionHost, Standing, lock_value};
use crate::connections::{Connections, Used};
use crate::other_provider::{self, There};
use crate::provider_setup::{self, CompatSource};

/// How often the answers of the providers are looked at while some are due.
const POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// How long a provider may take before the list says it is being waited for. A
/// line that comes and goes at once only makes the list jump.
const SLOW: std::time::Duration = std::time::Duration::from_millis(300);

/// The widest a model id is padded to, so one long id does not push what is
/// said about every other one off the screen.
const ID_COLUMN: usize = 40;

/// The last row, which connects a provider that is not listed.
const ADD: &str = "add a provider";

/// What is known about a provider's list.
#[derive(Clone, PartialEq, Eq, Debug)]
enum State {
    /// Asked, and not answered yet.
    Asked,
    /// It answered.
    Listed,
    /// It did not, for this reason; what is shown is older.
    Failed(String),
    /// Not asked, because the session is offline.
    Offline,
}

/// One connected provider.
struct Source {
    /// Its settings key, which is also how it is named.
    name: String,
    settings: Settings,
    models: Vec<ModelMetadata>,
    state: State,
    /// Whether `models` is only what this provider starts on, because it has
    /// never listed any.
    defaulted: bool,
    /// What is published about its models.
    limits: Option<ProviderLimits>,
}

impl Source {
    /// The efforts a model takes here.
    fn efforts(&self, model: &str) -> &'static [Effort] {
        let (_, traits) = CompatSource::from_settings(&self.settings).resolve(model);
        if traits.efforts.is_empty() {
            provider_setup::dialect_for(&self.settings.provider)
                .capabilities()
                .efforts
        } else {
            traits.efforts
        }
    }

    /// Whether a model is known to call no tools: it said so, or it is published.
    fn only_talks(&self, id: &str) -> bool {
        let told = self.models.iter().find(|model| model.id == id);
        told.is_some_and(|model| !model.capabilities.tools)
            || self
                .limits
                .as_ref()
                .and_then(|limits| limits.get(id)?.tools)
                == Some(false)
    }

    /// Whether a model is loaded with too little room for Rune.
    fn is_tight(&self, id: &str) -> bool {
        let told = self.models.iter().find(|model| model.id == id);
        told.is_some_and(|model| crate::served_window::is_tight(&self.settings, model))
    }

    /// Whether requests stay on this machine.
    fn is_local(&self) -> bool {
        provider_setup::configured_base_url(&self.settings)
            .is_some_and(|url| rune_net::transport::is_loopback_url(&url))
    }

    /// What has to be said about the list, if anything. `slow` says that it has
    /// been waited for long enough to mention.
    fn note(&self, slow: bool) -> Option<String> {
        let name = &self.name;
        let shown = if self.defaulted {
            "showing the model it starts on"
        } else if self.models.is_empty() {
            "none are known from before"
        } else {
            "showing what it listed before"
        };
        // The reason comes first, and what is long is wrapped.
        match &self.state {
            State::Asked if slow || self.models.is_empty() => {
                Some(format!("asking {name} for its models..."))
            }
            State::Asked => None,
            State::Listed => None,
            State::Failed(why) => Some(format!("{name}: {why}; {shown}")),
            State::Offline => Some(format!("offline, so {name} was not asked; {shown}")),
        }
    }
}

/// One row of the list.
#[derive(Clone, PartialEq, Eq, Debug)]
enum Row {
    /// Stay with the provider in use and wait until its limit resets.
    Wait,
    /// A model, by the position of its provider.
    Model {
        source: usize,
        id: String,
    },
    /// There is nothing to list, so an id has to be typed.
    Empty,
    Add,
}

/// Every connected provider, the one in use first, and the models used last.
struct Models {
    sources: Vec<Source>,
    used: Vec<Used>,
    /// The model in use, which the first provider serves.
    current: String,
    /// Whether the models of the other providers are shown first.
    elsewhere: bool,
    /// What the row that waits says, when waiting is a choice.
    wait: Option<String>,
    /// Its window and prices as the session has them.
    current_window: Option<u64>,
    current_prices: Option<rune_net::models_dev::Prices>,
}

impl Models {
    /// Collects what is known without asking anyone.
    fn known(host: &SessionHost, config: &Standing) -> Self {
        let connections = Connections::load(&config.paths);
        let mut sources: Vec<Source> = std::iter::once(config.settings.clone())
            .chain(connections.others(&config.settings, &config.paths))
            .map(|settings| {
                let name = provider_key(&settings.provider);
                let mut models = connections.models(&name).to_vec();
                let limits =
                    provider_setup::enrich_from_cache(&settings, &config.paths, &mut models);
                Source {
                    limits,
                    name,
                    settings,
                    models,
                    state: State::Asked,
                    defaulted: false,
                }
            })
            .collect();
        for source in &mut sources {
            if source.settings.offline && !source.is_local() {
                source.state = State::Offline;
                source.offer_default(&config.paths);
            }
        }
        let window = host.meter.limit.load(std::sync::atomic::Ordering::Relaxed);
        Self {
            sources,
            used: connections.used().to_vec(),
            current: host.model_name(),
            elsewhere: false,
            wait: None,
            current_window: (window > 0).then_some(window),
            current_prices: host.prices.prices(host.provider_name(), &host.model_name()),
        }
    }

    /// Returns what is known about a model of a provider.
    fn entry(&self, source: usize, id: &str) -> Option<&ModelMetadata> {
        self.sources
            .get(source)?
            .models
            .iter()
            .find(|model| model.id == id)
    }

    fn is_current(&self, source: usize, id: &str) -> bool {
        source == 0 && id == self.current
    }

    /// The rows in the order they are shown: the model in use, the ones used
    /// last, then each provider's list.
    fn rows(&self) -> Vec<Row> {
        let mut rows: Vec<Row> = Vec::new();
        let mut add = |source: usize, id: &str| {
            let row = Row::Model {
                source,
                id: id.to_owned(),
            };
            if !id.trim().is_empty() && !rows.contains(&row) {
                rows.push(row);
            }
        };
        // Nothing to offer from the provider in use: it knows no model, and one
        // that says so has no current one either.
        let nothing = self.sources.first().is_none_or(|source| {
            source.models.is_empty()
                && (source.state == State::Listed || self.current.trim().is_empty())
        });
        if !nothing {
            add(0, &self.current);
        }
        for used in &self.used {
            let Some(at) = self
                .sources
                .iter()
                .position(|source| source.name == used.provider)
            else {
                continue;
            };
            // One that is no longer listed would be refused.
            let known = self.sources.get(at).is_some_and(|source| {
                source.state != State::Listed || self.entry(at, &used.model).is_some()
            });
            if known {
                add(at, &used.model);
            }
        }
        for (at, source) in self.sources.iter().enumerate() {
            for model in &source.models {
                add(at, &model.id);
            }
        }
        // What cannot work on files is there for whoever looks for it.
        rune_core::sort::by_key(&mut rows, |row| match row {
            Row::Model { source, id } => {
                !self.is_current(*source, id)
                    && self
                        .sources
                        .get(*source)
                        .is_some_and(|source| source.only_talks(id))
            }
            _ => false,
        });
        if self.elsewhere {
            // The sort keeps the order within both halves.
            rune_core::sort::by_key(&mut rows, |row| matches!(row, Row::Model { source: 0, .. }));
        }
        if nothing {
            rows.insert(0, Row::Empty);
        }
        if self.wait.is_some() {
            rows.insert(0, Row::Wait);
        }
        rows.push(Row::Add);
        rows
    }

    /// What a row shows in `width` columns. The id comes first, because it is
    /// what is looked for; the rest is left out from the end when it does not
    /// fit whole.
    fn text(&self, row: &Row, id_width: usize, name_width: usize, width: usize) -> String {
        let (source, id) = match row {
            Row::Wait => return self.wait.clone().unwrap_or_default(),
            Row::Empty => return "type a model id".to_owned(),
            Row::Add => return ADD.to_owned(),
            Row::Model { source, id } => (*source, id),
        };
        let entry = self.entry(source, id);
        let current = self.is_current(source, id);
        let window = if current { self.current_window } else { None }
            .or_else(|| entry.and_then(|entry| entry.context_window));
        let prices = if current { self.current_prices } else { None }
            .or_else(|| entry.and_then(|entry| entry.prices));
        let name = transcript::sanitize(&self.label(source, id));
        let mut parts: Vec<String> = Vec::new();
        if self.sources.len() > 1 {
            let provider = self
                .sources
                .get(source)
                .map_or("", |source| source.name.as_str());
            parts.push(format!("{provider:<name_width$}"));
        }
        let window = window.map_or_else(
            || "unknown context".to_owned(),
            |window| {
                format!(
                    "{:<15}",
                    format!("{} context", footer::format_tokens(window))
                )
            },
        );
        let source = self.sources.get(source);
        let warning = if source.is_some_and(|source| source.only_talks(id)) {
            Some("no tools")
        } else if source.is_some_and(|source| source.is_tight(id)) {
            Some("too small for Rune")
        } else {
            None
        };
        if let Some(warning) = warning {
            // It goes last on a narrow terminal, so it stands before the size.
            parts.extend([format!("{warning:<15}"), window]);
        } else {
            let price = match prices {
                Some(prices) => format!(
                    "${} in, ${} out",
                    dollars(prices.input),
                    dollars(prices.output)
                ),
                None if source.is_some_and(|source| rune_net::chatgpt::is_plan(&source.name)) => {
                    "your ChatGPT plan".to_owned()
                }
                None if source.is_some_and(Source::is_local) => "local".to_owned(),
                None => "unknown price".to_owned(),
            };
            parts.extend([window, price]);
        }
        let mut text = format!("{name:<id_width$}");
        for part in parts {
            let wider = rune_term::width::str_width(&text)
                .saturating_add(2)
                .saturating_add(rune_term::width::str_width(&part));
            if wider > width {
                break;
            }
            let _ = write!(text, "  {part}");
        }
        text.truncate(text.trim_end().len());
        text
    }

    /// A model's id, marked when it is the one in use.
    fn label(&self, source: usize, id: &str) -> String {
        if self.is_current(source, id) {
            format!("{id} (current)")
        } else {
            id.to_owned()
        }
    }

    /// Builds the list, narrowed to `query`, for a terminal of `width` columns.
    fn picker(&self, rows: &[Row], query: &str, width: usize) -> Picker {
        let widest = |of: &dyn Fn(&Row) -> usize| rows.iter().map(of).max().unwrap_or_default();
        let id_width = widest(&|row| match row {
            Row::Model { source, id } => self.label(*source, id).chars().count(),
            _ => 0,
        })
        .min(ID_COLUMN);
        let name_width = self
            .sources
            .iter()
            .map(|source| source.name.len())
            .max()
            .unwrap_or_default();
        let items = rows
            .iter()
            // Two columns go to the mark of the highlighted row.
            .map(|row| self.text(row, id_width, name_width, width.saturating_sub(2)))
            .collect();
        let title = match self.sources.as_slice() {
            [only] => format!("models from {} (prices per million tokens)", only.name),
            all => format!(
                "models from {} providers (prices per million tokens)",
                all.len()
            ),
        };
        let mut picker = Picker::new(title, items, rune_term::picker::DEFAULT_WINDOW).with_fuzzy();
        let sought = query.trim().to_lowercase();
        let several = self.sources.len() > 1;
        picker.set_haystack(
            rows.iter()
                .map(|row| match row {
                    Row::Model { source, id } => {
                        let provider = self.sources.get(*source).filter(|_| several);
                        format!(
                            "{id} {}",
                            provider.map_or("", |source| source.name.as_str())
                        )
                    }
                    // Found by its own words and never by a few letters of
                    // them, which could be the start of an id.
                    Row::Add if ADD.contains(&sought) => ADD.to_owned(),
                    Row::Add | Row::Empty | Row::Wait => String::new(),
                })
                .collect(),
        );
        picker.set_query(query);
        // Waiting is above the highlight: it is the other thing to do.
        if self.wait.is_some() && query.is_empty() {
            picker.to(1);
        }
        picker
    }
}

impl Models {
    /// Whether a listed id has this text in it.
    fn has_part(&self, text: &str) -> bool {
        let text = text.trim().to_lowercase();
        self.sources
            .iter()
            .flat_map(|source| &source.models)
            .any(|model| model.id.to_lowercase().contains(&text))
    }

    /// The listed model whose id is nearest to one that is not listed.
    fn nearest(&self, id: &str) -> Option<Row> {
        self.sources
            .iter()
            .enumerate()
            .flat_map(|(source, of)| of.models.iter().map(move |model| (source, &model.id)))
            .filter_map(|(source, known)| {
                Some((rune_core::config::typo_distance(id, known)?, source, known))
            })
            .min_by_key(|(distance, ..)| *distance)
            .map(|(_, source, id)| Row::Model {
                source,
                id: id.clone(),
            })
    }
}

/// What a name typed behind `/model` leads to at the provider in use.
pub(super) enum Named {
    /// This model, with what to say of it.
    Take(String, Option<String>),
    /// The list, narrowed to the name: several match, or none.
    Look,
    /// Nothing changes, for this reason.
    Several(String),
}

/// Finds the model a person means with a name: the listed one that is called so, or
/// the only one with the name in it. `keyed` says that a list can be shown.
pub(super) fn named(host: &SessionHost, config: &Standing, name: &str, keyed: bool) -> Named {
    let models = Models::known(host, config);
    let own = models.sources.first();
    let provider = own.map_or("", |own| own.name.as_str());
    let listed = own.map_or(&[][..], |own| own.models.as_slice());
    let configured = config.settings.configured_models.get(provider);
    // Without a list there is nothing to compare with. A gateway takes a variant of a
    // model it lists, as in `vendor/name:free`.
    let is_it = |model: &ModelMetadata| {
        name.strip_prefix(model.id.as_str())
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(':'))
    };
    if listed.is_empty()
        || name == models.current
        || configured.is_some_and(|model| model.id() == name)
        || listed.iter().any(is_it)
    {
        let only_talks = own.is_some_and(|own| own.only_talks(name)) && name != models.current;
        return match only_talks {
            true if keyed => Named::Look,
            true => Named::Take(name.to_owned(), Some(format!("it {ONLY_TALKS}"))),
            false => Named::Take(name.to_owned(), None),
        };
    }
    let part = name.to_lowercase();
    let matches: Vec<(usize, &str)> = models
        .sources
        .iter()
        .enumerate()
        .flat_map(|(at, source)| {
            source
                .models
                .iter()
                .map(move |model| (at, model.id.as_str()))
        })
        .filter(|(_, id)| id.to_lowercase().contains(&part))
        .collect();
    match matches.as_slice() {
        // One of another provider is somebody else to pay, so it is only shown.
        [(0, only)] if !own.is_some_and(|own| own.only_talks(only)) => {
            Named::Take((*only).to_owned(), None)
        }
        _ if keyed => Named::Look,
        [] => {
            let near = match models.nearest(name) {
                Some(Row::Model { id, .. }) => format!("; the nearest name is {id}"),
                _ => String::new(),
            };
            let note = format!("{provider} does not list it{near}");
            Named::Take(name.to_owned(), Some(note))
        }
        several => {
            let shown = several.iter().take(5).map(|(_, id)| *id);
            let shown = shown.collect::<Vec<_>>().join(", ");
            let more = several.len().saturating_sub(5);
            let more = if more > 0 {
                format!(" and {more} more")
            } else {
                String::new()
            };
            Named::Several(format!(
                "the model stays {}: {name} is in {shown}{more}; /model <id> takes one of them",
                models.current
            ))
        }
    }
}

impl Source {
    /// Offers the model this provider starts on when it has listed nothing.
    fn offer_default(&mut self, paths: &Paths) {
        if self.models.is_empty() {
            self.models = provider_setup::catalog_without_listing(&self.settings).models;
            self.defaulted = !self.models.is_empty();
            self.limits =
                provider_setup::enrich_from_cache(&self.settings, paths, &mut self.models);
        }
    }
}

/// A price in dollars, without the zeros nobody reads.
fn dollars(micro: u64) -> String {
    let whole = micro.checked_div(1_000_000).unwrap_or_default();
    let part = micro.checked_rem(1_000_000).unwrap_or_default();
    if part == 0 {
        return whole.to_string();
    }
    let part = format!("{part:06}");
    format!("{whole}.{:0<2}", part.trim_end_matches('0'))
}

/// Which model was picked, and with which effort.
struct Chosen {
    row: Row,
    /// The level the user moved to, when they did.
    effort: Option<Effort>,
    /// Whether new sessions start on it too.
    keep: bool,
    /// Why it was taken without anyone choosing it.
    unasked: Option<String>,
}

/// The level a model would run at, and what the arrows chose.
struct Level {
    wanted: Effort,
    /// Whether an arrow was used. Until then the level is the model's own.
    moved: bool,
}

impl Level {
    /// Moves to the next or the previous level a model takes.
    fn step(&mut self, efforts: &[Effort], side: Side) {
        if efforts.is_empty() {
            return;
        }
        let at = efforts
            .iter()
            .position(|effort| *effort == rune_net::compat::clamp_effort(self.wanted, efforts))
            .unwrap_or_default();
        let next = match side {
            Side::Left => at.saturating_sub(1),
            Side::Right => at.saturating_add(1).min(efforts.len().saturating_sub(1)),
        };
        if let Some(effort) = efforts.get(next) {
            self.wanted = *effort;
            self.moved = true;
        }
    }
}

/// Where the model picker led.
pub(super) enum Picked {
    /// Left without a choice.
    Nothing,
    /// Another model of the provider in use, already applied.
    Here,
    /// The user wants a provider that is not connected yet.
    Add,
    /// A model of another provider.
    Elsewhere(After),
    /// The provider in use, once its limit has reset.
    Wait,
}

/// Lets the user pick a model from every connected provider.
///
/// A choice is applied to this session and written to the configuration, so the
/// next one starts on it. With `elsewhere` the other providers come first, and
/// `wait` is the text of a row that waits instead. The list opens narrowed to `query`.
pub(super) fn choose(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    out: &LiveSink,
    config: &Standing,
    elsewhere: bool,
    wait: Option<String>,
    query: &str,
) -> Result<Picked> {
    let mut models = Models::known(host, config);
    models.elsewhere = elsewhere;
    models.wait = wait;
    let (send, answers) = channel::unbounded();
    for (at, source) in models.sources.iter_mut().enumerate() {
        if source.state != State::Asked {
            continue;
        }
        let (send, settings, paths) = (send.clone(), source.settings.clone(), config.paths.clone());
        let asked = std::thread::Builder::new()
            .name("list-models".to_owned())
            .spawn(move || {
                let listed =
                    provider_setup::fetch_catalog_quickly(&settings, &paths, MODEL_PICKER_TIMEOUT);
                if let Ok(catalog) = &listed {
                    crate::connections::remember_models(&paths, &settings, &catalog.models);
                }
                let _ = send.send((at, listed));
            });
        if let Err(err) = asked {
            source.state = State::Failed(err.to_string());
        }
    }
    drop(send);

    let (chosen, source, id) = loop {
        reader.set_side_keys(true);
        let chosen = reader.with_temporary_line(|line| {
            line.replace(query);
            pick(line, host, out, config, &mut models, &answers)
        });
        reader.set_side_keys(false);
        let Some(chosen) = chosen? else {
            return Ok(Picked::Nothing);
        };
        let (source, id) = match &chosen.row {
            Row::Wait => return Ok(Picked::Wait),
            Row::Add => return Ok(Picked::Add),
            Row::Empty => return Ok(Picked::Nothing),
            Row::Model { source, id } => (*source, id.clone()),
        };
        let only_talks = models
            .sources
            .get(source)
            .is_some_and(|source| source.only_talks(&id));
        if only_talks && !models.is_current(source, &id) {
            let words = format!("{id} {ONLY_TALKS}. use it anyway?");
            if !decide(host, reader, out, &words, true, &Keys::YesNo("no"))? {
                continue;
            }
        }
        break (chosen, source, id);
    };
    let mut entry = models.entry(source, &id).cloned();
    let mut id = id;
    if let Some(small) = &entry
        && let Some(of) = models.sources.get_mut(source)
        && let Some(made) = with_room(reader, host, out, &of.settings, &config.paths, small)?
    {
        match made {
            Ok(copy) => {
                id.clone_from(&copy.id);
                of.models.retain(|model| model.id != copy.id);
                of.models.push(copy.clone());
                crate::connections::remember_models(&config.paths, &of.settings, &of.models);
                entry = Some(copy);
            }
            Err(why) => {
                let mut sink = LockedSink {
                    stream: Arc::clone(out),
                };
                flush_lines(host, &mut sink, &[why])?;
                return Ok(Picked::Nothing);
            }
        }
    }
    if source == 0 {
        *lock_value(&host.model_ids) = models.sources.first().map_or_else(Vec::new, |source| {
            source.models.iter().map(|model| model.id.clone()).collect()
        });
        if let Some(why) = chosen.unasked {
            set_here(host, config, &id, entry.as_ref());
            let name = provider_key(&config.settings.provider);
            let line = format!(
                "could not list models from {name}: {why}\nstarting on {id}, its default; /model picks another"
            );
            let mut sink = LockedSink {
                stream: Arc::clone(out),
            };
            flush_lines(
                host,
                &mut sink,
                &host.entry_rows(&[transcript::Entry::notice(line)]),
            )?;
            return Ok(Picked::Here);
        }
        let listed = entry.is_some();
        use_here(host, out, config, &id, entry.as_ref(), chosen.keep, listed)?;
        if let Some(effort) = chosen.effort {
            let line = set_effort(host, Some(effort.as_str()));
            let mut sink = LockedSink {
                stream: Arc::clone(out),
            };
            flush_lines(host, &mut sink, &[line])?;
        }
        return Ok(Picked::Here);
    }
    let Some(target) = models.sources.get(source) else {
        return Ok(Picked::Nothing);
    };
    Ok(Picked::Elsewhere(go_elsewhere(
        host,
        config,
        &target.settings,
        &id,
        entry.as_ref(),
        chosen.effort,
        chosen.keep,
    )))
}

/// Said of a model that calls no tools.
const ONLY_TALKS: &str = "cannot use tools: it can talk, but not read or change files";

/// The shortest text that is offered as the id of a model while the list has something
/// like it: anything shorter is a search.
const WHOLE_ID: usize = 8;

/// Runs the list until a row is taken or it is left.
fn pick(
    query: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    out: &LiveSink,
    config: &Standing,
    models: &mut Models,
    answers: &channel::Receiver<(usize, Result<rune_net::catalog::Catalog>)>,
) -> Result<Option<Chosen>> {
    let marker = rune_term::shell::prompt();
    let mut level = Level {
        wanted: host.effective_effort().1,
        moved: false,
    };
    let mut rows = models.rows();
    let mut width = usize::from(host.width()).saturating_sub(1);
    let mut picker = models.picker(&rows, query.line(), width);
    // Whether the highlight is on what was typed, below what is like it.
    let mut on_typed = false;
    // Until a key moves it, the highlight is on the first row, whatever
    // arrives; after that it stays on the model it was put on.
    let mut moved = false;
    let mut changed = true;
    let opened = std::time::Instant::now();
    let mut slow = false;
    // An id nobody listed that Enter was pressed on: it may be a message meant
    // for the model.
    let mut asked: Option<String> = None;
    loop {
        if !slow && opened.elapsed() >= SLOW {
            slow = true;
            changed = true;
        }
        let mut arrived = false;
        while let Ok((at, listed)) = answers.try_recv() {
            arrived = true;
            if let Some(source) = models.sources.get_mut(at) {
                match listed {
                    Ok(catalog) => {
                        source.models = catalog.models;
                        source.defaulted = false;
                        source.state = State::Listed;
                    }
                    Err(err) => {
                        source.state = State::Failed(err.message().to_owned());
                        source.offer_default(&config.paths);
                    }
                }
            }
        }
        // A session without a model starts on the default of its provider when
        // there is no list to choose from.
        if models.current.is_empty()
            && query.line().is_empty()
            && let Some(source) = models.sources.first().filter(|source| source.defaulted)
            && let Some(model) = source.models.first()
        {
            return Ok(Some(Chosen {
                row: Row::Model {
                    source: 0,
                    id: model.id.clone(),
                },
                effort: None,
                keep: false,
                unasked: Some(match &source.state {
                    State::Failed(why) => why.clone(),
                    _ => "offline".to_owned(),
                }),
            }));
        }
        host.refresh_size();
        let now = usize::from(host.width()).saturating_sub(1);
        if arrived || now != width {
            width = now;
            let on = picker
                .selected()
                .and_then(|_| rows.get(picker.cursor()))
                .cloned();
            rows = models.rows();
            picker = models.picker(&rows, query.line(), width);
            if moved
                && let Some(on) = on
                && let Some(at) = picker
                    .matches()
                    .iter()
                    .position(|index| rows.get(*index) == Some(&on))
            {
                picker.to(at);
            }
        }

        let found = picker.selected().and_then(|_| rows.get(picker.cursor()));
        // An id nobody lists is used as typed, on the provider in use.
        let typed = if found.is_none()
            || picker.query().len() >= WHOLE_ID && !models.has_part(picker.query())
        {
            match rune_net::catalog::Catalog::default().choose(picker.query()) {
                rune_net::catalog::ModelChoice::One(id) => Some(id),
                _ => None,
            }
        } else {
            None
        };
        // Beside it stands the nearest id that is listed.
        let near = typed
            .as_deref()
            .filter(|_| found.is_none())
            .and_then(|id| models.nearest(id));
        on_typed = typed.is_some() && (on_typed || found.is_none() && near.is_none());
        picker.set_away(on_typed);
        let highlighted = found.or(near.as_ref()).filter(|_| !on_typed).cloned();
        // Looking for answers is not a reason to draw the same list again.
        if changed || arrived {
            let menu = menu(
                host,
                models,
                &mut picker,
                highlighted.as_ref(),
                near.as_ref(),
                typed
                    .as_deref()
                    .map(|id| Typed {
                        id,
                        chosen: on_typed,
                        asked: asked.as_deref() == Some(id),
                    })
                    .as_ref(),
                &level,
                slow,
            );
            draw_prompt(query, host, out, &menu, marker, None)?;
        }

        let due = models
            .sources
            .iter()
            .any(|source| source.state == State::Asked);
        let key = if due {
            query.poll_key(host.resize_wait().map_or(POLL, |wait| wait.min(POLL)))
        } else {
            next_key(query, host)
        };
        // Without a key, only a size that is settling or has settled counts.
        changed = key.is_some() || !due || host.resize_wait().is_some();
        let Some(key) = key else {
            continue;
        };
        match key {
            KeyAction::Suspend => suspend_session(host, out)?,
            KeyAction::Submit | KeyAction::Complete if on_typed && asked != typed => {
                asked = typed;
            }
            KeyAction::Submit | KeyAction::Complete => {
                let keep = key == KeyAction::Submit;
                let row = highlighted.or(typed.map(|id| Row::Model { source: 0, id }));
                match row {
                    None | Some(Row::Empty) => {}
                    Some(row) => {
                        return Ok(Some(Chosen {
                            row,
                            effort: level.moved.then_some(level.wanted),
                            keep,
                            unasked: None,
                        }));
                    }
                }
            }
            KeyAction::Escape if typed.is_some() && asked == typed => asked = None,
            KeyAction::Interrupt | KeyAction::Cancel | KeyAction::Escape => return Ok(None),
            KeyAction::Up => {
                if on_typed {
                    on_typed = false;
                } else {
                    picker.up();
                }
                moved = true;
            }
            KeyAction::Down => {
                // Below the last one stands what was typed.
                on_typed |= !picker.down() && typed.is_some();
                moved = true;
            }
            KeyAction::Transcript => view_transcript(query, host)?,
            KeyAction::ExternalEditor | KeyAction::HistorySearch => {}
            _ => {
                if let Some(side) = query.take_side() {
                    if let Some(Row::Model { source, id }) = &highlighted
                        && let Some(source) = models.sources.get(*source)
                    {
                        level.step(source.efforts(id), side);
                    }
                } else if query.line() != picker.query() {
                    picker = models.picker(&rows, query.line(), width);
                    moved = false;
                    on_typed = false;
                }
            }
        }
    }
}

/// What was typed and is not listed, as a row of the list.
struct Typed<'a> {
    id: &'a str,
    /// Whether the highlight is on it.
    chosen: bool,
    /// Whether Enter was pressed on it once.
    asked: bool,
}

/// The rows drawn under the query: the list, and what is worth knowing before
/// Enter is pressed.
#[allow(clippy::too_many_arguments)]
fn menu(
    host: &SessionHost,
    models: &Models,
    picker: &mut Picker,
    highlighted: Option<&Row>,
    near: Option<&Row>,
    typed: Option<&Typed<'_>>,
    level: &Level,
    slow: bool,
) -> Vec<String> {
    let room = host.menu_room();
    let width = usize::from(host.width()).saturating_sub(1).max(1);
    let theme = host.theme();
    let dim = theme.sgr(Slot::Dim, host.depth);
    let mut notes: Vec<String> = models
        .sources
        .iter()
        .filter_map(|source| source.note(slow))
        .collect();
    // Two are enough to say that something is missing.
    if notes.len() > 2 {
        let more = notes.len().saturating_sub(1);
        notes.truncate(1);
        notes.push(format!("and {more} more providers have not listed theirs"));
    }
    notes.extend(switch_note(host, models, highlighted));
    if let Some(Row::Model { source, id }) = highlighted
        && let Some(source) = models.sources.get(*source)
    {
        notes.push(effort_note(source.efforts(id), level));
    }
    // The list needs at least three rows of its own beside its title and keys.
    let spare = room.saturating_sub(5);
    let mut notes: Vec<String> = notes
        .iter()
        .flat_map(|note| rune_term::width::wrap(note, width))
        .collect();
    notes.truncate(spare);
    // The keys take two rows on a narrow terminal, and what was typed has one of its own.
    // A low terminal shows the first of them, below a title and four rows of the list.
    let left = room.saturating_sub(notes.len());
    let own = usize::from(typed.is_some());
    let mut keys = key_rows(KEYS, width);
    keys.truncate(left.saturating_sub(own.saturating_add(5)).max(1));
    let more = keys.len().saturating_sub(1).saturating_add(own);
    let mut rows = picker_menu(
        picker,
        &theme,
        host.depth,
        left.saturating_sub(more).max(4).min(left),
    );
    let decorated = rows.len() > 1 && left >= 4;
    if decorated {
        rows.pop();
    }
    if let Some(&Typed { id, chosen, asked }) = typed {
        let mark = if chosen { ">" } else { " " };
        let row = if asked && chosen {
            format!("> no model {id} is listed; enter uses it anyway, esc goes back")
        } else {
            format!("{mark} use {id} (not listed)")
        };
        // Where nothing is like it, the list has a row that says so.
        if picker.selected().is_none() {
            rows.truncate(usize::from(decorated));
        }
        if let Some(Row::Model { id, .. }) = near {
            let near = format!("{} {id}  the nearest name", if chosen { " " } else { ">" });
            rows.push(if chosen {
                near
            } else {
                styled(&theme.sgr(Slot::Accent, host.depth), &near)
            });
        }
        rows.extend(rune_term::width::wrap(&row, width));
    }
    rows.extend(notes.iter().map(|note| styled(&dim, note)));
    if decorated {
        rows.extend(keys.iter().map(|row| styled(&dim, row)));
    }
    fitted(rows, width, host.ascii)
}

/// The keys of the list.
const KEYS: &str = "enter use, also for new sessions   tab only here   esc close   type to narrow";

/// The effort line under the list.
fn effort_note(efforts: &[Effort], level: &Level) -> String {
    if efforts.iter().all(|effort| *effort == Effort::Auto) {
        return "this model takes no effort setting".to_owned();
    }
    let effort = rune_net::compat::clamp_effort(level.wanted, efforts);
    format!("effort {effort}; left/right changes it")
}

/// Says what choosing the highlighted model costs and does, when it is not the
/// one in use.
fn switch_note(host: &SessionHost, models: &Models, highlighted: Option<&Row>) -> Option<String> {
    let Some(Row::Model { source, id }) = highlighted else {
        return None;
    };
    if models.is_current(*source, id) {
        return None;
    }
    let provider = models.sources.get(*source)?;
    let started = lock_value(&host.transcript)
        .iter()
        .any(|entry| entry.speaker == transcript::Speaker::User);
    match (started, *source) {
        (false, 0) => None,
        (false, _) => Some(format!("this session moves to {}", provider.name)),
        (true, 0) => Some(format!(
            "the next message pays for the whole conversation again, {}",
            conversation_size(host)
        )),
        (true, _) => Some(format!(
            "this conversation continues on {}; the next message pays for all of it again, {}",
            provider.name,
            conversation_size(host)
        )),
    }
}

/// How much a model that has not seen the conversation has to read.
fn conversation_size(host: &SessionHost) -> String {
    let used = host.meter.used.load(std::sync::atomic::Ordering::Relaxed);
    format!("about {} tokens", footer::format_tokens(used))
}

/// Puts the session on a model of the provider in use.
fn set_here(host: &SessionHost, config: &Standing, chosen: &str, entry: Option<&ModelMetadata>) {
    // The catalog is where a model's capacity is declared, so the window that
    // travels with the choice is the one the endpoint reported for it rather
    // than a number invented for it.
    *lock_value(&host.model_vision) = known_vision(entry);
    let resolved = crate::model_limits::resolve(&config.settings, &config.paths, chosen, entry);
    host.set_model(chosen, resolved.context_window, resolved.max_output);
    host.chose_model();
}

/// Applies a model of the provider in use, and saves it as its default when that is to be
/// kept. One that nobody `listed` is saved once it has answered.
fn use_here(
    host: &SessionHost,
    out: &LiveSink,
    config: &Standing,
    chosen: &str,
    entry: Option<&ModelMetadata>,
    keep: bool,
    listed: bool,
) -> Result<()> {
    set_here(host, config, chosen, entry);
    host.setup.prove(None);
    let mut sink = LockedSink {
        stream: Arc::clone(out),
    };
    let lasts = match (keep, listed) {
        (true, true) => ALSO_LATER,
        (true, false) => " for this session; new ones start on it once it has answered",
        (false, _) => HERE_ONLY,
    };
    if !keep || !listed {
        host.setup.prove(keep.then(|| chosen.to_owned()));
        return report_model_choice(host, &mut sink, chosen, lasts, None);
    }
    let saved = keep_model(config, chosen);
    report_model_choice(host, &mut sink, chosen, lasts, saved.err().as_ref())
}

/// Said of a model that new sessions start on as well.
const ALSO_LATER: &str = ", also for new sessions";

/// Said of a model that they do not start on.
const HERE_ONLY: &str = " for this session";

/// Makes a model of the provider in use the one new sessions start on.
pub(super) fn keep_model(config: &Standing, chosen: &str) -> Result<()> {
    // Written after the change takes effect, so a failed write cannot leave the
    // session on a model the file does not name.
    let selection = provider_setup::Selection {
        provider: provider_key(&config.settings.provider),
        model: Some(chosen.to_owned()),
        ..provider_setup::Selection::default()
    };
    let mut used = config.settings.clone();
    chosen.clone_into(&mut used.model);
    crate::connections::remember(&config.paths, &used);
    provider_setup::save_selection(&config.paths, &selection)
}

/// Moves the session to a model of another connected provider, where the next
/// one starts too when that is to be kept.
fn go_elsewhere(
    host: &SessionHost,
    config: &Standing,
    target: &Settings,
    id: &str,
    entry: Option<&ModelMetadata>,
    effort: Option<Effort>,
    keep: bool,
) -> After {
    let selection = crate::connect_flow::selection(target, Some(id.to_owned()));
    let name = &selection.provider;
    let started = lock_value(&host.transcript)
        .iter()
        .any(|entry| entry.speaker == transcript::Speaker::User);
    let lasts = if keep { ALSO_LATER } else { HERE_ONLY };
    let mut line = format!("model set to {id} on {name}{lasts}");
    if started {
        line.push_str("; this conversation continues there");
    }
    let mut to = match move_to(host, config, &selection, entry, effort, Vec::new()) {
        After::Move(to) => to,
        other => return other,
    };
    // Saved once the way there is known to work.
    if keep && let Err(err) = provider_setup::save_selection(&config.paths, &selection) {
        let _ = write!(
            line,
            "; it could not be saved for the next session: {}",
            err.message()
        );
    }
    to.say(line);
    After::Move(to)
}

/// The other provider a model belongs to, for a session on another one now.
fn elsewhere(
    host: &SessionHost,
    config: &Standing,
    model: &str,
) -> Option<std::result::Result<There, String>> {
    let there =
        other_provider::serving(&config.settings, &config.paths, &host.model_name(), model)?;
    Some(there.map_err(|named| format!("{named} is not connected; /connect {named} does that")))
}

/// Whether a model named without the list belongs to another provider.
pub(super) fn is_elsewhere(host: &SessionHost, config: &Standing, model: &str) -> bool {
    elsewhere(host, config, model).is_some()
}

/// The way to a model of another provider, named without the list, or `None`
/// for one of the provider in use. Nothing is said or saved.
pub(super) fn way_to(host: &SessionHost, config: &Standing, model: &str) -> Option<After> {
    let (target, id, mut entry) = match elsewhere(host, config, model)? {
        Ok(there) => there,
        Err(why) => return Some(After::Stay(vec![why])),
    };
    if let Some(entry) = &mut entry {
        let _ =
            provider_setup::enrich_from_cache(&target, &config.paths, std::slice::from_mut(entry));
    }
    let selection = crate::connect_flow::selection(&target, Some(id));
    Some(move_to(
        host,
        config,
        &selection,
        entry.as_ref(),
        None,
        Vec::new(),
    ))
}

/// A model as a connected provider listed it last.
pub(super) fn listed(config: &Standing, provider: &str, model: &str) -> Option<ModelMetadata> {
    Connections::load(&config.paths)
        .models(provider)
        .iter()
        .find(|entry| entry.id == model)
        .cloned()
}

/// Moves to the connected provider that serves a model named without the list.
pub(super) fn named_elsewhere(
    host: &SessionHost,
    config: &Standing,
    model: &str,
    keep: bool,
) -> Option<After> {
    let (target, model, mut entry) = match elsewhere(host, config, model)? {
        Ok(there) => there,
        Err(why) => return Some(After::Stay(vec![why])),
    };
    if let Some(entry) = &mut entry {
        let _ =
            provider_setup::enrich_from_cache(&target, &config.paths, std::slice::from_mut(entry));
    }
    Some(go_elsewhere(
        host,
        config,
        &target,
        &model,
        entry.as_ref(),
        None,
        keep,
    ))
}

/// The list as lines, for a session that reads whole lines: what is known now,
/// without waiting for anyone.
pub(super) fn as_lines(host: &SessionHost, config: &Standing) -> Vec<String> {
    const SHOWN: usize = 20;

    let models = Models::known(host, config);
    let rows: Vec<Row> = models
        .rows()
        .into_iter()
        .filter(|row| matches!(row, Row::Model { .. }))
        .collect();
    let mut lines: Vec<String> = rows
        .iter()
        .take(SHOWN)
        .map(|row| models.text(row, 0, 0, usize::MAX))
        .collect();
    let left = rows.len().saturating_sub(SHOWN);
    if left > 0 {
        lines.push(format!(
            "and {left} more; rune models lists all of a provider's"
        ));
    }
    lines.push(
        "use /model <id>; rune models lists model ids, and /connect adds a provider".to_owned(),
    );
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(name: &str, models: &[&str], state: State) -> Source {
        Source {
            name: name.to_owned(),
            settings: Settings {
                provider: rune_core::config::parse_provider(name),
                base_url: Some("https://example.invalid/v1".to_owned()),
                ..Settings::default()
            },
            models: models.iter().map(|id| ModelMetadata::new(*id)).collect(),
            state,
            defaulted: false,
            limits: None,
        }
    }

    fn models(sources: Vec<Source>, used: &[(&str, &str)], current: &str) -> Models {
        Models {
            sources,
            used: used
                .iter()
                .map(|(provider, model)| Used {
                    provider: (*provider).to_owned(),
                    model: (*model).to_owned(),
                })
                .collect(),
            current: current.to_owned(),
            current_window: None,
            current_prices: None,
            elsewhere: false,
            wait: None,
        }
    }

    fn ids(models: &Models) -> Vec<String> {
        models
            .rows()
            .iter()
            .map(|row| match row {
                Row::Model { source, id } => format!("{}/{id}", models.sources[*source].name),
                Row::Empty => "empty".to_owned(),
                Row::Add => "add".to_owned(),
                Row::Wait => "wait".to_owned(),
            })
            .collect()
    }

    #[test]
    fn the_model_in_use_comes_first_then_the_recent_ones() {
        let all = models(
            vec![
                source("groq", &["a", "b", "c"], State::Listed),
                source("mistral", &["x", "y"], State::Asked),
            ],
            &[("mistral", "y"), ("groq", "gone"), ("groq", "b")],
            "c",
        );
        assert_eq!(
            ids(&all),
            [
                "groq/c",
                "mistral/y",
                "groq/b",
                "groq/a",
                "mistral/x",
                "add"
            ]
        );
    }

    #[test]
    fn a_provider_without_models_asks_for_an_id() {
        let all = models(vec![source("ollama", &[], State::Listed)], &[], "old");
        assert_eq!(ids(&all), ["empty", "add"]);
        // Before the first answer, Enter has nothing to choose by accident.
        let asked = models(vec![source("ollama", &[], State::Asked)], &[], "");
        assert_eq!(ids(&asked), ["empty", "add"]);
        let rows = all.rows();
        let mut picker = all.picker(&rows, "qwen3:", 80);
        assert!(picker.selected().is_none(), "an id was taken for a row");
        picker = all.picker(&rows, "add", 80);
        assert_eq!(picker.selected(), Some(ADD));
    }

    #[test]
    fn what_is_not_known_is_said_and_never_shown_as_zero() {
        let mut known = source("groq", &["a", "b"], State::Listed);
        known.models[0].context_window = Some(200_000);
        known.models[0].prices = Some(rune_net::models_dev::Prices {
            input: 3_000_000,
            output: 280_000,
            ..rune_net::models_dev::Prices::default()
        });
        let all = models(vec![known], &[], "b");
        let text = |id: &str, width: usize| {
            all.text(
                &Row::Model {
                    source: 0,
                    id: id.to_owned(),
                },
                12,
                0,
                width,
            )
        };
        assert_eq!(
            text("a", 80),
            "a             200.0k context   $3 in, $0.28 out"
        );
        assert_eq!(
            text("b", 80),
            "b (current)   unknown context  unknown price"
        );
        // What does not fit is left out whole.
        assert_eq!(text("b", 32), "b (current)   unknown context");
        assert_eq!(text("b", 20), "b (current)");
    }

    #[test]
    fn a_failing_provider_is_named_with_what_is_shown_instead() {
        let failed = State::Failed("connection refused".to_owned());
        assert_eq!(
            source("groq", &["a"], failed.clone())
                .note(false)
                .as_deref(),
            Some("groq: connection refused; showing what it listed before")
        );
        assert!(source("groq", &["a"], State::Listed).note(true).is_none());
        // One that has just been asked is not worth a line yet.
        let asked = source("groq", &["a"], State::Asked);
        assert_eq!(asked.note(false), None);
        assert_eq!(
            asked.note(true).as_deref(),
            Some("asking groq for its models...")
        );
    }

    #[test]
    fn the_arrows_stay_within_what_the_model_takes() {
        let efforts = [Effort::Low, Effort::Medium, Effort::High];
        let mut level = Level {
            wanted: Effort::Medium,
            moved: false,
        };
        level.step(&efforts, Side::Right);
        level.step(&efforts, Side::Right);
        assert_eq!(level.wanted, Effort::High);
        for _ in 0..4 {
            level.step(&efforts, Side::Left);
        }
        assert_eq!(level.wanted, Effort::Low);
        assert!(level.moved);
        for none in [&[][..], &[Effort::Auto]] {
            assert_eq!(
                effort_note(none, &level),
                "this model takes no effort setting"
            );
        }
    }

    #[test]
    fn prices_read_as_a_person_writes_them() {
        for (micro, text) in [
            (3_000_000, "3"),
            (280_000, "0.28"),
            (1_500_000, "1.50"),
            (75_000, "0.075"),
            (0, "0"),
        ] {
            assert_eq!(dollars(micro), text);
        }
    }
}

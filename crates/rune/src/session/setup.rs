//! A session without a connection, and connecting one from inside it.
//!
//! The card is a list under the prompt, not a screen of its own: what is typed
//! still goes into the draft, and leaving the card leaves a prompt that works.
//! A message sent before there is anywhere to send it stays in the draft and is
//! sent once there is.

mod asking;
mod linked;

use std::sync::{Arc, Mutex};

use camino::Utf8Path;
use rune_core::channel;
use rune_core::config::Settings;
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::id::SessionId;
use rune_core::paths::Paths;
use rune_core::secrets::{
    begins_like_token, hidden_count, hidden_while_typed, holds_key, key_among, key_in, may_be_key,
    token_kind,
};
use rune_net::catalog::ModelMetadata;
use rune_net::providers::{self, KnownProvider};
use rune_net::transport::Endpoint;
use rune_term::input::KeyAction;
use rune_term::picker::Picker;
use rune_term::shell::{Input, InputSource};
use rune_term::theme::Slot;
use rune_term::transcript;

use asking::{Address, Field, Wanted, ask, ask_address, ask_key, ask_name};
pub(super) use asking::{Keys, decide, key_rows};
use linked::{Act, Linked};

use super::answer::{QUIET, QUIET_AFTER_TYPING, Quiet};
use super::completing::menu_window;
use super::composer::{
    draft_images, draw_prompt, line_break_notice, prompt_marker, suspend_session, take_submission,
};
use super::line::typed_line;
use super::local_models::with_room;
use super::pickers::{confirm_choice, run_picker};
use super::plan_ready::is_yes;
use super::reconnect::{After, move_to};
use super::screen::LiveSink;
use super::text::{RESET, error_note, styled};
use super::turn_report::Recovery;
use super::{
    CONNECTION_UNCHANGED, SessionConfig, SessionHost, Standing, assemble, lock_value, plan_sign_in,
};
use crate::connect_flow::Address::Known;
use crate::connect_flow::{self, Choice, Key, Picked};
use crate::provider_setup::{self, Answer, Ready};

/// What stands where the model is named while there is no connection.
pub(super) const NOT_CONNECTED: &str = "not connected";

/// What stands there while a connection has no model.
pub(super) const NO_MODEL: &str = "no model";

/// How often work done meanwhile is looked at.
const POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// How long after its last character a key pasted into the prompt is whole.
const SETTLED: std::time::Duration = std::time::Duration::from_millis(250);

/// How long a new connection waits for the published price list.
const CATALOG_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Whether the session has a connection, and the card that sets one up.
pub(super) struct Setup {
    connected: std::sync::atomic::AtomicBool,
    card: Mutex<Option<Card>>,
    held: Mutex<Option<Held>>,
    /// What this machine is already set up for, once it has been looked for.
    ready: Mutex<Option<Vec<Ready>>>,
    /// The look that is under way; the card opens when it ends.
    looking: Mutex<Option<channel::Receiver<Vec<Ready>>>>,
    /// What the next card says went wrong.
    problem: Mutex<Option<String>>,
    /// The provider the next card marks, which is what was tried last or is configured,
    /// and whether it was tried.
    tried: Mutex<Option<(String, bool)>>,
    /// The address of a server that was typed last.
    address: Mutex<String>,
    /// A key given before its provider was chosen, and the one provider that
    /// issues such keys, where there is one: it goes to no other then. It is gone with
    /// the card.
    key: Mutex<Option<(Option<&'static KnownProvider>, String)>>,
    /// What was chosen in the card for a provider that is connected, by its name.
    act: Mutex<Option<(String, Act)>>,
    /// A model nobody lists that new sessions start on once it has answered.
    unproven: Mutex<Option<String>>,
    /// Whether the next card is opened to add a provider.
    adding: std::sync::atomic::AtomicBool,
}

/// A message waiting for somewhere to go.
#[derive(Clone, PartialEq, Eq, Debug)]
struct Held {
    /// The draft as it is drawn, which is where the message still is.
    draft: String,
    /// Whether it is only ever text, so a leading `/` means nothing.
    literal: bool,
}

impl Setup {
    pub(super) fn new(connected: bool) -> Self {
        Self {
            connected: std::sync::atomic::AtomicBool::new(connected),
            card: Mutex::new(None),
            held: Mutex::new(None),
            ready: Mutex::new(None),
            looking: Mutex::new(None),
            problem: Mutex::new(None),
            tried: Mutex::new(None),
            address: Mutex::new(String::new()),
            key: Mutex::new(None),
            act: Mutex::new(None),
            unproven: Mutex::new(None),
            adding: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub(super) fn is_connected(&self) -> bool {
        self.connected.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Records whether there is a connection now, and takes the card down.
    pub(super) fn connected(&self, connected: bool) {
        self.connected
            .store(connected, std::sync::atomic::Ordering::Relaxed);
        *lock_value(&self.card) = None;
        *lock_value(&self.looking) = None;
        *lock_value(&self.tried) = None;
        lock_value(&self.address).clear();
    }

    /// Waits for an answer of this model before new sessions start on it.
    pub(super) fn prove(&self, model: Option<String>) {
        *lock_value(&self.unproven) = model;
    }

    /// The model that was waited for, when it is the one that answered.
    pub(super) fn proven(&self, answered: &str) -> Option<String> {
        lock_value(&self.unproven).take_if(|model| model == answered)
    }

    /// Marks this provider in the next card.
    pub(super) fn mark(&self, name: &str, tried: bool) {
        *lock_value(&self.tried) = Some((name.to_owned(), tried));
    }

    /// Keeps what the next card says went wrong.
    pub(super) fn explain(&self, problem: Option<String>) {
        *lock_value(&self.problem) = problem;
    }

    /// Opens the card on a fresh look at this machine. `adding` marks what is not
    /// connected yet.
    pub(super) fn open_again(&self, adding: bool) {
        self.adding
            .store(adding, std::sync::atomic::Ordering::Relaxed);
        *lock_value(&self.ready) = None;
        self.look();
    }

    /// Whether the card is open.
    pub(super) fn is_asking(&self) -> bool {
        lock_value(&self.card).is_some()
    }

    /// Starts looking for keys and local servers, once.
    fn look(&self) {
        let mut looking = lock_value(&self.looking);
        if looking.is_some() {
            return;
        }
        let (send, found) = channel::unbounded();
        *looking = Some(found);
        // Without a thread the channel closes at once, and the card opens
        // without what it would have found.
        let _ = std::thread::Builder::new()
            .name("look-for-providers".to_owned())
            .spawn(move || {
                let _ = send.send(provider_setup::ready_connections(&Paths::from_process()));
            });
    }

    /// Takes what a look that has ended found.
    fn found(&self) -> Option<Vec<Ready>> {
        {
            let mut looking = lock_value(&self.looking);
            let ready = match looking.as_ref()?.try_recv() {
                Ok(ready) => ready,
                Err(channel::TryRecvError::Empty) => return None,
                Err(channel::TryRecvError::Disconnected) => Vec::new(),
            };
            *looking = None;
            Some(ready)
        }
    }

    fn show(&self, mut ready: Vec<Ready>, linked: Vec<Linked>) {
        *lock_value(&self.ready) = Some(ready.clone());
        match &*lock_value(&self.key) {
            Some((Some(entry), _)) => {
                ready.retain(|found| found.entry.name != entry.name);
                ready.insert(
                    0,
                    Ready {
                        entry,
                        because: "with the key you gave".to_owned(),
                    },
                );
            }
            // Whose it is has to be chosen, and what is here already needs none.
            Some((None, _)) => ready.clear(),
            None => {}
        }
        let problem = lock_value(&self.problem).take();
        // A key in hand is for one provider, so there is nothing to look after.
        let linked = if lock_value(&self.key).is_some() {
            Vec::new()
        } else {
            linked
        };
        let mut card = Card::new(linked, ready, problem);
        if lock_value(&self.key).is_none()
            && let Some((name, tried)) = &*lock_value(&self.tried)
            && card.mark(name)
            && *tried
        {
            card.again = card.problem.is_some().then(|| card.picker.cursor());
        }
        if self
            .adding
            .swap(false, std::sync::atomic::Ordering::Relaxed)
        {
            card.picker.to(card.linked.len());
        }
        *lock_value(&self.card) = Some(card);
    }

    /// Asks one thing of a session that has a connection: whether this provider
    /// gets the key that was given as a message.
    fn ask_about(&self, offer: Offer, words: String) {
        *lock_value(&self.looking) = None;
        *lock_value(&self.card) = Some(Card {
            offer: Some(offer),
            ..Card::new(Vec::new(), Vec::new(), Some(words))
        });
    }

    /// How long the prompt may wait for a key while a look is under way.
    pub(super) fn wait(&self) -> Option<std::time::Duration> {
        lock_value(&self.looking).is_some().then_some(POLL)
    }

    /// Closes the card. A message that waited is a draft like any other again.
    fn close(&self) {
        *lock_value(&self.card) = None;
        *lock_value(&self.looking) = None;
        *lock_value(&self.key) = None;
        self.release();
    }

    /// Takes the key given before a provider was chosen, for the one chosen.
    fn take_key(&self, entry: &KnownProvider) -> Option<Key> {
        lock_value(&self.key)
            .take()
            .filter(|(issuer, _)| issuer.is_none_or(|issuer| issuer.name == entry.name))
            .map(|(_, key)| Key::given(key))
    }

    /// Stops waiting to send what is in the draft.
    pub(super) fn release(&self) {
        *lock_value(&self.held) = None;
    }

    /// Keeps a message to send later. A key is not one: it is not kept, and
    /// what is shown next says why.
    pub(super) fn hold(&self, draft: &str, literal: bool) -> bool {
        if is_key(draft) {
            self.explain(Some(connect_flow::KEY_TOO_EARLY.to_owned()));
            return false;
        }
        *lock_value(&self.held) = Some(Held {
            draft: draft.to_owned(),
            literal,
        });
        true
    }

    /// Whether this draft is a message waiting to be sent.
    fn holds(&self, draft: &str) -> bool {
        lock_value(&self.held)
            .as_ref()
            .is_some_and(|held| held.draft == draft)
    }

    /// Whether a message is waiting to be sent.
    pub(super) fn is_holding(&self) -> bool {
        lock_value(&self.held).is_some()
    }
}

impl SessionHost {
    /// Opens the card, on what was found before when that is known. Otherwise
    /// it opens once this machine has been looked over, which takes a moment
    /// the prompt does not wait for.
    pub(super) fn open_card(&self, problem: Option<String>) {
        if problem.is_some() {
            self.setup.explain(problem);
        }
        let known = lock_value(&self.setup.ready).clone();
        match known {
            Some(ready) => self.setup.show(ready, linked::all(self)),
            None => self.setup.look(),
        }
    }
}

/// One row of the card.
#[derive(Clone, Copy)]
enum Row {
    /// One that is connected, by its place among them.
    Linked(usize),
    /// What can be done with the one that was chosen.
    Do(Act),
    /// Opens the list of models.
    Models,
    Provider(&'static KnownProvider),
    /// Shows the providers that are not among the common ones.
    More,
    /// Shows what there is for people who have none of them.
    Nothing,
}

/// What a row of the card asks for.
enum Chosen {
    Provider(&'static KnownProvider),
    Act(String, Act),
    Models,
}

/// The list of providers under the prompt.
struct Card {
    linked: Vec<Linked>,
    /// The one of them whose choices are shown.
    about: Option<usize>,
    ready: Vec<Ready>,
    rows: Vec<Row>,
    picker: Picker,
    problem: Option<String>,
    /// The one provider this is about, in place of the list.
    offer: Option<Offer>,
    /// Since when it has been on the screen with a key to give away: the Enter that
    /// people press after pasting is no answer.
    quiet: Option<Quiet>,
    /// The row that was tried and failed.
    again: Option<usize>,
    /// Whether the rows are the ways to a model without a bill.
    free: bool,
}

/// A key that was given as a message, offered to one provider.
struct Offer {
    entry: &'static KnownProvider,
    /// Where that provider is, unless the key could only be meant for it and it is where
    /// everybody finds it.
    host: Option<String>,
    /// Whether a saved key that works is deleted for it, which takes more than an Enter.
    replaces: bool,
}

/// How the row for people with none of it is called.
const NOTHING_YET: &str = "nothing yet";

impl Card {
    fn new(linked: Vec<Linked>, ready: Vec<Ready>, problem: Option<String>) -> Self {
        let (rows, picker) = Self::list(&linked, &ready, false);
        Self {
            linked,
            about: None,
            ready,
            rows,
            picker,
            problem,
            offer: None,
            quiet: None,
            again: None,
            free: false,
        }
    }

    /// What is connected, what this machine is already set up for, then the common
    /// providers, then the rest or a row that shows them.
    fn list(linked: &[Linked], ready: &[Ready], all: bool) -> (Vec<Row>, Picker) {
        let is_linked = |entry: &KnownProvider| {
            // Of servers of one's own there can be more.
            entry.base_url.is_some() && linked.iter().any(|linked| linked.name == entry.name)
        };
        let mut entries: Vec<&'static KnownProvider> =
            ready.iter().map(|found| found.entry).collect();
        // Behind the last row somebody looks for their own server more than for any
        // provider that is not among the common ones.
        let everything = providers::lookup(connect_flow::OWN_SERVER)
            .into_iter()
            .chain(providers::KNOWN_PROVIDERS)
            .filter(|entry| all && entry.implemented);
        for entry in providers::common().chain(everything) {
            if !entries.iter().any(|shown| shown.name == entry.name) {
                entries.push(entry);
            }
        }
        entries.retain(|entry| !is_linked(entry));
        let names = linked.iter().map(|linked| linked.name.as_str());
        let width = entries
            .iter()
            .map(|entry| entry.name)
            .chain(names)
            .map(|name| connect_flow::spoken(name).len())
            .max()
            .unwrap_or_default()
            .max(NOTHING_YET.len());
        let mut rows: Vec<Row> = Vec::new();
        let mut items: Vec<String> = Vec::new();
        for (at, linked) in linked.iter().enumerate() {
            let name = connect_flow::spoken(&linked.name);
            items.push(format!("{name:<width$}  {}", linked.what));
            rows.push(Row::Linked(at));
        }
        for entry in entries {
            let found = ready.iter().find(|found| found.entry.name == entry.name);
            let what = match (found, entry.default_model) {
                (Some(found), Some(model)) => format!("{}, starts on {model}", found.because),
                (Some(found), None) => found.because.clone(),
                (None, _) => entry.summary.to_owned(),
            };
            let name = connect_flow::spoken(entry.name);
            items.push(format!("{name:<width$}  {what}"));
            rows.push(Row::Provider(entry));
        }
        if !all {
            items.push(format!(
                "{:<width$}  every other provider, and the address of your own",
                "more"
            ));
            rows.push(Row::More);
        }
        items.push(format!(
            "{NOTHING_YET:<width$}  how to get a model, also without paying"
        ));
        rows.push(Row::Nothing);
        let picker = Picker::new("", items, rune_term::picker::DEFAULT_WINDOW);
        (rows, picker)
    }

    /// Whether a yes deletes a key that works, so that it has to be said in a word.
    fn replaces(&self) -> bool {
        self.offer.as_ref().is_some_and(|offer| offer.replaces)
    }

    /// Highlights the provider a typed line names, and says whether it names one.
    fn mark_named(&mut self, line: &str) -> bool {
        let wanted = match line {
            "more" => {
                self.show_all();
                return true;
            }
            NOTHING_YET => {
                let nothing = |row: &Row| matches!(row, Row::Nothing);
                let at = self.rows.iter().position(nothing).unwrap_or_default();
                self.picker.to(at);
                return true;
            }
            "your own server" => connect_flow::OWN_SERVER,
            line => line,
        };
        if let Some(at) = self.linked.iter().position(|linked| linked.name == wanted)
            && wanted != connect_flow::OWN_SERVER
        {
            self.picker.to(at);
            return true;
        }
        !wanted.contains('@') && self.mark(wanted)
    }

    /// Puts the mark on a provider. Returns whether it is one of the list.
    fn mark(&mut self, name: &str) -> bool {
        let Some(entry) = providers::lookup(name) else {
            return false;
        };
        let linked = self
            .linked
            .iter()
            .position(|linked| linked.name == entry.name && entry.base_url.is_some());
        let place = |rows: &[Row]| {
            linked.or_else(|| {
                rows.iter()
                    .position(|row| matches!(row, Row::Provider(shown) if shown.name == entry.name))
            })
        };
        if place(&self.rows).is_none() {
            self.show_all();
        }
        place(&self.rows).is_some_and(|at| self.picker.to(at) || self.picker.cursor() == at)
    }

    /// Opens the rest of the list, on the first row that was not there before.
    fn show_all(&mut self) {
        let more = |row: &Row| matches!(row, Row::More);
        let at = self.rows.iter().position(more).unwrap_or_default();
        (self.rows, self.picker) = Self::list(&self.linked, &self.ready, true);
        self.picker.to(at);
    }

    /// Shows what costs nothing: a model on this machine, and one at a gateway.
    fn show_free(&mut self) {
        let ways = [
            (
                "ollama",
                "on this computer: install it from ollama.com and start it",
            ),
            (
                "openrouter",
                "an account and a key; models ending in :free cost nothing",
            ),
        ];
        self.rows.clear();
        let mut items = Vec::new();
        for (name, how) in ways {
            if let Some(entry) = providers::lookup(name) {
                self.rows.push(Row::Provider(entry));
                items.push(format!("{name:<10}  {how}"));
            }
        }
        self.picker = Picker::new("", items, rune_term::picker::DEFAULT_WINDOW);
        self.problem = None;
        self.again = None;
        self.free = true;
    }

    /// Shows what can be done with one that is connected.
    fn show_about(&mut self, at: usize) {
        let Some(linked) = self.linked.get(at) else {
            return;
        };
        self.rows.clear();
        let mut items = Vec::new();
        let mut add = |row, what: &str, how: &str| {
            self.rows.push(row);
            items.push(format!("{what:<20}  {how}"));
        };
        match &linked.model {
            _ if linked.in_use => add(Row::Models, "choose another model", "as /model does"),
            Some(model) => {
                let how = format!("goes on with {model}");
                add(Row::Do(Act::Use), "use it now", &how);
            }
            None => {}
        }
        if linked.takes_key {
            add(
                Row::Do(Act::Key),
                "give it another key",
                "in place of the one there",
            );
        }
        add(Row::Do(Act::Remove), "remove it", "saved sessions stay");
        self.picker = Picker::new("", items, rune_term::picker::DEFAULT_WINDOW);
        self.problem = None;
        self.again = None;
        self.about = Some(at);
    }

    /// Takes the highlighted row: what it asks for, or `None` after it opened another
    /// list.
    fn choose(&mut self) -> Option<Chosen> {
        if let Some(offer) = &self.offer {
            return Some(Chosen::Provider(offer.entry));
        }
        match self.rows.get(self.picker.cursor()).copied()? {
            Row::Provider(entry) => Some(Chosen::Provider(entry)),
            Row::Linked(at) => {
                self.show_about(at);
                None
            }
            Row::Do(act) => {
                let linked = self.linked.get(self.about?)?;
                Some(Chosen::Act(linked.name.clone(), act))
            }
            Row::Models => Some(Chosen::Models),
            Row::More => {
                self.show_all();
                None
            }
            Row::Nothing => {
                self.show_free();
                None
            }
        }
    }
}

/// Fits rows to the terminal: nothing wraps, so nothing they say can push the
/// prompt away. One that is cut says so.
pub(super) fn fitted(rows: Vec<String>, width: usize, ascii: bool) -> Vec<String> {
    let mark = if ascii { "..." } else { "\u{2026}" };
    rows.into_iter()
        .map(|row| {
            let row = if ascii {
                row.replace('\u{b7}', "-")
            } else {
                row
            };
            let cut = rune_term::width::truncate_to_width(&row, width).0.len();
            if cut == row.len() {
                return row;
            }
            let mut row = row;
            let styled = row.contains('\u{1b}');
            let room = width.saturating_sub(rune_term::width::str_width(mark));
            let cut = rune_term::width::truncate_to_width(&row, room).0.len();
            row.truncate(cut);
            row.push_str(mark);
            if styled {
                row.push_str(RESET);
            }
            row
        })
        .collect()
}

/// The rows of the open card, or none.
pub(super) fn card_rows(host: &SessionHost) -> Vec<String> {
    if let Some(ready) = host.setup.found() {
        host.setup.show(ready, linked::all(host));
    }
    let room = host.menu_room();
    let width = usize::from(host.width()).saturating_sub(1).max(1);
    let holding = host.is_holding();
    let theme = host.theme();
    let mut card = lock_value(&host.setup.card);
    let Some(card) = card.as_mut() else {
        return Vec::new();
    };
    // It begins when the card is seen, which can be after a turn.
    if card.quiet.is_none() && lock_value(&host.setup.key).is_some() {
        card.quiet = Some(Quiet::begins(QUIET_AFTER_TYPING));
    }
    let warning = theme.sgr(Slot::Warning, host.depth);
    let problem: Vec<String> = card
        .problem
        .iter()
        .flat_map(|problem| rune_term::width::wrap(problem, width))
        .take(8)
        .map(|line| styled(&warning, &line))
        .collect();
    if let Some(offer) = &card.offer {
        let mut name = connect_flow::spoken(offer.entry.name).to_owned();
        if let Some(place) = &offer.host {
            name = format!("{name} ({place})");
        }
        let used = if offer.replaces {
            format!("y then enter send it to {name}")
        } else if host.setup.is_connected() && is_in_use(host, offer.entry) {
            format!("enter use it for {name}, in place of the one there")
        } else {
            format!("enter connect {name} with it")
        };
        let dim = theme.sgr(Slot::Dim, host.depth);
        // The name of a host can be longer than the row, and is not cut.
        let keys = key_rows(&format!("{used}   esc forget it"), width);
        let keys = keys
            .iter()
            .flat_map(|row| rune_term::width::wrap(row, width));
        return problem
            .into_iter()
            .chain(keys.map(|row| styled(&dim, &row)))
            .collect();
    }
    // A choice stays visible even where the words around it do not fit.
    let decorated = room >= 6;
    let listed = card.about.is_none() && !card.free;
    let linked = if listed { card.linked.len() } else { 0 };
    let about = card.about.and_then(|at| card.linked.get(at)).map(|linked| {
        let name = connect_flow::spoken(&linked.name);
        rune_term::width::wrap(&format!("{name}   {}", linked.what), width)
    });
    let around = if decorated {
        problem
            .len()
            .saturating_add(2)
            .saturating_add(usize::from(linked > 0))
            .saturating_add(
                about
                    .as_ref()
                    .map_or(0, |rows| rows.len().saturating_sub(1)),
            )
    } else {
        0
    };
    let room = room.saturating_sub(around);
    card.picker.set_window(menu_window(
        card.rows.len(),
        rune_term::picker::DEFAULT_WINDOW,
        room,
    ));
    let mut rows = card.picker.rows(&theme, host.depth);
    rows.truncate(room);
    if decorated {
        // The connected ones have a title of their own, and so has what can be added.
        let above = linked.saturating_sub(card.picker.offset());
        if above > 0 && above < rows.len() {
            rows.insert(above, "add a provider".to_owned());
        }
        let title = if card.free {
            "two ways to a model without a bill"
        } else if holding {
            "your message is kept; choose who answers it"
        } else if above > 0 {
            "connected"
        } else if host.setup.is_connected() {
            "add a provider"
        } else {
            "connect a model to start; choose what you have"
        };
        let title = about.unwrap_or_else(|| vec![title.to_owned()]);
        rows.splice(0..0, title.into_iter().chain(problem));
        let (enter, back) = if card.about.is_some() {
            ("enter do it", "esc back")
        } else if card.picker.cursor() < linked {
            ("enter open", "esc not now")
        } else if card.free {
            ("enter connect", "esc back")
        } else if card.again == Some(card.picker.cursor()) {
            ("enter try again", "esc not now")
        } else {
            ("enter connect", "esc not now")
        };
        rows.push(styled(
            &theme.sgr(Slot::Dim, host.depth),
            &rune_term::footer::list_keys(enter, &[], back, width, host.ascii),
        ));
    }
    fitted(rows, width, host.ascii)
}

/// Whether a provider is the one the session is on.
fn is_in_use(host: &SessionHost, entry: &KnownProvider) -> bool {
    rune_core::config::is_same(&host.permission_settings.provider, &entry.provider())
}

/// A key found where a message is typed.
#[derive(Clone, Copy)]
struct Pasted<'a> {
    /// What it is, when it has the shape of one.
    kind: Option<&'static str>,
    key: &'a str,
    /// The provider it was typed behind, in `/connect openai <key>`.
    named: Option<&'a str>,
}

/// A line in the parts a key is looked for in.
struct Typed<'a> {
    /// The provider named behind `/connect`, before more words.
    provider: Option<&'a str>,
    /// Whether it is a line of `/connect`.
    connects: bool,
    /// What stands behind the command, the `#` or the `!` it begins with, or all of it.
    rest: &'a str,
}

fn parts(line: &str) -> Typed<'_> {
    let line = line.trim();
    let whole = |rest| Typed {
        provider: None,
        connects: false,
        rest,
    };
    let Some(command) = line.strip_prefix('/') else {
        return whole(line.trim_start_matches(['#', '!']).trim_start());
    };
    let Some((name, rest)) = command.split_once(' ') else {
        return whole(line);
    };
    let rest = rest.trim_start();
    if !matches!(name, "connect" | "login") {
        return whole(rest);
    }
    let named = rest
        .split_once(' ')
        .map(|(provider, key)| (provider, key.trim_start()))
        .filter(|(_, key)| !key.starts_with("--"));
    Typed {
        provider: named.map(|(provider, _)| provider),
        connects: true,
        rest: named.map_or(rest, |(_, key)| key),
    }
}

/// Whether a line is a key and nothing else, beside what it was copied with.
pub(super) fn is_key(line: &str) -> bool {
    key_in(line).is_some()
}

/// Whether a line that was read whole is a key, or a command with nothing but one.
pub(super) fn gives_key(line: &str, connected: bool) -> bool {
    pasted_key(line, true, connected).is_some()
}

/// The shortest word behind the name of a provider that is taken for a key while it is
/// typed: nothing else is expected there.
const BEHIND_PROVIDER: usize = 12;

/// Lays out a line that is being typed. A key is counted and not drawn, wherever it is
/// typed: it would stay in the scrollback.
pub(super) fn draft_rows(
    marker: &str,
    line: &str,
    column: usize,
    width: usize,
) -> (Vec<String>, (u16, u16)) {
    let typed = parts(line);
    let secret = hidden_while_typed(typed.rest).or_else(|| {
        let one_word = !typed.rest.contains(char::is_whitespace);
        let long = typed.rest.len() > BEHIND_PROVIDER;
        (typed.provider.is_some() && one_word && long)
            .then(|| hidden_count(typed.rest.chars().count()))
    });
    let Some(secret) = secret else {
        return transcript::render_draft_at(marker, line, column, width);
    };
    let before = line.trim().strip_suffix(typed.rest).unwrap_or_default();
    let shown = format!("{before}{secret}");
    transcript::render_draft_at(marker, &shown, shown.chars().count(), width)
}

/// Finds out whether what is typed is a key and no message. One without a shape is
/// taken for one only when it is `sent`, and only behind the name of a provider or while
/// there is no connection: it may be a word still being typed, or the name of a commit.
fn pasted_key<'a>(line: &'a str, sent: bool, connected: bool) -> Option<Pasted<'a>> {
    let Typed {
        provider,
        connects,
        rest,
    } = parts(line);
    let made = |kind, key: &'a str| Pasted {
        kind,
        key,
        named: provider,
    };
    if let Some((kind, key)) = key_in(rest) {
        return Some(made(Some(kind), key));
    }
    if connects && let Some(key) = key_among(rest) {
        return Some(made(token_kind(key), key));
    }
    // Behind another command it may be the name of a session.
    let expected = provider.is_some() || !connected && (connects || rest == line.trim());
    (sent && expected && may_be_key(rest)).then(|| made(None, rest))
}

/// Takes a key out of the prompt, where a message was expected, and offers it to the
/// provider it is for. It is not kept, not sent and not drawn. Returns whether there
/// was one, with what to say where the offer cannot be shown yet.
pub(super) fn take_pasted_key(
    host: &SessionHost,
    reader: &mut rune_term::input::KeyReader,
    sent: bool,
) -> Option<String> {
    let line = reader.expanded_line();
    let found = pasted_key(&line, sent, host.setup.is_connected())?;
    reader.forget();
    host.keep_typed_now("");
    Some(offer_key(host, found))
}

/// Said of a key that was typed where a message belongs.
pub(super) const KEY_NOT_SENT: &str = "that is an API key, so it was not sent or kept";

/// Opens the card for a key that was given as a message: on the provider that gets
/// it when that is clear, and on the list when it is not.
fn offer_key(host: &SessionHost, found: Pasted<'_>) -> String {
    let Pasted { kind, key, named } = found;
    let what = match kind {
        Some(kind) if !providers::is_provider_key(kind) => {
            // Nothing Rune connects takes it.
            let what = format!("that is a secret ({kind}), so it was not sent or kept");
            host.commit_lines(std::slice::from_ref(&what));
            return what;
        }
        Some(_) => KEY_NOT_SENT,
        None => "that looks like an API key, so it was not sent or kept",
    };
    let connected = host.setup.is_connected();
    let receiver = named
        .and_then(|name| known_entry(host, name))
        .or_else(|| receiver(host, kind).filter(|_| connected && named.is_none()))
        .or_else(|| kind.and_then(providers::issuer));
    *lock_value(&host.setup.key) = Some((receiver, key.to_owned()));
    match receiver {
        Some(entry) if connected => {
            let offer = offer_to(host, entry, kind);
            let mut words = what.to_owned();
            if offer.replaces {
                let name = connect_flow::spoken(entry.name);
                words = format!("{words}. {name} has a saved key, which is deleted for this one");
            }
            host.setup.ask_about(offer, words);
        }
        Some(entry) => host.open_card(Some(format!(
            "{what}; enter connects {} with it",
            entry.name
        ))),
        None => host.open_card(Some(format!(
            "{what}; choose whose it is, and only that provider gets it"
        ))),
    }
    what.to_owned()
}

/// What there is to say before a provider gets a key.
fn offer_to(host: &SessionHost, entry: &'static KnownProvider, kind: Option<&str>) -> Offer {
    let paths = host.usage_paths.clone().unwrap_or_else(Paths::from_process);
    let url = connect_flow::address_of(&paths, &host.permission_settings, entry);
    let usual = url.as_deref() == entry.base_url;
    // Many services give keys that look alike, so it may be one of another.
    let unmistakable = kind.is_some_and(|kind| kind != providers::PLAIN_KEY);
    Offer {
        entry,
        host: url
            .filter(|_| !usual || !unmistakable)
            .map(|url| rune_net::transport::authority(&url).to_owned()),
        replaces: connect_flow::has_saved_key(&paths, entry.name)
            && !host.wanted_key_of(&entry.provider()),
    }
}

/// The provider a key is for in a session that has one: the one whose key was
/// refused just now, or the one in use, when it may take such a key.
fn receiver(host: &SessionHost, kind: Option<&str>) -> Option<&'static KnownProvider> {
    let refused = match &*lock_value(&host.last_failed) {
        Some((_, Recovery::Connect(provider))) => Some(provider.clone()),
        _ => None,
    };
    let settings = &host.permission_settings;
    let name = refused
        .clone()
        .unwrap_or_else(|| settings.provider.to_string());
    let entry = known_entry(host, &name)?;
    let its_own = match kind {
        Some(kind) => providers::may_issue(entry, kind),
        None => entry.credential == providers::CredentialKind::ApiKey,
    };
    let any = refused.is_some() && entry.base_url.is_none();
    (its_own || any).then_some(entry)
}

impl SessionHost {
    /// The key of the provider in use, with the variable it was read from.
    pub(super) fn key_in_use(&self) -> Key {
        let settings = &self.permission_settings;
        let paths = self.usage_paths.clone().unwrap_or_else(Paths::from_process);
        connect_flow::exported_key(&paths, settings, Known).map_or_else(
            || Key::given(lock_value(&self.endpoint).credential.clone()),
            |(key, _)| key,
        )
    }
}

/// The entry of a provider in the table, or of a server the user named.
fn known_entry(host: &SessionHost, name: &str) -> Option<&'static KnownProvider> {
    let paths = host.usage_paths.clone().unwrap_or_else(Paths::from_process);
    connect_flow::known_entry(&paths, &host.permission_settings, name)
}

/// What a key did at a prompt that may have the card under it.
pub(super) enum CardKey {
    /// Nothing; it means what it always does.
    Unused,
    /// It was used up.
    Used,
    /// It asks for this.
    Submit(Input),
}

/// Handles a key for the card, and Enter on a message that has nowhere to go.
///
/// `menu` says that another menu is open over the card and has the keys.
pub(super) fn card_key(
    host: &SessionHost,
    reader: &mut rune_term::input::KeyReader,
    key: KeyAction,
    menu: bool,
) -> CardKey {
    let key = whole_key(reader, key);
    if take_pasted_key(host, reader, key == KeyAction::Submit).is_some() {
        return CardKey::Used;
    }
    if menu {
        return CardKey::Unused;
    }
    // The name of a provider is no message: it is what the list asks for.
    if key == KeyAction::Submit
        && !host.setup.is_holding()
        && lock_value(&host.setup.card).as_mut().is_some_and(|card| {
            let named = card.mark_named(reader.line().trim());
            if named && card.quiet.is_some() {
                card.quiet = Some(Quiet::begins(QUIET));
            }
            named
        })
    {
        reader.clear();
        host.keep_typed_now("");
        return CardKey::Used;
    }
    let chosen = {
        let mut card = lock_value(&host.setup.card);
        match (key, card.as_mut()) {
            (KeyAction::Up | KeyAction::Down, Some(card)) => {
                if key == KeyAction::Up {
                    card.picker.up();
                } else {
                    card.picker.down();
                }
                // Whoever chooses has read it.
                card.quiet = Some(Quiet::begins(std::time::Duration::ZERO));
                return CardKey::Used;
            }
            (KeyAction::Escape, Some(shown)) if shown.free || shown.about.is_some() => {
                let at = shown.about.unwrap_or_default();
                *shown = Card::new(shown.linked.clone(), shown.ready.clone(), None);
                shown.picker.to(at);
                return CardKey::Used;
            }
            (KeyAction::Escape, Some(_)) => None,
            // This empties the draft, and the message in it is no longer kept.
            (KeyAction::Cancel, Some(_)) => {
                host.setup.release();
                return CardKey::Unused;
            }
            // With a message typed and not sent yet, Enter is about that.
            (KeyAction::Submit, Some(card))
                if reader.line().trim().is_empty()
                    || host.setup.holds(reader.line())
                    || card.replaces() && is_yes(reader.line()) =>
            {
                let said = card.replaces() && is_yes(reader.line());
                if card.quiet.as_mut().is_some_and(|quiet| !quiet.is_over())
                    || card.replaces() && !said
                {
                    return CardKey::Used;
                }
                if said {
                    reader.clear();
                }
                Some(card.choose())
            }
            (KeyAction::Submit, _) if !host.can_send() => {
                drop(card);
                return hold_draft(host, reader);
            }
            _ => return CardKey::Unused,
        }
    };
    match chosen {
        None => {
            host.setup.close();
            CardKey::Used
        }
        Some(None) => CardKey::Used,
        Some(Some(Chosen::Models)) => {
            host.setup.close();
            CardKey::Submit(pick_model())
        }
        Some(Some(Chosen::Provider(entry))) => connect_to(entry.name.to_owned()),
        Some(Some(Chosen::Act(name, act))) => {
            *lock_value(&host.setup.act) = Some((name.clone(), act));
            connect_to(name)
        }
    }
}

/// The input that connects a provider.
fn connect_to(name: String) -> CardKey {
    CardKey::Submit(Input::Command {
        name: "connect".to_owned(),
        arguments: name,
    })
}

/// Reads on while the draft may be the beginning of an API key, and returns the
/// last key read. A console gives a paste as single keys, and nothing of a key
/// is drawn or saved before the whole of it is known.
pub(super) fn whole_key(reader: &mut rune_term::input::KeyReader, key: KeyAction) -> KeyAction {
    let mut last = key;
    let mut line = reader.expanded_line();
    let mut changed = std::time::Instant::now();
    // Typing is reported as `Ignored`; any other key acts on what is there.
    while last == KeyAction::Ignored && begins_like_token(parts(&line).rest) {
        let left = SETTLED.saturating_sub(changed.elapsed());
        if left.is_zero() {
            break;
        }
        // Nothing read is no sign of the end: the reader looks up sooner while
        // characters come fast.
        last = reader.poll_key(left).unwrap_or(last);
        let now = reader.expanded_line();
        if now != line {
            line = now;
            changed = std::time::Instant::now();
        }
    }
    last
}

/// Keeps the draft as a message to send later and offers what it waits for: a
/// provider, or a model of the one there is. A command in the draft is run.
fn hold_draft(host: &SessionHost, reader: &rune_term::input::KeyReader) -> CardKey {
    let input = typed_line(reader.expanded_line().trim());
    if !matches!(input, Input::Prompt(_)) || !needs_connection(&input) {
        return CardKey::Unused;
    }
    host.setup.hold(reader.line(), false);
    if host.setup.is_connected() {
        return CardKey::Submit(pick_model());
    }
    if lock_value(&host.setup.card).is_none() {
        host.open_card(None);
    }
    CardKey::Used
}

/// The input that asks for a model.
pub(super) fn pick_model() -> Input {
    Input::Command {
        name: "model".to_owned(),
        arguments: String::new(),
    }
}

/// Whether an input can do nothing without a provider to send to.
pub(super) fn needs_connection(input: &Input) -> bool {
    match input {
        Input::Prompt(text) => rune_term::commands::setting(text).is_none(),
        Input::Command { name, arguments } => match name.as_str() {
            "init" | "retry" => true,
            "compact" => arguments.trim() != "preview",
            _ => false,
        },
        _ => false,
    }
}

/// Puts an input that came from elsewhere than the prompt into the draft, to be
/// sent once there is a connection.
pub(super) fn hold_input(
    host: &SessionHost,
    reader: &mut rune_term::input::KeyReader,
    input: Input,
) {
    let (text, literal) = match input {
        Input::Prompt(text) => (text, true),
        Input::Command { name, arguments } => {
            (format!("/{name} {arguments}").trim().to_owned(), false)
        }
        _ => return,
    };
    // A line typed before this one arrived is recalled with Up.
    if !reader.line().is_empty() && reader.line() != text {
        host.save_cleared(&reader.expanded_line());
        // What it waits for is asked for next, with the arrows.
        host.commit_notice("what you were typing is kept: esc, then up brings it back");
    }
    reader.replace(&text);
    if !host.setup.hold(reader.line(), literal) {
        reader.forget();
    }
    if !host.setup.is_connected() {
        host.open_card(None);
    }
}

/// Takes the waiting message out of the draft once it can be sent. One that was
/// edited since is a draft again, and is left for the user to send.
pub(super) fn send_held(
    host: &SessionHost,
    reader: &mut rune_term::input::KeyReader,
) -> Option<Input> {
    if !host.can_send() {
        return None;
    }
    let held = lock_value(&host.setup.held).take()?;
    if held.draft != reader.line() {
        return None;
    }
    let images = draft_images(reader);
    let text = reader.expanded_line().trim().to_owned();
    reader.clear();
    let input = if held.literal {
        Input::Prompt(text)
    } else {
        Input::parse(&text)
    };
    take_submission(host, &input, images);
    host.keep_typed_now("");
    Some(input)
}

/// Takes the waiting message of a session that reads whole lines.
pub(super) fn held_line(host: &SessionHost) -> Option<String> {
    if !host.can_send() {
        return None;
    }
    lock_value(&host.setup.held).take().map(|held| held.draft)
}

/// Runs `work` beside a prompt that stays alive. `None` when the user did not
/// wait for it: what it would have said is dropped.
pub(super) fn meanwhile<T: Send + 'static>(
    host: &SessionHost,
    reader: &mut rune_term::input::KeyReader,
    out: &LiveSink,
    doing: &[String],
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<Option<T>> {
    meanwhile_saying(host, reader, out, &|| doing.to_vec(), work)
}

/// The same for work that has something to say on the way.
pub(super) fn meanwhile_saying<T: Send + 'static>(
    host: &SessionHost,
    reader: &mut rune_term::input::KeyReader,
    out: &LiveSink,
    doing: &dyn Fn() -> Vec<String>,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<Option<T>> {
    let slot = Arc::new(Mutex::new(None));
    let put = Arc::clone(&slot);
    let work = move || {
        let said = work();
        *lock_value(&put) = Some(said);
    };
    let thread = crate::on_thread("rune-beside", Box::new(work))?;
    if !wait_beside(host, reader, out, doing, &thread)? {
        return Ok(None);
    }
    let said = lock_value(&slot).take();
    said.map(Some)
        .ok_or_else(|| RuneError::new(ErrorCode::Internal, "it ended without an answer"))
}

/// Waits for a `thread` beside a prompt that stays alive. Returns false when the user
/// did not wait for it.
pub(super) fn wait_beside(
    host: &SessionHost,
    reader: &mut rune_term::input::KeyReader,
    out: &LiveSink,
    doing: &dyn Fn() -> Vec<String>,
    thread: &std::thread::JoinHandle<()>,
) -> Result<bool> {
    let mut changed = true;
    let mut shown = Vec::new();
    while !thread.is_finished() {
        let doing = doing();
        changed |= doing != shown;
        shown = doing;
        if changed {
            let width = usize::from(host.width()).saturating_sub(1).max(1);
            // Wrapped, not cut: one of the lines can be an address to copy.
            let menu: Vec<String> = shown
                .iter()
                .map(String::as_str)
                .chain(["esc stops waiting"])
                .flat_map(|line| rune_term::width::wrap(line, width))
                .collect();
            let notice = line_break_notice(reader);
            draw_prompt(reader, host, out, &menu, &prompt_marker(host), notice)?;
        }
        reader.set_context(rune_term::keys::Context::Editor);
        let key = reader.poll_key(POLL).map(|key| whole_key(reader, key));
        reader.set_context(rune_term::keys::Context::Menu);
        changed = key.is_some() || host.resize_wait().is_some();
        let sent = matches!(key, Some(KeyAction::Submit | KeyAction::Queue));
        if pasted_key(&reader.expanded_line(), sent, host.setup.is_connected()).is_some() {
            reader.forget();
            host.commit_lines(&[KEY_NOT_SENT.to_owned()]);
            continue;
        }
        match key {
            Some(KeyAction::Escape | KeyAction::Cancel | KeyAction::Interrupt) => return Ok(false),
            Some(KeyAction::Suspend) => suspend_session(host, out)?,
            // A message finished while this runs is sent after it.
            Some(KeyAction::Submit | KeyAction::Queue) => host.queue_typed(reader),
            Some(KeyAction::PullQueued) => {
                host.pull_queued(reader);
            }
            _ => {}
        }
        host.keep_typed(&reader.expanded_line());
    }
    Ok(true)
}

/// Where a provider is reached, when nobody has to be asked. `stays` says that a key is
/// given to the one that is connected, so its address is no question.
fn known_place(
    host: &SessionHost,
    config: &Standing,
    entry: &KnownProvider,
    stays: bool,
) -> Option<String> {
    let settings = config.to_connect();
    if let Some(url) = entry.base_url {
        // Connecting the provider in use again keeps an address set for it.
        let inherited = provider_setup::inherited_endpoint(
            &settings.provider,
            settings.base_url.as_deref(),
            entry.name,
        );
        return Some(inherited.unwrap_or_else(|| provider_setup::own_address(entry.name, url)));
    }
    connect_flow::known_address(&config.paths, settings, entry.name).or_else(|| {
        // It is connected already, and what it lacks is a key.
        let same = stays || host.wanted_key_of(&entry.provider());
        connect_flow::address_of(&config.paths, settings, entry).filter(|_| same)
    })
}

/// Connects a provider by its name, asking under the prompt for what is not
/// known: an address, a key, and a model where nothing favours one.
///
/// Nothing is sent before the provider was chosen, and nothing is saved before
/// it answered or its own default model is known.
pub(super) fn connect(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    out: &LiveSink,
    config: &Standing,
    named: &str,
) -> Result<After> {
    if holds_key(named) {
        return Ok(After::Card(Some(connect_flow::KEY_TOO_EARLY.to_owned())));
    }
    let act = lock_value(&host.setup.act)
        .take()
        .and_then(|(name, act)| (name == named).then_some(act));
    match act {
        Some(Act::Use) => return Ok(linked::go_to(host, config, named)),
        Some(Act::Remove) => return linked::remove(reader, host, out, config, named),
        Some(Act::Key) | None => {}
    }
    let entry = connect_flow::known_entry(&config.paths, config.to_connect(), named);
    let Some(entry) = entry else {
        return Ok(After::Stay(vec![
            error_note(&connect_flow::unknown_provider(named)),
            CONNECTION_UNCHANGED.to_owned(),
        ]));
    };
    // Leaving the questions leads back to the list only where the list led to them.
    let listed = lock_value(&host.setup.card)
        .take()
        .is_some_and(|card| card.offer.is_none());
    let back = |problem: Option<String>| {
        if problem.is_none() && !listed && host.setup.is_connected() {
            After::Stay(Vec::new())
        } else {
            After::Card(problem)
        }
    };
    host.setup.mark(entry.name, true);
    let name = entry.name;
    let settings = config.to_connect();
    let mut given = host.setup.take_key(entry);
    let stays =
        act == Some(Act::Key) || given.is_some() && host.can_send() && is_in_use(host, entry);
    let place = known_place(host, config, entry, stays);
    let mut address: Option<Address> = None;
    let mut problem = None;
    let (target, asked) = loop {
        let url = if let Some(url) = &place {
            url.clone()
        } else {
            let before = address.as_ref();
            address = ask_address(host, reader, out, settings, before, problem.take())?;
            match &address {
                Some(address) => address.url.clone(),
                None => return Ok(back(None)),
            }
        };
        let how = if place.is_none() {
            connect_flow::Address::given(&config.paths, settings, name, &url)
        } else {
            Known
        };
        let mut target = connect_flow::target_settings(settings, name, &url);
        if let Some(agreed) = address.as_ref().and_then(|address| address.agreed.clone()) {
            connect_flow::allow_plain_http(&mut target, agreed);
        }
        let first = match given.take() {
            Some(key) => Some(key),
            None if act.is_none() && host.wanted_key_of(&entry.provider()) => {
                newer_key(host, &config.paths, &target)
            }
            // The one there was refused just now. A list of models may be open to anybody,
            // so asking for it once more would prove nothing.
            None if act.is_some() => None,
            None => first_key(reader, host, out, config, &target, how)?,
        };
        let unchecked = address.as_ref().is_some_and(|address| address.unchecked);
        let asked = ask_until_answered(
            reader,
            host,
            out,
            config,
            entry,
            &mut target,
            first,
            unchecked,
        )?;
        match asked {
            // The address may be the mistake, so it is asked for again. The key stays.
            Asked::Unreached(key, why) if place.is_none() => {
                given = key;
                problem = Some(why);
            }
            Asked::Unreached(_, why) => return Ok(After::Card(Some(why))),
            asked => break (target, asked),
        }
    };
    let (key, answer) = match asked {
        Asked::Answered(key, answer) => (key, answer),
        Asked::Unreached(..) => return Ok(back(None)),
        Asked::Back(problem) => {
            // The key was one of another provider, which gets it now.
            let other = match &*lock_value(&host.setup.key) {
                Some((Some(other), _)) => Some(other.name),
                _ => None,
            };
            return match other {
                Some(other) => connect(reader, host, out, config, other),
                None => Ok(back(problem)),
            };
        }
    };
    // A server of the user's own gets a name, so that the next one does not take its place.
    let (entry, target) = if place.is_none() && entry.name == connect_flow::OWN_SERVER {
        let url = target.base_url.clone().unwrap_or_default();
        let known = crate::connections::Connections::load(&config.paths);
        let name = match known.server_at(&url) {
            Some(name) => name.to_owned(),
            None => match ask_name(host, reader, out, config, &url)? {
                Some(name) => name,
                None => return Ok(back(None)),
            },
        };
        let mut named = connect_flow::target_settings(settings, &name, &url);
        if let Some(agreed) = address.and_then(|address| address.agreed) {
            connect_flow::allow_plain_http(&mut named, agreed);
        }
        if name == entry.name {
            (entry, named)
        } else {
            // It has no variable of its own, so the one its key came from is named.
            named.api_key_env = key.as_ref().and_then(Key::variable).map(str::to_owned);
            (providers::own_server(&name), named)
        }
    } else {
        (entry, target)
    };
    let (name, said) = (entry.name, connect_flow::spoken(entry.name));
    let url = target.base_url.clone().unwrap_or_default();
    let wanted = connect_flow::chosen_before(&config.paths, settings, name, &url);
    let choice = connect_flow::choose_model(&config.paths, &target, wanted, answer.as_ref());
    let (model, note) = match choice {
        Choice::Model { id, note } => (id, note),
        Choice::Ask(ids) => match ask_model(host, reader, out, &target, &ids, answer.as_ref())? {
            Some(id) => (id, None),
            None => return Ok(back(None)),
        },
        Choice::Unknown(why) if matches!(answer, None | Some(Answer::Unlisted(_))) => {
            let check = |value: &str| {
                if value.is_empty() {
                    Err("type a model id".to_owned())
                } else if holds_key(value) {
                    Err(connect_flow::KEY_AS_MODEL.to_owned())
                } else {
                    Ok(value.to_owned())
                }
            };
            let field = Field {
                problem: Some(why),
                ..Field::new(format!("id of the model to use on {said}"), &check)
            };
            match ask(host, reader, out, field)? {
                Some(filled) => (filled.text, None),
                None => return Ok(back(None)),
            }
        }
        Choice::Unknown(why) => return Ok(After::Card(Some(why))),
    };

    let mut answer = answer;
    let mut model = model;
    if let Some(Answer::Listed(catalog)) = &mut answer
        && let Some(mut chosen) = catalog.get(&model).cloned()
    {
        if let Some(why) = with_room(reader, host, out, &target, &config.paths, &mut chosen)? {
            return Ok(After::Card(Some(why)));
        }
        if chosen.id != model {
            model.clone_from(&chosen.id);
            catalog.models.push(chosen);
        }
    }

    // Beside a connection that works another one is only added. Going there is a choice.
    let adds = host.can_send() && !is_in_use(host, entry);
    let had = act.is_some();
    let variable = target
        .api_key_env
        .as_deref()
        .filter(|_| providers::lookup(name).is_none());
    let chosen = Some(model.clone());
    let saved = if adds {
        connect_flow::add(&target, &config.paths, key.as_ref(), chosen.clone())
    } else {
        connect_flow::save(
            &target,
            &config.paths,
            key.as_ref(),
            variable,
            chosen.clone(),
        )
    };
    let used = match saved {
        Ok(used) => used,
        Err(err) => {
            let hint = err
                .hint()
                .map(|hint| format!("; {hint}"))
                .unwrap_or_default();
            let why = format!("{said} was not saved: {}{hint}", err.message());
            return Ok(After::Card(Some(why)));
        }
    };
    let listed = match &answer {
        Some(Answer::Listed(catalog)) => {
            crate::connections::remember_models(&config.paths, &target, &catalog.models);
            catalog.get(&model).cloned()
        }
        _ => None,
    };
    if adds {
        let done = if had {
            format!("{said} has the new key")
        } else {
            format!("added {said}")
        };
        let stays = format!("{done}. this session stays on {}", host.model_name());
        let goes_on = format!("use {model} from {said} now");
        let keys = Keys::Enter(&goes_on, "stay here");
        if !decide(host, reader, out, &stays, false, &keys)? {
            let mut lines = vec![format!("{stays}; /model goes there")];
            lines.extend(note.into_iter().chain(used));
            return Ok(After::Stay(lines));
        }
        if let Err(err) = connect_flow::select(&target, &config.paths, variable, chosen) {
            return Ok(After::Stay(vec![error_note(&err)]));
        }
    }
    let mut lines = vec![if answer.is_some() {
        format!("connected {said}; this session uses {model}, and /model changes it")
    } else {
        let offline = if target.offline { " (offline)" } else { "" };
        format!("saved {said} without checking it{offline}; this session uses {model}")
    }];
    lines.extend(note);
    lines.extend(used);
    if crate::chatgpt::signs_in(name) {
        lines.extend(crate::chatgpt::in_use_lines(&config.paths, name));
    }
    let chosen = connect_flow::selection(&target, Some(model));
    Ok(move_to(host, config, &chosen, listed.as_ref(), None, lines))
}

/// What became of asking a provider.
pub(super) enum Asked {
    /// It answered to this key, or is to be saved without an answer.
    Answered(Option<Key>, Option<Answer>),
    /// Nothing answered at an address that was typed or is on this machine, for this reason.
    Unreached(Option<Key>, String),
    /// Back to the list, with what went wrong.
    Back(Option<String>),
}

/// The key that is stored or exported by now, when it is not the one that was refused:
/// another session may have been given one meanwhile.
fn newer_key(host: &SessionHost, paths: &Paths, target: &Settings) -> Option<Key> {
    let name = target.provider.as_str();
    let found = rune_net::auth::resolve(paths, name, target.api_key_env.as_deref()).ok()??;
    let refused = lock_value(&host.endpoint).credential == found.expose();
    let from = match connect_flow::exported_key(paths, target, Known) {
        Some((key, _)) if key.value == found.expose() => key.from,
        _ => connect_flow::KeyFrom::Stored,
    };
    (!refused && !target.anonymous).then(|| Key {
        from,
        ..Key::given(found.expose().to_owned())
    })
}

/// The exported key to try a provider with. Its host has to be the vendor's, or one
/// the user agreed to, before it gets a key that was exported for the vendor.
fn first_key(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    out: &LiveSink,
    config: &Standing,
    target: &Settings,
    address: connect_flow::Address,
) -> Result<Option<Key>> {
    if target.anonymous || crate::chatgpt::signs_in(target.provider.as_str()) {
        return Ok(None);
    }
    let Some((key, stranger)) = connect_flow::exported_key(&config.paths, target, address) else {
        return Ok(None);
    };
    if let Some(stranger) = stranger {
        let question = connect_flow::may_have_key_question(&key, &stranger);
        if !confirm_choice(reader, host, out, &question)? {
            return Ok(None);
        }
        let variable = key.variable().unwrap_or(connect_flow::OPENAI_KEY);
        crate::connections::allow_key(&config.paths, variable, &stranger);
    }
    Ok(Some(key))
}

/// Asks a provider for its models, with the key in hand or one the user
/// pastes, until it answers and does not refuse the key, or the user saves it as it is.
///
/// A refused key is worth saying now rather than after the first message. An
/// endpoint that answers without a list is not a refusal: some keys may not
/// list models.
#[allow(clippy::too_many_arguments)]
fn ask_until_answered(
    reader: &mut rune_term::input::KeyReader,
    host: &SessionHost,
    out: &LiveSink,
    config: &Standing,
    entry: &KnownProvider,
    target: &mut Settings,
    first: Option<Key>,
    unchecked: bool,
) -> Result<Asked> {
    let name = connect_flow::spoken(entry.name);
    if crate::chatgpt::signs_in(name) {
        return plan_sign_in::ask(reader, host, out, config, target);
    }
    let mut first = first;
    let mut unchecked = unchecked;
    // The key nothing answered to.
    let mut tried: Option<Key> = None;
    let (mut instead_of, mut refused) = (None, None);
    if first.is_none() && host.wanted_key_of(&entry.provider()) {
        let key = connect_flow::exported_key(&config.paths, target, Known).map(|(key, _)| key);
        instead_of = key.as_ref().and_then(Key::variable).map(str::to_owned);
        refused = Some(match &instead_of {
            Some(variable) => format!("{name} refused the key in {variable}"),
            None => format!("{name} refused the key it was given"),
        });
    }
    let local = target
        .base_url
        .as_deref()
        .is_some_and(rune_net::transport::is_loopback_url);
    loop {
        let key = if target.anonymous {
            None
        } else if let Some(key) = first.take() {
            Some(key)
        } else {
            let offer = connect_flow::unset_variable(&config.paths, target);
            // One that is there is told of, since this one takes its place.
            let there = instead_of.clone().or_else(|| {
                let (key, _) = connect_flow::exported_key(&config.paths, target, Known)?;
                key.variable().map(str::to_owned)
            });
            let title = match there {
                Some(variable) => format!("API key for {name}, in place of {variable}"),
                None if connect_flow::has_saved_key(&config.paths, target.provider.as_str()) => {
                    format!("API key for {name}, in place of the one saved here")
                }
                None => format!("API key for {name}"),
            };
            let wanted = Wanted {
                title,
                variable: offer,
                without: connect_flow::may_need_no_key(entry.name),
                problem: refused.take(),
                tried: tried.as_ref(),
                page: entry.key_page,
            };
            let Some(filled) = ask_key(host, reader, out, wanted)? else {
                return Ok(Asked::Back(None));
            };
            unchecked = filled.unchecked;
            if filled.text.is_empty() {
                Some(tried.take().unwrap_or_else(Key::none))
            } else {
                Some(Key::typed(&filled.text))
            }
        };
        if let Some(found) = &key
            && let Some(not) = connect_flow::not_sent(target, found)
        {
            if let Some(issuer) = not.issuer.filter(|_| found.variable().is_none()) {
                let goes_on = format!("connect {} with it", issuer.name);
                let keys = Keys::Enter(&goes_on, "back");
                if decide(host, reader, out, &not.why, true, &keys)? {
                    *lock_value(&host.setup.key) = Some((Some(issuer), found.value.clone()));
                    return Ok(Asked::Back(None));
                }
            } else {
                refused = Some(not.why);
            }
            instead_of = found.variable().map(str::to_owned).or(instead_of);
            continue;
        }
        if unchecked || target.offline && !local {
            return Ok(Asked::Answered(key, None));
        }
        let (mut asked, paths) = (target.clone(), config.paths.clone());
        let value = key.as_ref().map(|key| key.value.clone());
        let doing = [format!("asking {name} for its models...")];
        let answer = meanwhile(host, reader, out, &doing, move || {
            let answer = ask_provider(&mut asked, &paths, value.as_deref());
            (answer, asked.base_url)
        })?;
        let answer = answer.map(|(answer, address)| {
            // Where it answered may be longer than what was typed.
            target.base_url = address;
            answer
        });
        match answer {
            None => return Ok(Asked::Back(None)),
            Some(Err(err)) => return Ok(Asked::Back(Some(err.message().to_owned()))),
            Some(Ok(Answer::Refused(err))) => {
                let why = connect_flow::refused_words(name, key.as_ref(), &err);
                let Some(key) = key else {
                    return Ok(Asked::Back(Some(format!(
                        "{why}; choose your own server to connect its address with a key"
                    ))));
                };
                instead_of = key.variable().map(str::to_owned).or(instead_of);
                refused = Some(why);
            }
            // Nothing is called connected that has not answered.
            Some(Ok(Answer::Silent(err))) => {
                let mut why = plan_sign_in::words(&err);
                let url = target.base_url.as_deref().unwrap_or_default();
                if local
                    && why.starts_with("nothing is listening")
                    && let Some(start) = connect_flow::how_to_start(entry.name)
                {
                    why = format!("{name} is not running: {}. {start}", err.message());
                }
                let place = rune_net::transport::authority(url);
                if !why.contains(place) {
                    why = format!("{place} was not reached: {why}");
                }
                if key.is_none() || entry.base_url.is_none() {
                    return Ok(Asked::Unreached(key, why));
                }
                refused = Some(why);
                tried = key;
            }
            Some(Ok(answer)) => return Ok(Asked::Answered(key, Some(answer))),
        }
    }
}

/// Asks a provider for its models, then fetches the published sizes and prices
/// when none are cached, so the first turn knows them.
pub(super) fn ask_provider(
    settings: &mut Settings,
    paths: &Paths,
    key: Option<&str>,
) -> Result<Answer> {
    let mut answer = provider_setup::find_models(settings, key, connect_flow::LISTING_WAIT)?;
    if let Answer::Listed(catalog) = &mut answer {
        provider_setup::prime_catalog(settings, paths, CATALOG_WAIT);
        provider_setup::enrich_from_cache(settings, paths, &mut catalog.models);
    }
    Ok(answer)
}

/// Asks which model of a new connection to start on.
fn ask_model(
    host: &SessionHost,
    reader: &mut rune_term::input::KeyReader,
    out: &LiveSink,
    target: &Settings,
    ids: &[String],
    answer: Option<&Answer>,
) -> Result<Option<String>> {
    let provider = connect_flow::spoken(target.provider.as_str());
    let wide = ids
        .iter()
        .map(String::len)
        .max()
        .unwrap_or_default()
        .min(40);
    let mut items = Vec::new();
    for id in ids {
        let model = match answer {
            Some(Answer::Listed(listed)) => listed.metadata_or_default(id),
            _ => ModelMetadata::new(id.clone()),
        };
        let mut said = format!("{id:<wide$}  ");
        if crate::served_window::is_tight(target, &model) {
            said.push_str("too small for Rune, ");
        }
        if !model.capabilities.tools {
            said.push_str("no tools: it only talks, ");
        }
        if let Some(window) = model.context_window {
            said.push_str(&rune_term::footer::format_tokens(window));
            said.push_str(" context");
        }
        said.truncate(said.trim_end_matches([' ', ',']).len());
        items.push(said);
    }
    let mut picker = Picker::new(
        format!("choose a model from {provider}"),
        items.clone(),
        rune_term::picker::DEFAULT_WINDOW,
    )
    .with_fuzzy();
    picker.set_haystack(ids.to_vec());
    let chosen = run_picker(reader, host, out, picker)?;
    Ok(chosen.map(|chosen| {
        let at = items.iter().position(|item| *item == chosen);
        at.and_then(|at| ids.get(at).cloned()).unwrap_or(chosen)
    }))
}

/// Connects a provider with numbered questions, for a session that reads whole
/// lines. `named` answers the first of them.
///
/// A line that starts with `/` is a command, whatever was asked: it ends the
/// questions and is run.
pub(super) fn connect_by_number(
    host: &SessionHost,
    source: &mut dyn InputSource,
    config: &Standing,
    named: Option<&str>,
) -> After {
    let mut answers = Lines {
        inner: connect_flow::SessionLines(source),
        command: None,
    };
    let connected = number_flow(host, config, named, &mut answers);
    if let Some(command) = answers.command.take() {
        if command == "/cancel" {
            return After::Stay(vec![left_unconnected(host)]);
        }
        source.put_back(command);
        return After::Stay(Vec::new());
    }
    let connected = match connected {
        Ok(Some(connected)) => connected,
        Ok(None) => return After::Stay(vec![left_unconnected(host)]),
        Err(err) => return After::Stay(vec![error_note(&err), left_unconnected(host)]),
    };
    let target = connect_flow::target_settings(
        config.to_connect(),
        &connected.provider,
        &connected.base_url,
    );
    let listed = connected.model.as_ref().and_then(|model| {
        crate::connections::Connections::load(&config.paths)
            .models(&rune_core::config::provider_key(&target.provider))
            .iter()
            .find(|listed| listed.id == *model)
            .cloned()
    });
    if connected.added {
        let model = connected.model.as_deref().unwrap_or(NO_MODEL);
        let stays = format!("this session stays on {}", host.model_name());
        let question = format!("Use {model} from {} now? [y/N] ", connected.provider);
        let answer =
            connect_flow::Answers::line(&mut connect_flow::SessionLines(source), &question);
        let answer = answer.ok().flatten();
        match answer.as_deref().map(str::to_ascii_lowercase).as_deref() {
            Some("y" | "yes") => {}
            // An Enter too many from the question before is no yes.
            None | Some("" | "n" | "no") => return After::Stay(vec![stays]),
            // A message or a command, which is not lost for having been typed here.
            Some(_) => {
                source.put_back(answer.unwrap_or_default());
                return After::Stay(vec![stays]);
            }
        }
        let chosen = connected.model.clone();
        if let Err(err) = connect_flow::select(&target, &config.paths, None, chosen) {
            return After::Stay(vec![error_note(&err)]);
        }
    }
    let line = format!(
        "this session uses {}",
        connected.model.as_deref().unwrap_or(NO_MODEL)
    );
    let chosen = connect_flow::selection(&target, connected.model);
    move_to(host, config, &chosen, listed.as_ref(), None, vec![line])
}

/// What a session that reads lines says when no provider was connected.
fn left_unconnected(host: &SessionHost) -> String {
    if host.setup.is_connected() {
        CONNECTION_UNCHANGED.to_owned()
    } else {
        "no provider is connected; /connect sets one up, and a message entered before that is kept"
            .to_owned()
    }
}

/// The numbered questions, up to a saved connection. `None` when the user gave
/// no answer.
fn number_flow(
    host: &SessionHost,
    config: &Standing,
    named: Option<&str>,
    answers: &mut Lines<'_>,
) -> Result<Option<connect_flow::Connected>> {
    let entry = if let Some(named) = named {
        connect_flow::known_entry(&config.paths, config.to_connect(), named)
            .ok_or_else(|| connect_flow::unknown_provider(named))?
    } else {
        if let Some(problem) = lock_value(&host.setup.problem).take() {
            println!();
            println!("{problem}");
        }
        let linked = linked::all(host);
        if !linked.is_empty() {
            println!();
            println!("Connected; `rune auth logout NAME` in a shell removes a key:");
            for linked in linked {
                println!("     {}: {}", linked.name, linked.what);
            }
            println!();
        }
        let ready = provider_setup::ready_connections(&config.paths);
        loop {
            match connect_flow::pick(&ready, answers) {
                Ok(Picked::Provider(entry)) => break entry,
                Ok(Picked::Nothing) => return Ok(None),
                Ok(Picked::Message(text)) => {
                    host.setup.hold(&text, true);
                    println!();
                    println!("Your message is kept, and is sent once a provider is connected.");
                }
                // An answer can be given again, but not where none can be read.
                Err(err) if err.code() != ErrorCode::InvalidConfiguration => return Err(err),
                Err(err) => {
                    println!();
                    println!("{}", error_note(&err));
                }
            }
            println!();
        }
    };
    let in_use = host
        .can_send()
        .then_some(&host.permission_settings.provider);
    connect_flow::run(&config.paths, config.to_connect(), entry, in_use, answers).map(Some)
}

/// The lines of a session, in which a command ends the questions.
struct Lines<'a> {
    inner: connect_flow::SessionLines<'a>,
    command: Option<String>,
}

impl connect_flow::Answers for Lines<'_> {
    fn line(&mut self, prompt: &str) -> Result<Option<String>> {
        let line = self.inner.line(prompt)?;
        if line.as_ref().is_some_and(|line| line.starts_with('/')) {
            self.command = line;
            return Ok(None);
        }
        Ok(line)
    }

    fn secret(&mut self, prompt: &str) -> Result<String> {
        self.inner.secret(prompt)
    }
}

/// Returns whether a session can open without the connection it asked for: none
/// was asked for, or the key for it is nowhere to be found.
pub fn can_open_unconnected(settings: &Settings, err: &RuneError) -> bool {
    !settings.provider.is_configured() || err.code() == ErrorCode::AuthenticationRequired
}

/// These settings without what describes a connection. Everything else the user set
/// applies as it does in any session.
pub(super) fn unconnected(settings: &Settings) -> Settings {
    let mut open = settings.clone();
    open.provider = rune_core::config::Provider::Unconfigured;
    open.base_url = None;
    open.api_key_env = None;
    open.anonymous = false;
    open.model.clear();
    open.context_window = None;
    open.vision_model = None;
    open
}

/// What stands for an endpoint while there is none.
pub(super) fn no_endpoint() -> Endpoint {
    Endpoint::new(String::new(), String::new()).offline(true)
}

/// Builds a session that has nowhere to send yet, after `err` said why.
pub fn prepare_unconnected(
    settings: &Settings,
    paths: &Paths,
    workspace: &Utf8Path,
    resume: Option<SessionId>,
    err: &RuneError,
) -> Result<SessionConfig> {
    let open = unconnected(settings);
    let mut config = assemble(&open, paths, workspace, no_endpoint(), None)?;
    config.resume = resume;
    config.connected = false;
    config.problem = settings
        .provider
        .is_configured()
        .then(|| connect_flow::missing_key_words(settings, err));
    config.wanted = Some(Box::new(settings.clone()));
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready(name: &str, because: &str) -> Ready {
        Ready {
            entry: providers::lookup(name).expect("known"),
            because: because.to_owned(),
        }
    }

    /// The provider the highlighted row connects.
    fn chosen(card: &mut Card) -> Option<&'static str> {
        match card.choose() {
            Some(Chosen::Provider(entry)) => Some(entry.name),
            _ => None,
        }
    }

    #[test]
    fn the_card_offers_seven_providers_and_then_the_rest() {
        let mut card = Card::new(Vec::new(), Vec::new(), None);
        assert_eq!(card.rows.len(), 9);
        let shown = card.picker.items().join("\n");
        assert!(shown.contains("a Claude API key"), "{shown}");
        for jargon in ["compatible", "Generate Content", "dialect", "loopback"] {
            assert!(!shown.contains(jargon), "{shown}");
        }
        assert!(card.mark_named("nothing yet") && card.picker.to(7));
        assert!(card.choose().is_none(), "more is not a provider");
        assert_eq!(card.rows.len(), providers::KNOWN_PROVIDERS.len() + 1);
        // The highlight is on the first row that was not there before.
        assert!(chosen(&mut card).is_some_and(|name| !providers::COMMON_PROVIDERS.contains(&name)));
    }

    #[test]
    fn what_is_ready_comes_first_and_is_listed_once() {
        let ready = vec![ready("groq", "GROQ_API_KEY is set")];
        let mut card = Card::new(Vec::new(), ready, None);
        assert_eq!(chosen(&mut card), Some("groq"));
        let first = card.picker.items()[0].clone();
        assert!(
            first.starts_with("groq  ")
                && first.ends_with("GROQ_API_KEY is set, starts on openai/gpt-oss-120b"),
            "{first}"
        );
        card.show_all();
        let groq = card
            .picker
            .items()
            .iter()
            .filter(|item| item.starts_with("groq "))
            .count();
        assert_eq!(groq, 1);
    }

    #[test]
    fn rows_are_cut_to_the_terminal_and_never_wrapped() {
        let rows = fitted(
            vec![
                "short".to_owned(),
                format!("\u{1b}[2m{}\u{1b}[0m", "x".repeat(50)),
            ],
            20,
            false,
        );
        assert_eq!(rows[0], "short");
        assert_eq!(rune_term::width::str_width(&rows[1]), 20);
        assert!(rows[1].ends_with("\u{2026}\u{1b}[0m"));
    }

    #[test]
    fn only_what_asks_a_model_waits_for_one() {
        for text in ["fix the bug", "/init", "/retry", "/compact"] {
            assert!(needs_connection(&Input::parse(text)), "{text}");
        }
        for text in [
            "/help",
            "/compact preview",
            "!ls",
            "# a note",
            "/theme",
            "/plan_model",
            "",
        ] {
            assert!(!needs_connection(&Input::parse(text)), "{text}");
        }
    }
}

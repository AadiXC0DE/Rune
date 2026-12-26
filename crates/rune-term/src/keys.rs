//! Key actions by id, their default keys, and the keymap a key file builds.
//!
//! Every rebindable key of the composer and the viewer is one row of
//! [`ACTIONS`]. The reader asks a [`Keymap`] which action a key means in its
//! current [`Context`], so the defaults here are the only description of what
//! those keys do.

use std::fmt::Write as _;

use std::collections::HashMap;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use rune_core::SortedMap;

/// Where a key is read.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Context {
    /// The idle prompt's draft.
    Editor,
    /// The draft while a turn runs; editor keys apply there too.
    Turn,
    /// A menu or picker; editor keys apply there too.
    Menu,
    /// The transcript viewer.
    Viewer,
    /// A permission or question prompt; editor keys apply there too.
    Approval,
}

impl Context {
    /// The lower-case name shown in listings and errors.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Editor => "editor",
            Self::Turn => "turn",
            Self::Menu => "menu",
            Self::Viewer => "viewer",
            Self::Approval => "approval",
        }
    }

    /// The context whose keys apply when this one has none for a key.
    const fn fallback(self) -> Option<Self> {
        match self {
            Self::Turn | Self::Menu | Self::Approval => Some(Self::Editor),
            Self::Editor | Self::Viewer => None,
        }
    }
}

/// One bindable action.
#[derive(Debug)]
pub struct ActionInfo {
    /// The id a key file names.
    pub id: &'static str,
    /// Where the action is read.
    pub context: Context,
    /// Its keys when the key file does not name it.
    pub defaults: &'static [&'static str],
    /// One short line for help and listings.
    pub summary: &'static str,
}

/// The keys somebody needs first, in this order.
const FIRST: [&str; 8] = [
    "interrupt",
    "submit",
    "newline",
    "queue",
    "mode_cycle",
    "transcript",
    "complete",
    "clear",
];

/// The other groups of the list of keys, in order, with the context each lists.
const HELP_GROUPS: [(&str, Context); 4] = [
    ("Keys when Rune asks you", Context::Approval),
    ("Keys while it works", Context::Turn),
    ("Keys for writing", Context::Editor),
    ("Keys on this page and in the transcript", Context::Viewer),
];

/// The heading the list of keys begins with.
pub const KEYS_HEADING: &str = "Keys";

/// Keys nobody can move, under the heading they belong to.
const FIXED: &[(&str, &str, &str)] = &[
    (
        "Keys for writing",
        "up, down",
        "earlier messages, or the rows of a longer draft",
    ),
    (
        "Keys for writing",
        "ctrl-c",
        "clear the draft; twice on an empty one leaves",
    ),
    ("Keys for writing", "ctrl-d", "leave, on an empty draft"),
    (
        "Keys for writing",
        "alt-t",
        "show the thinking in full, in short or not at all",
    ),
    (
        "Keys on this page and in the transcript",
        "up, down",
        "one row; pageup and pagedown a page, home and end all the way",
    ),
    (
        "Keys on this page and in the transcript",
        "tab",
        "the next step; space opens or closes it",
    ),
    ("Keys in every list", "up, down", "choose; letters search"),
    ("Keys in every list", "enter", "take what is marked"),
    ("Keys in every list", "esc", "go back"),
    #[cfg(windows)]
    (
        "Keys Windows Terminal keeps for itself",
        "alt-enter",
        "full screen; take it out there, or write in ctrl-g",
    ),
    #[cfg(windows)]
    (
        "Keys Windows Terminal keeps for itself",
        "ctrl-v",
        "pastes text; alt-v attaches a picture",
    ),
];

/// How a key is written for people: `shift-tab`.
fn shown(key: &str) -> String {
    match key.strip_suffix("++") {
        Some(with) => format!("{}-+", with.replace('+', "-")),
        None if key == "+" => key.to_owned(),
        None => key.replace('+', "-"),
    }
}

/// Adds the fixed keys that belong under a heading.
fn fixed(out: &mut String, heading: &str) {
    for (_, key, summary) in FIXED.iter().filter(|(under, _, _)| *under == heading) {
        out.push_str(&crate::commands::help_row(&format!("  {key}"), summary));
        out.push('\n');
    }
}

/// Renders the list of keys, one to a row: the ones that are needed first, then the
/// rest by where they work. Other keys of an action follow what it does.
#[must_use]
pub fn help_text(keymap: &Keymap) -> String {
    let first = FIRST
        .iter()
        .filter_map(|id| ACTIONS.iter().find(|info| info.id == *id));
    let first = (KEYS_HEADING, first.collect::<Vec<_>>());
    let rest = HELP_GROUPS.iter().map(|(heading, context)| {
        let listed = ACTIONS
            .iter()
            .filter(|info| info.context == *context && !FIRST.contains(&info.id));
        (*heading, listed.collect())
    });
    let mut out = String::new();
    for (heading, actions) in std::iter::once(first).chain(rest) {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(heading);
        out.push('\n');
        for info in actions {
            let keys = keymap.keys(info.id);
            let Some((first, others)) = keys.split_first() else {
                continue;
            };
            let mut summary = info.summary.to_owned();
            if !others.is_empty() {
                let others: Vec<String> = others.iter().map(|key| shown(key)).collect();
                let _ = write!(summary, " (also {})", others.join(", "));
            }
            let key = format!("  {}", shown(first));
            out.push_str(&crate::commands::help_row(&key, &summary));
            out.push('\n');
        }
        fixed(&mut out, heading);
    }
    // The groups that have no other keys.
    for (heading, _, _) in FIXED {
        if !out.contains(&format!("\n{heading}\n")) {
            let _ = write!(out, "\n{heading}\n");
            fixed(&mut out, heading);
        }
    }
    out.trim_end().to_owned()
}

const fn action(
    id: &'static str,
    context: Context,
    defaults: &'static [&'static str],
    summary: &'static str,
) -> ActionInfo {
    ActionInfo {
        id,
        context,
        defaults,
        summary,
    }
}

/// Every bindable action, in the order help lists them.
pub const ACTIONS: &[ActionInfo] = &[
    action("submit", Context::Editor, &["enter"], "send the draft"),
    action(
        "newline",
        Context::Editor,
        &["shift+enter", "ctrl+j", "alt+enter"],
        "insert a newline",
    ),
    action(
        "complete",
        Context::Editor,
        &["tab"],
        "complete a command, value or path",
    ),
    action(
        "queue",
        Context::Turn,
        &["tab"],
        "queue the draft for after this turn",
    ),
    action(
        "pull_queued",
        Context::Turn,
        &["alt+up"],
        "edit the newest queued message",
    ),
    action(
        "interrupt",
        Context::Turn,
        &["esc"],
        "stop the running turn; with text, press twice",
    ),
    action(
        "agents",
        Context::Turn,
        &["ctrl+x"],
        "list running subagents to view, stop or steer one",
    ),
    action(
        "clear",
        Context::Editor,
        &["esc"],
        "clear the draft; up brings it back; twice when empty rewinds",
    ),
    action(
        "history_search",
        Context::Editor,
        &["ctrl+r"],
        "search earlier prompts",
    ),
    action(
        "transcript",
        Context::Editor,
        &["ctrl+o"],
        "open the transcript, or expand the paste at the caret",
    ),
    action(
        "external_editor",
        Context::Editor,
        &["ctrl+g"],
        "edit the draft in VISUAL, EDITOR, or vi",
    ),
    action(
        "mode_cycle",
        Context::Editor,
        &["shift+tab"],
        "cycle ask, auto and plan",
    ),
    action(
        "paste_image",
        Context::Editor,
        &["ctrl+v", "alt+v"],
        "attach the image on the clipboard",
    ),
    action(
        "help",
        Context::Editor,
        &["?"],
        "show every key, on an empty draft",
    ),
    action(
        "toggle_plan",
        Context::Editor,
        &["ctrl+t"],
        "show or hide the plan above the prompt",
    ),
    action(
        "effort_cycle",
        Context::Editor,
        &["alt+e"],
        "step through the efforts the model accepts",
    ),
    action(
        "model_cycle",
        Context::Editor,
        &["ctrl+p"],
        "switch to the next model in model_cycle, else the one used before",
    ),
    action(
        "word_left",
        Context::Editor,
        &["alt+b", "ctrl+b", "alt+left"],
        "move one word left",
    ),
    action(
        "word_right",
        Context::Editor,
        &["alt+f", "ctrl+f", "alt+right"],
        "move one word right",
    ),
    action(
        "kill_word_back",
        Context::Editor,
        &["ctrl+w", "alt+backspace"],
        "cut the word before the caret",
    ),
    action(
        "kill_word_forward",
        Context::Editor,
        &["alt+d"],
        "cut the word after the caret",
    ),
    action(
        "kill_to_line_end",
        Context::Editor,
        &["ctrl+k"],
        "cut to the end of the line",
    ),
    action(
        "kill_to_line_start",
        Context::Editor,
        &["ctrl+u"],
        "cut to the start of the line",
    ),
    action(
        "yank",
        Context::Editor,
        &["ctrl+y"],
        "insert the last cut text",
    ),
    action(
        "yank_pop",
        Context::Editor,
        &["alt+y"],
        "cycle earlier cuts after a yank",
    ),
    action(
        "undo",
        Context::Editor,
        &["ctrl+_", "ctrl+7"],
        "undo a draft edit",
    ),
    action("redo", Context::Editor, &["alt+r"], "redo a draft edit"),
    action(
        "line_start",
        Context::Editor,
        &["home", "ctrl+a"],
        "start of the line; again for the draft",
    ),
    action(
        "line_end",
        Context::Editor,
        &["end", "ctrl+e"],
        "end of the line; again for the draft",
    ),
    action(
        "viewer_close",
        Context::Viewer,
        &["q", "esc", "ctrl+o", "ctrl+d"],
        "close the transcript",
    ),
    action(
        "approve_once",
        Context::Approval,
        &["y"],
        "run the action once",
    ),
    action(
        "approve_session",
        Context::Approval,
        &["a"],
        "allow the action for this session",
    ),
    action(
        "approve_always",
        Context::Approval,
        &["p"],
        "always allow the action in this project",
    ),
    action("deny", Context::Approval, &["n", "esc"], "deny the action"),
    action(
        "deny_with_message",
        Context::Approval,
        &["tab"],
        "deny and tell the model what to do instead",
    ),
    action(
        "viewer_search",
        Context::Viewer,
        &["/"],
        "search the transcript",
    ),
    action(
        "viewer_next",
        Context::Viewer,
        &["n"],
        "go to the next match",
    ),
    action(
        "viewer_previous",
        Context::Viewer,
        &["shift+n"],
        "go to the previous match",
    ),
    action(
        "viewer_expand",
        Context::Viewer,
        &["e"],
        "expand or collapse the selected entry",
    ),
    action(
        "viewer_expand_all",
        Context::Viewer,
        &["shift+e"],
        "expand every entry, or collapse them all",
    ),
    action(
        "viewer_pager",
        Context::Viewer,
        &["v"],
        "open the whole transcript in a pager",
    ),
];

/// Keys that share a context and may still be bound together, one in each:
/// the turn's binding wins while a turn runs.
const SHARED: &[(&str, &str, &str)] =
    &[("tab", "queue", "complete"), ("esc", "interrupt", "clear")];

/// The modifiers a binding can name.
const MODIFIERS: KeyModifiers = KeyModifiers::CONTROL
    .union(KeyModifiers::ALT)
    .union(KeyModifiers::SHIFT);

/// A key with its modifiers, normalised so a name and an event compare equal.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub struct Key {
    /// The key itself; Shift+Tab is [`KeyCode::BackTab`] and a shifted letter
    /// is its upper-case character.
    pub code: KeyCode,
    /// Control, Alt and Shift only; Shift never accompanies a character.
    pub mods: KeyModifiers,
}

impl Key {
    /// Normalises an event the way [`parse_key`] normalises a name.
    #[must_use]
    pub fn from_event(event: &KeyEvent) -> Self {
        let mut mods = event.modifiers.intersection(MODIFIERS);
        if matches!(event.code, KeyCode::Char(_) | KeyCode::BackTab) {
            mods.remove(KeyModifiers::SHIFT);
        }
        Self {
            code: event.code,
            mods,
        }
    }

    /// The name a key file uses for this key.
    #[must_use]
    pub fn name(&self) -> String {
        let mut name = String::new();
        if self.mods.contains(KeyModifiers::CONTROL) {
            name.push_str("ctrl+");
        }
        if self.mods.contains(KeyModifiers::ALT) {
            name.push_str("alt+");
        }
        let shifted = self.mods.contains(KeyModifiers::SHIFT)
            || matches!(self.code, KeyCode::BackTab)
            || matches!(self.code, KeyCode::Char(c) if c.is_ascii_uppercase());
        if shifted {
            name.push_str("shift+");
        }
        match self.code {
            KeyCode::Char(' ') => name.push_str("space"),
            KeyCode::Char(c) => name.push(c.to_ascii_lowercase()),
            KeyCode::F(n) => {
                name.push('f');
                name.push_str(&n.to_string());
            }
            code => name.push_str(
                NAMED
                    .iter()
                    .find(|(_, named)| *named == code)
                    .map_or("?", |(text, _)| text),
            ),
        }
        name
    }

    /// Keys to try for this key, most specific first.
    ///
    /// A binding without a modifier also answers the key with extra ones, as
    /// Control-Enter submits; Control is kept before Alt, and a character
    /// never loses its last modifier, so Alt-q still types `q`.
    fn candidates(self) -> impl Iterator<Item = Self> {
        let control = KeyModifiers::CONTROL;
        let alt = KeyModifiers::ALT;
        let shift = KeyModifiers::SHIFT;
        let order = [
            control | alt | shift,
            control | alt,
            control | shift,
            control,
            alt | shift,
            alt,
            shift,
            KeyModifiers::NONE,
        ];
        let character = matches!(self.code, KeyCode::Char(_));
        order.into_iter().filter_map(move |mods| {
            let keeps = if !self.mods.contains(mods) {
                false
            } else if character && self.mods.contains(control) {
                mods.contains(control)
            } else if character && self.mods.contains(alt) {
                mods.contains(alt)
            } else {
                true
            };
            keeps.then_some(Self {
                code: self.code,
                mods,
            })
        })
    }
}

/// Named keys other than characters and function keys.
const NAMED: &[(&str, KeyCode)] = &[
    ("enter", KeyCode::Enter),
    ("tab", KeyCode::Tab),
    ("tab", KeyCode::BackTab),
    ("esc", KeyCode::Esc),
    ("backspace", KeyCode::Backspace),
    ("delete", KeyCode::Delete),
    ("up", KeyCode::Up),
    ("down", KeyCode::Down),
    ("left", KeyCode::Left),
    ("right", KeyCode::Right),
    ("home", KeyCode::Home),
    ("end", KeyCode::End),
    ("pageup", KeyCode::PageUp),
    ("pagedown", KeyCode::PageDown),
];

/// Reads a key name such as `ctrl+j`, `alt+enter` or `shift+tab`.
///
/// # Errors
///
/// Returns a message for a name that is not lower case, names no key, or
/// shifts something other than a letter or Tab.
pub fn parse_key(name: &str) -> Result<Key, String> {
    let unreadable = || format!("`{name}` is not a key name");
    if name.chars().any(char::is_uppercase) {
        return Err(unreadable());
    }
    let mut mods = KeyModifiers::NONE;
    let mut rest = name;
    loop {
        if let Some(after) = rest.strip_prefix("ctrl+").filter(|after| !after.is_empty()) {
            mods.insert(KeyModifiers::CONTROL);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("alt+").filter(|after| !after.is_empty()) {
            mods.insert(KeyModifiers::ALT);
            rest = after;
        } else if let Some(after) = rest
            .strip_prefix("shift+")
            .filter(|after| !after.is_empty())
        {
            mods.insert(KeyModifiers::SHIFT);
            rest = after;
        } else {
            break;
        }
    }
    let mut chars = rest.chars();
    let code = match (chars.next(), chars.next()) {
        (Some(c), None) => KeyCode::Char(c),
        _ if rest == "space" => KeyCode::Char(' '),
        _ => {
            if let Some(n) = rest
                .strip_prefix('f')
                .and_then(|digits| digits.parse::<u8>().ok())
                .filter(|n| (1..=12).contains(n))
                .filter(|_| !rest.starts_with("f0"))
            {
                KeyCode::F(n)
            } else {
                NAMED
                    .iter()
                    .find(|(text, code)| *text == rest && *code != KeyCode::BackTab)
                    .map(|(_, code)| *code)
                    .ok_or_else(unreadable)?
            }
        }
    };
    let code = if mods.contains(KeyModifiers::SHIFT) {
        match code {
            KeyCode::Tab => {
                mods.remove(KeyModifiers::SHIFT);
                KeyCode::BackTab
            }
            KeyCode::Char(c) if c.is_ascii_lowercase() => {
                mods.remove(KeyModifiers::SHIFT);
                KeyCode::Char(c.to_ascii_uppercase())
            }
            KeyCode::Char(_) => return Err(unreadable()),
            code => code,
        }
    } else {
        code
    };
    Ok(Key { code, mods })
}

/// Which action each key means in each context.
#[derive(Debug, Clone)]
pub struct Keymap {
    map: HashMap<(Context, Key), &'static str>,
    keys: HashMap<&'static str, Vec<Key>>,
}

impl Keymap {
    /// The keys of [`ACTIONS`] as written there.
    #[must_use]
    pub fn defaults() -> Self {
        Self::with_overrides(&SortedMap::new()).unwrap_or_else(|_| Self {
            map: HashMap::new(),
            keys: HashMap::new(),
        })
    }

    /// Builds the keymap with each named action's keys replaced by its list.
    ///
    /// # Errors
    ///
    /// Returns a message naming an unknown action, an unreadable key, a key
    /// bound to two actions in one context, or a reserved key.
    pub fn with_overrides(overrides: &SortedMap<String, Vec<String>>) -> Result<Self, String> {
        if let Some(id) = overrides
            .keys()
            .find(|id| !ACTIONS.iter().any(|action| action.id == id.as_str()))
        {
            return Err(format!("unknown action `{id}`"));
        }
        if overrides.contains_key("submit") {
            return Err("`submit` cannot be rebound".to_owned());
        }
        let reserved = Key {
            code: KeyCode::Char('c'),
            mods: KeyModifiers::CONTROL,
        };
        let mut keymap = Self {
            map: HashMap::new(),
            keys: HashMap::new(),
        };
        for info in ACTIONS {
            let names: Vec<&str> = overrides.get(info.id).map_or_else(
                || info.defaults.to_vec(),
                |names| names.iter().map(String::as_str).collect(),
            );
            let mut bound = Vec::new();
            for name in names {
                let key = parse_key(name)
                    .map_err(|_| format!("cannot read key `{name}` for `{}`", info.id))?;
                if key == reserved {
                    return Err("ctrl+c cannot be bound".to_owned());
                }
                if bound.contains(&key) {
                    continue;
                }
                keymap.check(info, key)?;
                keymap.map.insert((info.context, key), info.id);
                bound.push(key);
            }
            keymap.keys.insert(info.id, bound);
        }
        Ok(keymap)
    }

    /// Refuses a key another action already holds where both would be read.
    fn check(&self, info: &ActionInfo, key: Key) -> Result<(), String> {
        let shared = match info.context {
            Context::Editor => Some(Context::Turn),
            Context::Turn => Some(Context::Editor),
            _ => None,
        };
        let taken = |context: Context| self.map.get(&(context, key)).copied();
        let clash = taken(info.context).or_else(|| {
            shared.and_then(taken).filter(|other| {
                let name = key.name();
                !SHARED.iter().any(|(shared_key, turn, editor)| {
                    *shared_key == name
                        && ((info.id == *turn && other == editor)
                            || (info.id == *editor && other == turn))
                })
            })
        });
        match clash {
            Some(other) => Err(format!(
                "`{}` is bound to both `{other}` and `{}` in the {} keys",
                key.name(),
                info.id,
                info.context.as_str()
            )),
            None => Ok(()),
        }
    }

    /// Whether exactly this key, with its modifiers, has an action in a context.
    #[must_use]
    pub fn names(&self, context: Context, key: &KeyEvent) -> bool {
        let key = Key::from_event(key);
        [Some(context), context.fallback()]
            .into_iter()
            .flatten()
            .any(|context| self.map.contains_key(&(context, key)))
    }

    /// Returns the action a key means in a context, if any.
    #[must_use]
    pub fn action(&self, context: Context, key: &KeyEvent) -> Option<&'static str> {
        let contexts = [Some(context), context.fallback()];
        Key::from_event(key).candidates().find_map(|candidate| {
            contexts
                .iter()
                .flatten()
                .find_map(|context| self.map.get(&(*context, candidate)).copied())
        })
    }

    /// Returns the names of the keys bound to an action, in the order given.
    #[must_use]
    pub fn keys(&self, id: &str) -> Vec<String> {
        self.keys
            .get(id)
            .map(|keys| keys.iter().map(Key::name).collect())
            .unwrap_or_default()
    }
}

impl Default for Keymap {
    fn default() -> Self {
        Self::defaults()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_of_keys_has_every_action_once_and_begins_with_what_is_needed_first() {
        let keymap = Keymap::defaults();
        let text = help_text(&keymap);
        let rows: Vec<&str> = text.lines().collect();
        assert_eq!(rows[0], KEYS_HEADING);
        assert!(rows[1].trim_start().starts_with("esc "), "{text}");
        assert!(rows[1].contains("stop the running turn"), "{text}");
        for info in ACTIONS {
            for key in &keymap.keys(info.id) {
                assert!(text.contains(&shown(key)), "{}: {text}", info.id);
            }
            assert_eq!(text.matches(info.summary).count(), 1, "{}: {text}", info.id);
        }
        // Written as the row above the prompt has them, one in the first column.
        assert!(
            text.contains("  shift-enter           insert a newline (also ctrl-j, alt-enter)"),
            "{text}"
        );
        assert!(!text.contains("shift+"), "{text}");
        for row in rows.iter().filter(|row| row.starts_with("  ")) {
            assert!(row.get(22..24) == Some("  "), "{row:?} breaks the column");
        }
        assert_eq!(
            cfg!(windows),
            text.contains("Keys Windows Terminal keeps for itself")
        );
        // Rebound keys are what it names.
        let mut file = SortedMap::new();
        file.insert("queue".to_owned(), vec!["ctrl+q".to_owned()]);
        let rebound = Keymap::with_overrides(&file).expect("valid");
        assert!(help_text(&rebound).contains("\n  ctrl-q "), "{text}");
    }

    fn overrides(pairs: &[(&str, &[&str])]) -> SortedMap<String, Vec<String>> {
        pairs
            .iter()
            .map(|(id, keys)| {
                (
                    (*id).to_owned(),
                    keys.iter().map(|key| (*key).to_owned()).collect(),
                )
            })
            .collect()
    }

    fn event(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }

    #[test]
    fn every_default_parses() {
        for info in ACTIONS {
            assert!(!info.summary.is_empty(), "{} has no summary", info.id);
            for name in info.defaults {
                let key = parse_key(name).unwrap_or_else(|err| panic!("{}: {err}", info.id));
                assert_eq!(&key.name(), name, "{} does not round-trip", info.id);
            }
        }
        assert_eq!(
            parse_key("shift+tab"),
            Ok(Key {
                code: KeyCode::BackTab,
                mods: KeyModifiers::NONE
            })
        );
        assert_eq!(
            parse_key("ctrl+j"),
            Ok(Key {
                code: KeyCode::Char('j'),
                mods: KeyModifiers::CONTROL
            })
        );
        assert_eq!(
            parse_key("alt+shift+n").map(|key| key.name()),
            Ok("alt+shift+n".to_owned())
        );
        assert_eq!(parse_key("f12").map(|key| key.code), Ok(KeyCode::F(12)));
        assert_eq!(
            parse_key("space").map(|key| key.code),
            Ok(KeyCode::Char(' '))
        );
        for bad in [
            "Ctrl+J", "ctrl+", "f13", "f0", "hyper+x", "shift+1", "", "N",
        ] {
            assert!(parse_key(bad).is_err(), "{bad} parsed");
        }
    }

    #[test]
    fn the_default_table_has_no_conflicts() {
        let keymap = Keymap::with_overrides(&SortedMap::new()).expect("defaults build");
        let mut ids: Vec<&str> = ACTIONS.iter().map(|info| info.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), ACTIONS.len(), "an id is listed twice");
        for info in ACTIONS {
            assert_eq!(keymap.keys(info.id), info.defaults, "{}", info.id);
        }
        let tab = event(KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(keymap.action(Context::Editor, &tab), Some("complete"));
        assert_eq!(keymap.action(Context::Turn, &tab), Some("queue"));
        let esc = event(KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(keymap.action(Context::Editor, &esc), Some("clear"));
        assert_eq!(keymap.action(Context::Turn, &esc), Some("interrupt"));
        assert_eq!(keymap.action(Context::Viewer, &esc), Some("viewer_close"));
        let control_enter = event(KeyCode::Enter, KeyModifiers::CONTROL);
        assert_eq!(
            keymap.action(Context::Editor, &control_enter),
            Some("submit")
        );
        let alt_q = event(KeyCode::Char('q'), KeyModifiers::ALT);
        assert_eq!(keymap.action(Context::Editor, &alt_q), None);
    }

    #[test]
    fn the_agents_key_is_read_during_a_turn_and_can_move() {
        let keymap = Keymap::defaults();
        let control_x = event(KeyCode::Char('x'), KeyModifiers::CONTROL);
        assert_eq!(keymap.action(Context::Turn, &control_x), Some("agents"));
        assert_eq!(keymap.action(Context::Editor, &control_x), None);
        assert_eq!(keymap.action(Context::Viewer, &control_x), None);
        let moved = Keymap::with_overrides(&overrides(&[("agents", &["alt+a"])])).expect("valid");
        assert_eq!(moved.action(Context::Turn, &control_x), None);
        let alt_a = event(KeyCode::Char('a'), KeyModifiers::ALT);
        assert_eq!(moved.action(Context::Turn, &alt_a), Some("agents"));
        // The draft keys share the turn's, so an editor key cannot take it.
        assert_eq!(
            Keymap::with_overrides(&overrides(&[("yank", &["ctrl+x"])])).err(),
            Some("`ctrl+x` is bound to both `agents` and `yank` in the editor keys".to_owned())
        );
    }

    #[test]
    fn an_override_replaces_defaults() {
        let keymap = Keymap::with_overrides(&overrides(&[
            ("queue", &["ctrl+q"]),
            ("newline", &["ctrl+j"]),
        ]))
        .expect("valid");
        assert_eq!(keymap.keys("queue"), ["ctrl+q"]);
        assert_eq!(keymap.keys("newline"), ["ctrl+j"]);
        let tab = event(KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(keymap.action(Context::Turn, &tab), Some("complete"));
        let control_q = event(KeyCode::Char('q'), KeyModifiers::CONTROL);
        assert_eq!(keymap.action(Context::Turn, &control_q), Some("queue"));
        let shift_enter = event(KeyCode::Enter, KeyModifiers::SHIFT);
        assert_eq!(keymap.action(Context::Editor, &shift_enter), Some("submit"));

        let unbound = Keymap::with_overrides(&overrides(&[("queue", &[])])).expect("valid");
        assert!(unbound.keys("queue").is_empty());
        assert_eq!(unbound.action(Context::Turn, &tab), Some("complete"));
        assert!(Keymap::with_overrides(&overrides(&[("newline", &["ctrl+enter"])])).is_ok());
        assert_eq!(
            Keymap::with_overrides(&overrides(&[("bogus", &["x"])])).err(),
            Some("unknown action `bogus`".to_owned())
        );
        assert_eq!(
            Keymap::with_overrides(&overrides(&[("newline", &["Ctrl+J"])])).err(),
            Some("cannot read key `Ctrl+J` for `newline`".to_owned())
        );
    }

    #[test]
    fn a_conflict_names_both_actions() {
        assert_eq!(
            Keymap::with_overrides(&overrides(&[("transcript", &["ctrl+r"])])).err(),
            Some(
                "`ctrl+r` is bound to both `history_search` and `transcript` in the editor keys"
                    .to_owned()
            )
        );
        assert_eq!(
            Keymap::with_overrides(&overrides(&[("queue", &["ctrl+g"])])).err(),
            Some(
                "`ctrl+g` is bound to both `queue` and `external_editor` in the editor keys"
                    .to_owned()
            )
        );
        let moved = overrides(&[("transcript", &["ctrl+r"]), ("history_search", &["ctrl+s"])]);
        assert!(Keymap::with_overrides(&moved).is_ok());
    }

    #[test]
    fn submit_and_ctrl_c_are_reserved() {
        assert_eq!(
            Keymap::with_overrides(&overrides(&[("submit", &["ctrl+s"])])).err(),
            Some("`submit` cannot be rebound".to_owned())
        );
        assert_eq!(
            Keymap::with_overrides(&overrides(&[("clear", &["ctrl+c"])])).err(),
            Some("ctrl+c cannot be bound".to_owned())
        );
    }
}

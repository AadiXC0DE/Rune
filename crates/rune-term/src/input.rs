//! Reading keys from a terminal.
//!
//! A line editor needs each keystroke as it arrives, not each line once the
//! terminal decides it is finished. That requires the terminal to stop
//! collecting input itself and to stop echoing it, which is what this module
//! arranges and, more importantly, undoes.
//!
//! Echo being off is what makes a visible cursor possible: with the terminal
//! echoing, every key appears twice and the cursor is wherever the terminal left
//! it rather than where the editor thinks it is.

use std::io::IsTerminal;
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::editor::Composer;
use crate::keys::{ACTIONS, Context, Keymap};
use crate::probe::Tri;

/// Columns of the prompt marker until the session reports its layout.
const DEFAULT_PROMPT_WIDTH: usize = 2;

/// Terminal columns until the session reports its layout.
const DEFAULT_WIDTH: usize = 80;

/// How long a blocking key read waits before checking for a redraw request.
const REDRAW_POLL: Duration = Duration::from_millis(100);

/// The longest gap between two keys of a paste that arrives as keystrokes.
const BURST_GAP: Duration = Duration::from_millis(8);

/// Keys that arrive this close together before they count as a paste.
const BURST_MIN: usize = 3;

/// How long after a paste's last key an Enter still inserts a line break.
const BURST_ENTER_GRACE: Duration = Duration::from_millis(120);

/// How long without a key ends a paste that arrives as keystrokes.
#[cfg(windows)]
const BURST_IDLE: Duration = Duration::from_millis(60);
#[cfg(not(windows))]
const BURST_IDLE: Duration = Duration::from_millis(8);

/// How long a paste may pause, on a busy machine, and still go on where it was.
const BURST_PAUSE: Duration = Duration::from_secs(1);

/// How long nobody looks for keys before those that waited say nothing about how
/// fast they came: somebody may have typed them one by one.
const AWAY: Duration = Duration::from_millis(50);

/// How an event came, which is how typed keys are told from pasted ones.
#[derive(Clone, Copy, Debug, Default)]
struct Arrival {
    /// It was already waiting when the read began.
    queued: bool,
    /// Nobody had looked for it for longer than [`AWAY`].
    away: bool,
    /// Nothing but more Enters came behind it.
    last: bool,
}

/// How long a paste that arrives as keystrokes is read before it is drawn. To
/// draw after each key makes a long one take half a minute.
const BURST_DRAWN: Duration = Duration::from_millis(100);

/// Tracks keys that arrive faster than anyone types, which is how a paste
/// looks on a terminal that does not bracket it.
#[derive(Clone, Copy, Debug, Default)]
struct Burst {
    /// When the last key of the current run arrived.
    last: Option<Instant>,
    /// Keys in the current run.
    run: usize,
    /// Caret position where the current run began.
    start_char: usize,
    /// Until when Enter and Tab are taken as pasted text.
    active_until: Option<Instant>,
    /// Where the text of the paste before began and ended, and when.
    ended: Option<(usize, usize, Instant)>,
    /// Whether the last key was an Enter that came too soon after a paste to be told
    /// from it, and too late to be surely of it.
    doubtful: bool,
    /// Whether the last key was an Enter, which a line feed right behind it completes.
    returned: bool,
    /// Whether the keys of the current run waited while nobody looked, and are one line
    /// so far: they may be typed as well as pasted.
    waited: bool,
}

impl Burst {
    /// Returns whether the current run is long enough to be a paste.
    const fn active(&self) -> bool {
        self.run >= BURST_MIN
    }

    /// Whether the current run, however short, goes on with the paste before it.
    fn goes_on(&self) -> bool {
        self.run > 0
            && self
                .ended
                .is_some_and(|(start, _, _)| start == self.start_char)
    }

    /// Whether something is to be done once no more keys come.
    fn is_open(&self) -> bool {
        self.active() || self.goes_on()
    }
}

/// The image files a paste names, with their sizes, when every word of it is
/// one: a dropped path as terminals write it (`my\\ shot.png`, quoted, or a
/// `file://` URL). Anything else is text.
///
/// On Windows a backslash separates path parts, so it is kept as written and
/// only quotes group a path that has spaces.
#[must_use]
pub fn image_paths(text: &str) -> Option<Vec<(std::path::PathBuf, u64)>> {
    let text = text.trim();
    if text.is_empty() || text.contains('\n') {
        return None;
    }
    let backslash_escapes = !cfg!(windows);
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote: Option<char> = None;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match (quote, ch) {
            (None, '\\') if backslash_escapes => {
                if let Some(next) = chars.next() {
                    word.push(next);
                }
            }
            (None, '\'' | '"') => quote = Some(ch),
            (Some(open), _) if ch == open => quote = None,
            (None, ' ') => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            _ => word.push(ch),
        }
    }
    if quote.is_some() {
        return None;
    }
    if !word.is_empty() {
        words.push(word);
    }
    let mut found = Vec::new();
    for word in words {
        let path = word
            .strip_prefix("file://")
            .map_or_else(|| word.clone(), |rest| rest.replace("%20", " "));
        let path = std::path::PathBuf::from(without_url_slash(&path));
        let image = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                matches!(
                    extension.to_ascii_lowercase().as_str(),
                    "png" | "jpg" | "jpeg" | "gif" | "webp"
                )
            });
        let meta = std::fs::metadata(&path)
            .ok()
            .filter(std::fs::Metadata::is_file)?;
        if !image {
            return None;
        }
        found.push((path, meta.len()));
    }
    (!found.is_empty()).then_some(found)
}

/// Drops the slash a `file:///C:/a.png` URL puts before a Windows drive.
fn without_url_slash(path: &str) -> &str {
    let bytes = path.as_bytes();
    let drive = cfg!(windows)
        && bytes.first() == Some(&b'/')
        && bytes.get(1).is_some_and(u8::is_ascii_alphabetic)
        && bytes.get(2) == Some(&b':');
    if drive {
        path.strip_prefix('/').unwrap_or(path)
    } else {
        path
    }
}

/// Describes the bindings used by this reader and the session's input modes.
/// Line input leaves editing to the terminal instead of the Rune composer.
/// The rebindable keys come from the action table and the keymap in use.
#[must_use]
pub fn render_bindings_help(active: bool, keymap: &Keymap) -> String {
    if !active {
        return "Input: terminal line mode\nEnter submits one line; end of input leaves the session.\nComposer shortcuts, menus, and live steering require interactive key input."
            .to_owned();
    }
    let rows = |contexts: &[Context]| {
        ACTIONS
            .iter()
            .filter(|info| contexts.contains(&info.context))
            .map(|info| {
                let keys: Vec<String> = keymap
                    .keys(info.id)
                    .iter()
                    .map(|name| key_label(name))
                    .collect();
                let keys = if keys.is_empty() {
                    "(none)".to_owned()
                } else {
                    keys.join(" / ")
                };
                format!("  {keys:<32} {}  ({})", info.summary, info.id)
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    format!(
        "Keyboard bindings (interactive key input)
Actions are rebound by id in keys.toml; `rune keys` lists them.

Composer:
{}
  Left / Right  move by one grapheme, including across newlines
  Up / Down     move between rows of a long or multiline draft
  Backspace     delete the grapheme before the caret
  Delete        delete the grapheme at the caret
  Ctrl-D        delete at the caret; empty idle draft leaves the session
  Alt-T         cycle how reasoning is shown

While a turn runs (composer keys also apply):
{}

Idle prompt and menus:
  Up / Down     recall prompts from the first / last draft row;
                select a menu row when a menu is open
  Enter         accept an incomplete command; run a complete command
  Tab / Enter   accept a path, model, or history selection
                Ctrl-R again in history search switches to all workspaces
  Esc / Ctrl-C / Ctrl-D  cancel model/history menus (Ctrl-D: empty query)
                cancelling preserves the draft and caret
  Esc           close a path menu first; otherwise clear the idle draft

Permission and question menus:
{}
  Up / Down     select an option without editing the draft
  Enter         confirm the selected option
  Esc           cancel the turn at a question; at a permission it denies
  Ctrl-C / Ctrl-D  cancel the turn, preserving the draft and caret

Interrupting:
  Esc           with an empty draft, stop the running turn now;
                with text, press twice within {} ms
  Ctrl-C        clear the draft (Up brings it back); with an empty
                draft, stop the turn, or press twice to leave when idle

Transcript:
{}
  Up / Down / k / j  scroll one row
  PageUp / PageDown  scroll one page
  Home / End    jump to the beginning / end; the end follows new output
  g / G         the same as Home / End
  Enter         run a search while one is typed
  Tab / Shift-Tab  select the next / previous entry
  Space         collapse or expand the selected entry
  Ctrl-C        close and restore the draft and caret

Paste:
  Bracketed paste inserts at the caret without submitting or completing.
  Newlines and tabs stay in the draft; CR/CRLF become LF; other controls
  are removed. Terminals without bracketed paste send ordinary keys.{}",
        rows(&[Context::Editor]),
        rows(&[Context::Turn]),
        rows(&[Context::Approval]),
        crate::shell::ESCAPE_CANCEL_WINDOW.as_millis(),
        rows(&[Context::Viewer]),
        WINDOWS_QUIRKS,
    )
}

/// What Windows Terminal does with keys Rune also uses.
#[cfg(windows)]
const WINDOWS_QUIRKS: &str = "

Windows Terminal:
  alt-enter  Windows Terminal uses it for full screen; unbind it there or use ctrl-g
  ctrl-v     Windows Terminal pastes with it; alt-v attaches a clipboard image";

#[cfg(not(windows))]
const WINDOWS_QUIRKS: &str = "";

/// Spells a key file name the way help writes keys: `ctrl+r` is `Ctrl-R`.
fn key_label(name: &str) -> String {
    let parts: Vec<&str> = name.split('+').collect();
    let parts = if name.ends_with("++") || name == "+" {
        let mut parts: Vec<&str> = name.trim_end_matches('+').split('+').collect();
        parts.retain(|part| !part.is_empty());
        parts.push("+");
        parts
    } else {
        parts
    };
    parts
        .iter()
        .map(|part| match *part {
            "pageup" => "PageUp".to_owned(),
            "pagedown" => "PageDown".to_owned(),
            part => {
                let mut chars = part.chars();
                chars.next().map_or_else(String::new, |first| {
                    first.to_uppercase().chain(chars).collect()
                })
            }
        })
        .collect::<Vec<_>>()
        .join("-")
}

/// What a key asks the session to do.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum KeyAction {
    /// Nothing changed that the caller needs to act on.
    Ignored,
    /// The line was submitted.
    Submit,
    /// The user asked to leave.
    Interrupt,
    /// The user asked to cancel what is running.
    ///
    /// Control-C. It clears a partly typed line first, because that is what the
    /// key does in every other shell, and only then reaches the work.
    Cancel,
    /// The user pressed Escape.
    ///
    /// Kept apart from [`KeyAction::Cancel`] because the two carry different
    /// gestures: Escape is also the key that clears a line, so cancelling on a
    /// single press would make a stray Escape stop the work the user was about
    /// to steer.
    Escape,
    /// The user moved the selection up.
    Up,
    /// The user moved the selection down.
    Down,
    /// The user asked to complete what is being typed.
    Complete,
    /// Open the full transcript without editing the composer.
    Transcript,
    /// Edit the draft in the configured external editor.
    ExternalEditor,
    /// Search recorded prompts without submitting the composer.
    HistorySearch,
    /// Pause the process, as the terminal's suspend key does.
    Suspend,
    /// Cycle how reasoning is shown: collapsed, tail, full.
    CycleReasoning,
    /// Move to the next permission mode: ask, auto, then plan.
    ModeCycle,
    /// Take the newest message waiting for a turn back into the draft.
    PullQueued,
    /// Hold the draft as a new turn that starts once the running one ends.
    Queue,
    /// Show or hide the plan pinned above the prompt.
    TogglePlan,
    /// Move the effort to the next level the model accepts.
    EffortCycle,
    /// Switch to the next model in the cycle list.
    ModelCycle,
    /// Show the key overlay.
    Help,
    /// Attach the image on the clipboard.
    PasteImage,
    /// Replace the paste chip at the caret with its text.
    ExpandChip,
    /// List the running subagents.
    Agents,
}

/// A key read while a one-key answer is awaited.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ChoiceKey {
    /// A key bound to an approval action in the approval keys.
    Bound(&'static str),
    /// A character typed without Control or Alt.
    Char(char),
    /// Any other key, as the action it maps to.
    Action(KeyAction),
}

/// Navigation while the transcript owns the terminal.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TranscriptAction {
    /// Leave the viewer and restore the draft; while typing a search, leave
    /// the search.
    Close,
    /// Scroll one row up.
    Up,
    /// Scroll one row down.
    Down,
    /// Scroll one page up.
    PageUp,
    /// Scroll one page down.
    PageDown,
    /// Jump to the beginning.
    Top,
    /// Jump to the end and follow new rows.
    Bottom,
    /// Select the next collapsible entry.
    NextTool,
    /// Select the previous collapsible entry.
    PreviousTool,
    /// Collapse or expand the selected entry.
    ToggleTool,
    /// Start typing a search.
    Search,
    /// Jump to the next match.
    NextMatch,
    /// Jump to the previous match.
    PreviousMatch,
    /// Expand or collapse the selected entry, choosing one when none is.
    Expand,
    /// Expand every entry, or collapse them all when all are expanded.
    ExpandAll,
    /// Hand the whole transcript to a pager.
    Pager,
    /// A plain character no action holds.
    Char(char),
    /// Backspace.
    Backspace,
    /// Enter.
    Enter,
    /// Text pasted where text is typed; [`KeyReader::take_pasted`] has it.
    Pasted,
    /// Ignore editing, paste, and non-input events.
    Ignored,
}

/// Maps viewer input without touching a composer or its editing history.
#[must_use]
pub fn transcript_event(keymap: &Keymap, event: &Event) -> TranscriptAction {
    let Event::Key(key) = event else {
        return TranscriptAction::Ignored;
    };
    if key.kind == KeyEventKind::Release {
        return TranscriptAction::Ignored;
    }
    let bound = match keymap.action(Context::Viewer, key) {
        Some("viewer_close") => Some(TranscriptAction::Close),
        Some("viewer_search") => Some(TranscriptAction::Search),
        Some("viewer_next") => Some(TranscriptAction::NextMatch),
        Some("viewer_previous") => Some(TranscriptAction::PreviousMatch),
        Some("viewer_expand") => Some(TranscriptAction::Expand),
        Some("viewer_expand_all") => Some(TranscriptAction::ExpandAll),
        Some("viewer_pager") => Some(TranscriptAction::Pager),
        _ => None,
    };
    if let Some(action) = bound {
        return action;
    }
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    let plain = !key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
    match key.code {
        KeyCode::Char('c') if control => TranscriptAction::Close,
        KeyCode::Up => TranscriptAction::Up,
        KeyCode::Down => TranscriptAction::Down,
        KeyCode::PageUp => TranscriptAction::PageUp,
        KeyCode::PageDown => TranscriptAction::PageDown,
        KeyCode::Home => TranscriptAction::Top,
        KeyCode::End => TranscriptAction::Bottom,
        KeyCode::Tab if !control => TranscriptAction::NextTool,
        KeyCode::BackTab if !control => TranscriptAction::PreviousTool,
        KeyCode::Enter => TranscriptAction::Enter,
        KeyCode::Backspace => TranscriptAction::Backspace,
        KeyCode::Char(c) if plain => match c {
            'k' => TranscriptAction::Up,
            'j' => TranscriptAction::Down,
            'g' => TranscriptAction::Top,
            'G' => TranscriptAction::Bottom,
            ' ' => TranscriptAction::ToggleTool,
            c => TranscriptAction::Char(c),
        },
        _ => TranscriptAction::Ignored,
    }
}

/// Maps input while a viewer search is typed: every plain character is text.
#[must_use]
pub fn search_event(keymap: &Keymap, event: &Event) -> TranscriptAction {
    let Event::Key(key) = event else {
        return if matches!(event, Event::Paste(_)) {
            TranscriptAction::Pasted
        } else {
            TranscriptAction::Ignored
        };
    };
    if key.kind == KeyEventKind::Release {
        return TranscriptAction::Ignored;
    }
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    let plain = !key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
    match key.code {
        KeyCode::Esc => TranscriptAction::Close,
        KeyCode::Char('c') if control => TranscriptAction::Close,
        KeyCode::Enter => TranscriptAction::Enter,
        KeyCode::Backspace => TranscriptAction::Backspace,
        KeyCode::Char(c) if plain => TranscriptAction::Char(c),
        _ if keymap.action(Context::Viewer, key) == Some("viewer_close") => TranscriptAction::Close,
        _ => TranscriptAction::Ignored,
    }
}

/// Reads keys and drives a composer.
///
/// Restores the terminal on drop, including when the process is unwinding, so a
/// session that ends for any reason does not leave the terminal without echo.
#[derive(Debug)]
pub struct KeyReader {
    composer: Composer,
    active: bool,
    prompt_width: usize,
    width: usize,
    menu_open: bool,
    focus: Tri,
    keymap: Keymap,
    context: Context,
    burst_enabled: bool,
    /// Whether pasted image paths become attachments.
    images_allowed: bool,
    /// Whether an image paste was refused since the session last asked.
    image_refused: bool,
    /// Whether the plain side arrows are reported instead of moving the caret.
    side_keys: bool,
    /// The side arrow pressed since the last look, while they are reported.
    side: Option<Side>,
    /// Whether Ctrl-S was pressed since the last look.
    save: bool,
    burst: Burst,
    /// An Escape still to be reported: the second of two read as one.
    escape_owed: bool,
    /// When something was last typed or pasted into the draft.
    typed_at: Option<Instant>,
    /// What a key at the end of a paste asked for, which the next read reports.
    owed: Option<KeyAction>,
    /// The character behind the last key a one-key answer was read from.
    answered_with: Option<char>,
    /// The last text pasted into a search or a comment, as one line.
    pasted: String,
    /// Events read to see what follows another one.
    ahead: std::collections::VecDeque<Event>,
    /// When it was last looked for keys.
    looked: Option<Instant>,
}

/// A plain left or right arrow, for a menu that gives them a meaning.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Side {
    /// The left arrow.
    Left,
    /// The right arrow.
    Right,
}

impl KeyReader {
    /// Puts the terminal into the mode a key reader needs.
    ///
    /// A terminal that cannot report keys keeps the terminal's own line
    /// collection, so a session over a pipe still works rather than hanging.
    ///
    /// Bracketed paste is turned on with raw mode. Without it a paste arrives
    /// as keystrokes, so each line break in it is an Enter that submits the
    /// line so far and each tab asks for a completion.
    #[must_use]
    pub fn new() -> Self {
        let active =
            std::io::stdin().is_terminal() && crossterm::terminal::enable_raw_mode().is_ok();
        if active {
            install_panic_hook();
            crate::modes::install_signal_handlers();
            // A terminal that cannot bracket a paste delivers it as keystrokes,
            // which still works, so a failure is ignored.
            let _ = crossterm::ExecutableCommand::execute(
                &mut std::io::stdout(),
                crossterm::event::EnableBracketedPaste,
            );
            crate::modes::mark(|modes| {
                modes.raw = true;
                modes.bracketed_paste = true;
            });
        }
        Self {
            composer: Composer::new(),
            active,
            prompt_width: DEFAULT_PROMPT_WIDTH,
            width: DEFAULT_WIDTH,
            menu_open: false,
            focus: Tri::Unknown,
            keymap: Keymap::defaults(),
            context: Context::Menu,
            // Bracketed paste covers other terminals. A program that types does it
            // quickly too, and says with the variable that this is no paste.
            burst_enabled: match std::env::var_os("RUNE_PASTE_BURST") {
                Some(value) if value == "0" => false,
                Some(value) if value == "1" => true,
                _ => cfg!(windows),
            },
            images_allowed: true,
            image_refused: false,
            side_keys: false,
            side: None,
            save: false,
            burst: Burst::default(),
            escape_owed: false,
            typed_at: None,
            owed: None,
            answered_with: None,
            pasted: String::new(),
            ahead: std::collections::VecDeque::new(),
            looked: None,
        }
    }

    /// Keeps canonical line input without enabling raw mode or terminal escapes.
    #[must_use]
    pub fn line_mode() -> Self {
        Self {
            composer: Composer::new(),
            active: false,
            prompt_width: DEFAULT_PROMPT_WIDTH,
            width: DEFAULT_WIDTH,
            menu_open: false,
            focus: Tri::Unknown,
            keymap: Keymap::defaults(),
            context: Context::Menu,
            burst_enabled: false,
            images_allowed: true,
            image_refused: false,
            side_keys: false,
            side: None,
            save: false,
            burst: Burst::default(),
            escape_owed: false,
            typed_at: None,
            owed: None,
            answered_with: None,
            pasted: String::new(),
            ahead: std::collections::VecDeque::new(),
            looked: None,
        }
    }

    /// Records how the draft is drawn, so Up and Down move by drawn rows.
    pub const fn set_layout(&mut self, prompt_width: usize, width: usize) {
        self.prompt_width = prompt_width;
        self.width = width;
    }

    /// Records whether a menu under the draft takes the vertical arrows.
    pub const fn set_menu_open(&mut self, open: bool) {
        self.menu_open = open;
    }

    /// Replaces the keys every action answers to.
    pub fn set_keymap(&mut self, keymap: Keymap) {
        self.keymap = keymap;
    }

    /// Returns the keys every action answers to.
    #[must_use]
    pub const fn keymap(&self) -> &Keymap {
        &self.keymap
    }

    /// Records where keys are being read, which decides what a key means.
    ///
    /// A reader starts in [`Context::Menu`]; the session names the idle
    /// prompt and the running turn around the reads it makes there.
    pub const fn set_context(&mut self, context: Context) {
        self.context = context;
    }

    /// Returns whether the terminal window has focus, as its last focus report
    /// said: [`Tri::Unknown`] until one arrives.
    #[must_use]
    pub const fn focus(&self) -> Tri {
        self.focus
    }

    /// Returns whether keys are being read directly.
    #[must_use]
    pub const fn is_active(&self) -> bool {
        self.active
    }

    /// Returns the line being edited, as drawn: a paste chip shows as its
    /// marker.
    #[must_use]
    pub fn line(&self) -> &str {
        self.composer.text()
    }

    /// Whether the last key was an Enter that a person may have pressed, and that was
    /// taken for the end of a line of the paste before it. Whoever pressed it has to be
    /// told, since nothing was sent.
    #[must_use]
    pub const fn took_enter_for_paste(&self) -> bool {
        self.burst.doubtful
    }

    /// Returns the line with every paste chip replaced by its text, which
    /// is what a submitted or queued draft sends.
    #[must_use]
    pub fn expanded_line(&self) -> String {
        self.composer.expanded()
    }

    /// Puts an image chip at the caret.
    pub fn attach_image(&mut self, path: std::path::PathBuf, bytes: u64) {
        self.composer.attach_image(path, bytes);
    }

    /// The draft's image files, in order, with their sizes and markers.
    #[must_use]
    pub fn images(&self) -> Vec<(std::path::PathBuf, u64, String)> {
        self.composer.images()
    }

    /// Removes one image chip by its marker.
    pub fn remove_image(&mut self, marker: &str) -> bool {
        self.composer.remove_marker(marker)
    }

    /// Says whether pasted image paths may become attachments: false while
    /// the model does not accept images.
    pub const fn set_images_allowed(&mut self, allowed: bool) {
        self.images_allowed = allowed;
    }

    /// Returns true once after an image paste was refused.
    pub const fn take_image_refusal(&mut self) -> bool {
        let refused = self.image_refused;
        self.image_refused = false;
        refused
    }

    /// Says whether the plain side arrows belong to an open menu. While they
    /// do they leave the caret alone, and [`Self::take_side`] tells which was
    /// pressed.
    pub const fn set_side_keys(&mut self, on: bool) {
        self.side_keys = on;
        self.side = None;
    }

    /// Returns the side arrow pressed since the last call, once.
    pub const fn take_side(&mut self) -> Option<Side> {
        self.side.take()
    }

    /// Returns whether Ctrl-S was pressed since the last call, once. Only a question
    /// that offers it asks.
    pub const fn take_save(&mut self) -> bool {
        let save = self.save;
        self.save = false;
        save
    }

    /// Replaces the paste chip at or before the caret with its text, as one
    /// undoable edit. Returns whether there was one.
    pub fn expand_chip_at_caret(&mut self) -> bool {
        self.composer.expand_chip_at_caret()
    }

    /// Returns whether the caret touches a paste chip.
    #[must_use]
    pub fn caret_on_chip(&self) -> bool {
        self.composer.caret_on_chip()
    }

    /// Returns the displayed prefix width, counting each newline and tab as
    /// one column. A multiline renderer resolves it into the caret's row and
    /// column within that row.
    #[must_use]
    pub fn column(&self) -> usize {
        self.composer.cursor_column()
    }

    /// Returns the byte offset of the caret in the draft.
    #[must_use]
    pub fn cursor_byte(&self) -> usize {
        self.line()
            .char_indices()
            .nth(self.composer.cursor())
            .map_or(self.line().len(), |(offset, _)| offset)
    }

    /// Replaces a completed token as one undoable edit, preserving its suffix.
    pub fn complete_path(&mut self, range: std::ops::Range<usize>, replacement: &str) {
        self.composer.replace_range(range, replacement);
    }

    /// Inserts text typed before the reader started at the caret, as one
    /// undoable edit.
    pub fn type_ahead(&mut self, text: &str) {
        self.composer.insert(text);
    }

    /// Takes what was typed before the reader started. One line that ends with an
    /// Enter was meant to be sent, so the next read reports it. More than one, or a
    /// paste, stays in the draft, and whoever pressed Enter is told.
    pub fn take_early(&mut self, text: &str, pasted: bool) {
        let line = text.trim_end_matches('\n');
        self.type_ahead(line);
        if line.is_empty() || line.len() == text.len() || pasted {
            return;
        }
        self.burst.doubtful = line.contains('\n');
        self.owed = Some(if self.burst.doubtful {
            KeyAction::Ignored
        } else {
            KeyAction::Submit
        });
    }

    /// Empties the line.
    pub fn clear(&mut self) {
        self.composer.clear();
    }

    /// Clears a line that must not be seen again, not by undoing either.
    pub fn forget(&mut self) {
        self.composer.forget();
    }

    /// Replaces the line with the previous entry of a prompt history.
    ///
    /// The entries are supplied by the caller rather than held here, because
    /// which prompts are worth recalling depends on the session, not on the
    /// line editor. Returns whether the line changed.
    pub fn recall_previous(&mut self, entries: &[String]) -> bool {
        self.composer.history_previous(entries)
    }

    /// Walks back toward the line that was being edited when recall started.
    ///
    /// Returns whether the line changed.
    pub fn recall_next(&mut self, entries: &[String]) -> bool {
        self.composer.history_next(entries)
    }

    /// Puts text on the line, replacing whatever is there.
    pub fn replace(&mut self, text: &str) {
        self.composer.set(text);
    }

    /// Runs a query with a separate composer, then restores the entire draft.
    /// Query edits cannot change the draft's caret, recall, kill, or undo state.
    pub fn with_temporary_line<T>(&mut self, action: impl FnOnce(&mut Self) -> T) -> T {
        let draft = std::mem::take(&mut self.composer);
        let result = action(self);
        self.composer = draft;
        result
    }

    /// Restores a selected prompt as one undoable draft edit.
    pub fn restore_prompt(&mut self, text: &str) {
        self.composer.replace_draft(text);
        self.composer.move_end();
    }

    /// Runs `action` with the terminal in its ordinary line mode, as a child
    /// program would find it, and puts the session's modes back after.
    pub fn with_cooked_terminal<T>(&mut self, action: impl FnOnce() -> T) -> std::io::Result<T> {
        if !self.active {
            return Ok(action());
        }
        let suspension = TerminalSuspension::new()?;
        let result = action();
        suspension.resume()?;
        Ok(result)
    }

    /// Hands the terminal to VISUAL, EDITOR, or vi, then reloads the draft.
    /// Failed edits leave the complete composer untouched.
    pub fn edit_external(&mut self) -> std::io::Result<()> {
        let edited = if self.active {
            let suspension = TerminalSuspension::new()?;
            let result = crate::external_editor::edit(self.line());
            suspension.resume()?;
            result?
        } else {
            crate::external_editor::edit(self.line())?
        };
        let edited = edited.replace("\r\n", "\n").replace('\r', "\n");
        let edited = crate::transcript::sanitize(&edited);
        self.composer.replace_draft(&edited);
        Ok(())
    }

    /// Shows `text` in the user's pager with the terminal handed over, and
    /// takes it back after.
    ///
    /// # Errors
    ///
    /// Returns the error when no pager could be started.
    pub fn page(&self, text: &str) -> std::io::Result<()> {
        if !self.active {
            return crate::external_editor::page(text);
        }
        let suspension = TerminalSuspension::new()?;
        let result = crate::external_editor::page(text);
        suspension.resume()?;
        result
    }

    /// Waits for one key and applies it.
    ///
    /// Blocks until a key arrives, so the caller can render between keystrokes
    /// without polling. A terminal that is not reporting keys returns
    /// [`KeyAction::Ignored`] immediately, and the caller falls back to reading
    /// whole lines.
    pub fn read_key(&mut self) -> KeyAction {
        self.read_key_within(None).unwrap_or(KeyAction::Ignored)
    }

    /// The same for at most `limit`, where there is one: `None` when no key came.
    pub fn read_key_within(&mut self, limit: Option<Duration>) -> Option<KeyAction> {
        let begun = Instant::now();
        if !self.active {
            return Some(KeyAction::Ignored);
        }
        if std::mem::take(&mut self.escape_owed) {
            return Some(self.apply(KeyCode::Esc.into()));
        }
        if let Some(owed) = self.owed.take() {
            return Some(owed);
        }
        // Polled rather than blocking, so a resumed process redraws without
        // waiting for a key.
        loop {
            let came = self.arrival();
            let pair = loop {
                if crate::modes::redraw_pending() {
                    return Some(KeyAction::Ignored);
                }
                let left = limit.map(|limit| limit.saturating_sub(begun.elapsed()));
                let wait = if self.burst.is_open() {
                    BURST_IDLE
                } else {
                    left.map_or(REDRAW_POLL, |left| left.min(REDRAW_POLL))
                };
                match self.poll_event(wait) {
                    Ok(Polled::Nothing) => {}
                    Ok(Polled::Event { two_bytes }) => break two_bytes,
                    Err(_) => break false,
                }
                if self.burst.is_open() {
                    self.end_burst();
                    self.burst.waited = false;
                    return Some(KeyAction::Ignored);
                }
                if left.is_some_and(|left| left <= wait) {
                    self.looked = Some(Instant::now());
                    return None;
                }
            };
            self.note_wait(came);
            let Ok(event) = self.next_event() else {
                return Some(KeyAction::Ignored);
            };
            // Letting go of a key, which a Windows console reports, is none.
            if matches!(&event, Event::Key(key) if key.kind == KeyEventKind::Release) {
                continue;
            }
            let event = self.split_escapes(event, pair);
            let action = self.take_event(event, came).unwrap_or(KeyAction::Ignored);
            if action == KeyAction::Ignored {
                self.read_burst();
            }
            return Some(action);
        }
    }

    /// Reads on while a paste arrives as keystrokes, for at most
    /// [`BURST_DRAWN`]. A key that is no text ends it and is owed.
    fn read_burst(&mut self) {
        let begun = Instant::now();
        while self.burst.active()
            && self.owed.is_none()
            && begun.elapsed() < BURST_DRAWN
            && self.is_waiting(BURST_GAP)
        {
            let Ok(event) = self.next_event() else {
                return;
            };
            let event = self.split_escapes(event, false);
            let came = Arrival {
                queued: true,
                ..Arrival::default()
            };
            self.owed = self
                .take_event(event, came)
                .filter(|action| *action != KeyAction::Ignored);
        }
    }

    /// Returns the next key if one is already waiting, without blocking.
    ///
    /// Used while a turn runs, where the reader cannot afford to wait for a key
    /// that may never come: the turn's own progress still has to be drawn.
    /// Returns `None` when nothing is ready.
    pub fn poll_key(&mut self, timeout: Duration) -> Option<KeyAction> {
        if !self.active {
            return None;
        }
        if std::mem::take(&mut self.escape_owed) {
            return Some(self.apply(KeyCode::Esc.into()));
        }
        if let Some(owed) = self.owed.take() {
            return Some(owed);
        }
        let came = self.arrival();
        let wait = if self.burst.is_open() {
            timeout.min(BURST_IDLE)
        } else {
            timeout
        };
        let Ok(Polled::Event { two_bytes }) = self.poll_event(wait) else {
            self.looked = Some(Instant::now());
            let idle = self
                .burst
                .last
                .is_none_or(|last| last.elapsed() >= BURST_IDLE);
            if self.burst.is_open() && idle {
                self.end_burst();
                self.burst.waited = false;
                return Some(KeyAction::Ignored);
            }
            return None;
        };
        self.note_wait(came);
        let Ok(event) = self.next_event() else {
            return None;
        };
        let event = self.split_escapes(event, two_bytes);
        let action = self.take_event(event, came);
        if action == Some(KeyAction::Ignored) {
            self.read_burst();
        }
        action
    }

    /// Makes two presses of an Escape that stands for two: the second is
    /// reported by the next read. A Windows console names them Alt with Escape.
    fn split_escapes(&mut self, event: Event, two_bytes: bool) -> Event {
        let one = Event::Key(KeyCode::Esc.into());
        self.escape_owed = if cfg!(windows) {
            event == Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::ALT))
        } else {
            two_bytes && event == one
        };
        if self.escape_owed { one } else { event }
    }

    /// Says how the next event came. One that already waits arrived while the last
    /// one was being handled: as part of a paste, unless that took so long that it
    /// may as well have been typed.
    fn arrival(&self) -> Arrival {
        let queued = self.burst_enabled && self.is_waiting(Duration::ZERO);
        Arrival {
            queued,
            away: queued && self.looked.is_none_or(|looked| looked.elapsed() > AWAY),
            last: false,
        }
    }

    /// Whether an event comes within `timeout`.
    fn is_waiting(&self, timeout: Duration) -> bool {
        !self.ahead.is_empty() || crate::events::poll(timeout).unwrap_or(false)
    }

    /// Waits up to `timeout` for an event, unless one was read ahead.
    fn poll_event(&self, timeout: Duration) -> std::io::Result<Polled> {
        if self.ahead.is_empty() {
            poll_event(timeout)
        } else {
            Ok(Polled::Event { two_bytes: false })
        }
    }

    /// Notes that an event was waited for, unless it was there already.
    fn note_wait(&mut self, came: Arrival) {
        if !came.queued {
            self.looked = Some(Instant::now());
        }
    }

    /// The next event: one read ahead, or one of the terminal.
    fn next_event(&mut self) -> std::io::Result<Event> {
        let event = self.ahead.pop_front().map_or_else(read_event, Ok);
        // The last key let go of may come first of what waited, and is not all of it.
        if event.as_ref().is_ok_and(is_pressed) || !self.is_waiting(Duration::ZERO) {
            self.looked = Some(Instant::now());
        }
        event
    }

    /// Applies an event read just now.
    fn take_event(&mut self, event: Event, mut came: Arrival) -> Option<KeyAction> {
        let now = Instant::now();
        // The end of a line that waited: what follows says whether it is of a paste.
        if (came.away || self.burst.waited)
            && self.burst.run.saturating_add(1) >= BURST_MIN
            && matches!(&event, Event::Key(key) if key.modifiers.is_empty()
                && matches!(key.code, KeyCode::Enter | KeyCode::Tab))
        {
            came.last = self.nothing_follows(&event, now);
        }
        self.handle_at(event, now, came)
    }

    /// Whether nothing comes behind the Enter or Tab read at `now`. Somebody who sees
    /// nothing happen presses Enter again, so more of them are the same one.
    fn nothing_follows(&mut self, event: &Event, now: Instant) -> bool {
        let mut read = std::collections::VecDeque::new();
        let last = loop {
            let left = BURST_ENTER_GRACE.saturating_sub(now.elapsed());
            if !self.is_waiting(left) {
                break true;
            }
            let Ok(next) = self.next_event() else {
                break true;
            };
            if matches!(&next, Event::Key(key) if key.kind == KeyEventKind::Release) {
                continue;
            }
            let again = next == *event && *event == Event::Key(KeyCode::Enter.into());
            let pressed = is_pressed(&next);
            read.push_back(next);
            if !again {
                break !pressed;
            }
        };
        if last {
            read.retain(|event| !is_pressed(event));
        }
        read.append(&mut self.ahead);
        self.ahead = read;
        last
    }

    /// Polls a choice without changing the draft, caret, or editing history.
    ///
    /// Used by permission prompts, where typing and pasting must never become
    /// steering input or replace the correction being edited.
    pub fn poll_choice(&mut self, timeout: Duration) -> Option<KeyAction> {
        let draft = std::mem::take(&mut self.composer);
        let action = self.poll_key(timeout);
        self.composer = draft;
        action
    }

    /// Polls a one-key answer without changing the draft: a plain character
    /// is reported as itself, anything else as the action it maps to. Pastes
    /// are ignored, so pasted text never answers.
    pub fn poll_choice_key(&mut self, timeout: Duration) -> Option<ChoiceKey> {
        if !self.active {
            return None;
        }
        if !self.is_waiting(timeout) {
            self.looked = Some(Instant::now());
            return None;
        }
        let event = self.next_event().ok()?;
        self.choice_event(event)
    }

    /// Maps one event the way [`Self::poll_choice_key`] does. In the
    /// approval context a key bound to an approval action is reported by
    /// the action's id, so `keys.toml` can move it.
    pub fn choice_event(&mut self, event: Event) -> Option<ChoiceKey> {
        self.answered_with = None;
        if let Event::Key(key) = &event
            && key.kind != KeyEventKind::Release
        {
            if let KeyCode::Char(ch) = key.code
                && !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            {
                self.answered_with = Some(ch);
            }
            if self.context == Context::Approval
                && let Some(id) = self.keymap.action(Context::Approval, key)
                && ACTIONS
                    .iter()
                    .any(|info| info.id == id && info.context == Context::Approval)
            {
                return Some(ChoiceKey::Bound(id));
            }
            if let KeyCode::Char(ch) = key.code
                && !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            {
                return Some(ChoiceKey::Char(ch));
            }
        }
        if matches!(event, Event::Paste(_)) {
            return None;
        }
        let draft = std::mem::take(&mut self.composer);
        let action = self.handle(event);
        self.composer = draft;
        action.map(ChoiceKey::Action)
    }

    /// When something was last typed or pasted into the draft.
    #[must_use]
    pub const fn typed_at(&self) -> Option<Instant> {
        self.typed_at
    }

    /// Types one character into the draft.
    pub fn type_char(&mut self, ch: char) {
        self.typed_at = Some(Instant::now());
        self.composer.insert(&ch.to_string());
    }

    /// Whether the letter just read as an answer was the start of more text:
    /// waits up to `within` for another character. If one comes both go to the
    /// draft, where whoever types them meant them.
    pub fn answer_was_typing(&mut self, within: Duration) -> bool {
        let Some(first) = self.answered_with.take().filter(|_| self.active) else {
            return false;
        };
        let until = Instant::now().checked_add(within);
        loop {
            let left = until.map_or(Duration::ZERO, |until| {
                until.saturating_duration_since(Instant::now())
            });
            if !self.is_waiting(left) {
                return false;
            }
            let Ok(event) = self.next_event() else {
                return false;
            };
            if let Some(typing) = self.typing_after(first, event) {
                return typing;
            }
        }
    }

    /// What an event after the letter `first` says: more text, an answer that
    /// is over, or nothing yet, as when a key is released.
    fn typing_after(&mut self, first: char, event: Event) -> Option<bool> {
        match &event {
            Event::Key(key) if key.kind == KeyEventKind::Release => None,
            Event::Key(KeyEvent {
                code: KeyCode::Char(next),
                modifiers,
                kind,
                ..
            }) if !modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
                // A key that is held down repeats its letter.
                if *kind == KeyEventKind::Repeat || *next == first {
                    return None;
                }
                self.composer.insert(&first.to_string());
                let context = std::mem::replace(&mut self.context, Context::Turn);
                self.handle(event);
                self.context = context;
                Some(true)
            }
            Event::Key(_) => Some(false),
            _ => {
                self.note_focus(&event);
                None
            }
        }
    }

    /// Reads and drops every event already waiting, so keys typed before a
    /// question appeared cannot answer it.
    pub fn discard_pending(&mut self) {
        if !self.active {
            return;
        }
        self.escape_owed = false;
        while self.is_waiting(Duration::ZERO) {
            match self.next_event() {
                Ok(event) => self.note_focus(&event),
                Err(_) => break,
            }
        }
    }

    /// Polls viewer navigation, leaving the complete composer untouched.
    /// While `typing` a search, characters arrive as text.
    pub fn poll_transcript(&mut self, timeout: Duration, typing: bool) -> Option<TranscriptAction> {
        if self.ahead.is_empty() && !self.active || !self.is_waiting(timeout) {
            return None;
        }
        let event = self.next_event().ok()?;
        self.note_focus(&event);
        if !typing {
            return Some(transcript_event(&self.keymap, &event));
        }
        let action = search_event(&self.keymap, &event);
        if let Event::Paste(text) = &event {
            self.pasted = one_line(text);
        }
        // The Windows console hands a paste on key by key, and what is typed must
        // not end in the middle of it: what followed would be read as commands.
        if cfg!(windows)
            && action == TranscriptAction::Enter
            && self.is_waiting(Duration::ZERO)
            && let Ok(next) = self.next_event()
        {
            let pressed = is_pressed(&next);
            self.ahead.push_front(next);
            if pressed {
                return Some(TranscriptAction::Char(' '));
            }
        }
        Some(action)
    }

    /// Takes the text of the last [`TranscriptAction::Pasted`].
    pub fn take_pasted(&mut self) -> String {
        std::mem::take(&mut self.pasted)
    }

    /// Records a focus report.
    const fn note_focus(&mut self, event: &Event) {
        match event {
            Event::FocusGained => self.focus = Tri::Yes,
            Event::FocusLost => self.focus = Tri::No,
            _ => {}
        }
    }

    /// Applies one terminal event, returning `None` for one that is not input.
    ///
    /// Shared by both ways of reading, so a paste means the same thing whether
    /// it arrives at the prompt or while a turn runs.
    pub fn handle(&mut self, event: Event) -> Option<KeyAction> {
        self.handle_at(event, Instant::now(), Arrival::default())
    }

    /// Applies one event that arrived at `now`, as `came` says.
    fn handle_at(&mut self, event: Event, now: Instant, came: Arrival) -> Option<KeyAction> {
        match event {
            // A release also arrives on some terminals, and acting on it would
            // insert every character twice.
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                self.typed_at = Some(now);
                Some(self.apply_burst(key, now, came))
            }
            Event::Paste(text) => {
                self.typed_at = Some(now);
                self.paste(&text);
                Some(KeyAction::Ignored)
            }
            // A focus report is not input: it is recorded, never typed.
            Event::FocusGained | Event::FocusLost => {
                self.note_focus(&event);
                None
            }
            _ => None,
        }
    }

    /// Inserts pasted text at the cursor, line breaks included.
    ///
    /// A terminal sends a pasted line break as a carriage return, so both
    /// spellings become a newline that stays part of the line. Escapes and
    /// other control characters are dropped, because the line is drawn back to
    /// the terminal and a pasted sequence would act on it.
    pub fn paste(&mut self, text: &str) {
        // A dropped or pasted image file becomes an attachment.
        if let Some(paths) = image_paths(text) {
            if self.images_allowed {
                for (path, bytes) in paths {
                    self.composer.attach_image(path, bytes);
                }
            } else {
                self.image_refused = true;
            }
            return;
        }
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        // A large paste is drawn as a chip; the submitted line is expanded.
        self.composer
            .paste_text(&crate::transcript::sanitize(&text));
    }

    /// Applies one key as though it arrived at `now`, so a test can control
    /// the time that paste burst detection sees.
    pub fn apply_at(&mut self, key: KeyEvent, now: Instant) -> KeyAction {
        self.apply_burst(key, now, Arrival::default())
    }

    /// Applies a key, first taking Enter and Tab as text inside a burst of
    /// keys that arrive faster than anyone types.
    fn apply_burst(&mut self, key: KeyEvent, now: Instant, came: Arrival) -> KeyAction {
        if !self.burst_enabled {
            return self.apply(key);
        }
        let close = came.queued
            || self
                .burst
                .last
                .is_some_and(|last| now.saturating_duration_since(last) <= BURST_GAP);
        let enter = key.code == KeyCode::Enter && key.modifiers.is_empty();
        let returned = std::mem::replace(&mut self.burst.returned, enter);
        let key = if self.is_line_feed(&key, close) {
            if returned && close {
                // The two are one line break.
                self.burst.last = Some(now);
                return KeyAction::Ignored;
            }
            KeyEvent::from(KeyCode::Char('\n'))
        } else {
            key
        };
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let counted = match key.code {
            KeyCode::Char(_) => plain,
            KeyCode::Enter | KeyCode::Tab => key.modifiers.is_empty(),
            _ => false,
        };
        // What waited goes on with a paste that was being read, and is else anything.
        if came.away && !self.is_in_paste(now) {
            self.burst.waited = true;
        }
        if !counted {
            self.end_burst();
            self.burst.last = None;
            self.burst.doubtful = false;
            return self.apply(key);
        }
        if close && self.burst.run > 0 {
            self.burst.run = self.burst.run.saturating_add(1);
        } else {
            self.end_burst();
            self.burst.waited &= close;
            self.burst.run = 1;
            let here = self.composer.cursor();
            self.burst.start_char = match self.burst.ended {
                Some((start, end, at))
                    if end == here && now.saturating_duration_since(at) <= BURST_PAUSE =>
                {
                    start
                }
                _ => here,
            };
        }
        self.burst.last = Some(now);
        self.burst.doubtful = false;
        if self.burst.active() {
            if self.burst.waited && matches!(key.code, KeyCode::Enter | KeyCode::Tab) {
                if came.last {
                    // One line, and its end came last: that is how a message is sent.
                    self.end_burst();
                    self.burst.waited = false;
                    self.burst.doubtful = false;
                    return self.apply(key);
                }
                // More lines than one are a paste.
                self.burst.waited = key.code == KeyCode::Tab;
            }
            // A key right behind one line that waited is pressed by the same hand.
            self.burst.active_until = now
                .checked_add(BURST_ENTER_GRACE)
                .filter(|_| !self.burst.waited);
        }
        // After a pause as well, right behind another key of it.
        let went_on = self.burst.run > 1 && self.burst.goes_on();
        let pasting = went_on
            || self.burst.active()
            || self.burst.active_until.is_some_and(|until| now <= until);
        match key.code {
            KeyCode::Enter if pasting => {
                self.burst.doubtful = !close;
                self.composer.insert("\n");
                KeyAction::Ignored
            }
            KeyCode::Tab if pasting => {
                self.composer.insert("\t");
                KeyAction::Ignored
            }
            _ => {
                let action = self.apply(key);
                if action != KeyAction::Ignored {
                    // The draft is sent or something else is done: no paste goes on.
                    self.burst.ended = None;
                }
                action
            }
        }
    }

    /// Whether a key is a line feed. A Windows console hands one over as Ctrl with
    /// Enter, so it is not told from those two keys: a line break either way, but in a
    /// menu, unless it is `close` behind another key or the user gave the two a meaning.
    fn is_line_feed(&self, key: &KeyEvent, close: bool) -> bool {
        cfg!(windows)
            && key.code == KeyCode::Enter
            && key.modifiers == KeyModifiers::CONTROL
            && (close
                || !matches!(self.context, Context::Menu | Context::Approval)
                    && !self.keymap.names(self.context, key))
    }

    /// Whether a paste was being read a moment before `now`.
    fn is_in_paste(&self, now: Instant) -> bool {
        self.burst.is_open()
            || self.burst.ended.is_some_and(|(_, end, at)| {
                end == self.composer.cursor() && now.saturating_duration_since(at) <= BURST_PAUSE
            })
    }

    /// Ends a burst of pasted keys, which is then what a bracketed paste of the
    /// same text would be: a chip when it is large, an attachment when it names
    /// an image file.
    fn end_burst(&mut self) {
        if self.burst.run == 0 {
            return;
        }
        let start = self.burst.start_char;
        let end = self.composer.cursor();
        let pasted = self.burst.is_open() && end > start;
        if pasted {
            self.settle_paste(start, end, self.burst.active());
        }
        // What became a chip is one still when the rest arrives.
        self.burst.ended = self
            .burst
            .last
            .filter(|_| pasted && !self.burst.waited)
            .map(|at| (start, self.composer.cursor(), at));
        // Its last key may have been pressed by somebody who waits for an answer now.
        self.burst.doubtful = pasted && self.burst.returned;
        self.burst.run = 0;
    }

    /// Makes of the pasted characters from `start` to `end` what they are. A few
    /// keys after a pause may be the end of the paste or typed behind it: unless
    /// `surely` they only complete the path of an image.
    fn settle_paste(&mut self, start: usize, end: usize, surely: bool) {
        let text = self.composer.text().to_owned();
        let byte = |chars| text.char_indices().nth(chars).map_or(text.len(), |at| at.0);
        let range = byte(start)..byte(end);
        let pasted = text.get(range.clone()).unwrap_or_default().to_owned();
        // Its first part may have become a chip before a pause.
        if surely && self.composer.extend_chip(start, end) {
            // One paste again.
        } else if surely && crate::editor::exceeds_chip_thresholds(&pasted) {
            self.composer.collapse_into_chip(start, end);
        } else {
            // Its first letters may have come one by one, as typed ones do: the
            // path then begins where its word or its line does.
            let before = text.get(..range.start).unwrap_or_default();
            let line = before.rfind('\n').map_or(0, |at| at.saturating_add(1));
            let word = before
                .rfind(char::is_whitespace)
                .map_or(0, |at| before.len().min(at.saturating_add(1)));
            let path = [word, line, range.start].into_iter().find_map(|from| {
                let path = text.get(from..range.end)?;
                image_paths(path)?;
                Some((from, path.to_owned()))
            });
            if let Some((from, path)) = path {
                self.composer.replace_range(from..range.end, "");
                self.paste(&path);
            }
        }
    }

    /// Applies one key to the line.
    ///
    /// Split from reading so a test drives the same mapping a terminal does.
    /// The keymap decides first; a key no action holds keeps its fixed
    /// meaning or is typed.
    pub fn apply(&mut self, key: KeyEvent) -> KeyAction {
        match self.keymap.action(self.context, &key) {
            // The overlay opens only on an empty draft at the idle prompt;
            // anywhere else the key is typed.
            Some("help") if self.context != Context::Editor || !self.composer.text().is_empty() => {
                self.apply_unbound(key)
            }
            Some("help") => KeyAction::Help,
            Some(id) => self.run_action(id),
            None => self.apply_unbound(key),
        }
    }

    /// Runs one action of the keymap.
    fn run_action(&mut self, id: &str) -> KeyAction {
        match id {
            "submit" => {
                if self.composer.newline_after_backslash() {
                    KeyAction::Ignored
                } else {
                    KeyAction::Submit
                }
            }
            "newline" => {
                self.composer.insert("\n");
                KeyAction::Ignored
            }
            // Tab completes rather than inserting a tab. Pasted tabs stay in
            // the draft and are displayed as spaces.
            "complete" => KeyAction::Complete,
            "queue" => KeyAction::Queue,
            "pull_queued" => KeyAction::PullQueued,
            "agents" => KeyAction::Agents,
            "interrupt" => KeyAction::Escape,
            // While a turn runs, Escape is the interrupt gesture, so clearing
            // on another key only empties the draft.
            "clear" if self.context == Context::Turn => {
                self.composer.clear();
                KeyAction::Ignored
            }
            "clear" => KeyAction::Escape,
            "history_search" => KeyAction::HistorySearch,
            // On a paste chip at the idle prompt Ctrl-O opens the paste
            // instead; during a turn it always opens the viewer.
            "transcript" if self.context != Context::Turn && self.composer.caret_on_chip() => {
                KeyAction::ExpandChip
            }
            "transcript" => KeyAction::Transcript,
            "paste_image" => KeyAction::PasteImage,
            "external_editor" => KeyAction::ExternalEditor,
            // An open menu keeps the key, so it never changes the mode behind it.
            "mode_cycle" if self.menu_open => KeyAction::Ignored,
            "mode_cycle" => KeyAction::ModeCycle,
            "toggle_plan" => KeyAction::TogglePlan,
            "effort_cycle" | "model_cycle" if self.menu_open => KeyAction::Ignored,
            "effort_cycle" => KeyAction::EffortCycle,
            "model_cycle" => KeyAction::ModelCycle,
            "line_start" => {
                if !self.composer.move_line_start() {
                    self.composer.move_home();
                }
                KeyAction::Ignored
            }
            "line_end" => {
                if !self.composer.move_line_end() {
                    self.composer.move_end();
                }
                KeyAction::Ignored
            }
            "kill_to_line_start" => {
                self.composer.kill_to_start();
                KeyAction::Ignored
            }
            "kill_to_line_end" => {
                self.composer.kill_to_end();
                KeyAction::Ignored
            }
            "yank" => {
                self.composer.yank();
                KeyAction::Ignored
            }
            "yank_pop" => {
                self.composer.yank_pop();
                KeyAction::Ignored
            }
            "undo" => {
                self.composer.undo();
                KeyAction::Ignored
            }
            "redo" => {
                self.composer.redo();
                KeyAction::Ignored
            }
            "kill_word_back" => {
                self.composer.kill_word_back();
                KeyAction::Ignored
            }
            "kill_word_forward" => {
                self.composer.kill_word_forward();
                KeyAction::Ignored
            }
            "word_left" => {
                self.composer.move_word_left();
                KeyAction::Ignored
            }
            "word_right" => {
                self.composer.move_word_right();
                KeyAction::Ignored
            }
            _ => KeyAction::Ignored,
        }
    }

    /// Applies a key that no action holds.
    fn apply_unbound(&mut self, key: KeyEvent) -> KeyAction {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        // Menus keep Tab and Escape even when their actions moved elsewhere,
        // so a picker can always be accepted and left.
        let menu = matches!(self.context, Context::Menu | Context::Approval);

        match (key.code, control, alt) {
            (KeyCode::Char('c'), true, _) => KeyAction::Cancel,
            #[cfg(unix)]
            (KeyCode::Char('z'), true, _) => KeyAction::Suspend,
            (KeyCode::Char('d'), true, _) => {
                if self.composer.is_empty() {
                    KeyAction::Interrupt
                } else {
                    self.composer.delete_forward();
                    KeyAction::Ignored
                }
            }
            (KeyCode::Char('t'), false, true) => KeyAction::CycleReasoning,
            (KeyCode::Tab, _, _) if menu => KeyAction::Complete,
            (KeyCode::Esc, _, _) if menu => KeyAction::Escape,
            // Ctrl-H is the traditional backspace, and some consoles send it
            // for the Backspace key.
            (KeyCode::Backspace, _, _) | (KeyCode::Char('h'), true, _) => {
                self.composer.delete_back();
                KeyAction::Ignored
            }
            (KeyCode::Delete, _, _) => {
                self.composer.delete_forward();
                KeyAction::Ignored
            }
            (KeyCode::Left, false, false) if self.side_keys => {
                self.side = Some(Side::Left);
                KeyAction::Ignored
            }
            (KeyCode::Right, false, false) if self.side_keys => {
                self.side = Some(Side::Right);
                KeyAction::Ignored
            }
            (KeyCode::Left, _, _) => {
                self.composer.move_left();
                KeyAction::Ignored
            }
            (KeyCode::Right, _, _) => {
                self.composer.move_right();
                KeyAction::Ignored
            }
            (KeyCode::Up, _, true) => KeyAction::Ignored,
            // An open menu takes the vertical arrows. Otherwise they move
            // between drawn rows and are reported only from the first or last
            // row, where the session recalls an earlier prompt.
            (KeyCode::Up, _, _) => {
                if !self.menu_open
                    && self
                        .composer
                        .move_up(self.prompt_width, self.prompt_width, self.width)
                {
                    KeyAction::Ignored
                } else {
                    KeyAction::Up
                }
            }
            (KeyCode::Down, _, _) => {
                if !self.menu_open
                    && self
                        .composer
                        .move_down(self.prompt_width, self.prompt_width, self.width)
                {
                    KeyAction::Ignored
                } else {
                    KeyAction::Down
                }
            }
            (KeyCode::Char('s'), true, false) => {
                self.save = true;
                KeyAction::Ignored
            }
            // A control combination that is not a known binding must not insert
            // its letter, which is what a naive fallthrough would do.
            (KeyCode::Char(_), true, _) => KeyAction::Ignored,
            (KeyCode::Char(c), _, _) => {
                self.composer.insert(&c.to_string());
                KeyAction::Ignored
            }
            _ => KeyAction::Ignored,
        }
    }
}

impl Default for KeyReader {
    fn default() -> Self {
        Self::new()
    }
}

/// What a wait for the next terminal event ended with.
enum Polled {
    /// The time passed without one.
    Nothing,
    /// One is ready to be read.
    Event {
        /// It came from a read that took exactly two bytes. When it is a plain
        /// Escape, those were two Escape bytes, which the key library reports
        /// as one key: any other second byte would have made another key.
        two_bytes: bool,
    },
}

/// Waits up to `timeout` for a terminal event.
///
/// On Unix it waits on the terminal itself, so the bytes can be counted before
/// the key library takes them. Only a read that empties the terminal counts:
/// events the library still held leave the count as it was. Two bytes and no
/// more, because Option with an arrow also begins with two Escape bytes on
/// some terminals.
#[cfg(unix)]
fn poll_event(timeout: Duration) -> std::io::Result<Polled> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let started = Instant::now();
    let stdin = rustix::stdio::stdin();
    let waiting = || rustix::io::ioctl_fionread(stdin).unwrap_or(0);
    // Once the terminal has bytes, or cannot be waited on here, the rest of
    // the wait is the library's: the bytes may be only part of a key.
    let mut handed_over = false;
    loop {
        let before = waiting();
        let left = timeout.saturating_sub(started.elapsed());
        let wait = if handed_over { left } else { Duration::ZERO };
        if crate::events::poll(wait)? {
            return Ok(Polled::Event {
                two_bytes: before == 2 && waiting() == 0,
            });
        }
        if left.is_zero() || handed_over {
            return Ok(Polled::Nothing);
        }
        // Short, because a new window size is an event this wait does not see.
        let wait = Timespec::try_from(left.min(REDRAW_POLL)).ok();
        let mut fds = [PollFd::new(&stdin, PollFlags::IN)];
        handed_over = !matches!(
            poll(&mut fds, wait.as_ref()),
            Ok(0) | Err(rustix::io::Errno::INTR)
        );
    }
}

/// Waits up to `timeout` for a terminal event. The console reports each press.
#[cfg(not(unix))]
fn poll_event(timeout: Duration) -> std::io::Result<Polled> {
    Ok(if crate::events::poll(timeout)? {
        Polled::Event { two_bytes: false }
    } else {
        Polled::Nothing
    })
}

/// Restores key input even when spawning or reading the editor fails.
struct TerminalSuspension(bool);

impl TerminalSuspension {
    fn new() -> std::io::Result<Self> {
        let guard = Self(true);
        crate::modes::pause_for_child();
        Ok(guard)
    }

    fn resume(mut self) -> std::io::Result<()> {
        Self::restore()?;
        self.0 = false;
        Ok(())
    }

    fn restore() -> std::io::Result<()> {
        crate::modes::reapply();
        Ok(())
    }
}

impl Drop for TerminalSuspension {
    fn drop(&mut self) {
        if self.0 {
            let _ = Self::restore();
        }
    }
}

impl Drop for KeyReader {
    fn drop(&mut self) {
        if self.active {
            restore_terminal();
            self.active = false;
        }
    }
}

/// What one key or paste does to a secret being read.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SecretStep {
    /// Keep reading.
    Continue,
    /// Enter was pressed and the secret is complete.
    Submit,
    /// Input ended before anything was typed.
    End,
    /// Control-C was pressed.
    Interrupt,
}

/// Reads the next terminal event, as the keyboard layout means it.
/// Pasted text as one line that draws nothing but itself.
fn one_line(text: &str) -> String {
    let clean = crate::transcript::sanitize(text);
    clean.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether an event is a key going down, and not one let go.
const fn is_pressed(event: &Event) -> bool {
    matches!(event, Event::Key(key) if !matches!(key.kind, KeyEventKind::Release))
}

fn read_event() -> std::io::Result<Event> {
    crate::events::read().map(|event| as_typed(event, cfg!(windows)))
}

/// A character typed with `AltGr`, without the modifiers that made it.
///
/// The Windows console reports `AltGr` as Control with Alt, beside the character
/// the layout gives: `@` on a German keyboard, a letter with a tail on a Polish
/// one. Both would make it a key binding. A plain letter or digit with the two is
/// a binding, since no layout needs `AltGr` for those.
fn as_typed(event: Event, windows: bool) -> Event {
    let both = KeyModifiers::CONTROL | KeyModifiers::ALT;
    match event {
        Event::Key(mut key)
            if windows
                && key.modifiers.contains(both)
                && matches!(key.code, KeyCode::Char(c) if !c.is_ascii_alphanumeric()) =>
        {
            key.modifiers.remove(both);
            Event::Key(key)
        }
        other => other,
    }
}

/// Applies one terminal event to a secret being read.
///
/// A paste is taken whole with its line breaks dropped, because a key copied
/// with the end of its line is still one key, and it is Enter that finishes it.
pub fn secret_event(secret: &mut String, event: Event) -> SecretStep {
    let key = match event {
        Event::Paste(text) => {
            secret.extend(text.chars().filter(|c| !c.is_control()));
            return SecretStep::Continue;
        }
        Event::Key(key) if key.kind != KeyEventKind::Release => key,
        _ => return SecretStep::Continue,
    };
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    match (key.code, control) {
        (KeyCode::Enter, _) => SecretStep::Submit,
        (KeyCode::Char('c'), true) => SecretStep::Interrupt,
        (KeyCode::Char('d'), true) if secret.is_empty() => SecretStep::End,
        (KeyCode::Char('u'), true) => {
            secret.clear();
            SecretStep::Continue
        }
        (KeyCode::Backspace, _) => {
            secret.pop();
            SecretStep::Continue
        }
        (KeyCode::Char(c), false) => {
            secret.push(c);
            SecretStep::Continue
        }
        _ => SecretStep::Continue,
    }
}

/// Writes `prompt`, then reads one line from the terminal without showing it.
///
/// A credential that is echoed stays on screen and in the terminal's
/// scrollback. Raw mode keeps the terminal from echoing, and bracketed paste
/// delivers a pasted key in one piece, so a line break copied with it does not
/// end the read. Returns `None` when input ends before anything is typed, and
/// an interrupted error for Control-C.
pub fn read_secret(prompt: &str) -> std::io::Result<Option<String>> {
    /// Puts the terminal back however the read ends.
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            restore_terminal();
        }
    }

    crossterm::terminal::enable_raw_mode()?;
    let _restore = Restore;
    install_panic_hook();
    let _ = crossterm::ExecutableCommand::execute(
        &mut std::io::stdout(),
        crossterm::event::EnableBracketedPaste,
    );
    crate::modes::mark(|modes| {
        modes.raw = true;
        modes.bracketed_paste = true;
    });
    // The prompt is written once echo is off, so nothing typed after it can
    // appear on screen.
    {
        use std::io::Write as _;
        let mut out = std::io::stdout();
        out.write_all(prompt.as_bytes())?;
        out.flush()?;
    }
    let mut secret = String::new();
    loop {
        match secret_event(&mut secret, read_event()?) {
            SecretStep::Continue => {}
            SecretStep::Submit => return Ok(Some(secret)),
            SecretStep::End => return Ok(None),
            SecretStep::Interrupt => {
                return Err(std::io::Error::from(std::io::ErrorKind::Interrupted));
            }
        }
    }
}

/// Undoes what the reader and the renderer change about the terminal.
///
/// The reader turns on raw mode and bracketed paste, and the renderer hides the
/// cursor while it writes a frame, so a process that stops partway through one
/// would otherwise leave the cursor hidden as well.
fn restore_terminal() {
    crate::modes::restore();
}

thread_local! {
    /// Only this thread's caught worker panic bypasses the ordinary hook.
    static CATCHING_WORKER_PANIC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Catches a worker panic without writing into the renderer's live region.
///
/// The caller must discard the worker's partially mutated state on failure and
/// pass the returned panic payload to the renderer. Other threads and aborting
/// builds retain the ordinary panic hook and terminal restoration.
pub fn catch_worker_panic<T>(work: impl FnOnce() -> T) -> std::thread::Result<T> {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            CATCHING_WORKER_PANIC.set(self.0);
        }
    }

    install_panic_hook();
    let _restore = Restore(CATCHING_WORKER_PANIC.replace(true));
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
}

/// Restores the terminal before a panic ends the process.
///
/// The release build aborts on a panic, so nothing unwinds and the reader's
/// drop never runs: without this a panic leaves the shell in raw mode, with no
/// echo and a hidden cursor. A build that unwinds is left to the drop, because
/// a panic there can be caught, as a turn's worker's is, and the session then
/// goes on in the mode it needs. Caught workers return their diagnostic to the
/// renderer; every other panic still invokes the previous hook. An aborting
/// build restores the terminal before printing the fatal report.
fn install_panic_hook() {
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            // A caught worker panic is reported by the session, which goes on
            // in the modes it needs; every other panic restores first, so its
            // message is readable.
            if CATCHING_WORKER_PANIC.get() && !cfg!(panic = "abort") {
                return;
            }
            restore_terminal();
            previous(info);
        }));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn control(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    /// `AltGr` with a key, as the Windows console reports it.
    /// A paste into a search or a comment was passed over without a word.
    #[test]
    fn a_paste_is_text_where_text_is_typed() {
        let keymap = Keymap::default();
        let paste = Event::Paste("see\n https://example.test/a\u{1b}[2J\r\n".to_owned());
        assert_eq!(search_event(&keymap, &paste), TranscriptAction::Pasted);
        assert_eq!(transcript_event(&keymap, &paste), TranscriptAction::Ignored);
        assert_eq!(
            one_line("see\n https://example.test/a\r\n"),
            "see https://example.test/a"
        );
        assert!(!one_line("a\u{1b}[2Jb").contains('\u{1b}'));
        let mut key = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        assert!(is_pressed(&Event::Key(key)));
        key.kind = KeyEventKind::Release;
        assert!(!is_pressed(&Event::Key(key)));
    }

    #[test]
    fn what_a_layout_needs_altgr_for_is_typed() {
        let altgr = |c| {
            let modifiers = KeyModifiers::CONTROL | KeyModifiers::ALT;
            Event::Key(KeyEvent::new(KeyCode::Char(c), modifiers))
        };
        let mut reader = KeyReader::new();
        let mut secret = String::new();
        let typed = "@{[\\|~\u{20ac}\u{105}\u{15b}";
        for c in typed.chars() {
            reader.handle(as_typed(altgr(c), true));
            secret_event(&mut secret, as_typed(altgr(c), true));
            assert_eq!(
                reader.choice_event(as_typed(altgr(c), true)),
                Some(ChoiceKey::Char(c))
            );
        }
        assert_eq!(reader.line(), typed);
        assert_eq!(secret, typed);
        // A letter is a binding, or nothing, and elsewhere the two keys are what
        // they are.
        assert_eq!(as_typed(altgr('w'), true), altgr('w'));
        assert_eq!(as_typed(altgr('@'), false), altgr('@'));
        let control = Event::Key(KeyEvent::new(KeyCode::Char('_'), KeyModifiers::CONTROL));
        assert_eq!(as_typed(control.clone(), true), control);
    }

    #[test]
    fn control_h_deletes_the_character_before_the_caret() {
        let mut reader = KeyReader::new();
        reader.replace("abc");
        reader.apply(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL));
        assert_eq!(reader.line(), "ab");
    }

    #[cfg(windows)]
    #[test]
    fn windows_help_names_the_terminal_quirks() {
        let help = render_bindings_help(true, &Keymap::default());
        assert!(help.contains("alt-enter  Windows Terminal uses it for full screen"));
        assert!(help.contains("ctrl-v     Windows Terminal pastes with it"));
    }

    #[test]
    fn focus_events_update_focus_and_are_not_keys() {
        let mut reader = reader();
        typed(&mut reader, "draft");
        assert_eq!(reader.focus(), Tri::Unknown);
        assert_eq!(reader.handle(Event::FocusLost), None);
        assert_eq!(reader.focus(), Tri::No);
        assert_eq!(reader.handle(Event::FocusGained), None);
        assert_eq!(reader.focus(), Tri::Yes);
        assert_eq!(reader.line(), "draft");
        assert_eq!(reader.column(), 5);
        // A key afterwards still edits the line and leaves focus as it was.
        assert!(reader.handle(Event::Key(key(KeyCode::Char('s')))).is_some());
        assert_eq!(reader.line(), "drafts");
        assert_eq!(reader.focus(), Tri::Yes);
    }

    #[test]
    fn path_completion_preserves_unicode_suffix_and_is_one_undoable_edit() {
        let mut reader = reader();
        reader.replace("界 read fiOLD please e\u{301}");
        for _ in crate::width::graphemes("OLD please e\u{301}") {
            reader.apply(key(KeyCode::Left));
        }
        let original_caret = reader.cursor_byte();
        assert_eq!(original_caret, "界 read fi".len());
        let start = "界 read ".len();
        reader.complete_path(start..start + 5, "'file space.txt'");
        assert_eq!(reader.line(), "界 read 'file space.txt' please e\u{301}");
        assert_eq!(reader.cursor_byte(), "界 read 'file space.txt'".len());
        reader.apply(control('_'));
        assert_eq!(reader.line(), "界 read fiOLD please e\u{301}");
        assert_eq!(reader.cursor_byte(), original_caret);
        reader.apply(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::ALT));
        assert_eq!(reader.line(), "界 read 'file space.txt' please e\u{301}");
        assert_eq!(reader.cursor_byte(), "界 read 'file space.txt'".len());
    }

    #[test]
    fn type_ahead_is_one_undoable_edit_at_the_caret() {
        let mut reader = reader();
        reader.type_ahead("");
        assert_eq!(reader.line(), "");
        reader.replace("ab");
        reader.apply(key(KeyCode::Left));
        reader.type_ahead("hello ");
        assert_eq!(reader.line(), "ahello b");
        assert_eq!(reader.cursor_byte(), "ahello ".len());
        reader.apply(control('_'));
        assert_eq!(reader.line(), "ab");
    }

    #[test]
    fn history_search_requests_a_picker_without_editing_or_submitting() {
        let mut reader = reader();
        reader.replace("draft 界");
        reader.apply(key(KeyCode::Left));
        let before = (reader.line().to_owned(), reader.cursor_byte());
        assert_eq!(
            reader.handle(Event::Key(control('r'))),
            Some(KeyAction::HistorySearch)
        );
        assert_eq!((reader.line().to_owned(), reader.cursor_byte()), before);
        let mut release = control('r');
        release.kind = KeyEventKind::Release;
        assert_eq!(reader.handle(Event::Key(release)), None);
        assert_eq!((reader.line().to_owned(), reader.cursor_byte()), before);
    }

    #[test]
    fn search_queries_preserve_draft_state_and_restoration_is_one_undoable_edit() {
        let mut reader = reader();
        reader.replace("draft 界");
        reader.apply(key(KeyCode::Left));
        reader.apply(key(KeyCode::Char('!')));
        let before = (reader.line().to_owned(), reader.cursor_byte());
        let result = reader.with_temporary_line(|query| {
            assert_eq!(query.line(), "");
            query.apply(key(KeyCode::Char('x')));
            query.apply(control('u'));
            Err::<(), _>("cancelled")
        });
        assert_eq!(result, Err("cancelled"));
        assert_eq!((reader.line().to_owned(), reader.cursor_byte()), before);
        reader.restore_prompt("older middle word\n界");
        assert_eq!(reader.line(), "older middle word\n界");
        assert_eq!(reader.cursor_byte(), reader.line().len());
        reader.apply(key(KeyCode::Left));
        reader.restore_prompt("older middle word\n界");
        assert_eq!(reader.cursor_byte(), reader.line().len());
        reader.apply(control('_'));
        assert_eq!((reader.line().to_owned(), reader.cursor_byte()), before);
        reader.apply(control('_'));
        assert_eq!(reader.line(), "draft 界");
    }

    #[test]
    fn editor_binding_requests_handoff_without_changing_the_draft() {
        let mut reader = reader();
        reader.replace("draft 界");
        reader.apply(key(KeyCode::Left));
        let before = (reader.line().to_owned(), reader.column());
        assert_eq!(
            reader.handle(Event::Key(control('g'))),
            Some(KeyAction::ExternalEditor)
        );
        assert_eq!((reader.line().to_owned(), reader.column()), before);
        let mut release = control('g');
        release.kind = KeyEventKind::Release;
        assert_eq!(reader.handle(Event::Key(release)), None);
        assert_eq!((reader.line().to_owned(), reader.column()), before);
    }

    #[test]
    fn transcript_shortcut_and_navigation_leave_the_complete_draft_untouched() {
        let mut reader = reader();
        let history = vec![String::from("earlier prompt")];
        reader.replace("draft 界 tail");
        reader.apply(key(KeyCode::Left));
        reader.recall_previous(&history);
        reader.recall_next(&history);
        let before = (reader.line().to_owned(), reader.column());
        assert_eq!(reader.apply(control('o')), KeyAction::Transcript);
        for (event, expected) in [
            (Event::Key(key(KeyCode::Up)), TranscriptAction::Up),
            (Event::Key(key(KeyCode::Down)), TranscriptAction::Down),
            (Event::Key(key(KeyCode::PageUp)), TranscriptAction::PageUp),
            (
                Event::Key(key(KeyCode::PageDown)),
                TranscriptAction::PageDown,
            ),
            (Event::Key(key(KeyCode::Home)), TranscriptAction::Top),
            (Event::Key(key(KeyCode::End)), TranscriptAction::Bottom),
            (Event::Key(key(KeyCode::Tab)), TranscriptAction::NextTool),
            (
                Event::Key(key(KeyCode::BackTab)),
                TranscriptAction::PreviousTool,
            ),
            (
                Event::Key(key(KeyCode::Char(' '))),
                TranscriptAction::ToggleTool,
            ),
            (
                Event::Key(key(KeyCode::Char('x'))),
                TranscriptAction::Char('x'),
            ),
            (
                Event::Paste(String::from("replace\nthis")),
                TranscriptAction::Ignored,
            ),
            (Event::Key(key(KeyCode::Enter)), TranscriptAction::Enter),
            (Event::Resize(32, 8), TranscriptAction::Ignored),
            (Event::Key(key(KeyCode::Esc)), TranscriptAction::Close),
            (Event::Key(control('o')), TranscriptAction::Close),
            (Event::Key(control('c')), TranscriptAction::Close),
        ] {
            assert_eq!(transcript_event(&Keymap::defaults(), &event), expected);
            assert_eq!((reader.line().to_owned(), reader.column()), before);
        }
        reader.recall_previous(&history);
        reader.recall_next(&history);
        assert_eq!((reader.line().to_owned(), reader.column()), before);
    }

    #[test]
    fn viewer_keys_map_to_actions() {
        let keymap = Keymap::defaults();
        let shifted = |c: char| KeyEvent::new(KeyCode::Char(c), KeyModifiers::SHIFT);
        for (event, expected) in [
            (key(KeyCode::Char('j')), TranscriptAction::Down),
            (key(KeyCode::Down), TranscriptAction::Down),
            (key(KeyCode::Char('k')), TranscriptAction::Up),
            (key(KeyCode::Up), TranscriptAction::Up),
            (key(KeyCode::PageUp), TranscriptAction::PageUp),
            (key(KeyCode::PageDown), TranscriptAction::PageDown),
            (key(KeyCode::Char('g')), TranscriptAction::Top),
            (key(KeyCode::Home), TranscriptAction::Top),
            (shifted('G'), TranscriptAction::Bottom),
            (key(KeyCode::End), TranscriptAction::Bottom),
            (key(KeyCode::Char('q')), TranscriptAction::Close),
            (key(KeyCode::Esc), TranscriptAction::Close),
            (control('o'), TranscriptAction::Close),
            (control('c'), TranscriptAction::Close),
            (control('d'), TranscriptAction::Close),
            (key(KeyCode::Tab), TranscriptAction::NextTool),
            (
                KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
                TranscriptAction::PreviousTool,
            ),
            (key(KeyCode::Char(' ')), TranscriptAction::ToggleTool),
            (key(KeyCode::Enter), TranscriptAction::Enter),
            (key(KeyCode::Backspace), TranscriptAction::Backspace),
            (key(KeyCode::Char('/')), TranscriptAction::Search),
            (key(KeyCode::Char('n')), TranscriptAction::NextMatch),
            (shifted('N'), TranscriptAction::PreviousMatch),
            (key(KeyCode::Char('e')), TranscriptAction::Expand),
            (shifted('E'), TranscriptAction::ExpandAll),
            (key(KeyCode::Char('v')), TranscriptAction::Pager),
            (key(KeyCode::Char('z')), TranscriptAction::Char('z')),
            (control('z'), TranscriptAction::Ignored),
        ] {
            assert_eq!(
                transcript_event(&keymap, &Event::Key(event)),
                expected,
                "{event:?}"
            );
        }
        for (event, expected) in [
            (key(KeyCode::Char('q')), TranscriptAction::Char('q')),
            (key(KeyCode::Char('n')), TranscriptAction::Char('n')),
            (key(KeyCode::Char('/')), TranscriptAction::Char('/')),
            (shifted('G'), TranscriptAction::Char('G')),
            (key(KeyCode::Char(' ')), TranscriptAction::Char(' ')),
            (key(KeyCode::Backspace), TranscriptAction::Backspace),
            (key(KeyCode::Enter), TranscriptAction::Enter),
            (key(KeyCode::Esc), TranscriptAction::Close),
            (control('c'), TranscriptAction::Close),
            (control('o'), TranscriptAction::Close),
            (key(KeyCode::Up), TranscriptAction::Ignored),
        ] {
            assert_eq!(
                search_event(&keymap, &Event::Key(event)),
                expected,
                "{event:?}"
            );
        }
        let mut file = rune_core::SortedMap::new();
        file.insert("viewer_search".to_owned(), vec!["ctrl+f".to_owned()]);
        let moved = Keymap::with_overrides(&file).expect("valid");
        assert_eq!(
            transcript_event(&moved, &Event::Key(control('f'))),
            TranscriptAction::Search
        );
        assert_eq!(
            transcript_event(&moved, &Event::Key(key(KeyCode::Char('/')))),
            TranscriptAction::Char('/')
        );
    }

    /// Builds a reader with keys enabled, without touching a real terminal.
    fn reader() -> KeyReader {
        KeyReader {
            composer: Composer::new(),
            active: true,
            prompt_width: DEFAULT_PROMPT_WIDTH,
            width: DEFAULT_WIDTH,
            menu_open: false,
            focus: Tri::Unknown,
            keymap: Keymap::defaults(),
            context: Context::Menu,
            burst_enabled: false,
            images_allowed: true,
            image_refused: false,
            side_keys: false,
            side: None,
            save: false,
            burst: Burst::default(),
            escape_owed: false,
            typed_at: None,
            owed: None,
            answered_with: None,
            pasted: String::new(),
            ahead: std::collections::VecDeque::new(),
            looked: None,
        }
    }

    fn typed(reader: &mut KeyReader, text: &str) {
        for c in text.chars() {
            reader.apply(key(KeyCode::Char(c)));
        }
    }

    #[test]
    fn a_menu_can_take_the_side_arrows() {
        let mut reader = reader();
        typed(&mut reader, "ab");
        reader.apply(key(KeyCode::Left));
        assert_eq!(reader.column(), 1, "the arrow moves the caret");
        assert_eq!(reader.take_side(), None);

        reader.set_side_keys(true);
        assert_eq!(reader.apply(key(KeyCode::Left)), KeyAction::Ignored);
        assert_eq!(reader.column(), 1, "the caret moved behind the menu");
        assert_eq!(reader.take_side(), Some(Side::Left));
        assert_eq!(reader.take_side(), None, "one press counts once");
        reader.apply(key(KeyCode::Right));
        reader.set_side_keys(false);
        assert_eq!(reader.take_side(), None);
        reader.apply(key(KeyCode::Right));
        assert_eq!(reader.column(), 2);
    }

    #[test]
    fn shift_enter_inserts_a_newline() {
        let mut reader = reader();
        typed(&mut reader, "a");
        let shift = KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT);
        assert_eq!(reader.apply(shift), KeyAction::Ignored);
        typed(&mut reader, "b");
        assert_eq!(reader.line(), "a\nb");
    }

    #[test]
    fn ctrl_j_inserts_a_newline() {
        let mut reader = reader();
        typed(&mut reader, "a");
        assert_eq!(reader.apply(control('j')), KeyAction::Ignored);
        typed(&mut reader, "b");
        assert_eq!(reader.line(), "a\nb");
    }

    #[test]
    fn backslash_enter_replaces_the_backslash() {
        let enter_after = |text: &str| {
            let mut reader = reader();
            typed(&mut reader, text);
            let action = reader.apply(key(KeyCode::Enter));
            (action, reader.line().to_owned())
        };
        assert_eq!(enter_after("a\\"), (KeyAction::Ignored, "a\n".to_owned()));
        // A backslash alone becomes a newline too.
        assert_eq!(enter_after("\\"), (KeyAction::Ignored, "\n".to_owned()));
        // Two backslashes keep the first.
        assert_eq!(enter_after("\\\\"), (KeyAction::Ignored, "\\\n".to_owned()));
        // With the caret away from the backslash, Enter submits.
        assert_eq!(enter_after("a\\b"), (KeyAction::Submit, "a\\b".to_owned()));
        let mut middle = reader();
        typed(&mut middle, "a\\b");
        middle.apply(key(KeyCode::Left));
        assert_eq!(middle.apply(key(KeyCode::Enter)), KeyAction::Ignored);
        assert_eq!(middle.line(), "a\nb");
    }

    #[test]
    fn plain_enter_submits() {
        let mut reader = reader();
        typed(&mut reader, "a");
        assert_eq!(reader.apply(key(KeyCode::Enter)), KeyAction::Submit);
        assert_eq!(reader.line(), "a");
        // Control+Enter is not one of the newline keys.
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL);
        assert_eq!(reader.apply(enter), KeyAction::Submit);
    }

    #[test]
    fn alt_enter_still_inserts_a_newline() {
        let mut reader = reader();
        typed(&mut reader, "a");
        let alt = KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT);
        assert_eq!(reader.apply(alt), KeyAction::Ignored);
        assert_eq!(reader.line(), "a\n");
    }

    #[test]
    fn alt_letters_edit_instead_of_inserting() {
        let alt = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT);
        let mut reader = reader();
        typed(&mut reader, "alpha beta");
        reader.apply(alt('b'));
        assert_eq!(reader.column(), 6);
        reader.apply(alt('f'));
        assert_eq!(reader.column(), 10);
        reader.apply(KeyEvent::new(KeyCode::Backspace, KeyModifiers::ALT));
        assert_eq!(reader.line(), "alpha ");
        reader.apply(control('y'));
        assert_eq!(reader.line(), "alpha beta");
        reader.apply(key(KeyCode::Home));
        reader.apply(alt('d'));
        assert_eq!(reader.line(), " beta");
        reader.apply(control('y'));
        assert_eq!(reader.line(), "alpha beta");
        reader.apply(alt('y'));
        assert_eq!(reader.line(), "beta beta");
        assert_eq!(reader.column(), 4);
    }

    #[test]
    fn alt_up_pulls_a_queued_message_without_moving_the_caret() {
        let mut reader = reader();
        reader.set_context(Context::Turn);
        typed(&mut reader, "one");
        reader.apply(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
        typed(&mut reader, "two");
        let alt_up = KeyEvent::new(KeyCode::Up, KeyModifiers::ALT);
        assert_eq!(reader.apply(alt_up), KeyAction::PullQueued);
        assert_eq!(reader.column(), 7);
        assert_eq!(reader.apply(key(KeyCode::Up)), KeyAction::Ignored);
        assert_eq!(reader.column(), 3);
    }

    #[test]
    fn arrows_go_to_an_open_menu() {
        let mut reader = reader();
        typed(&mut reader, "one");
        reader.apply(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
        typed(&mut reader, "two");
        reader.set_menu_open(true);
        assert_eq!(reader.apply(key(KeyCode::Up)), KeyAction::Up);
        assert_eq!(reader.column(), 7, "the caret stays while a menu is open");
        reader.set_menu_open(false);
        assert_eq!(reader.apply(key(KeyCode::Up)), KeyAction::Ignored);
        assert_eq!(reader.column(), 3);
        assert_eq!(reader.apply(key(KeyCode::Up)), KeyAction::Up);
        assert_eq!(reader.apply(key(KeyCode::Down)), KeyAction::Ignored);
        assert_eq!(reader.column(), 7);
        assert_eq!(reader.apply(key(KeyCode::Down)), KeyAction::Down);
        assert_eq!(reader.line(), "one\ntwo");
    }

    #[test]
    fn typing_builds_the_line() {
        let mut reader = reader();
        typed(&mut reader, "hello");
        assert_eq!(reader.line(), "hello");
        assert_eq!(reader.column(), 5);
    }

    #[test]
    fn enter_submits_and_escape_is_its_own_gesture() {
        // Escape is reported apart from Control-C because the two mean
        // different things while a turn runs: Escape arms a cancel that a
        // second press confirms, while Control-C cancels at once.
        let mut reader = reader();
        assert_eq!(reader.apply(key(KeyCode::Enter)), KeyAction::Submit);
        assert_eq!(reader.apply(key(KeyCode::Esc)), KeyAction::Escape);
        assert_ne!(
            reader.apply(key(KeyCode::Esc)),
            reader.apply(control('c')),
            "escape and control-c must be told apart"
        );
    }

    #[test]
    fn alt_enter_inserts_a_newline_at_the_caret_and_enter_submits_it() {
        let mut reader = reader();
        reader.replace("界tail");
        reader.apply(key(KeyCode::Home));
        reader.apply(key(KeyCode::Right));
        let newline = KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT);
        assert_eq!(reader.handle(Event::Key(newline)), Some(KeyAction::Ignored));
        assert_eq!(reader.line(), "界\ntail");
        assert_eq!(reader.composer.cursor(), 2);
        assert_eq!(reader.column(), 3);

        // The inserted break is a regular draft edit, including its caret.
        reader.apply(control('_'));
        assert_eq!(reader.line(), "界tail");
        assert_eq!(reader.column(), 2);
        reader.apply(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::ALT));
        assert_eq!(reader.line(), "界\ntail");
        assert_eq!(reader.column(), 3);
        typed(&mut reader, "second ");
        assert_eq!(
            reader.handle(Event::Key(key(KeyCode::Enter))),
            Some(KeyAction::Submit)
        );
        assert_eq!(reader.line(), "界\nsecond tail");
    }

    #[test]
    fn releasing_alt_enter_does_not_insert_another_newline() {
        let mut reader = reader();
        typed(&mut reader, "first");
        let mut newline = KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT);
        assert_eq!(reader.handle(Event::Key(newline)), Some(KeyAction::Ignored));
        newline.kind = KeyEventKind::Release;
        assert_eq!(reader.handle(Event::Key(newline)), None);
        assert_eq!(reader.line(), "first\n");
        assert_eq!(reader.column(), 6);
    }

    #[test]
    fn control_c_cancels_and_control_d_leaves_an_empty_line() {
        let mut reader = reader();
        assert_eq!(reader.apply(control('c')), KeyAction::Cancel);
        assert_eq!(reader.apply(control('d')), KeyAction::Interrupt);
        typed(&mut reader, "x");
        // On a line with content, control-d is a forward delete rather than an
        // exit, which is what the shell it imitates does.
        assert_eq!(reader.apply(control('d')), KeyAction::Ignored);
    }

    #[test]
    fn backspace_removes_the_character_before_the_cursor() {
        let mut reader = reader();
        typed(&mut reader, "abc");
        reader.apply(key(KeyCode::Backspace));
        assert_eq!(reader.line(), "ab");
    }

    #[test]
    fn the_arrow_keys_move_the_cursor() {
        let mut reader = reader();
        typed(&mut reader, "abc");
        reader.apply(key(KeyCode::Left));
        assert_eq!(reader.column(), 2);
        reader.apply(key(KeyCode::Right));
        assert_eq!(reader.column(), 3);
        reader.apply(key(KeyCode::Home));
        assert_eq!(reader.column(), 0);
        reader.apply(key(KeyCode::End));
        assert_eq!(reader.column(), 3);
    }

    #[test]
    fn the_vertical_arrows_are_reported_rather_than_applied() {
        // They move a picker or recall a prompt, both of which the caller owns,
        // so the reader must not consume them as cursor movement.
        let mut reader = reader();
        typed(&mut reader, "abc");
        assert_eq!(reader.apply(key(KeyCode::Up)), KeyAction::Up);
        assert_eq!(reader.apply(key(KeyCode::Down)), KeyAction::Down);
        assert_eq!(reader.line(), "abc");
        assert_eq!(reader.column(), 3);
    }

    #[test]
    fn recalling_walks_the_history_and_stops_at_the_newest() {
        let history = vec!["first".to_owned(), "second".to_owned()];
        let mut reader = reader();
        assert!(reader.recall_previous(&history));
        assert_eq!(reader.line(), "second");
        assert!(reader.recall_previous(&history));
        assert_eq!(reader.line(), "first");
        // At the oldest entry the walk stops rather than wrapping.
        assert!(!reader.recall_previous(&history));
        assert_eq!(reader.line(), "first");
        assert!(reader.recall_next(&history));
        assert_eq!(reader.line(), "second");
    }

    #[test]
    fn recalling_restores_the_draft_when_it_walks_past_the_newest() {
        // A half-typed line must survive a look back through the history.
        let history = vec!["earlier".to_owned()];
        let mut reader = reader();
        typed(&mut reader, "half typed");
        reader.recall_previous(&history);
        assert_eq!(reader.line(), "earlier");
        reader.recall_next(&history);
        assert_eq!(reader.line(), "half typed");
    }

    #[test]
    fn an_empty_history_recalls_nothing() {
        let mut reader = reader();
        typed(&mut reader, "kept");
        assert!(!reader.recall_previous(&[]));
        assert_eq!(reader.line(), "kept");
    }

    #[test]
    fn text_is_inserted_at_the_cursor_rather_than_appended() {
        // The point of a line editor is that the caret is where typing goes.
        let mut reader = reader();
        typed(&mut reader, "ac");
        reader.apply(key(KeyCode::Left));
        reader.apply(key(KeyCode::Char('b')));
        assert_eq!(reader.line(), "abc");
        assert_eq!(reader.column(), 2);
    }

    #[test]
    fn a_control_key_never_inserts_its_letter() {
        // Without the explicit arm these letters reach the line and a keystroke
        // meant as a command becomes text.
        let mut reader = reader();
        for c in ['p', 'n', 'o', 'r', 't', 'y'] {
            reader.apply(control(c));
        }
        assert_eq!(reader.line(), "");
    }

    #[test]
    fn control_u_and_control_k_cut_both_sides_of_the_cursor() {
        let mut reader = reader();
        typed(&mut reader, "hello world");
        reader.apply(key(KeyCode::Home));
        for _ in 0..6 {
            reader.apply(key(KeyCode::Right));
        }
        reader.apply(control('k'));
        assert_eq!(reader.line(), "hello ");
        reader.apply(control('u'));
        assert_eq!(reader.line(), "");
    }

    #[test]
    fn control_y_restores_control_u_text_with_the_caret_at_its_end() {
        let mut reader = reader();
        typed(&mut reader, "abc");
        assert_eq!(
            reader.handle(Event::Key(control('u'))),
            Some(KeyAction::Ignored)
        );
        assert_eq!(reader.line(), "");
        assert_eq!(reader.column(), 0);

        assert_eq!(
            reader.handle(Event::Key(control('y'))),
            Some(KeyAction::Ignored)
        );
        assert_eq!(reader.line(), "abc");
        assert_eq!(reader.column(), 3);
    }

    #[test]
    fn control_y_inserts_control_k_text_at_the_caret() {
        let mut reader = reader();
        typed(&mut reader, "ab界");
        reader.apply(key(KeyCode::Left));
        reader.apply(control('k'));
        assert_eq!(reader.line(), "ab");
        reader.apply(key(KeyCode::Home));

        assert_eq!(reader.apply(control('y')), KeyAction::Ignored);
        assert_eq!(reader.line(), "界ab");
        assert_eq!(reader.column(), 2);
    }

    #[test]
    fn control_y_without_killed_text_leaves_the_draft_and_caret_unchanged() {
        let mut reader = reader();
        typed(&mut reader, "abc");
        reader.apply(key(KeyCode::Left));

        assert_eq!(reader.apply(control('y')), KeyAction::Ignored);
        assert_eq!(reader.line(), "abc");
        assert_eq!(reader.column(), 2);
    }

    #[test]
    fn control_w_removes_the_word_before_the_cursor() {
        let mut reader = reader();
        typed(&mut reader, "one two");
        reader.apply(control('w'));
        assert_eq!(reader.line(), "one ");
    }

    #[test]
    fn undo_binding_restores_unicode_edits_and_their_carets() {
        for binding in [
            control('_'),
            control('7'),
            KeyEvent::new(
                KeyCode::Char('_'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ),
        ] {
            for grapheme in ["e\u{301}", "👍🏽", "👩‍💻", "界"] {
                for deletion in [KeyCode::Backspace, KeyCode::Delete] {
                    let mut reader = reader();
                    reader.replace("界ab");
                    reader.apply(key(KeyCode::Left));
                    let original = (reader.line().to_owned(), reader.composer.cursor());
                    reader.handle(Event::Paste(grapheme.to_owned()));
                    if deletion == KeyCode::Delete {
                        reader.apply(key(KeyCode::Left));
                    }
                    let inserted = (reader.line().to_owned(), reader.composer.cursor());
                    let inserted_column = reader.column();
                    reader.handle(Event::Key(key(deletion)));
                    assert_eq!(reader.line(), original.0);
                    // Undo restores the saved caret, even after navigation.
                    reader.apply(key(KeyCode::Home));

                    assert_eq!(reader.handle(Event::Key(binding)), Some(KeyAction::Ignored));
                    assert_eq!(reader.line(), inserted.0);
                    assert_eq!(reader.composer.cursor(), inserted.1);
                    assert_eq!(reader.column(), inserted_column);

                    assert_eq!(reader.handle(Event::Key(binding)), Some(KeyAction::Ignored));
                    assert_eq!(reader.line(), original.0);
                    assert_eq!(reader.composer.cursor(), original.1);
                    assert_eq!(reader.column(), 3);
                    // An exhausted undo history leaves the draft untouched.
                    assert_eq!(reader.handle(Event::Key(binding)), Some(KeyAction::Ignored));
                    assert_eq!(reader.line(), original.0);
                    assert_eq!(reader.composer.cursor(), original.1);
                }
            }
        }
    }

    #[test]
    fn releasing_undo_does_not_revert_another_edit() {
        let mut reader = reader();
        reader.replace("ab");
        reader.apply(key(KeyCode::Left));
        reader.handle(Event::Key(key(KeyCode::Char('x'))));
        reader.handle(Event::Key(key(KeyCode::Char('界'))));
        let mut undo = control('_');
        assert_eq!(reader.handle(Event::Key(undo)), Some(KeyAction::Ignored));
        assert_eq!(reader.line(), "axb");
        assert_eq!(reader.column(), 2);
        undo.kind = KeyEventKind::Release;
        assert_eq!(reader.handle(Event::Key(undo)), None);
        assert_eq!(reader.line(), "axb");
        assert_eq!(reader.column(), 2);
    }

    #[test]
    fn alt_r_redoes_unicode_edits_and_restores_their_carets() {
        let redo = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::ALT);
        for grapheme in ["e\u{301}", "👍🏽", "👩‍💻", "界"] {
            for deletion in [KeyCode::Backspace, KeyCode::Delete] {
                let mut reader = reader();
                reader.replace("界ab");
                reader.apply(key(KeyCode::Left));
                reader.handle(Event::Paste(grapheme.to_owned()));
                if deletion == KeyCode::Delete {
                    reader.apply(key(KeyCode::Left));
                }
                let inserted = (
                    reader.line().to_owned(),
                    reader.composer.cursor(),
                    reader.column(),
                );
                reader.handle(Event::Key(key(deletion)));
                let deleted = (
                    reader.line().to_owned(),
                    reader.composer.cursor(),
                    reader.column(),
                );
                reader.handle(Event::Key(control('_')));
                reader.handle(Event::Key(control('_')));
                assert_eq!(reader.line(), "界ab");
                // Moving after undo must not change the caret restored by redo.
                reader.apply(key(KeyCode::Home));

                for expected in [inserted, deleted.clone(), deleted] {
                    assert_eq!(reader.handle(Event::Key(redo)), Some(KeyAction::Ignored));
                    assert_eq!(reader.line(), expected.0);
                    assert_eq!(reader.composer.cursor(), expected.1);
                    assert_eq!(reader.column(), expected.2);
                }
            }
        }
    }

    #[test]
    fn releasing_alt_r_does_not_redo_another_edit() {
        let mut reader = reader();
        reader.replace("ab");
        reader.apply(key(KeyCode::Left));
        typed(&mut reader, "x界");
        reader.apply(control('_'));
        reader.apply(control('_'));
        let mut redo = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::ALT);
        assert_eq!(reader.handle(Event::Key(redo)), Some(KeyAction::Ignored));
        assert_eq!(reader.line(), "axb");
        assert_eq!(reader.column(), 2);
        redo.kind = KeyEventKind::Release;
        assert_eq!(reader.handle(Event::Key(redo)), None);
        assert_eq!(reader.line(), "axb");
        assert_eq!(reader.column(), 2);
    }

    #[test]
    fn alt_r_without_redo_history_leaves_the_draft_and_caret_unchanged() {
        let mut reader = reader();
        reader.replace("ab");
        reader.apply(key(KeyCode::Left));
        let redo = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::ALT);
        assert_eq!(reader.handle(Event::Key(redo)), Some(KeyAction::Ignored));
        assert_eq!(reader.line(), "ab");
        assert_eq!(reader.column(), 1);

        typed(&mut reader, "x");
        reader.apply(control('_'));
        typed(&mut reader, "界");
        assert_eq!(reader.handle(Event::Key(redo)), Some(KeyAction::Ignored));
        assert_eq!(reader.line(), "a界b");
        assert_eq!(reader.column(), 3);
    }

    #[test]
    fn alt_arrows_move_by_word() {
        let mut reader = reader();
        typed(&mut reader, "one two");
        let mut word_left = KeyEvent::new(KeyCode::Left, KeyModifiers::ALT);
        reader.apply(word_left);
        assert_eq!(reader.column(), 4);
        word_left = KeyEvent::new(KeyCode::Right, KeyModifiers::ALT);
        reader.apply(word_left);
        assert_eq!(reader.column(), 7);
    }

    #[test]
    fn clearing_empties_the_line() {
        let mut reader = reader();
        typed(&mut reader, "something");
        reader.clear();
        assert_eq!(reader.line(), "");
        assert_eq!(reader.column(), 0);
    }

    #[test]
    fn a_pasted_block_stays_on_the_line_rather_than_submitting_it() {
        // Without bracketed paste every line break in a pasted stack trace is
        // an Enter, so the first line starts a turn and each later line is
        // sent on its own.
        let mut reader = reader();
        typed(&mut reader, "why: ");
        let action = reader.handle(Event::Paste(
            "first line\r\n\tsecond line\rthird line".to_owned(),
        ));
        assert_eq!(action, Some(KeyAction::Ignored));
        assert_eq!(
            reader.line(),
            "why: first line\n\tsecond line\nthird line",
            "the pasted text was not kept whole"
        );
        // The pasted tab is text, not a request to complete.
        assert!(reader.line().contains('\t'));
    }

    #[test]
    fn a_paste_is_inserted_at_the_cursor() {
        let mut reader = reader();
        typed(&mut reader, "ac");
        reader.apply(key(KeyCode::Left));
        reader.handle(Event::Paste("b\nb".to_owned()));
        assert_eq!(reader.line(), "ab\nbc");
    }

    #[test]
    fn a_pasted_escape_sequence_does_not_reach_the_line() {
        // The line is drawn back to the terminal, so a sequence in it would act.
        let mut reader = reader();
        reader.handle(Event::Paste("a\u{1b}]52;c;eA==\u{7}b\u{1b}[2Jc".to_owned()));
        assert_eq!(reader.line(), "abc");
    }

    #[test]
    fn a_pasted_line_is_drawn_on_one_row_with_the_caret_after_it() {
        // A raw line break written to a terminal in raw mode moves down without
        // returning, so the row would spill into the rows below it.
        let mut reader = reader();
        reader.handle(Event::Paste("one\ntwo".to_owned()));
        let row = crate::transcript::render_prompt("> ", reader.line(), 80);
        assert!(!row.contains('\n'), "{row:?}");
        assert_eq!(
            crate::width::str_width(&row),
            2 + reader.column(),
            "the caret is not after the drawn text: {row:?}"
        );
    }

    #[test]
    fn a_secret_is_built_from_keys_and_pastes_and_ends_at_enter() {
        let mut secret = String::new();
        for c in "sk-ab".chars() {
            assert_eq!(
                secret_event(&mut secret, Event::Key(key(KeyCode::Char(c)))),
                SecretStep::Continue
            );
        }
        secret_event(&mut secret, Event::Key(key(KeyCode::Backspace)));
        secret_event(&mut secret, Event::Paste("cd\r\n".to_owned()));
        assert_eq!(
            secret_event(&mut secret, Event::Key(key(KeyCode::Enter))),
            SecretStep::Submit
        );
        assert_eq!(secret, "sk-acd");
    }

    #[test]
    fn a_secret_read_stops_at_control_c_and_at_the_end_of_input() {
        let mut secret = String::new();
        assert_eq!(
            secret_event(&mut secret, Event::Key(control('d'))),
            SecretStep::End
        );
        secret.push_str("typed");
        // With text on the line, Control-D is not the end of input.
        assert_eq!(
            secret_event(&mut secret, Event::Key(control('d'))),
            SecretStep::Continue
        );
        secret_event(&mut secret, Event::Key(control('u')));
        assert_eq!(secret, "");
        assert_eq!(
            secret_event(&mut secret, Event::Key(control('c'))),
            SecretStep::Interrupt
        );
    }

    #[test]
    fn worker_panic_hook_is_scoped_to_the_catching_thread() {
        if std::env::var_os("RUNE_R059_HOOK_CHILD").is_none() {
            let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
                .args([
                    "--exact",
                    "input::tests::worker_panic_hook_is_scoped_to_the_catching_thread",
                    "--nocapture",
                ])
                .env("RUNE_R059_HOOK_CHILD", "1")
                .output()
                .expect("hook fixture subprocess");
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        // Only this subprocess changes the global hook. Fatal/unmanaged panics
        // must keep reaching it while a different worker is being caught.
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let recorded = std::sync::Arc::clone(&calls);
        std::panic::set_hook(Box::new(move |_| {
            recorded.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }));
        assert!(
            catch_worker_panic(|| {
                assert!(catch_worker_panic(|| panic!("nested caught panic")).is_err());
                assert!(CATCHING_WORKER_PANIC.get());
                assert!(
                    std::thread::spawn(|| panic!("other thread"))
                        .join()
                        .is_err()
                );
                panic!("caught worker panic");
            })
            .is_err()
        );
        assert!(!CATCHING_WORKER_PANIC.get());
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(catch_worker_panic(|| 42).expect("successful work"), 42);
        assert!(!CATCHING_WORKER_PANIC.get());
        assert!(std::panic::catch_unwind(|| panic!("ordinary panic")).is_err());
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 2);
    }

    #[test]
    fn restoring_turns_paste_off_and_shows_the_cursor() {
        // What a panic hook writes before an aborting build ends the process;
        // raw mode is restored beside it through the terminal settings.
        let out = crate::modes::restore_bytes(&crate::modes::ModeState {
            raw: true,
            bracketed_paste: true,
            ..crate::modes::ModeState::default()
        });
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("\u{1b}[?2004l"), "{text:?}");
        assert!(text.contains("\u{1b}[?25h"), "{text:?}");
    }

    #[test]
    fn ctrl_z_is_a_suspend_key() {
        let mut reader = reader();
        reader.replace("draft");
        let action = reader.apply(control('z'));
        if cfg!(unix) {
            assert_eq!(action, KeyAction::Suspend);
        } else {
            assert_eq!(action, KeyAction::Ignored);
        }
        assert_eq!(reader.line(), "draft");
    }

    #[test]
    fn the_effort_and_model_keys_are_actions_except_over_a_menu() {
        let mut reader = reader();
        reader.replace("draft");
        let alt_e = KeyEvent::new(KeyCode::Char('e'), KeyModifiers::ALT);
        assert_eq!(reader.apply(alt_e), KeyAction::EffortCycle);
        assert_eq!(reader.apply(control('p')), KeyAction::ModelCycle);
        assert_eq!(reader.line(), "draft");
        reader.set_menu_open(true);
        assert_eq!(reader.apply(alt_e), KeyAction::Ignored);
        assert_eq!(reader.apply(control('p')), KeyAction::Ignored);
        assert_eq!(reader.line(), "draft");
    }

    #[test]
    fn alt_t_cycles_reasoning_and_inserts_nothing() {
        let mut reader = reader();
        reader.replace("draft");
        let action = reader.apply(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::ALT));
        assert_eq!(action, KeyAction::CycleReasoning);
        assert_eq!(reader.line(), "draft");
        assert!(
            render_bindings_help(true, &Keymap::defaults())
                .contains("Alt-T         cycle how reasoning is shown")
        );
    }

    #[test]
    fn a_rebound_queue_key_returns_the_queue_action() {
        let mut reader = reader();
        reader.set_context(Context::Turn);
        let tab = key(KeyCode::Tab);
        let control_q = control('q');
        assert_eq!(reader.apply(tab), KeyAction::Queue);
        assert_eq!(reader.apply(control_q), KeyAction::Ignored);

        let mut file = rune_core::SortedMap::new();
        file.insert("queue".to_owned(), vec!["ctrl+q".to_owned()]);
        reader.set_keymap(Keymap::with_overrides(&file).expect("valid"));
        assert_eq!(reader.apply(control_q), KeyAction::Queue);
        assert_eq!(reader.apply(tab), KeyAction::Complete);
        reader.set_context(Context::Editor);
        assert_eq!(reader.apply(control_q), KeyAction::Ignored);
        assert_eq!(reader.apply(tab), KeyAction::Complete);
        assert_eq!(reader.line(), "");
    }

    #[test]
    fn a_rebound_clear_key_leaves_escape_to_menus_only() {
        let mut file = rune_core::SortedMap::new();
        file.insert("clear".to_owned(), vec!["ctrl+l".to_owned()]);
        file.insert("interrupt".to_owned(), vec!["ctrl+n".to_owned()]);
        let mut reader = reader();
        reader.set_keymap(Keymap::with_overrides(&file).expect("valid"));
        let escape = key(KeyCode::Esc);
        reader.set_context(Context::Editor);
        assert_eq!(reader.apply(escape), KeyAction::Ignored);
        assert_eq!(reader.apply(control('l')), KeyAction::Escape);
        reader.set_context(Context::Menu);
        assert_eq!(reader.apply(escape), KeyAction::Escape);
        reader.set_context(Context::Turn);
        typed(&mut reader, "draft");
        assert_eq!(reader.apply(escape), KeyAction::Ignored);
        assert_eq!(reader.line(), "draft");
        assert_eq!(reader.apply(control('n')), KeyAction::Escape);
        assert_eq!(reader.apply(control('l')), KeyAction::Ignored);
        assert_eq!(reader.line(), "");
    }

    #[test]
    fn the_bindings_help_shows_the_keys_in_use() {
        let help = render_bindings_help(true, &Keymap::defaults());
        assert!(help.contains("Shift-Tab"), "{help}");
        assert!(help.contains("Home / Ctrl-A"), "{help}");
        assert!(help.contains("(mode_cycle)"), "{help}");
        let mut file = rune_core::SortedMap::new();
        file.insert("transcript".to_owned(), vec!["ctrl+s".to_owned()]);
        let help = render_bindings_help(true, &Keymap::with_overrides(&file).expect("valid"));
        let row = help
            .lines()
            .find(|line| line.ends_with("(transcript)"))
            .expect("a transcript row");
        assert!(row.contains("Ctrl-S") && !row.contains("Ctrl-O"), "{row}");
    }

    #[test]
    fn shift_tab_cycles_modes() {
        let mut reader = reader();
        reader.replace("draft");
        let back_tab = KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(reader.apply(back_tab), KeyAction::ModeCycle);
        assert_eq!(reader.line(), "draft");
        reader.set_menu_open(true);
        assert_eq!(reader.apply(back_tab), KeyAction::Ignored);
        reader.set_menu_open(false);
        assert_eq!(reader.apply(back_tab), KeyAction::ModeCycle);
    }

    fn image_fixture(name: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(name);
        std::fs::write(&path, b"\x89PNG\r\n\x1a\nfixture").expect("image");
        (dir, path)
    }

    #[test]
    fn a_pasted_image_path_attaches() {
        let (_dir, path) = image_fixture("shot.png");
        let mut pasted = reader();
        pasted.replace("see");
        pasted.paste(&format!("{}\n", path.display()));
        assert_eq!(pasted.images().len(), 1);
        assert!(
            pasted.line().starts_with("see [image #1: shot.png 0 KB]"),
            "{}",
            pasted.line()
        );
        let mut refused = reader();
        refused.set_images_allowed(false);
        refused.paste(&path.display().to_string());
        assert!(refused.images().is_empty());
        assert!(refused.take_image_refusal());
        assert!(!refused.take_image_refusal());
    }

    // A backslash escapes a space only where it is not the path separator.
    #[cfg(unix)]
    #[test]
    fn an_escaped_dropped_path_attaches() {
        let (_dir, path) = image_fixture("my shot.PNG");
        let escaped = path.display().to_string().replace(' ', "\\ ");
        let mut pasted = reader();
        pasted.paste(&escaped);
        assert_eq!(pasted.images().len(), 1, "{}", pasted.line());
        let mut quoted = reader();
        quoted.paste(&format!("'{}'", path.display()));
        assert_eq!(quoted.images().len(), 1);
        let mut url = reader();
        url.paste(&format!(
            "file://{}",
            path.display().to_string().replace(' ', "%20")
        ));
        assert_eq!(url.images().len(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn a_dropped_windows_path_attaches() {
        let (_dir, path) = image_fixture("my shot.PNG");
        let shown = path.display().to_string();
        // Windows Terminal and Explorer quote a path that has a space.
        let mut quoted = reader();
        quoted.paste(&format!("\"{shown}\""));
        assert_eq!(quoted.images().len(), 1, "{}", quoted.line());
        let mut single = reader();
        single.paste(&format!("'{shown}'"));
        assert_eq!(single.images().len(), 1, "{}", single.line());
        let mut url = reader();
        url.paste(&format!(
            "file:///{}",
            shown.replace('\\', "/").replace(' ', "%20")
        ));
        assert_eq!(url.images().len(), 1, "{}", url.line());
        // A path without a space needs no quotes.
        let (_plain_dir, plain) = image_fixture("shot.png");
        let mut bare = reader();
        bare.paste(&plain.display().to_string());
        assert_eq!(bare.images().len(), 1, "{}", bare.line());
    }

    #[test]
    fn a_pasted_text_path_stays_text() {
        let (dir, _path) = image_fixture("shot.png");
        let text = dir.path().join("notes.txt");
        std::fs::write(&text, "notes").expect("text");
        let mut pasted = reader();
        pasted.paste(&text.display().to_string());
        assert!(pasted.images().is_empty());
        assert_eq!(pasted.line(), text.display().to_string());
        let missing = dir.path().join("gone.png");
        let mut absent = reader();
        absent.paste(&missing.display().to_string());
        assert!(absent.images().is_empty());
    }

    #[test]
    fn a_letter_with_more_text_behind_it_is_no_answer() {
        let key = |code, kind| Event::Key(KeyEvent::new_with_kind(code, KeyModifiers::NONE, kind));
        let press = |ch| key(KeyCode::Char(ch), KeyEventKind::Press);
        let mut reader = reader();
        reader.replace("fix ");
        reader.set_context(Context::Approval);
        assert_eq!(
            reader.choice_event(press('a')),
            Some(ChoiceKey::Bound("approve_session"))
        );
        assert_eq!(reader.answered_with, Some('a'));
        // Letting go of the key, or holding it, says nothing.
        let released = key(KeyCode::Char('a'), KeyEventKind::Release);
        assert_eq!(reader.typing_after('a', released), None);
        let held = key(KeyCode::Char('a'), KeyEventKind::Repeat);
        assert_eq!(reader.typing_after('a', held), None);
        assert_eq!(reader.typing_after('a', press('a')), None);
        let enter = key(KeyCode::Enter, KeyEventKind::Press);
        assert_eq!(reader.typing_after('a', enter), Some(false));
        assert_eq!(reader.line(), "fix ");
        assert_eq!(reader.typing_after('a', press('n')), Some(true));
        assert_eq!(reader.line(), "fix an");
        // A letter that answers is no longer remembered after another key.
        reader.choice_event(key(KeyCode::Esc, KeyEventKind::Press));
        assert_eq!(reader.answered_with, None);
    }

    #[test]
    fn poll_choice_key_reports_plain_characters() {
        let mut reader = reader();
        reader.replace("draft");
        let plain = Event::Key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert_eq!(reader.choice_event(plain), Some(ChoiceKey::Char('y')));
        let shifted = Event::Key(KeyEvent::new(KeyCode::Char('Y'), KeyModifiers::SHIFT));
        assert_eq!(reader.choice_event(shifted), Some(ChoiceKey::Char('Y')));
        let control = Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(
            reader.choice_event(control),
            Some(ChoiceKey::Action(KeyAction::Cancel))
        );
        let enter = Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            reader.choice_event(enter),
            Some(ChoiceKey::Action(KeyAction::Submit))
        );
        assert_eq!(reader.choice_event(Event::Paste("y".to_owned())), None);
        assert_eq!(reader.line(), "draft");

        // In the approval keys a bound key reports its action, and a key file
        // moves it.
        reader.set_context(Context::Approval);
        let key = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
        assert_eq!(
            reader.choice_event(key(KeyCode::Char('y'))),
            Some(ChoiceKey::Bound("approve_once"))
        );
        assert_eq!(
            reader.choice_event(key(KeyCode::Esc)),
            Some(ChoiceKey::Bound("deny"))
        );
        assert_eq!(
            reader.choice_event(key(KeyCode::Tab)),
            Some(ChoiceKey::Bound("deny_with_message"))
        );
        let mut file = rune_core::SortedMap::new();
        file.insert("approve_once".to_owned(), vec!["o".to_owned()]);
        reader.set_keymap(Keymap::with_overrides(&file).expect("valid"));
        assert_eq!(
            reader.choice_event(key(KeyCode::Char('o'))),
            Some(ChoiceKey::Bound("approve_once"))
        );
        assert_eq!(
            reader.choice_event(key(KeyCode::Char('y'))),
            Some(ChoiceKey::Char('y'))
        );
    }

    #[test]
    fn question_mark_opens_help_only_on_an_empty_idle_draft() {
        let mut reader = reader();
        reader.set_context(Context::Editor);
        let question = KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE);
        assert_eq!(reader.apply(question), KeyAction::Help);
        assert_eq!(reader.line(), "");
        reader.replace("why");
        assert_eq!(reader.apply(question), KeyAction::Ignored);
        assert_eq!(reader.line(), "why?");
        reader.clear();
        reader.set_context(Context::Turn);
        assert_eq!(reader.apply(question), KeyAction::Ignored);
        assert_eq!(reader.line(), "?");
    }

    #[test]
    fn ctrl_t_toggles_the_plan_at_the_prompt_and_during_a_turn() {
        let mut reader = reader();
        reader.replace("draft");
        let ctrl_t = KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL);
        assert_eq!(reader.apply(ctrl_t), KeyAction::TogglePlan);
        assert_eq!(reader.line(), "draft");
        reader.set_context(Context::Turn);
        assert_eq!(reader.apply(ctrl_t), KeyAction::TogglePlan);
        assert_eq!(reader.line(), "draft");
    }

    #[test]
    fn a_resize_is_not_input() {
        let mut reader = reader();
        assert_eq!(reader.handle(Event::Resize(80, 24)), None);
        assert_eq!(reader.line(), "");
    }

    #[test]
    fn a_wide_character_advances_the_column_by_its_display_width() {
        // The column is a display column, which is what places the cursor.
        let mut reader = reader();
        typed(&mut reader, "書");
        assert_eq!(reader.column(), 2);
    }

    #[test]
    fn ctrl_o_on_a_chip_expands_it() {
        let mut reader = reader();
        reader.set_context(Context::Editor);
        typed(&mut reader, "x ");
        reader.paste("one\ntwo\nthree\nfour");
        assert_eq!(reader.line(), "x [pasted #1: 4 lines]");
        assert_eq!(reader.expanded_line(), "x one\ntwo\nthree\nfour");
        assert!(reader.caret_on_chip());
        assert_eq!(reader.apply(control('o')), KeyAction::ExpandChip);
        assert_eq!(reader.line(), "x [pasted #1: 4 lines]");
        assert!(reader.expand_chip_at_caret());
        assert_eq!(reader.line(), "x one\ntwo\nthree\nfour");
        // Off the chip, and always during a turn, the key opens the viewer.
        assert_eq!(reader.apply(control('o')), KeyAction::Transcript);
        reader.apply(control('_'));
        assert_eq!(reader.line(), "x [pasted #1: 4 lines]");
        reader.set_context(Context::Turn);
        assert_eq!(reader.apply(control('o')), KeyAction::Transcript);
        reader.set_context(Context::Editor);
        reader.apply(key(KeyCode::Home));
        assert_eq!(reader.apply(control('o')), KeyAction::Transcript);
    }

    #[test]
    fn burst_enter_inserts_a_newline() {
        let mut reader = reader();
        reader.burst_enabled = true;
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        for (ms, code) in [
            (0, KeyCode::Char('a')),
            (2, KeyCode::Char('b')),
            (4, KeyCode::Enter),
            (6, KeyCode::Char('c')),
            (8, KeyCode::Char('d')),
        ] {
            assert_eq!(reader.apply_at(key(code), at(ms)), KeyAction::Ignored);
        }
        assert_eq!(reader.line(), "ab\ncd");
        // Inside the grace after the last pasted key Enter is still text,
        // and Tab is a tab rather than a completion.
        assert_eq!(
            reader.apply_at(key(KeyCode::Tab), at(100)),
            KeyAction::Ignored
        );
        assert_eq!(
            reader.apply_at(key(KeyCode::Enter), at(110)),
            KeyAction::Ignored
        );
        assert_eq!(reader.line(), "ab\ncd\t\n");
        // After it, Enter submits again.
        assert_eq!(
            reader.apply_at(key(KeyCode::Enter), at(400)),
            KeyAction::Submit
        );
    }

    /// A Windows console hands a line feed over as Ctrl with Enter.
    #[cfg(windows)]
    #[test]
    fn a_line_feed_is_a_line_break() {
        let feed = KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL);
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        for ending in [&[feed][..], &[key(KeyCode::Enter), feed]] {
            let mut reader = reader();
            reader.burst_enabled = true;
            reader.set_context(Context::Editor);
            let mut ms = 0;
            for letter in "one two three".chars() {
                if letter == ' ' {
                    for key in ending {
                        assert_eq!(reader.apply_at(*key, at(ms)), KeyAction::Ignored);
                        ms += 1;
                    }
                } else {
                    reader.apply_at(key(KeyCode::Char(letter)), at(ms));
                    ms += 1;
                }
            }
            assert_eq!(reader.line(), "one\ntwo\nthree");
            // Alone it is what Ctrl-J is, and does nothing to the Enter after it.
            assert_eq!(reader.apply_at(feed, at(1_000)), KeyAction::Ignored);
            assert_eq!(reader.line(), "one\ntwo\nthree\n");
            let enter = reader.apply_at(key(KeyCode::Enter), at(2_000));
            assert_eq!(enter, KeyAction::Submit);
        }
        // Somebody can give the two keys a meaning of their own.
        let mut keys = rune_core::SortedMap::new();
        keys.insert("queue".to_owned(), vec!["ctrl+enter".to_owned()]);
        let mut reader = reader();
        reader.burst_enabled = true;
        reader.set_context(Context::Turn);
        reader.set_keymap(Keymap::with_overrides(&keys).expect("keys"));
        assert_eq!(reader.apply_at(feed, at(0)), KeyAction::Queue);
    }

    #[test]
    fn an_enter_soon_after_a_paste_is_told_from_one_of_it() {
        let mut reader = reader();
        reader.burst_enabled = true;
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        for (ms, letter) in ['a', 'b', 'c', 'd'].into_iter().enumerate() {
            let ms = u64::try_from(ms).expect("few");
            reader.apply_at(key(KeyCode::Char(letter)), at(ms));
        }
        // Right behind the others it is a line of the paste.
        reader.apply_at(key(KeyCode::Enter), at(5));
        assert!(!reader.took_enter_for_paste());
        reader.apply_at(key(KeyCode::Char('e')), at(6));
        reader.apply_at(key(KeyCode::Enter), at(80));
        assert!(reader.took_enter_for_paste());
        reader.apply_at(key(KeyCode::Char('f')), at(500));
        assert!(!reader.took_enter_for_paste());
    }

    /// What a read makes of a key that waited while the program was busy.
    fn waited(reader: &mut KeyReader, code: KeyCode, first: bool, last: bool) -> KeyAction {
        let came = Arrival {
            queued: true,
            away: first,
            last,
        };
        reader
            .handle_at(Event::Key(key(code)), Instant::now(), came)
            .expect("a key")
    }

    /// Types `text` all at once, as it arrives after the program was busy, with a
    /// line break for Enter. Returns what the last key asked for.
    fn all_waited(reader: &mut KeyReader, text: &str) -> KeyAction {
        let last = text.chars().count().saturating_sub(1);
        let mut asked = KeyAction::Ignored;
        for (at, ch) in text.chars().enumerate() {
            assert_eq!(asked, KeyAction::Ignored, "before the end of {text:?}");
            let code = match ch {
                '\n' => KeyCode::Enter,
                '\u{8}' => KeyCode::Backspace,
                ch => KeyCode::Char(ch),
            };
            asked = waited(reader, code, at == 0, at == last);
        }
        asked
    }

    #[test]
    fn a_line_that_waited_is_sent_by_the_enter_at_its_end() {
        let mut reader = reader();
        reader.burst_enabled = true;
        assert_eq!(all_waited(&mut reader, "fix it\n"), KeyAction::Submit);
        assert_eq!(reader.line(), "fix it");
        assert!(!reader.took_enter_for_paste());
        // Put right on the way.
        reader.clear();
        let typed = "fix itt\u{8} now\n";
        assert_eq!(all_waited(&mut reader, typed), KeyAction::Submit);
        assert_eq!(reader.line(), "fix it now");
        // Also when what was sent before it had come all at once.
        reader.clear();
        let start = Instant::now();
        for (ms, ch) in (0..).zip("first".chars()) {
            reader.apply_at(key(KeyCode::Char(ch)), start + Duration::from_millis(ms));
        }
        reader.end_burst();
        let later = start + Duration::from_millis(300);
        let sent = reader.apply_at(key(KeyCode::Enter), later);
        assert_eq!(sent, KeyAction::Submit);
        reader.clear();
        assert_eq!(all_waited(&mut reader, "fix it\n"), KeyAction::Submit);
        // The Enter that comes a moment after what waited, at the pace of typing.
        reader.clear();
        assert_eq!(all_waited(&mut reader, "fix it"), KeyAction::Ignored);
        let soon = Instant::now() + Duration::from_millis(30);
        assert_eq!(
            reader.apply_at(key(KeyCode::Enter), soon),
            KeyAction::Submit
        );
    }

    #[test]
    fn more_lines_that_waited_are_a_paste_and_that_is_said() {
        let mut reader = reader();
        reader.burst_enabled = true;
        let pasted = "first line\nsecond line\n";
        assert_eq!(all_waited(&mut reader, pasted), KeyAction::Ignored);
        assert_eq!(reader.line(), pasted);
        reader.end_burst();
        assert!(reader.took_enter_for_paste());
        // The next key takes the notice away.
        reader.apply(key(KeyCode::Char('x')));
        waited(&mut reader, KeyCode::Char('y'), true, true);
        assert!(!reader.took_enter_for_paste());
        // What waits behind the first part of a paste goes on with it.
        reader.clear();
        reader.burst = Burst::default();
        let start = Instant::now();
        for (ms, ch) in (0..).zip("some text".chars()) {
            reader.apply_at(key(KeyCode::Char(ch)), start + Duration::from_millis(ms));
        }
        assert_eq!(all_waited(&mut reader, " more\n"), KeyAction::Ignored);
        assert_eq!(reader.line(), "some text more\n");
    }

    #[test]
    fn what_was_typed_before_the_start_is_sent_when_it_was_sent() {
        let mut reader = reader();
        reader.take_early("fix it\n", false);
        assert_eq!(reader.line(), "fix it");
        assert_eq!(reader.owed.take(), Some(KeyAction::Submit));
        for (text, pasted, kept, told) in [
            ("fix", false, "fix", false),
            ("\n", false, "", false),
            ("a\nb\n", false, "a\nb", true),
            ("a line\n", true, "a line", false),
        ] {
            let mut reader = self::reader();
            reader.take_early(text, pasted);
            assert_eq!(reader.line(), kept, "{text:?}");
            assert_ne!(reader.owed.take(), Some(KeyAction::Submit), "{text:?}");
            assert_eq!(reader.took_enter_for_paste(), told, "{text:?}");
        }
    }

    #[test]
    fn slow_typing_is_not_a_burst() {
        let mut plain = reader();
        let mut reader = reader();
        reader.burst_enabled = true;
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        assert_eq!(
            reader.apply_at(key(KeyCode::Char('a')), at(0)),
            KeyAction::Ignored
        );
        assert_eq!(
            reader.apply_at(key(KeyCode::Char('b')), at(90)),
            KeyAction::Ignored
        );
        assert_eq!(
            reader.apply_at(key(KeyCode::Enter), at(180)),
            KeyAction::Submit
        );
        assert_eq!(reader.line(), "ab");
        // Two quick keys are not yet a burst.
        reader.clear();
        reader.apply_at(key(KeyCode::Char('o')), at(1000));
        assert_eq!(
            reader.apply_at(key(KeyCode::Enter), at(1003)),
            KeyAction::Submit
        );
        // Off, as it is by default where the terminal brackets pastes, a
        // fast Enter submits.
        typed(&mut plain, "ab");
        assert_eq!(
            plain.apply_at(key(KeyCode::Enter), at(0)),
            KeyAction::Submit
        );
    }

    #[test]
    fn a_large_burst_becomes_a_chip_when_it_ends() {
        let mut reader = reader();
        reader.burst_enabled = true;
        typed(&mut reader, "see ");
        let start = Instant::now();
        let mut ms = 1000u64;
        for line in ["l1", "l2", "l3", "l4"] {
            for c in line.chars() {
                reader.apply_at(key(KeyCode::Char(c)), start + Duration::from_millis(ms));
                ms += 1;
            }
            reader.apply_at(key(KeyCode::Enter), start + Duration::from_millis(ms));
            ms += 1;
        }
        assert_eq!(reader.line(), "see l1\nl2\nl3\nl4\n");
        reader.end_burst();
        assert_eq!(reader.line(), "see [pasted #1: 4 lines]");
        assert_eq!(reader.expanded_line(), "see l1\nl2\nl3\nl4\n");
        // The collapse is one edit.
        reader.apply(control('_'));
        assert_eq!(reader.line(), "see l1\nl2\nl3\nl4\n");
    }

    /// A busy machine pauses in the middle of a paste.
    #[test]
    fn a_paste_that_pauses_is_still_one() {
        let mut reader = reader();
        reader.burst_enabled = true;
        let begun = Instant::now();
        let feed = |reader: &mut KeyReader, text: &str, from: u64| {
            for (ms, c) in (from..).zip(text.chars()) {
                let code = if c == '\n' {
                    KeyCode::Enter
                } else {
                    KeyCode::Char(c)
                };
                reader.apply_at(key(code), begun + Duration::from_millis(ms));
            }
            reader.end_burst();
        };
        typed(&mut reader, "see ");
        feed(&mut reader, "l1\nl2\nl3\nl4\n", 1_000);
        assert_eq!(reader.line(), "see [pasted #1: 4 lines]");
        // Then two keys, and the rest after another pause.
        feed(&mut reader, "l5", 1_300);
        feed(&mut reader, "+\nl6\nl7\n", 1_600);
        assert_eq!(reader.line(), "see [pasted #1: 7 lines]");
        assert_eq!(reader.expanded_line(), "see l1\nl2\nl3\nl4\nl5+\nl6\nl7\n");
        // Much later it is something else.
        feed(&mut reader, "and more", 5_000);
        assert_eq!(reader.line(), "see [pasted #1: 7 lines]and more");

        // The path of an image in two pieces.
        let dir = tempfile::tempdir().expect("folder");
        let picture = dir.path().join("shot.png");
        std::fs::write(&picture, [0x89, b'P', b'N', b'G', 13, 10, 26, 10]).expect("picture");
        let path = picture.display().to_string();
        let (one, two) = path.split_at(path.len() / 2);
        let mut reader = self::reader();
        reader.burst_enabled = true;
        feed(&mut reader, one, 0);
        feed(&mut reader, two, 400);
        assert_eq!(reader.images().len(), 1, "{}", reader.line());
        // Its last letters one by one.
        let mut reader = self::reader();
        reader.burst_enabled = true;
        let (most, last) = path.split_at(path.len() - 3);
        feed(&mut reader, most, 0);
        for (letter, at) in last.chars().zip([400, 700, 1_000]) {
            assert!(reader.images().is_empty());
            feed(&mut reader, &letter.to_string(), at);
        }
        assert_eq!(reader.images().len(), 1, "{}", reader.line());
        // Its first letters one by one, behind a word of the message.
        let mut reader = self::reader();
        reader.burst_enabled = true;
        typed(&mut reader, "see ");
        let (first, most) = path.split_at(2);
        for (letter, at) in first.chars().zip([0, 100]) {
            reader.apply_at(
                key(KeyCode::Char(letter)),
                begun + Duration::from_millis(at),
            );
        }
        feed(&mut reader, most, 200);
        assert_eq!(reader.images().len(), 1, "{}", reader.line());
        assert!(
            reader.line().starts_with("see [image #1"),
            "{}",
            reader.line()
        );
        // What is typed right behind a paste stays outside of it.
        let mut reader = self::reader();
        reader.burst_enabled = true;
        feed(&mut reader, "aaa\nb\nc\nd\n", 0);
        feed(&mut reader, "x", 300);
        assert_eq!(reader.line(), "[pasted #1: 4 lines]x");
    }
}

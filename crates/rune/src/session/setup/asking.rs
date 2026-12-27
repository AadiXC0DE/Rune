//! The questions a connection leads to, one at a time under the prompt, with the draft
//! set aside: an address, a key, a yes. What was typed is still there after a failure.

use rune_core::config::Settings;
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::secrets::{key_among, may_be_key};
use rune_term::footer::UiState;
use rune_term::input::{KeyAction, KeyReader};
use rune_term::theme::Slot;
use rune_term::transcript;

use super::super::composer::{next_key, suspend_session};
use super::super::screen::LiveSink;
use super::super::text::styled;
use super::super::{SessionHost, Standing, lock_value};
use super::fitted;
use crate::connect_flow::{self, Key};
use crate::provider_setup;

/// Said beside a question that can be left without a check.
const SAVE: &str = "ctrl-s save without checking";

/// Draws a prompt that is not the draft, with rows under it.
fn draw(
    host: &SessionHost,
    out: &LiveSink,
    shown: &str,
    column: usize,
    menu: &[String],
) -> Result<()> {
    host.refresh_size();
    let mut sink = out
        .lock()
        .map_err(|_| RuneError::new(ErrorCode::Internal, "the output lock was poisoned"))?;
    let (rows, caret) = transcript::render_draft_at(
        &crate::session::composer::open_marker(host),
        shown,
        column,
        usize::from(host.width()),
    );
    let ui = Some(UiState::Card);
    let painted = host.paint_in(ui, &[], None, &rows, &[], menu, caret, false)?;
    if !painted.is_empty() {
        sink.write_all(&painted)?;
        sink.flush()?;
    }
    Ok(())
}

/// Lays out keys, `enter connect   esc back`, without parting a key from what it does.
pub(in crate::session) fn key_rows(keys: &str, width: usize) -> Vec<String> {
    let mut rows: Vec<String> = Vec::new();
    for key in keys.split("   ") {
        match rows.last_mut() {
            Some(row) if row.len().saturating_add(key.len()).saturating_add(3) <= width => {
                row.push_str("   ");
                row.push_str(key);
            }
            _ => rows.push(key.to_owned()),
        }
    }
    rows
}

/// The rows of a question: the reason it is asked again, what is asked, what helps, and
/// its keys. Nothing of it is cut but on a terminal too low for all.
fn rows(
    host: &SessionHost,
    problem: Option<&str>,
    title: &str,
    notes: &[String],
    keys: &str,
) -> Vec<String> {
    let width = usize::from(host.width()).saturating_sub(1).max(1);
    let theme = host.theme();
    let dim = theme.sgr(Slot::Dim, host.depth);
    let warning = theme.sgr(Slot::Warning, host.depth);
    let wrap = |text: &str| rune_term::width::wrap(text, width);
    let mut rows: Vec<String> = problem
        .map(wrap)
        .unwrap_or_default()
        .iter()
        .take(6)
        .map(|line| styled(&warning, line))
        .collect();
    rows.extend(wrap(title));
    let helps = notes.iter().flat_map(|note| wrap(note));
    rows.extend(
        helps
            .chain(key_rows(keys, width))
            .map(|line| styled(&dim, &line)),
    );
    fitted(rows, width, host.ascii)
}

/// A question that is answered with one line.
pub(super) struct Field<'a> {
    pub(super) title: String,
    /// What helps to answer it.
    pub(super) notes: Vec<String>,
    /// Whether the answer is a secret, which is counted and never drawn.
    pub(super) hidden: bool,
    /// What stands in it at first.
    pub(super) initial: String,
    /// What went wrong before.
    pub(super) problem: Option<String>,
    /// What Enter does.
    pub(super) goes_on: &'a str,
    /// Whether Ctrl-S takes the answer without a check.
    pub(super) save: bool,
    /// The page Ctrl-O opens.
    pub(super) page: Option<&'static str>,
    /// Turns the answer into what is used, or says what is wrong with it.
    pub(super) check: &'a dyn Fn(&str) -> std::result::Result<String, String>,
}

impl<'a> Field<'a> {
    pub(super) fn new(
        title: impl Into<String>,
        check: &'a dyn Fn(&str) -> std::result::Result<String, String>,
    ) -> Self {
        Self {
            title: title.into(),
            notes: Vec::new(),
            hidden: false,
            initial: String::new(),
            problem: None,
            goes_on: "continue",
            save: false,
            page: None,
            check,
        }
    }
}

/// An answer, and whether it is to be used without a check.
pub(super) struct Filled {
    pub(super) text: String,
    pub(super) unchecked: bool,
}

/// Asks a question. `None` on Escape.
pub(super) fn ask(
    host: &SessionHost,
    reader: &mut KeyReader,
    out: &LiveSink,
    field: Field<'_>,
) -> Result<Option<Filled>> {
    let mut problem = field.problem;
    let save = if field.save {
        format!("   {SAVE}")
    } else {
        String::new()
    };
    let keys = format!("enter {}{save}   esc back", field.goes_on);
    reader.with_temporary_line(|answer| {
        answer.replace(&field.initial);
        // One pressed before was for something else.
        answer.take_save();
        loop {
            let text = answer.expanded_line().trim().to_owned();
            let menu = rows(host, problem.as_deref(), &field.title, &field.notes, &keys);
            if field.hidden {
                let shown = match text.chars().count() {
                    0 => String::new(),
                    1 => "(hidden, 1 character)".to_owned(),
                    count => format!("(hidden, {count} characters)"),
                };
                draw(host, out, &shown, shown.len(), &menu)?;
            } else {
                draw(host, out, answer.line(), answer.column(), &menu)?;
            }
            let Some(key) = next_key(answer, host) else {
                continue;
            };
            let unchecked = answer.take_save() && field.save;
            match key {
                _ if unchecked || key == KeyAction::Submit => match (field.check)(&text) {
                    Ok(text) => return Ok(Some(Filled { text, unchecked })),
                    Err(message) => problem = Some(message),
                },
                KeyAction::Escape | KeyAction::Cancel | KeyAction::Interrupt => return Ok(None),
                KeyAction::Suspend => suspend_session(host, out)?,
                KeyAction::Transcript | KeyAction::ExpandChip => {
                    if let Some(page) = field.page.filter(|_| !crate::chatgpt::sign_in::is_remote())
                    {
                        crate::mcp_oauth::open_in_browser(page);
                    }
                }
                _ => {}
            }
        }
    })
}

/// How a question without a field is answered.
pub(in crate::session) enum Keys<'a> {
    /// Enter does this and Escape that.
    Enter(&'a str, &'a str),
    /// `y`, or `n`, which does this.
    YesNo(&'a str),
}

/// Says something under the prompt and waits for a yes. `warns` draws it as something
/// that went wrong.
pub(in crate::session) fn decide(
    host: &SessionHost,
    reader: &mut KeyReader,
    out: &LiveSink,
    words: &str,
    warns: bool,
    keys: &Keys<'_>,
) -> Result<bool> {
    let shown = match keys {
        Keys::Enter(yes, no) => format!("enter {yes}   esc {no}"),
        Keys::YesNo(no) => format!("y yes   n {no}"),
    };
    let menu = |host| {
        if warns {
            rows(host, Some(words), "", &[], &shown)
        } else {
            rows(host, None, words, &[], &shown)
        }
    };
    reader.with_temporary_line(|answer| {
        loop {
            let menu: Vec<String> = menu(host)
                .into_iter()
                .filter(|row| !row.is_empty())
                .collect();
            draw(host, out, "", 0, &menu)?;
            let Some(key) = next_key(answer, host) else {
                continue;
            };
            let typed = answer.line().to_ascii_lowercase();
            answer.clear();
            match key {
                KeyAction::Submit if matches!(keys, Keys::Enter(..)) => return Ok(true),
                KeyAction::Escape | KeyAction::Cancel | KeyAction::Interrupt => return Ok(false),
                KeyAction::Suspend => suspend_session(host, out)?,
                _ if matches!(keys, Keys::YesNo(_)) => match typed.as_str() {
                    "y" => return Ok(true),
                    "n" => return Ok(false),
                    _ => {}
                },
                _ => {}
            }
        }
    })
}

/// Where a server of the user's own is.
pub(super) struct Address {
    pub(super) url: String,
    /// The host they agreed to reach without encryption.
    pub(super) agreed: Option<String>,
    /// Whether it is saved without asking it anything.
    pub(super) unchecked: bool,
}

/// Asks for the address of a server, and for a yes where it is not encrypted. After a
/// `problem` the address typed before stands in the field, to be corrected or tried again.
pub(super) fn ask_address(
    host: &SessionHost,
    reader: &mut KeyReader,
    out: &LiveSink,
    settings: &Settings,
    before: Option<&Address>,
    mut problem: Option<String>,
) -> Result<Option<Address>> {
    loop {
        let failed = problem.is_some();
        let check = |value: &str| {
            if key_among(value).is_some() || may_be_key(value) {
                return Err("that looks like an API key, not an address".to_owned());
            }
            let address = provider_setup::typed_address(value);
            let private = rune_net::transport::private_http_host(&address);
            rune_net::transport::validate_url_agreed(&address, private.as_deref())
                .map(|()| address)
                .map_err(|err| err.message().to_owned())
        };
        let field = Field {
            notes: vec!["https:// and /v1 are added when they are missing".to_owned()],
            initial: lock_value(&host.setup.address).clone(),
            problem: problem.take(),
            goes_on: if failed { "try again" } else { "continue" },
            save: failed,
            ..Field::new("address of the server, as in https://host/v1", &check)
        };
        let Some(filled) = ask(host, reader, out, field)? else {
            return Ok(None);
        };
        lock_value(&host.setup.address).clone_from(&filled.text);
        let private = rune_net::transport::private_http_host(&filled.text);
        let known = private.is_none()
            || before.is_some_and(|before| before.agreed == private)
            || provider_setup::agreed_plain_http(settings, &filled.text) == private;
        if !known {
            let words = "this address is not encrypted: anyone on that network can read your \
                         key, your code and the answers. use it anyway?";
            let no = Keys::YesNo("no, change the address");
            if !decide(host, reader, out, words, true, &no)? {
                continue;
            }
        }
        return Ok(Some(Address {
            url: filled.text,
            agreed: private,
            unchecked: filled.unchecked,
        }));
    }
}

/// Asks how a server is to be called. Enter takes the name that is proposed.
pub(super) fn ask_name(
    host: &SessionHost,
    reader: &mut KeyReader,
    out: &LiveSink,
    config: &Standing,
    url: &str,
) -> Result<Option<String>> {
    let taken = |name: &str| connect_flow::is_taken(&config.paths, config.to_connect(), name, url);
    let check = |typed: &str| {
        let name = connect_flow::own_name(typed)?;
        if taken(&name) {
            return Err(format!("{name} is another server; choose another name"));
        }
        Ok(name)
    };
    let field = Field {
        notes: vec!["it stands in /model and in the settings".to_owned()],
        initial: connect_flow::propose_name(url, &taken),
        ..Field::new("name for this server", &check)
    };
    Ok(ask(host, reader, out, field)?.map(|filled| filled.text))
}

/// What is known when a key is asked for.
pub(super) struct Wanted<'a> {
    pub(super) title: String,
    /// A variable that could hold it.
    pub(super) variable: Option<&'a str>,
    /// Whether there may be none, which an empty answer means then.
    pub(super) without: bool,
    pub(super) problem: Option<String>,
    /// The key nothing answered to, which is tried again with Enter.
    pub(super) tried: Option<&'a Key>,
    /// Where one is made.
    pub(super) page: Option<&'static str>,
}

/// Asks for a key without showing it.
pub(super) fn ask_key(
    host: &SessionHost,
    reader: &mut KeyReader,
    out: &LiveSink,
    wanted: Wanted<'_>,
) -> Result<Option<Filled>> {
    let Wanted {
        title,
        variable,
        without,
        problem,
        tried,
        page,
    } = wanted;
    let mut notes = Vec::new();
    if let Some(page) = page {
        let opens = if crate::chatgpt::sign_in::is_remote() {
            ""
        } else {
            "   ctrl-o opens it"
        };
        notes.push(format!("make one at {page}{opens}"));
    }
    notes.push(match (tried.and_then(Key::variable), variable) {
        (Some(variable), _) => format!("enter alone tries the one in {variable} again"),
        _ if without => "enter alone if the server needs none".to_owned(),
        (_, Some(variable)) => {
            format!("it is kept in a file on this computer; {variable} works too")
        }
        _ => "it is kept in a file on this computer that only you can read".to_owned(),
    });
    let empty = without || tried.is_some();
    let check = |value: &str| {
        if value.is_empty() && !empty {
            Err("paste the key, or press esc to go back".to_owned())
        } else {
            Ok(value.to_owned())
        }
    };
    let field = Field {
        notes,
        hidden: true,
        // One that was typed is there still; the others have a name.
        initial: tried
            .filter(|key| key.variable().is_none() && !key.is_none())
            .map(|key| key.value.clone())
            .unwrap_or_default(),
        problem,
        goes_on: if tried.is_some() {
            "try again"
        } else {
            "connect"
        },
        save: tried.is_some(),
        page,
        ..Field::new(title, &check)
    };
    ask(host, reader, out, field)
}

//! What counts as an answer: the rules every question under the prompt or on a card has
//! in common.
//!
//! A question can open under the hands of somebody who writes. So no key answers it before
//! there was a moment without one, a letter with another one right after it is a word, and
//! an Enter that is held down is none. What is typed meanwhile goes to the draft, where
//! whoever types it means it to be. What cannot be taken back wants a letter and then
//! Enter, and nothing is taken for a yes that was only not refused.

use std::time::{Duration, Instant};

use rune_core::error::Result;
use rune_term::input::{ChoiceKey, KeyAction, KeyReader};
use rune_term::keys::Context;

use super::SessionHost;

/// How long nobody may have typed before a question takes an answer, so keys typed for
/// something else cannot answer it.
pub(super) const QUIET: Duration = Duration::from_millis(300);

/// The same while the user is writing, who also stops within a sentence, and for the Enter
/// of a question that follows others: people press it again while they wait.
pub(super) const QUIET_AFTER_TYPING: Duration = Duration::from_millis(800);

/// How soon before a question a key still means that the user is writing.
pub(super) const WRITING: Duration = Duration::from_secs(2);

/// How soon after a letter that would answer another one makes both of them text.
pub(super) const NEXT_LETTER: Duration = Duration::from_millis(150);

/// How long an Enter is no answer after a question has opened, and after an Enter that
/// came too soon. One pressed by habit answers nothing, and one that is held down never
/// does.
pub(super) struct Quiet {
    until: Instant,
    time: Duration,
}

impl Quiet {
    /// Begins with a question that opens now.
    pub(super) fn begins(time: Duration) -> Self {
        let now = Instant::now();
        Self {
            until: now.checked_add(time).unwrap_or(now),
            time,
        }
    }

    /// How much of it is left.
    fn left(&self) -> Duration {
        self.until.saturating_duration_since(Instant::now())
    }

    /// Whether an Enter that came now is an answer. One that is not begins the time again.
    pub(super) fn is_over(&mut self) -> bool {
        let over = self.left().is_zero();
        if !over {
            *self = Self::begins(self.time);
        }
        over
    }

    /// Lets this much time pass.
    #[cfg(test)]
    pub(super) fn passes(&mut self, time: Duration) {
        self.until = self.until.checked_sub(time).unwrap_or(self.until);
    }
}

/// What a yes is given with.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Yes {
    /// Enter.
    Enter,
    /// `y`.
    Letter,
    /// `y` and then Enter, for what cannot be taken back.
    LetterAndEnter,
}

/// How a question ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Reply {
    Yes,
    No,
    /// Control-C or Control-D.
    Stopped,
}

/// Waits for the answer to a question that `draw` shows. It is given the draft, whether
/// `y` was pressed and only Enter is missing, and whether nothing has happened since it
/// drew last. `suspend` hands the terminal back to the shell. Without keys to read the
/// answer is no.
pub(super) fn wait_for_yes(
    host: &SessionHost,
    reader: &mut KeyReader,
    yes: Yes,
    draw: &mut dyn FnMut(&KeyReader, bool, bool) -> Result<()>,
    suspend: &mut dyn FnMut() -> Result<()>,
) -> Result<Reply> {
    if !reader.is_active() {
        return Ok(Reply::No);
    }
    let was_empty = reader.line().is_empty();
    let writing = !was_empty && reader.typed_at().is_some_and(|at| at.elapsed() < WRITING);
    let mut quiet = Quiet::begins(if writing || yes == Yes::Enter {
        QUIET_AFTER_TYPING
    } else {
        QUIET
    });
    let (mut open, mut armed, mut idle) = (false, false, false);
    let reply = loop {
        draw(reader, armed, idle)?;
        let left = quiet.left();
        if !open && left.is_zero() {
            open = true;
            // One key is an answer that came too soon, not the start of a message.
            if was_empty && reader.line().chars().count() == 1 {
                reader.replace("");
                continue;
            }
        }
        let wait = rune_term::shell::POLL_INTERVAL;
        let wait = host.resize_wait().map_or(wait, |settles| settles.min(wait));
        if !open {
            let typed = reader.typed_at();
            reader.set_context(Context::Editor);
            let key = reader.poll_key(wait.min(left));
            idle = key.is_none();
            if reader.typed_at() != typed {
                quiet = Quiet::begins(QUIET_AFTER_TYPING);
            }
            match key {
                Some(KeyAction::Submit) => _ = quiet.is_over(),
                Some(KeyAction::Escape) => break Reply::No,
                Some(KeyAction::Cancel | KeyAction::Interrupt) => break Reply::Stopped,
                Some(KeyAction::Suspend) => suspend()?,
                _ => {}
            }
            continue;
        }
        reader.set_context(Context::Menu);
        let key = reader.poll_choice_key(wait);
        idle = key.is_none();
        match key {
            Some(ChoiceKey::Char(letter)) => {
                let answers = match letter {
                    'y' | 'Y' => yes != Yes::Enter,
                    'n' | 'N' => true,
                    _ => false,
                };
                let typing = if answers {
                    reader.answer_was_typing(NEXT_LETTER)
                } else {
                    reader.type_char(letter);
                    true
                };
                armed = false;
                if typing {
                    quiet = Quiet::begins(QUIET_AFTER_TYPING);
                    open = false;
                } else if matches!(letter, 'n' | 'N') {
                    break Reply::No;
                } else if yes == Yes::Letter {
                    break Reply::Yes;
                } else {
                    armed = true;
                }
            }
            Some(ChoiceKey::Action(key)) => match key {
                KeyAction::Submit if yes == Yes::Enter || armed => break Reply::Yes,
                KeyAction::Escape => break Reply::No,
                KeyAction::Cancel | KeyAction::Interrupt => break Reply::Stopped,
                KeyAction::Suspend => suspend()?,
                _ => armed = false,
            },
            Some(ChoiceKey::Bound(_)) | None => {}
        }
    };
    reader.set_context(Context::Menu);
    Ok(reply)
}

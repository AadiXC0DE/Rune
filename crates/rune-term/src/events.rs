//! Terminal events, without the terminal's answers to what a start asks it.
//!
//! On Unix an answer arrives as bytes and is read before the key reader starts.
//! A Windows console hands it on as key presses, one for each character, among
//! the keys being typed, and at any time. Here the answer is taken out and
//! every other event stays in its place, so nothing typed is lost and no answer
//! is taken for typing, also when it comes long after anyone waited for it.

use std::io;
use std::time::Duration;

use crossterm::event::Event;

/// Whether the key library may hold an event it has read and not handed on.
#[cfg(not(windows))]
static HOLDS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Waits up to `timeout` for an event that is no answer.
#[cfg(not(windows))]
pub fn poll(timeout: Duration) -> io::Result<bool> {
    let found = crossterm::event::poll(timeout)?;
    HOLDS.store(found, std::sync::atomic::Ordering::Relaxed);
    Ok(found)
}

/// Reads the next event that is no answer.
#[cfg(not(windows))]
pub fn read() -> io::Result<Event> {
    HOLDS.store(true, std::sync::atomic::Ordering::Relaxed);
    crossterm::event::read()
}

/// Whether [`poll`] may find something though the terminal has no bytes: an event read
/// before, or a new size of the window, of which the library hears a moment later.
#[cfg(unix)]
pub fn may_hold() -> bool {
    static SIZE: std::sync::Mutex<Option<((u16, u16), std::time::Instant)>> =
        std::sync::Mutex::new(None);
    let size = rustix::termios::tcgetwinsize(rustix::stdio::stdin())
        .map_or((0, 0), |size| (size.ws_col, size.ws_row));
    let mut known = SIZE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let since = match *known {
        Some((last, since)) if last == size => since,
        _ => std::time::Instant::now(),
    };
    *known = Some((size, since));
    since.elapsed() < Duration::from_secs(1) || HOLDS.load(std::sync::atomic::Ordering::Relaxed)
}

/// The background, when the terminal named it after the start stopped waiting.
#[cfg(not(windows))]
#[must_use]
pub const fn late_background() -> Option<(u8, u8, u8)> {
    None
}

#[cfg(windows)]
pub use console::{exchange, late_background, poll, read};

#[cfg(windows)]
mod console {
    use std::io::Write as _;
    use std::sync::{Mutex, MutexGuard, PoisonError};
    use std::time::Instant;

    use super::answers::Answers;
    use super::{Duration, Event, io};
    use crate::probe::{
        BACKGROUND_QUERY, DEVICE_ATTRIBUTES_QUERY, FIRST_REPLY, LAST_REPLY, TerminalCaps,
    };

    static ANSWERS: Mutex<Answers> = Mutex::new(Answers::new());

    fn answers() -> MutexGuard<'static, Answers> {
        ANSWERS.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits up to `timeout` for one event and sorts it. Says whether to go on
    /// at once: something came, or what was held back is given up.
    fn take_one(timeout: Duration) -> io::Result<bool> {
        let patience = answers().patience(Instant::now());
        let wait = patience.map_or(timeout, |patience| patience.min(timeout));
        if crossterm::event::poll(wait)? {
            let event = crossterm::event::read()?;
            let late = {
                let mut answers = answers();
                answers.push(event, Instant::now());
                answers.has_news()
            };
            if late {
                // Whoever waits for a key draws the screen again first.
                crate::modes::request_redraw();
            }
            return Ok(true);
        }
        Ok(answers().give_up(Instant::now()))
    }

    /// Waits up to `timeout` for an event that is no answer.
    pub fn poll(timeout: Duration) -> io::Result<bool> {
        let started = Instant::now();
        loop {
            {
                let mut answers = answers();
                if answers.is_ready() {
                    return Ok(true);
                }
                if !answers.expects(Instant::now()) {
                    drop(answers);
                    return crossterm::event::poll(timeout.saturating_sub(started.elapsed()));
                }
            }
            let left = timeout.saturating_sub(started.elapsed());
            if !take_one(left)? && started.elapsed() >= timeout {
                return Ok(false);
            }
        }
    }

    /// Reads the next event that is no answer.
    pub fn read() -> io::Result<Event> {
        loop {
            {
                let mut answers = answers();
                if let Some(event) = answers.next() {
                    return Ok(event);
                }
                if !answers.expects(Instant::now()) {
                    drop(answers);
                    return crossterm::event::read();
                }
            }
            poll(LAST_REPLY)?;
        }
    }

    /// Asks for the background and waits briefly for the answer.
    ///
    /// The console between this program and the terminal decides what becomes of
    /// the question. The one Windows Terminal brings since version 1.22 passes
    /// it on, and the terminal answers. The one in Windows itself drops it and
    /// answers the second question at once, so the first answer of either kind
    /// ends the wait. The question goes to the console and not to standard
    /// output, because only the console's answer can be read here.
    pub fn exchange(caps: &mut TerminalCaps) {
        let console = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("CONOUT$");
        let question = [BACKGROUND_QUERY, DEVICE_ATTRIBUTES_QUERY].concat();
        answers().ask(Instant::now());
        if console
            .and_then(|mut console| console.write_all(question.as_bytes()))
            .is_err()
        {
            *answers() = Answers::new();
            return;
        }
        let started = Instant::now();
        loop {
            let limit = if answers().begun() {
                LAST_REPLY
            } else {
                FIRST_REPLY
            };
            let left = limit.saturating_sub(started.elapsed());
            if left.is_zero() || take_one(left).is_err() || answers().answered() {
                break;
            }
        }
        let mut answers = answers();
        caps.replied = answers.answered();
        caps.background = answers.take_news();
    }

    /// The background, when the terminal named it after the start stopped
    /// waiting. It is told once.
    #[must_use]
    pub fn late_background() -> Option<(u8, u8, u8)> {
        answers().take_news()
    }
}

#[cfg(any(windows, test))]
mod answers {
    use std::collections::VecDeque;
    use std::time::{Duration, Instant};

    use crossterm::event::{Event, KeyCode, KeyEventKind};

    /// How long after the question an answer is still looked for.
    const EXPECTED: Duration = Duration::from_secs(30);
    /// How long the first characters of an answer are held back. They may be
    /// typed, and the rest of an answer follows them at once.
    const PATIENCE: Duration = Duration::from_millis(50);
    /// How long more than that is held back: nobody types it.
    const LONG_PATIENCE: Duration = Duration::from_secs(1);

    /// Takes the answers out of a stream of events.
    #[derive(Debug)]
    pub struct Answers {
        /// When the question was asked, while an answer may still come.
        asked: Option<Instant>,
        /// The device attributes arrived. The answer before them may be missing
        /// even so, because a console can answer these itself.
        attributes: bool,
        /// The background arrived.
        background: bool,
        /// The background, until someone took note of it.
        news: Option<(u8, u8, u8)>,
        /// Events that may be the beginning of an answer.
        held: Vec<Event>,
        /// When the last of them came.
        since: Option<Instant>,
        /// Events that are no answer, in the order they came.
        ready: VecDeque<Event>,
    }

    /// What the events held back are.
    enum Held {
        /// An answer of so many events.
        Background(usize, (u8, u8, u8)),
        /// The device attributes, of so many events.
        Attributes(usize),
        /// Perhaps an answer; more has to come.
        Begun,
        /// The first event belongs to no answer.
        Typed,
    }

    impl Answers {
        pub const fn new() -> Self {
            Self {
                asked: None,
                attributes: false,
                background: false,
                news: None,
                held: Vec::new(),
                since: None,
                ready: VecDeque::new(),
            }
        }

        /// Looks for answers from now on.
        pub fn ask(&mut self, now: Instant) {
            self.asked = Some(now);
            self.attributes = false;
            self.background = false;
        }

        /// Whether an answer may still come.
        pub fn expects(&mut self, now: Instant) -> bool {
            let over = self
                .asked
                .is_some_and(|asked| now.saturating_duration_since(asked) >= EXPECTED);
            if over && self.held.is_empty() {
                self.asked = None;
            }
            self.asked.is_some()
        }

        /// Whether an answer has come.
        pub const fn answered(&self) -> bool {
            self.attributes || self.background
        }

        /// Whether part of an answer has come.
        pub fn begun(&self) -> bool {
            self.typed() > 2
        }

        /// How many characters are held back.
        fn typed(&self) -> usize {
            self.held.iter().filter(|event| is_press(event)).count()
        }

        /// How much longer what is held back may be completed.
        pub fn patience(&self, now: Instant) -> Option<Duration> {
            let patience = if self.begun() {
                LONG_PATIENCE
            } else {
                PATIENCE
            };
            self.since
                .map(|since| patience.saturating_sub(now.saturating_duration_since(since)))
        }

        /// Lets go of what is held back once nothing completed it in time.
        /// Returns whether it did.
        pub fn give_up(&mut self, now: Instant) -> bool {
            let over = self.patience(now).is_some_and(|left| left.is_zero());
            if over {
                self.sort(true);
            }
            over
        }

        /// Takes in the next event.
        pub fn push(&mut self, event: Event, now: Instant) {
            self.held.push(event);
            self.since = Some(now);
            self.sort(false);
        }

        pub fn is_ready(&self) -> bool {
            !self.ready.is_empty()
        }

        pub fn next(&mut self) -> Option<Event> {
            self.ready.pop_front()
        }

        pub const fn has_news(&self) -> bool {
            self.news.is_some()
        }

        pub const fn take_news(&mut self) -> Option<(u8, u8, u8)> {
            self.news.take()
        }

        /// Sorts what is held back into answers and the rest. `over` says that
        /// nothing more belongs to it.
        fn sort(&mut self, over: bool) {
            while !self.held.is_empty() {
                let held = if self.asked.is_some() {
                    self.look(over)
                } else {
                    Held::Typed
                };
                let events = match held {
                    Held::Begun => return,
                    Held::Typed => {
                        self.ready.push_back(self.held.remove(0));
                        continue;
                    }
                    Held::Background(events, rgb) => {
                        self.background = true;
                        self.news = Some(rgb);
                        events
                    }
                    Held::Attributes(events) => {
                        self.attributes = true;
                        events
                    }
                };
                // A new size or focus that fell in between is no part of it.
                let others = self.held.drain(..events);
                self.ready
                    .extend(others.filter(|event| !matches!(event, Event::Key(_))));
                if self.attributes && self.background {
                    self.asked = None;
                }
            }
            self.since = None;
        }

        /// Reads the answer that begins with the first event held back.
        ///
        /// The key library drops the Escape an answer begins with, because it
        /// comes without a key, so the text starts after it and the one that
        /// ends the text is missing as well.
        fn look(&self, over: bool) -> Held {
            const BACKGROUND: &str = "]11;";
            const ATTRIBUTES: &str = "[?";
            if !self.held.first().is_some_and(is_press) {
                return Held::Typed;
            }
            let mut text = String::new();
            let mut colour = None;
            for (at, event) in self.held.iter().enumerate() {
                let Event::Key(key) = event else {
                    continue;
                };
                if key.kind == KeyEventKind::Release {
                    continue;
                }
                let end = at.saturating_add(1);
                let ch = match key.code {
                    KeyCode::Char(ch) if key.modifiers.is_empty() => ch,
                    KeyCode::Esc if !text.is_empty() => continue,
                    // An answer whose end got lost is over with the next key.
                    _ => {
                        return colour.map_or(Held::Typed, |rgb| Held::Background(at, rgb));
                    }
                };
                if let Some(body) = text.strip_prefix(BACKGROUND) {
                    if matches!(ch, '\\' | '\u{7}') {
                        return colour.map_or(Held::Typed, |rgb| Held::Background(end, rgb));
                    }
                    if !(ch.is_ascii_hexdigit() || "rgba:/".contains(ch)) || body.len() > 32 {
                        return colour.map_or(Held::Typed, |rgb| Held::Background(at, rgb));
                    }
                    text.push(ch);
                    let body = text.strip_prefix(BACKGROUND).unwrap_or_default();
                    colour = crate::probe::rgb(body);
                } else if text.starts_with(ATTRIBUTES) {
                    match ch {
                        'c' => return Held::Attributes(end),
                        '0'..='9' | ';' if text.len() < 128 => text.push(ch),
                        _ => return Held::Typed,
                    }
                } else {
                    text.push(ch);
                    if !BACKGROUND.starts_with(&text) && !ATTRIBUTES.starts_with(&text) {
                        return Held::Typed;
                    }
                }
            }
            match colour {
                _ if !over => Held::Begun,
                Some(rgb) => Held::Background(self.held.len(), rgb),
                None => Held::Typed,
            }
        }
    }

    /// Whether an event is a key going down.
    fn is_press(event: &Event) -> bool {
        matches!(event, Event::Key(key) if key.kind != KeyEventKind::Release)
    }

    #[cfg(test)]
    mod tests {
        use crossterm::event::{KeyEvent, KeyModifiers};

        use super::*;

        const WHITE: &str = "]11;rgb:ffff/ffff/ffff\\";
        const ATTRIBUTES: &str = "[?61;4;22c";

        fn press(ch: char) -> Event {
            Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE))
        }

        fn release(ch: char) -> Event {
            Event::Key(KeyEvent::new_with_kind(
                KeyCode::Char(ch),
                KeyModifiers::NONE,
                KeyEventKind::Release,
            ))
        }

        /// What a key pressed and let go gives.
        fn typed(text: &str) -> Vec<Event> {
            text.chars()
                .flat_map(|ch| [press(ch), release(ch)])
                .collect()
        }

        fn asked() -> (Answers, Instant) {
            let now = Instant::now();
            let mut answers = Answers::new();
            answers.ask(now);
            (answers, now)
        }

        fn rest(answers: &mut Answers) -> Vec<Event> {
            std::iter::from_fn(|| answers.next()).collect()
        }

        #[test]
        fn answers_are_taken_out_and_what_is_typed_keeps_its_place() {
            // Before the answers, between them and after them.
            let backspace = Event::Key(KeyCode::Backspace.into());
            let interrupt = Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
            let (mut answers, now) = asked();
            let mut events = typed("a]");
            events.extend(WHITE.chars().map(press));
            events.push(backspace.clone());
            events.extend(typed("[b"));
            events.extend(ATTRIBUTES.chars().map(press));
            events.extend([Event::Key(KeyCode::Enter.into()), interrupt.clone()]);
            events.extend(typed("]11;x"));
            for event in events {
                answers.push(event, now);
            }
            let mut expected = typed("a]");
            expected.push(backspace);
            expected.extend(typed("[b"));
            expected.extend([Event::Key(KeyCode::Enter.into()), interrupt]);
            expected.extend(typed("]11;x"));
            assert_eq!(rest(&mut answers), expected);
            assert!(answers.answered() && answers.has_news());
            assert_eq!(answers.take_news(), Some((255, 255, 255)));
            assert!(!answers.has_news());
            // Both came, so nothing is looked for any more.
            assert!(!answers.expects(now));
        }

        #[test]
        fn an_answer_in_pieces_is_put_together_and_a_typed_bracket_goes_on() {
            let (mut answers, now) = asked();
            let (head, tail) = WHITE.split_at(9);
            for ch in head.chars() {
                answers.push(press(ch), now);
            }
            assert!(answers.begun() && !answers.is_ready());
            // A new size in between is kept.
            answers.push(Event::Resize(80, 24), now);
            assert!(!answers.give_up(now + PATIENCE));
            for ch in tail.chars() {
                answers.push(press(ch), now + PATIENCE);
            }
            assert_eq!(rest(&mut answers), [Event::Resize(80, 24)]);
            assert_eq!(answers.take_news(), Some((255, 255, 255)));

            // The device attributes are still missing, so a bracket is held, but
            // only for a moment.
            answers.push(press('['), now);
            assert!(!answers.is_ready());
            assert!(!answers.give_up(now));
            assert!(answers.give_up(now + PATIENCE));
            assert_eq!(rest(&mut answers), [press('[')]);
        }

        #[test]
        fn an_answer_whose_end_got_lost_is_still_no_typing() {
            // The bell that may end it is dropped like the Escape.
            let colour = "]11;rgb:ff/ff/ff";
            for next in ['x', '['] {
                let (mut answers, now) = asked();
                for ch in colour.chars().chain([next, 'y']) {
                    answers.push(press(ch), now);
                }
                assert_eq!(rest(&mut answers), [press(next), press('y')]);
                assert_eq!(answers.take_news(), Some((255, 255, 255)));
            }
            let (mut answers, now) = asked();
            for ch in colour.chars() {
                answers.push(press(ch), now);
            }
            assert!(answers.give_up(now + LONG_PATIENCE));
            assert_eq!(answers.take_news(), Some((255, 255, 255)));
            assert!(rest(&mut answers).is_empty());
        }

        #[test]
        fn nothing_is_held_back_without_a_question_or_long_after_it() {
            let now = Instant::now();
            let mut answers = Answers::new();
            answers.push(press(']'), now);
            assert_eq!(rest(&mut answers), [press(']')]);
            let (mut answers, now) = asked();
            assert!(answers.expects(now));
            assert!(!answers.expects(now + EXPECTED));
            answers.push(press(']'), now + EXPECTED);
            assert_eq!(rest(&mut answers), [press(']')]);
        }
    }
}

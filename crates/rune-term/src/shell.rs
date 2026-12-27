//! The interactive shell.
//!
//! Drives the turn loop against a terminal: reads input, renders frames, and
//! handles approval prompts. The renderer and the agent are both supplied, so
//! this module owns only the loop that connects them.
//!
//! The loop writes output inline. The session can open an on-demand transcript
//! on the alternate screen while preserving this shell underneath. Finished
//! content is promoted into the terminal's own scrollback, which is what
//! keeps a long session readable with the terminal's own search and copy.

use std::io::BufRead;
use std::time::Duration;

use rune_core::error::Result;

/// What the shell should do after handling one line.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action {
    /// Keep going.
    Continue,
    /// Leave the shell.
    Exit,
}

/// A command typed by the user rather than sent to the model.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Input {
    /// Text to send to the model.
    Prompt(String),
    /// A slash command with its arguments.
    Command {
        /// The command name without the leading slash.
        name: String,
        /// Everything after the name.
        arguments: String,
    },
    /// A command to run in the workspace, typed after `!`; what it prints
    /// goes to the model with the next prompt.
    Shell(String),
    /// A command typed after `!!`: it runs the same way, and what it prints
    /// stays on the screen without reaching the model.
    LocalShell(String),
    /// A note for the workspace `AGENTS.md`, typed after `#`.
    Memory(String),
    /// Nothing to do.
    Empty,
}

impl Input {
    /// Classifies a line of input.
    ///
    /// A leading slash is a command only when it is followed by a letter, so a
    /// path typed as a prompt is not mistaken for one. A `#` is a note only
    /// when a space or a letter follows it, so a Markdown heading or an issue
    /// number stays a prompt.
    #[must_use]
    pub fn parse(line: &str) -> Self {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Self::Empty;
        }
        // A pinned constraint is literal text. Remove only the input line's
        // terminator and the command separator, preserving its whitespace.
        let command_line = line
            .strip_suffix("\r\n")
            .or_else(|| line.strip_suffix('\n'))
            .unwrap_or(line)
            .trim_start();
        if let Some(rest) = command_line.strip_prefix('/') {
            let mut parts = rest.splitn(2, char::is_whitespace);
            let name = parts.next().unwrap_or_default();
            let arguments = parts.next().unwrap_or_default();
            let arguments = if name == "pin" {
                arguments.to_owned()
            } else {
                arguments.trim().to_owned()
            };
            if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
                return Self::Command {
                    name: name.to_owned(),
                    arguments,
                };
            }
        }
        if let Some(rest) = trimmed.strip_prefix("!!") {
            return Self::LocalShell(rest.trim().to_owned());
        }
        if let Some(rest) = trimmed.strip_prefix('!') {
            return Self::Shell(rest.trim().to_owned());
        }
        if let Some(rest) = trimmed.strip_prefix('#')
            && rest
                .chars()
                .next()
                .is_none_or(|c| c == ' ' || c.is_alphabetic())
        {
            return Self::Memory(rest.trim().to_owned());
        }
        Self::Prompt(trimmed.to_owned())
    }
}

/// How a shell exits.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ExitReason {
    /// The input stream ended.
    EndOfInput,
    /// The user asked to leave.
    Requested,
    /// The user interrupted twice.
    Interrupted,
}

impl ExitReason {
    /// Returns the process exit code.
    #[must_use]
    pub const fn exit_code(self) -> u8 {
        match self {
            Self::EndOfInput | Self::Requested => 0,
            Self::Interrupted => 130,
        }
    }
}

/// How long the shell waits between checking for input and rendering.
///
/// Small enough that a keystroke feels immediate, large enough that an idle
/// session does not spin a core.
pub const POLL_INTERVAL: Duration = Duration::from_millis(8);

/// The window in which a second interrupt is treated as a request to exit.
///
/// A single interrupt cancels the running turn; a second one within the window
/// leaves the shell, which is what a user reaching for Ctrl-C twice expects.
pub const INTERRUPT_WINDOW: Duration = Duration::from_millis(1000);

/// The window in which a second Escape is treated as a request to cancel.
///
/// Escape is also the key that clears a typed line, so the first press only
/// arms: cancelling a turn on a single press would make a stray Escape in the
/// composer stop the work the user was about to steer.
pub const ESCAPE_CANCEL_WINDOW: Duration = Duration::from_millis(1000);

/// The window in which Escape clears the composer rather than arming.
///
/// A press inside this window of the previous one is a repeated press, which
/// means the user is reaching for the cancel gesture rather than clearing.
pub const ESCAPE_CLEAR_WINDOW: Duration = Duration::from_millis(500);

/// Tracks the Escape gesture across presses.
///
/// The gesture is armed by the first press and confirmed by a second one inside
/// [`ESCAPE_CANCEL_WINDOW`]. Any other key disarms it, so a press followed by
/// typing is an edit rather than half of a cancel.
#[derive(Debug, Default)]
pub struct EscapeGesture {
    armed_at: Option<std::time::Instant>,
}

impl EscapeGesture {
    /// Records an Escape and reports whether it cancels.
    ///
    /// The first press arms and returns false; a confirming press inside the
    /// window returns true.
    pub fn record(&mut self) -> bool {
        self.record_at(std::time::Instant::now())
    }

    /// Records an Escape at a given time, for tests.
    pub fn record_at(&mut self, now: std::time::Instant) -> bool {
        let confirmed = self
            .armed_at
            .is_some_and(|armed| now.duration_since(armed) <= ESCAPE_CANCEL_WINDOW);
        self.armed_at = if confirmed { None } else { Some(now) };
        confirmed
    }

    /// Forgets the gesture, used when anything other than Escape arrives.
    pub fn disarm(&mut self) {
        self.armed_at = None;
    }

    /// Returns whether the gesture is armed and awaiting a second press.
    #[must_use]
    pub fn is_armed(&self) -> bool {
        self.armed_at.is_some()
    }
}

/// Tracks repeated interrupts.
#[derive(Debug, Default)]
pub struct Interrupts {
    last: Option<std::time::Instant>,
}

impl Interrupts {
    /// Records an interrupt and reports whether it completes the gesture.
    ///
    /// Returns true when a previous interrupt happened inside the window, which
    /// means the user asked to leave rather than to cancel.
    pub fn record(&mut self) -> bool {
        self.record_at(std::time::Instant::now())
    }

    /// Records an interrupt at a given time, for tests.
    pub fn record_at(&mut self, now: std::time::Instant) -> bool {
        let repeated = self
            .last
            .is_some_and(|previous| now.duration_since(previous) <= INTERRUPT_WINDOW);
        self.last = if repeated { None } else { Some(now) };
        repeated
    }

    /// Clears the gesture, used when the running turn finishes normally.
    pub fn clear(&mut self) {
        self.last = None;
    }
}

/// Reads lines from a source.
pub trait InputSource {
    /// Returns the next line, or `None` at end of input.
    fn next_line(&mut self) -> Result<Option<String>>;

    /// Returns the answer to a question that was just shown: the next line to
    /// arrive. Lines put back were typed before it, so they answer nothing and
    /// stay for [`Self::next_line`].
    fn next_answer(&mut self) -> Result<Option<String>> {
        self.next_line()
    }

    /// Returns a line if one arrives within `timeout`, without waiting longer.
    ///
    /// A source that can only block reports `Nothing` after sleeping, so a
    /// caller polling it while a turn runs keeps its cadence.
    fn poll_line(&mut self, timeout: Duration) -> Result<Polled> {
        std::thread::sleep(timeout);
        Ok(Polled::Nothing)
    }

    /// Returns a polled line to the source, to be read again before any
    /// later input. Lines put back come out in the order they were put back.
    ///
    /// The default keeps nothing, which is right for a source whose
    /// `poll_line` never returns a line.
    fn put_back(&mut self, _line: String) {}

    /// Whether lines that were put back wait to be read again.
    fn holds_lines(&self) -> bool {
        false
    }
}

/// What a poll for a line found.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Polled {
    /// A line arrived.
    Line(String),
    /// The input has ended.
    End,
    /// Nothing arrived in time.
    Nothing,
}

/// Lines read on a thread of their own, so a caller can wait for one with a
/// timeout while it does other work.
///
/// Standard input cannot be read with a timeout, and an accessible session
/// has to notice `/cancel` while a turn runs. A line is read only once someone
/// has asked for one: a read left waiting between two questions would take the
/// answer to a question asked some other way, and would echo a key typed at a
/// prompt that hides it. An ended input is remembered, so later reads report
/// the end at once.
#[derive(Debug)]
pub struct LineChannel {
    /// Asks the thread for one more line.
    wanted: rune_core::channel::Sender<()>,
    lines: rune_core::channel::Receiver<std::io::Result<String>>,
    /// Whether a line was asked for and has not arrived.
    waiting: bool,
    /// Lines put back, read before anything newer.
    held: std::collections::VecDeque<String>,
    ended: bool,
}

impl LineChannel {
    /// Starts a thread that reads `reader` a line at a time, as asked.
    pub fn spawn<R: BufRead + Send + 'static>(mut reader: R) -> Self {
        let (send, lines) = rune_core::channel::unbounded();
        let (wanted, asked) = rune_core::channel::unbounded();
        std::thread::spawn(move || {
            while asked.recv().is_ok() {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        if send.send(Ok(line)).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = send.send(Err(err));
                        break;
                    }
                }
            }
        });
        Self {
            wanted,
            lines,
            waiting: false,
            held: std::collections::VecDeque::new(),
            ended: false,
        }
    }

    /// Asks for a line unless one is already on its way.
    fn ask(&mut self) {
        if !self.waiting {
            // A thread that has ended is noticed by the receive that follows.
            let _ = self.wanted.send(());
            self.waiting = true;
        }
    }
}

impl InputSource for LineChannel {
    fn next_line(&mut self) -> Result<Option<String>> {
        match self.held.pop_front() {
            Some(line) => Ok(Some(line)),
            None => self.next_answer(),
        }
    }

    fn next_answer(&mut self) -> Result<Option<String>> {
        if self.ended {
            return Ok(None);
        }
        self.ask();
        let received = self.lines.recv();
        self.waiting = false;
        match received {
            Ok(Ok(line)) => Ok(Some(line)),
            Ok(Err(err)) => {
                self.ended = true;
                Err(err.into())
            }
            Err(_) => {
                self.ended = true;
                Ok(None)
            }
        }
    }

    fn poll_line(&mut self, timeout: Duration) -> Result<Polled> {
        if self.ended {
            return Ok(Polled::End);
        }
        self.ask();
        match self.lines.recv_timeout(timeout) {
            Ok(Ok(line)) => {
                self.waiting = false;
                Ok(Polled::Line(line))
            }
            Ok(Err(err)) => {
                self.ended = true;
                Err(err.into())
            }
            Err(rune_core::channel::RecvTimeoutError::Timeout) => Ok(Polled::Nothing),
            Err(rune_core::channel::RecvTimeoutError::Disconnected) => {
                self.ended = true;
                Ok(Polled::End)
            }
        }
    }

    fn put_back(&mut self, line: String) {
        self.held.push_back(line);
    }

    fn holds_lines(&self) -> bool {
        !self.held.is_empty()
    }
}

/// Reads lines from a buffered reader.
#[derive(Debug)]
pub struct StdinSource<R: BufRead> {
    reader: R,
}

impl<R: BufRead> StdinSource<R> {
    /// Wraps a reader.
    pub fn new(reader: R) -> Self {
        Self { reader }
    }
}

impl<R: BufRead> InputSource for StdinSource<R> {
    fn next_line(&mut self) -> Result<Option<String>> {
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(0) => Ok(None),
            Ok(_) => Ok(Some(line)),
            Err(err) => Err(err.into()),
        }
    }
}

/// Collects lines from a fixed list, for tests.
#[derive(Debug, Default)]
pub struct ScriptedSource {
    lines: std::collections::VecDeque<String>,
    /// Lines put back, read before the rest.
    held: std::collections::VecDeque<String>,
}

impl ScriptedSource {
    /// Builds a source from a list of lines.
    #[must_use]
    pub fn new<I, S>(lines: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            lines: lines.into_iter().map(Into::into).collect(),
            held: std::collections::VecDeque::new(),
        }
    }
}

impl InputSource for ScriptedSource {
    fn next_line(&mut self) -> Result<Option<String>> {
        Ok(self.held.pop_front().or_else(|| self.lines.pop_front()))
    }

    fn poll_line(&mut self, _timeout: Duration) -> Result<Polled> {
        Ok(self.lines.pop_front().map_or(Polled::End, Polled::Line))
    }

    fn put_back(&mut self, line: String) {
        self.held.push_back(line);
    }

    fn holds_lines(&self) -> bool {
        !self.held.is_empty()
    }
}

/// A run of the shell over one input source.
///
/// The loop owns no output handle. A caller that wants to write during a turn
/// does so through whatever it already holds, which keeps the shell from
/// borrowing the same stream the handler needs.
pub struct Shell<'a> {
    source: &'a mut dyn InputSource,
    interrupts: Interrupts,
    seen: usize,
}

impl std::fmt::Debug for Shell<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shell")
            .field("interrupts", &self.interrupts)
            .field("seen", &self.seen)
            .finish_non_exhaustive()
    }
}

impl<'a> Shell<'a> {
    /// Builds a shell over an input source.
    pub fn new(source: &'a mut dyn InputSource) -> Self {
        Self {
            source,
            interrupts: Interrupts::default(),
            seen: 0,
        }
    }

    /// Returns how many prompts and commands have been accepted.
    #[must_use]
    pub const fn seen(&self) -> usize {
        self.seen
    }

    /// Returns the interrupt tracker.
    pub fn interrupts(&mut self) -> &mut Interrupts {
        &mut self.interrupts
    }

    /// Runs until the input ends, a command leaves, or two interrupts arrive.
    ///
    /// Each accepted line is handed to `handle`, which returns the next action.
    /// The loop itself makes no decisions about what a command means, so a
    /// command added later does not change this function.
    pub fn run<F>(&mut self, mut handle: F) -> Result<ExitReason>
    where
        F: FnMut(Input) -> Result<Action>,
    {
        loop {
            let Some(line) = self.source.next_line()? else {
                return Ok(ExitReason::EndOfInput);
            };

            let input = Input::parse(&line);
            if input == Input::Empty {
                continue;
            }
            self.seen = self.seen.saturating_add(1);
            match handle(input)? {
                Action::Continue => {
                    // A completed exchange clears a pending interrupt, so the
                    // next one starts a fresh gesture.
                    self.interrupts.clear();
                }
                Action::Exit => return Ok(ExitReason::Requested),
            }
        }
    }
}

/// Renders the prompt shown while waiting for input.
///
/// A single character, because a prompt that grows competes with the answer for
/// the reader's attention.
#[must_use]
pub fn prompt() -> &'static str {
    "> "
}

/// Returns the terminal size, when one reports it.
///
/// Read through the terminal interface rather than an environment variable,
/// because the variables are not set for every terminal. A terminal that does
/// not answer yields `None`, so a caller supplies its own default rather than
/// composing a frame with no room.
#[must_use]
pub fn terminal_size() -> Option<(u16, u16)> {
    crossterm::terminal::size().ok()
}

/// The row of the window the cursor is on, counted from its top. A Windows console says
/// so at once; elsewhere it is a question the terminal answers among the keys.
#[cfg(windows)]
#[must_use]
pub fn cursor_row() -> Option<u16> {
    crossterm::cursor::position().ok().map(|(_, row)| row)
}

/// Renders the notice shown when a turn is cancelled.
#[must_use]
pub fn cancelled_notice() -> &'static str {
    "cancelled"
}

/// Renders the notice shown when a turn is interrupted.
#[must_use]
pub fn interrupt_notice(remaining: bool) -> &'static str {
    if remaining {
        "interrupted"
    } else {
        "interrupted; press again to leave"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_channel_polls_without_blocking_and_remembers_the_end() {
        // A pipe the test writes to, read by the channel's thread.
        let (reader, mut writer) = std::io::pipe().expect("pipe");
        let mut channel = LineChannel::spawn(std::io::BufReader::new(reader));
        let started = std::time::Instant::now();
        assert_eq!(
            channel.poll_line(Duration::from_millis(50)).expect("poll"),
            Polled::Nothing
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        std::io::Write::write_all(&mut writer, b"/cancel\nnext\n").expect("write");
        assert_eq!(
            channel.poll_line(Duration::from_secs(5)).expect("poll"),
            Polled::Line("/cancel\n".to_owned())
        );
        assert_eq!(
            channel.next_line().expect("read"),
            Some("next\n".to_owned())
        );
        drop(writer);
        assert_eq!(
            channel.poll_line(Duration::from_secs(5)).expect("poll"),
            Polled::End
        );
        // A line put back is read again before anything newer, in order, and
        // a poll never hands it out again.
        channel.put_back("held one\n".to_owned());
        channel.put_back("held two\n".to_owned());
        assert_eq!(
            channel.next_line().expect("read"),
            Some("held one\n".to_owned())
        );
        assert_eq!(
            channel.next_line().expect("read"),
            Some("held two\n".to_owned())
        );
        // Once ended, every read reports it at once.
        assert_eq!(channel.next_line().expect("read"), None);
        assert_eq!(
            channel.poll_line(Duration::from_secs(60)).expect("poll"),
            Polled::End
        );
    }

    /// Counts the reads made of it.
    struct Counting(std::sync::Arc<std::sync::atomic::AtomicUsize>);

    impl std::io::Read for Counting {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            buf[..2].copy_from_slice(b"x\n");
            Ok(2)
        }
    }

    #[test]
    fn a_line_channel_reads_nothing_nobody_asked_for() {
        let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut channel = LineChannel::spawn(std::io::BufReader::new(Counting(
            std::sync::Arc::clone(&reads),
        )));
        for expected in 1..=3 {
            assert_eq!(channel.next_line().expect("read"), Some("x\n".to_owned()));
            // The thread waits for the next request, so between two of them
            // the input belongs to whoever else asks.
            assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), expected);
        }
    }

    #[test]
    fn a_plain_line_is_a_prompt() {
        assert_eq!(
            Input::parse("explain this file"),
            Input::Prompt("explain this file".to_owned())
        );
    }

    #[test]
    fn a_leading_slash_is_a_command() {
        assert_eq!(
            Input::parse("/help"),
            Input::Command {
                name: "help".to_owned(),
                arguments: String::new()
            }
        );
    }

    #[test]
    fn pin_arguments_preserve_whitespace_unicode_and_line_breaks() {
        let constraint = "  Preserve café and 日本語.\nNever commit.  ";
        for terminator in ["", "\n", "\r\n"] {
            assert_eq!(
                Input::parse(&format!("/pin {constraint}{terminator}")),
                Input::Command {
                    name: "pin".to_owned(),
                    arguments: constraint.to_owned(),
                }
            );
        }
        assert_eq!(
            Input::parse(" /model  vendor/name  \n"),
            Input::Command {
                name: "model".to_owned(),
                arguments: "vendor/name".to_owned(),
            }
        );
    }

    #[test]
    fn a_command_carries_its_arguments() {
        assert_eq!(
            Input::parse("/model vendor/name"),
            Input::Command {
                name: "model".to_owned(),
                arguments: "vendor/name".to_owned()
            }
        );
    }

    #[test]
    fn a_slash_followed_by_a_non_letter_is_not_a_command() {
        // A path typed as a prompt must reach the model rather than being
        // swallowed as an unknown command.
        assert_eq!(
            Input::parse("/usr/local/bin"),
            Input::Prompt("/usr/local/bin".to_owned())
        );
        assert_eq!(Input::parse("/"), Input::Prompt("/".to_owned()));
        assert_eq!(Input::parse("/ two"), Input::Prompt("/ two".to_owned()));
    }

    #[test]
    fn a_hyphenated_command_name_is_a_command() {
        assert_eq!(
            Input::parse("/no-save"),
            Input::Command {
                name: "no-save".to_owned(),
                arguments: String::new()
            }
        );
    }

    #[test]
    fn bang_and_hash_lines_parse_to_their_inputs() {
        assert_eq!(
            Input::parse("!echo hi \n"),
            Input::Shell("echo hi".to_owned())
        );
        assert_eq!(Input::parse("! ls -la"), Input::Shell("ls -la".to_owned()));
        assert_eq!(Input::parse("!"), Input::Shell(String::new()));
        assert_eq!(
            Input::parse("!! git log -3"),
            Input::LocalShell("git log -3".to_owned())
        );
        assert_eq!(Input::parse("!!"), Input::LocalShell(String::new()));
        assert_eq!(
            Input::parse("# always use tabs"),
            Input::Memory("always use tabs".to_owned())
        );
        assert_eq!(
            Input::parse("#prefer small commits"),
            Input::Memory("prefer small commits".to_owned())
        );
        assert_eq!(Input::parse("#"), Input::Memory(String::new()));
    }

    #[test]
    fn hash_digits_and_headings_stay_prompts() {
        assert_eq!(
            Input::parse("#1 is broken"),
            Input::Prompt("#1 is broken".to_owned())
        );
        assert_eq!(
            Input::parse("## Title"),
            Input::Prompt("## Title".to_owned())
        );
        assert_eq!(Input::parse("#!"), Input::Prompt("#!".to_owned()));
    }

    #[test]
    fn blank_input_is_empty() {
        assert_eq!(Input::parse(""), Input::Empty);
        assert_eq!(Input::parse("   "), Input::Empty);
        assert_eq!(Input::parse("\n"), Input::Empty);
    }

    #[test]
    fn a_prompt_is_trimmed_of_surrounding_whitespace() {
        assert_eq!(
            Input::parse("  hello  \n"),
            Input::Prompt("hello".to_owned())
        );
    }

    #[test]
    fn a_single_interrupt_does_not_complete_the_gesture() {
        let mut interrupts = Interrupts::default();
        assert!(!interrupts.record());
    }

    #[test]
    fn two_interrupts_inside_the_window_complete_the_gesture() {
        let mut interrupts = Interrupts::default();
        let start = std::time::Instant::now();
        assert!(!interrupts.record_at(start));
        assert!(interrupts.record_at(start + Duration::from_millis(100)));
    }

    #[test]
    fn a_second_interrupt_outside_the_window_starts_again() {
        let mut interrupts = Interrupts::default();
        let start = std::time::Instant::now();
        assert!(!interrupts.record_at(start));
        assert!(!interrupts.record_at(start + Duration::from_secs(5)));
    }

    #[test]
    fn a_third_interrupt_after_completing_does_not_fire_again() {
        // The gesture resets once it completes, so a third press behaves like a
        // first one rather than exiting again on its own.
        let mut interrupts = Interrupts::default();
        let start = std::time::Instant::now();
        assert!(!interrupts.record_at(start));
        assert!(interrupts.record_at(start + Duration::from_millis(50)));
        assert!(!interrupts.record_at(start + Duration::from_millis(100)));
    }

    #[test]
    fn a_cleared_gesture_does_not_carry_over() {
        let mut interrupts = Interrupts::default();
        let start = std::time::Instant::now();
        assert!(!interrupts.record_at(start));
        interrupts.clear();
        assert!(!interrupts.record_at(start + Duration::from_millis(10)));
    }

    #[test]
    fn one_escape_only_arms_the_cancel() {
        // Escape is also the key that clears a typed line, so a single press
        // must not cancel the work the user was about to steer.
        let mut gesture = EscapeGesture::default();
        assert!(!gesture.record());
        assert!(gesture.is_armed());
    }

    #[test]
    fn a_second_escape_inside_the_window_cancels() {
        let mut gesture = EscapeGesture::default();
        let start = std::time::Instant::now();
        assert!(!gesture.record_at(start));
        assert!(gesture.record_at(start + Duration::from_millis(200)));
        assert!(
            !gesture.is_armed(),
            "the gesture survives its own completion"
        );
    }

    #[test]
    fn a_second_escape_outside_the_window_only_arms_again() {
        let mut gesture = EscapeGesture::default();
        let start = std::time::Instant::now();
        assert!(!gesture.record_at(start));
        assert!(!gesture.record_at(start + ESCAPE_CANCEL_WINDOW + Duration::from_millis(1)));
    }

    #[test]
    fn typing_between_two_escapes_disarms_the_cancel() {
        // A press followed by an edit is an edit, not half of a cancel.
        let mut gesture = EscapeGesture::default();
        let start = std::time::Instant::now();
        assert!(!gesture.record_at(start));
        gesture.disarm();
        assert!(!gesture.record_at(start + Duration::from_millis(50)));
    }

    #[test]
    fn the_shell_processes_every_line_in_order() {
        let mut source = ScriptedSource::new(["first", "second", "third"]);
        assert_eq!(
            source.poll_line(Duration::ZERO).expect("poll"),
            Polled::Line("first".to_owned())
        );
        let mut source = ScriptedSource::new(["first", "second", "third"]);
        let mut shell = Shell::new(&mut source);
        let mut seen = Vec::new();

        let reason = shell
            .run(|input| {
                if let Input::Prompt(text) = input {
                    seen.push(text);
                }
                Ok(Action::Continue)
            })
            .expect("ran");

        assert_eq!(reason, ExitReason::EndOfInput);
        assert_eq!(seen, vec!["first", "second", "third"]);
        assert_eq!(shell.seen(), 3);
    }

    #[test]
    fn a_command_can_leave_the_shell() {
        let mut source = ScriptedSource::new(["/quit", "never reached"]);
        let mut shell = Shell::new(&mut source);

        let reason = shell
            .run(|input| match input {
                Input::Command { name, .. } if name == "quit" => Ok(Action::Exit),
                _ => Ok(Action::Continue),
            })
            .expect("ran");

        assert_eq!(reason, ExitReason::Requested);
        assert_eq!(shell.seen(), 1, "the shell read past the exit");
    }

    #[test]
    fn blank_lines_are_skipped_without_counting() {
        let mut source = ScriptedSource::new(["", "  ", "real"]);
        let mut shell = Shell::new(&mut source);
        shell.run(|_| Ok(Action::Continue)).expect("ran");
        assert_eq!(shell.seen(), 1);
    }

    #[test]
    fn an_empty_source_exits_immediately() {
        let mut source = ScriptedSource::new(Vec::<String>::new());
        let mut shell = Shell::new(&mut source);
        let reason = shell.run(|_| Ok(Action::Continue)).expect("ran");
        assert_eq!(reason, ExitReason::EndOfInput);
        assert_eq!(shell.seen(), 0);
    }

    #[test]
    fn a_completed_exchange_clears_a_pending_interrupt() {
        // An interrupt recorded by the handler must not carry into the next
        // line, so two keystrokes across two separate exchanges never combine
        // into an exit request.
        let mut source = ScriptedSource::new(["one", "two", "three"]);
        let mut shell = Shell::new(&mut source);
        let mut repeats = Vec::new();

        shell
            .run(|_| {
                repeats.push(false);
                Ok(Action::Continue)
            })
            .expect("ran");

        assert_eq!(repeats.len(), 3);
        assert_eq!(shell.seen(), 3);
        // The tracker holds no pending gesture once the run finished.
        assert!(!shell.interrupts().record(), "a gesture carried over");
    }

    #[test]
    fn an_interrupt_gesture_completes_only_when_repeated_quickly() {
        let mut interrupts = Interrupts::default();
        let start = std::time::Instant::now();
        assert!(!interrupts.record_at(start));
        // Outside the window, so this is a fresh gesture rather than an exit.
        assert!(!interrupts.record_at(start + Duration::from_secs(10)));
        // Inside the window of the second one, so this completes it.
        assert!(interrupts.record_at(start + Duration::from_secs(10) + Duration::from_millis(50)));
    }

    #[test]
    fn exit_codes_follow_the_documented_values() {
        assert_eq!(ExitReason::EndOfInput.exit_code(), 0);
        assert_eq!(ExitReason::Requested.exit_code(), 0);
        assert_eq!(ExitReason::Interrupted.exit_code(), 130);
    }

    #[test]
    fn the_prompt_stays_out_of_the_way() {
        // The prompt competes with the answer for the reader's attention, so it
        // is a marker and a space rather than a label.
        assert!(
            prompt().chars().count() <= 3,
            "the prompt grew to {} characters",
            prompt().chars().count()
        );
        assert!(prompt().ends_with(' '), "the prompt needs a trailing space");
    }

    #[test]
    fn the_interrupt_notice_names_the_next_press() {
        assert!(!interrupt_notice(true).contains("leave"));
        assert!(interrupt_notice(false).contains("leave"));
    }
}

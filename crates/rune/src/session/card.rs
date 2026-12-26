//! The card: what Rune shows when it wants something from the person.
//!
//! A permission, a question of the model and a finished plan look alike, with a
//! coloured bar at the left from the question to the last answer, and nothing else
//! has that look. A card stands above the status row and is gone once it is
//! answered. One that is taller than the screen leaves what it is about in the
//! scrollback, where all of it can be read, and keeps its answers in view.

use std::io::Write as _;

use rune_core::error::{ErrorCode, Result, RuneError};
use rune_term::engine::flag;
use rune_term::theme::Slot;
use rune_term::transcript;
use rune_term::width::{str_width, wrap};

use super::composer::prompt_marker;
use super::screen::{LockedSink, RowKind};
use super::text::styled;
use super::{SessionHost, lock_value};

/// What stands on a card, from the question down.
#[derive(Default)]
pub(super) struct Card {
    /// The question. It begins with what would be done.
    pub(super) title: String,
    /// Which one of several it is, at the right of the question.
    pub(super) count: String,
    /// What there is to know before answering, under the question.
    pub(super) notes: Vec<String>,
    /// What it is about, such as a command. A line may hold styles.
    pub(super) about: Vec<String>,
    /// Whether that is a text and not code: where it wraps it is not set in.
    pub(super) prose: bool,
    /// The answers: the key or the name of each, and what it means.
    pub(super) answers: Vec<(String, String)>,
    /// The answer that Enter takes, when there is one.
    pub(super) marked: Option<usize>,
    /// Whether the meanings only explain the names, and are drawn quietly.
    pub(super) explains: bool,
    /// The keys and what each does, where the answers do not name them.
    pub(super) keys: Vec<String>,
}

/// How a card is drawn. Every style is empty where there are no colours.
#[derive(Default)]
pub(super) struct Look {
    /// The bar.
    pub(super) ask: String,
    /// The question, and what is dangerous in a command.
    pub(super) strong: String,
    accent: String,
    pub(super) dim: String,
    ascii: bool,
}

/// The widest a card is laid out for, as the rows of tools are.
const WIDEST: usize = 100;

/// The narrowest column in which the meaning of an answer stands beside its key.
const MEANING: usize = 16;

/// The columns a line of what a card is about has on a screen of `width` columns.
pub(super) fn line_room(width: usize) -> usize {
    width.min(WIDEST).saturating_sub(6).max(1)
}

impl Card {
    /// The rows above the answers and the rows of the answers, for a screen of
    /// `width` columns.
    pub(super) fn rows(&self, look: &Look, width: usize) -> (Vec<String>, Vec<String>) {
        let room = width.min(WIDEST).saturating_sub(2).max(1);
        let bar = styled(&look.ask, if look.ascii { "|" } else { "\u{258c}" });
        let row = |text: &str| {
            if text.is_empty() {
                bar.clone()
            } else {
                format!("{bar} {text}")
            }
        };
        let beside = match str_width(&self.count) {
            0 => 0,
            count => count.saturating_add(2),
        };
        let mut above = vec![String::new()];
        let title = wrap(
            &styled(&look.strong, &self.title),
            room.saturating_sub(beside).max(1),
        );
        for (index, line) in title.iter().enumerate() {
            let line = line.trim_end();
            if index == 0 && beside > 0 {
                let gap =
                    room.saturating_sub(str_width(line).saturating_add(str_width(&self.count)));
                let count = styled(&look.dim, &self.count);
                above.push(row(&format!("{line}{}{count}", " ".repeat(gap))));
            } else {
                above.push(row(line));
            }
        }
        for note in &self.notes {
            above.extend(wrap(note, room).iter().map(|line| row(line.trim_end())));
        }
        if !self.about.is_empty() {
            above.push(row(""));
        }
        for line in &self.about {
            // A command that goes on is set in further than its next part.
            for (at, part) in wrap(line, line_room(width)).iter().enumerate() {
                let indent = if at == 0 || self.prose { "  " } else { "    " };
                above.push(row(&format!("{indent}{part}")));
            }
        }
        above.push(row(""));
        let mut below: Vec<String> = self
            .answer_rows(look, room)
            .iter()
            .map(|line| row(line))
            .collect();
        if !self.keys.is_empty() {
            below.push(row(""));
            // A key and what it does stay together where they do not all fit.
            let mut lines = vec![String::new()];
            for key in &self.keys {
                let line = lines.last().map_or(0, |line| str_width(line));
                if line > 0 && line.saturating_add(3).saturating_add(str_width(key)) > room {
                    lines.push(String::new());
                }
                if let Some(line) = lines.last_mut() {
                    if !line.is_empty() {
                        line.push_str("   ");
                    }
                    line.push_str(key);
                }
            }
            let lines = lines.iter().flat_map(|line| wrap(line, room));
            below.extend(lines.map(|line| row(&styled(&look.dim, &line))));
        }
        (above, below)
    }

    /// The answers in two columns, or each meaning under its key where there is
    /// no room for that.
    fn answer_rows(&self, look: &Look, room: usize) -> Vec<String> {
        const GAP: usize = 3;
        let names = self.answers.iter().map(|(name, _)| str_width(name));
        let names = names.max().unwrap_or_default();
        let indent = names.saturating_add(GAP).saturating_add(2);
        let beside = indent.saturating_add(MEANING) <= room;
        let mut rows = Vec::new();
        for (index, (name, meaning)) in self.answers.iter().enumerate() {
            let marked = self.marked == Some(index);
            let mark = if marked { "> " } else { "  " };
            let own = if marked { look.accent.as_str() } else { "" };
            let quiet = if self.explains {
                look.dim.as_str()
            } else {
                own
            };
            if beside {
                let gap = " ".repeat(indent.saturating_sub(str_width(name)).saturating_sub(2));
                let mut lines = wrap(meaning, room.saturating_sub(indent)).into_iter();
                let first = lines.next().unwrap_or_default();
                rows.push(if first.is_empty() {
                    styled(own, &format!("{mark}{name}"))
                } else {
                    let name = styled(own, &format!("{mark}{name}"));
                    format!("{name}{gap}{}", styled(quiet, &first))
                });
                let indent = " ".repeat(indent);
                rows.extend(lines.map(|line| format!("{indent}{}", styled(quiet, &line))));
            } else {
                let lines = wrap(name, room.saturating_sub(2).max(1));
                for (at, line) in lines.iter().enumerate() {
                    let mark = if at == 0 { mark } else { "  " };
                    rows.push(styled(own, &format!("{mark}{line}")));
                }
                if !meaning.is_empty() {
                    let lines = wrap(meaning, room.saturating_sub(4).max(1));
                    rows.extend(
                        lines
                            .iter()
                            .map(|line| format!("    {}", styled(quiet, line))),
                    );
                }
            }
        }
        rows
    }

    /// What the card says above its answers, as plain lines.
    pub(super) fn lines(&self) -> Vec<String> {
        let mut lines = vec![self.title.clone()];
        lines.extend(self.notes.iter().cloned());
        lines.extend(self.about.iter().map(|line| format!("  {line}")));
        lines
    }
}

/// A card on the screen, until this is dropped.
pub(super) struct Shown<'a> {
    host: &'a SessionHost,
    /// Whether what it is about went to the scrollback, for want of room.
    settled: bool,
}

impl<'a> Shown<'a> {
    pub(super) const fn new(host: &'a SessionHost) -> Self {
        Self {
            host,
            settled: false,
        }
    }

    /// Draws the card, with `line` and its caret in the row of the prompt.
    ///
    /// A `paced` redraw that would change nothing on screen writes nothing. Fails
    /// where nothing can be shown, so a question nobody saw is never answered.
    pub(super) fn draw(
        &mut self,
        card: &Card,
        (line, column): (&str, usize),
        paced: bool,
    ) -> Result<()> {
        let host = self.host;
        host.refresh_size();
        let width = usize::from(host.width());
        let (mut rows, answers) = card.rows(&host.look(), width);
        let (prompt, caret) =
            transcript::render_draft_at(&prompt_marker(host), line, column, width);
        *lock_value(&host.typed) = (line.to_owned(), column);
        let arriving = host.streaming_rows();
        let height = host
            .screen
            .height
            .load(std::sync::atomic::Ordering::Relaxed);
        // The hints and the status, and the two rows the renderer leaves free.
        let room = usize::from(height)
            .saturating_sub(4)
            .saturating_sub(host.lane_rows(width).len())
            .saturating_sub(prompt.len());
        let _frame = host
            .screen
            .frame
            .lock()
            .map_err(|_| RuneError::new(ErrorCode::Internal, "the frame lock was poisoned"))?;
        let out = lock_value(&host.screen.live_out).clone().ok_or_else(|| {
            RuneError::new(ErrorCode::InputRequired, "choice output is unavailable")
        })?;
        let mut above = Vec::new();
        if self.settled {
            rows.clear();
        } else if rows.len().saturating_add(answers.len()) > room {
            above = std::mem::take(&mut rows);
            self.settled = true;
            *lock_value(&host.screen.last_kind) = RowKind::Notice;
        }
        rows.extend(answers);
        *lock_value(&host.screen.card) = rows;
        let painted = host.paint_in(
            None,
            &above,
            None,
            &prompt,
            &arriving,
            &[],
            caret,
            paced && above.is_empty(),
        )?;
        if !painted.is_empty() {
            let mut sink = LockedSink { stream: out };
            sink.write_all(&painted)?;
            sink.flush()?;
        }
        Ok(())
    }
}

impl Drop for Shown<'_> {
    fn drop(&mut self) {
        lock_value(&self.host.screen.card).clear();
    }
}

impl SessionHost {
    /// How this session draws a card.
    pub(super) fn look(&self) -> Look {
        let theme = self.theme();
        let ask = theme.sgr(Slot::Warning, self.depth);
        let strong = if ask.is_empty() {
            String::new()
        } else {
            let mut style = theme.style(Slot::Warning, self.depth);
            style.set_flag(flag::BOLD);
            style.sgr()
        };
        Look {
            ask,
            strong,
            accent: theme.sgr(Slot::Accent, self.depth),
            dim: theme.sgr(Slot::Dim, self.depth),
            ascii: self.ascii,
        }
    }

    /// Whether a card is on the screen.
    pub(super) fn card_is_open(&self) -> bool {
        !lock_value(&self.screen.card).is_empty()
    }
}

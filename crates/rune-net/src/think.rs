//! Thinking that arrives inside the answer.
//!
//! A server that does not separate a model's reasoning sends it as content,
//! wrapped in `<think>` tags before the answer. Shown as it comes, the answer
//! would open with pages of the model talking to itself, and a script reading
//! the answer would get them too.

/// The tags a model wraps its thinking in, opening and closing.
const TAGS: [(&str, &str); 2] = [("<think>", "</think>"), ("<thinking>", "</thinking>")];

/// A part of the content, told apart.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Piece {
    /// Text of the answer.
    Answer(String),
    /// Thinking.
    Thinking(String),
}

/// Where in the content the splitter is.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum Place {
    /// Before the answer, where a tag may open.
    #[default]
    Start,
    /// Right after a closed tag, where another may open.
    Closed,
    /// Inside a tag that this text closes.
    Inside(&'static str),
    /// In the answer. A tag from here on is something the model writes about.
    Answer,
}

/// Splits streamed content into thinking and answer.
///
/// Tags count only before the answer begins. A tag cut across two deltas is
/// held back until it is whole, so nothing of it is ever shown.
#[derive(Clone, Debug, Default)]
pub struct Splitter {
    place: Place,
    held: String,
}

impl Splitter {
    /// Takes the next delta and returns what is certain by now.
    pub fn push(&mut self, delta: &str) -> Vec<Piece> {
        self.held.push_str(delta);
        let mut out = Vec::new();
        while self.step(&mut out) {}
        out
    }

    /// Returns what is still held, when nothing more will come.
    pub fn finish(&mut self) -> Option<Piece> {
        let held = std::mem::take(&mut self.held);
        let piece = match self.place {
            Place::Inside(_) => Piece::Thinking(held),
            Place::Closed => Piece::Answer(held.trim_start().to_owned()),
            Place::Start | Place::Answer => Piece::Answer(held),
        };
        match &piece {
            Piece::Answer(text) | Piece::Thinking(text) if text.is_empty() => None,
            _ => Some(piece),
        }
    }

    /// Decides one thing about the held text. Returns false when it takes more
    /// text to go on.
    fn step(&mut self, out: &mut Vec<Piece>) -> bool {
        if self.held.is_empty() {
            return false;
        }
        match self.place {
            Place::Answer => {
                out.push(Piece::Answer(std::mem::take(&mut self.held)));
                false
            }
            Place::Start | Place::Closed => {
                let text = self.held.trim_start();
                if let Some((open, close)) = TAGS.iter().find(|(open, _)| text.starts_with(open)) {
                    self.held = text[open.len()..].to_owned();
                    self.place = Place::Inside(close);
                    return true;
                }
                if TAGS.iter().any(|(open, _)| open.starts_with(text)) {
                    return false;
                }
                // The blank lines between the thinking and the answer belong
                // to neither.
                if self.place == Place::Closed {
                    self.held = text.to_owned();
                }
                self.place = Place::Answer;
                true
            }
            Place::Inside(close) => {
                if let Some(at) = self.held.find(close) {
                    let rest = self.held.split_off(at);
                    let thinking =
                        std::mem::replace(&mut self.held, rest[close.len()..].to_owned());
                    if !thinking.is_empty() {
                        out.push(Piece::Thinking(thinking));
                    }
                    self.place = Place::Closed;
                    return true;
                }
                let kept = (1..close.len())
                    .rev()
                    .find(|length| self.held.ends_with(&close[..*length]))
                    .unwrap_or(0);
                let rest = self.held.split_off(self.held.len().saturating_sub(kept));
                let thinking = std::mem::replace(&mut self.held, rest);
                if !thinking.is_empty() {
                    out.push(Piece::Thinking(thinking));
                }
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Splits `deltas` and joins neighbouring pieces of a kind.
    fn split(deltas: &[&str]) -> (String, String) {
        let mut splitter = Splitter::default();
        let mut pieces: Vec<Piece> = deltas.iter().flat_map(|d| splitter.push(d)).collect();
        pieces.extend(splitter.finish());
        let (mut thinking, mut answer) = (String::new(), String::new());
        for piece in pieces {
            match piece {
                Piece::Thinking(text) => thinking.push_str(&text),
                Piece::Answer(text) => answer.push_str(&text),
            }
        }
        (thinking, answer)
    }

    #[test]
    fn tags_are_found_wherever_the_deltas_are_cut() {
        for (text, thinking, answer) in [
            (
                "<think>\nIs a < b? </thin air\n</think>\n\nYes, é < z.",
                "\nIs a < b? </thin air\n",
                "Yes, é < z.",
            ),
            ("\n<thinking>hm</thinking>Done", "hm", "Done"),
            ("<think>a</think>\n<think>b</think>\nc", "ab", "c"),
            ("<think></think>\n\nPlain", "", "Plain"),
            // Cut off by the length limit before it closed.
            ("<think>still going </thi", "still going </thi", ""),
            ("No tags at all", "", "No tags at all"),
            ("  indented", "", "  indented"),
            ("<thermal>", "", "<thermal>"),
            ("<thin", "", "<thin"),
            ("Use <think>x</think> tags", "", "Use <think>x</think> tags"),
            ("", "", ""),
        ] {
            let expected = (thinking.to_owned(), answer.to_owned());
            assert_eq!(split(&[text]), expected, "whole {text:?}");
            let letters: Vec<String> = text.chars().map(String::from).collect();
            let letters: Vec<&str> = letters.iter().map(String::as_str).collect();
            assert_eq!(split(&letters), expected, "by letter {text:?}");
            for at in (0..=text.len()).filter(|at| text.is_char_boundary(*at)) {
                let (first, second) = text.split_at(at);
                assert_eq!(split(&[first, second]), expected, "{first:?} + {second:?}");
            }
        }
    }

    #[test]
    fn an_answer_is_passed_on_at_once() {
        let mut splitter = Splitter::default();
        assert_eq!(splitter.push("He"), [Piece::Answer("He".to_owned())]);
        assert_eq!(splitter.push("<"), [Piece::Answer("<".to_owned())]);
        assert_eq!(splitter.finish(), None);
    }
}

//! Questions a tool asks the user, by menu or by number.

use std::sync::Mutex;

use rune_agent::steering::Cancellation;
use rune_core::channel;
use rune_core::error::Result;
use rune_term::input::{KeyAction, KeyReader};
use rune_term::shell::InputSource;
use rune_term::transcript::{self, Entry};
use rune_tools::ask_user::{Answer, Answerer, Question, Unavailable};
use rune_tools::contract::ExecutionContext;

use super::approval::wait_for_quiet;
use super::card::{Card, Shown};
use super::doing::Doing;
use super::text::styled;
use super::turns::set_typed_aside;
use super::{SessionHost, lock_value};

/// A tool worker hands questions to the thread that owns terminal input.
#[derive(Debug)]
pub(super) struct QuestionRequest {
    pub(super) questions: Vec<Question>,
    pub(super) answer: channel::Sender<Result<Answer>>,
}

#[derive(Debug, Default)]
pub(super) struct TerminalQuestions {
    pub(super) requests: Mutex<Option<channel::Sender<QuestionRequest>>>,
    pub(super) cancellation: Cancellation,
}

impl Answerer for TerminalQuestions {
    fn ask(&self, questions: &[Question], context: &ExecutionContext) -> Result<Answer> {
        let Some(requests) = self.requests.lock().ok().and_then(|slot| slot.clone()) else {
            return Unavailable.ask(questions, context);
        };
        let (answer, response) = channel::bounded(1);
        if requests
            .send(QuestionRequest {
                questions: questions.to_vec(),
                answer,
            })
            .is_err()
        {
            return Unavailable.ask(questions, context);
        }
        loop {
            self.cancellation.check()?;
            context.check_cancelled()?;
            match response.recv_timeout(rune_term::shell::POLL_INTERVAL) {
                Ok(answer) => {
                    self.cancellation.check()?;
                    context.check_cancelled()?;
                    return answer;
                }
                Err(channel::RecvTimeoutError::Timeout) => {}
                Err(channel::RecvTimeoutError::Disconnected) => {
                    return Unavailable.ask(questions, context);
                }
            }
        }
    }
}

/// The questions put to the user, one after the other.
pub(super) fn questions_line(questions: &[Question]) -> String {
    let texts: Vec<&str> = questions
        .iter()
        .map(|question| question.text.as_str())
        .collect();
    texts.join(" ")
}

pub(super) fn collect_accessible_questions(
    questions: &[Question],
    host: &SessionHost,
    input: &mut dyn InputSource,
) -> Result<Answer> {
    let mut answers = Vec::new();
    for question in questions {
        if !answers.is_empty() && !set_typed_aside(host, input) {
            return Ok(Answer::Cancelled);
        }
        let mut lines = vec![format!("Question: {}", question.text)];
        for (index, option) in question.options.iter().enumerate() {
            lines.push(format!(
                "Option {}: {}",
                index.saturating_add(1),
                option.label
            ));
            if let Some(description) = &option.description {
                lines.push(format!("Description: {description}"));
            }
        }
        lines.push("Answer: enter an option number, or /cancel".to_owned());
        host.show(&transcript::append_lines(&lines));
        loop {
            let Some(line) = input.next_answer()? else {
                host.interrupt();
                return Ok(Answer::Cancelled);
            };
            if line.trim() == "/cancel" {
                host.interrupt();
                return Ok(Answer::Cancelled);
            }
            if let Some(choice) = line
                .trim()
                .parse::<usize>()
                .ok()
                .and_then(|number| number.checked_sub(1))
                .filter(|index| *index < question.options.len())
            {
                answers.push(choice);
                break;
            }
            host.show(b"Answer: invalid option number; try again or /cancel\n");
        }
    }
    Ok(Answer::Chosen(answers))
}

/// Asks the model's questions, with the window title saying the user is needed.
pub(super) fn collect_questions(
    questions: &[Question],
    host: &SessionHost,
    reader: &mut KeyReader,
) -> Result<Answer> {
    host.set_doing(Doing::Question);
    host.notify_unfocused(
        reader.focus(),
        host.turn_elapsed(),
        "waiting for your answer",
    );
    let answer = collect_questions_inner(questions, host, reader);
    host.set_doing(Doing::Working);
    answer
}

/// Collects every answer without editing or submitting the current draft.
fn collect_questions_inner(
    questions: &[Question],
    host: &SessionHost,
    reader: &mut KeyReader,
) -> Result<Answer> {
    let mut answers = Vec::with_capacity(questions.len());
    for (index, question) in questions.iter().enumerate() {
        host.cancellation.check()?;
        let mut shown = Shown::new(host);
        let mut at = 0;
        let count = if questions.len() > 1 {
            format!("{} of {}", index.saturating_add(1), questions.len())
        } else {
            String::new()
        };
        let mut card = question_card(question, count, host.ascii);
        shown.draw(&card, (reader.line(), reader.column()), false)?;
        // Enter sends a message as well as it takes a row.
        if !wait_for_quiet(host, reader, None, &mut |reader, idle| {
            shown.draw(&card, (reader.line(), reader.column()), idle)
        })? {
            host.cancellation.check()?;
        }
        lock_value(&host.approvals.hint).take();
        reader.set_context(rune_term::keys::Context::Menu);
        loop {
            host.cancellation.check()?;
            let key = reader.poll_choice(rune_term::shell::POLL_INTERVAL);
            let idle = key.is_none();
            if let Some(key) = key {
                let chosen = question_key(key, &mut at, question.options.len(), host);
                host.cancellation.check()?;
                if chosen {
                    answers.push(at);
                    break;
                }
            }
            card.marked = Some(at);
            shown.draw(&card, (reader.line(), reader.column()), idle)?;
        }
    }
    Ok(Answer::Chosen(answers))
}

/// The card of one question, with the first answer marked.
fn question_card(question: &Question, count: String, ascii: bool) -> Card {
    let line = |text: &str| {
        let text = transcript::sanitize(text);
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    let options = question.options.iter();
    let arrows = if ascii { "up/down" } else { "\u{2191}\u{2193}" };
    Card {
        title: line(&question.text),
        count,
        answers: options
            .map(|option| {
                let meaning = option.description.as_deref().map(line);
                (line(&option.label), meaning.unwrap_or_default())
            })
            .collect(),
        marked: Some(0),
        explains: true,
        keys: vec![
            format!("{arrows} choose"),
            "enter answer".to_owned(),
            "esc cancel".to_owned(),
        ],
        ..Card::default()
    }
}

impl SessionHost {
    /// The line that stays for each question once it is answered. `told` is what
    /// the model was told, so a saved session shows the same.
    pub(super) fn answered_rows(&self, told: &str) -> Vec<String> {
        let look = self.look();
        let mut rows = Vec::new();
        let mut asked: Vec<&str> = Vec::new();
        for line in told.lines() {
            let Some(answer) = line.strip_prefix("Answer: ") else {
                asked.push(line.trim());
                continue;
            };
            let asked = transcript::sanitize(&std::mem::take(&mut asked).join(" "));
            let answer = transcript::sanitize(answer);
            if self.accessible {
                let entry = Entry::notice(format!("answered: {asked} {answer}"));
                rows.extend(transcript::accessible_lines(&[entry]));
                continue;
            }
            let text = format!("{}  {answer}", styled(&look.dim, &asked));
            let room = usize::from(self.width()).saturating_sub(4).max(1);
            for (at, part) in rune_term::width::wrap(&text, room).iter().enumerate() {
                let mark = if at == 0 {
                    format!("  {} ", styled(&look.ask, "?"))
                } else {
                    " ".repeat(4)
                };
                rows.push(format!("{mark}{part}"));
            }
        }
        rows
    }
}

/// Moves the mark, or says that Enter took the marked answer.
fn question_key(key: KeyAction, at: &mut usize, count: usize, host: &SessionHost) -> bool {
    match key {
        KeyAction::Suspend => rune_term::modes::suspend(),
        KeyAction::Submit => return true,
        KeyAction::Up => *at = at.saturating_sub(1),
        KeyAction::Down => *at = at.saturating_add(1).min(count.saturating_sub(1)),
        KeyAction::Escape | KeyAction::Cancel | KeyAction::Interrupt => host.interrupt(),
        _ => {}
    }
    false
}

#[cfg(test)]
mod tests {
    use camino::Utf8PathBuf;
    use rune_core::error::ErrorCode;

    use super::*;
    use crate::session::test_support::{fixture_question, test_host};

    #[test]
    fn question_input_unavailable_or_closed_never_selects_an_answer() {
        let answerer = TerminalQuestions::default();
        let context = ExecutionContext::new(Utf8PathBuf::from("/tmp"));
        let questions = [fixture_question()];
        assert_eq!(
            answerer
                .ask(&questions, &context)
                .expect_err("unavailable")
                .code(),
            ErrorCode::InputRequired
        );
        let (requests, pending) = channel::unbounded();
        *answerer.requests.lock().expect("lock") = Some(requests);
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| answerer.ask(&questions, &context));
            let request = pending
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("question request");
            assert_eq!(request.questions, questions);
            drop(request);
            assert_eq!(
                worker.join().expect("worker").expect_err("closed").code(),
                ErrorCode::InputRequired
            );
        });
        drop(pending);
        assert_eq!(
            answerer
                .ask(&questions, &context)
                .expect_err("disconnected")
                .code(),
            ErrorCode::InputRequired
        );
    }

    #[test]
    fn cancellation_wakes_a_worker_waiting_for_question_input() {
        for cancel_context in [false, true] {
            let answerer = TerminalQuestions::default();
            let context = ExecutionContext::new(Utf8PathBuf::from("/tmp"));
            let questions = [fixture_question()];
            let (requests, pending) = channel::unbounded();
            *answerer.requests.lock().expect("lock") = Some(requests);
            std::thread::scope(|scope| {
                let worker = scope.spawn(|| answerer.ask(&questions, &context));
                let _request = pending
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .expect("question request");
                if cancel_context {
                    context.cancellation().cancel();
                } else {
                    answerer.cancellation.cancel();
                }
                assert_eq!(
                    worker
                        .join()
                        .expect("worker")
                        .expect_err("cancelled")
                        .code(),
                    ErrorCode::Cancelled
                );
            });
        }
    }

    /// The rows of a card as they stand on the screen, without colours.
    fn drawn(card: &Card, width: usize) -> Vec<String> {
        let (mut above, below) = card.rows(&crate::session::card::Look::default(), width);
        above.extend(below);
        above
    }

    #[test]
    fn a_question_is_one_card_with_each_answer_and_what_it_means_once() {
        let option = |label: &str, means: &str| rune_tools::ask_user::Choice {
            label: label.to_owned(),
            description: (!means.is_empty()).then(|| means.to_owned()),
        };
        let question = Question {
            text: "Which database should the cache use?".to_owned(),
            options: vec![
                option("SQLite", "One file, no server; enough for one machine"),
                option("Postgres", "Needs a server"),
                option("None", ""),
            ],
        };
        let mut card = question_card(&question, "1 of 2".to_owned(), false);
        assert_eq!(
            drawn(&card, 60),
            [
                "",
                "\u{258c} Which database should the cache use?                1 of 2",
                "\u{258c}",
                "\u{258c} > SQLite     One file, no server; enough for one machine",
                "\u{258c}   Postgres   Needs a server",
                "\u{258c}   None",
                "\u{258c}",
                "\u{258c} \u{2191}\u{2193} choose   enter answer   esc cancel",
            ]
        );
        card.marked = Some(1);
        assert!(drawn(&card, 60).contains(&"\u{258c} > Postgres   Needs a server".to_owned()));
        // On a narrow screen everything is still there, and nothing is wider.
        for width in [40, 24, 12] {
            let rows = drawn(&card, width);
            let widest = rows
                .iter()
                .map(|row| rune_term::width::str_width(row))
                .max();
            assert!(widest <= Some(width), "{rows:#?}");
            let text: String = rows.concat().replace(['\u{258c}', ' ', '>'], "");
            for part in ["enoughforonemachine", "Needsaserver", "esccancel"] {
                assert!(text.contains(part), "{part} at {width}: {rows:#?}");
            }
        }
    }

    #[test]
    fn question_choices_keep_indices_and_sanitize_displayed_text() {
        let mut question = fixture_question();
        question.text.push_str("\u{1b}[2JTAIL-END");
        question.options[0].label = "Beta".to_owned();
        question.options[1].description = Some("\u{1b}]52;c;clipboard\u{7}details".to_owned());
        let rows = drawn(&question_card(&question, String::new(), true), 40).join("\n");
        assert!(
            !rows.contains('\u{1b}') && rows.contains("up/down"),
            "{rows}"
        );
        assert!(rows.contains("TAIL-END") && rows.contains("details"));
        let host = test_host();
        let mut at = 0;
        assert!(!question_key(KeyAction::Down, &mut at, 2, &host));
        assert!(!question_key(KeyAction::Down, &mut at, 2, &host));
        assert!(!question_key(KeyAction::Ignored, &mut at, 2, &host));
        assert!(question_key(KeyAction::Submit, &mut at, 2, &host));
        assert_eq!(at, 1);
        assert!(!host.cancellation.is_cancelled());
    }

    #[test]
    fn an_answered_question_leaves_one_line_with_the_answer() {
        let host = test_host();
        let told = "Which database?\nAnswer: SQLite\nKeep the\nold file?\nAnswer: Yes";
        assert_eq!(
            crate::session::test_support::plain_rows(&host.answered_rows(told)),
            ["  ? Which database?  SQLite", "  ? Keep the old file?  Yes"]
        );
    }

    #[test]
    fn a_question_that_cannot_be_displayed_requires_input() {
        let host = test_host();
        let mut reader = KeyReader::new();
        let error = collect_questions(&[fixture_question()], &host, &mut reader)
            .expect_err("cannot display the question");
        assert_eq!(error.code(), ErrorCode::InputRequired);
    }
}

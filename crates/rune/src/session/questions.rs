//! Questions a tool asks the user, by menu or by number.

use std::sync::{Mutex, mpsc};

use rune_agent::steering::Cancellation;
use rune_core::error::Result;
use rune_term::input::KeyAction;
use rune_term::shell::InputSource;
use rune_term::transcript;
use rune_tools::ask_user::{Answer, Answerer, Question, Unavailable};
use rune_tools::contract::ExecutionContext;

use super::approval::{draw_choice, wait_for_quiet};
use super::screen::RowKind;
use super::turns::set_typed_aside;
use super::{SessionHost, lock_value};

/// A tool worker hands questions to the thread that owns terminal input.
#[derive(Debug)]
pub(super) struct QuestionRequest {
    pub(super) questions: Vec<Question>,
    pub(super) answer: mpsc::SyncSender<Result<Answer>>,
}

#[derive(Debug, Default)]
pub(super) struct TerminalQuestions {
    pub(super) requests: Mutex<Option<mpsc::Sender<QuestionRequest>>>,
    pub(super) cancellation: Cancellation,
}

impl Answerer for TerminalQuestions {
    fn ask(&self, questions: &[Question], context: &ExecutionContext) -> Result<Answer> {
        let Some(requests) = self.requests.lock().ok().and_then(|slot| slot.clone()) else {
            return Unavailable.ask(questions, context);
        };
        let (answer, response) = mpsc::sync_channel(1);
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
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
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
    reader: &mut rune_term::input::KeyReader,
) -> Result<Answer> {
    host.set_title_state("waiting for you");
    host.set_progress(4);
    host.notify_unfocused(
        reader.focus(),
        host.turn_elapsed(),
        "waiting for your answer",
    );
    let answer = collect_questions_inner(questions, host, reader);
    host.set_title_state("working");
    host.set_progress(3);
    answer
}

/// Collects every answer without editing or submitting the current draft.
fn collect_questions_inner(
    questions: &[Question],
    host: &SessionHost,
    reader: &mut rune_term::input::KeyReader,
) -> Result<Answer> {
    let mut answers = Vec::with_capacity(questions.len());
    for (index, question) in questions.iter().enumerate() {
        host.cancellation.check()?;
        let mut picker = rune_term::picker::Picker::new(
            format!(
                "answer required ({}/{})",
                index.saturating_add(1),
                questions.len()
            ),
            question
                .options
                .iter()
                .map(|option| transcript::sanitize(&option.label))
                .collect(),
            question.options.len(),
        );
        host.refresh_size();
        let lines = host.spaced(
            RowKind::Notice,
            &question_lines(question, usize::from(host.width())),
        );
        draw_choice(
            host,
            picker.title(),
            &picker.rows(&host.theme(), host.depth),
            &lines,
            false,
        )?;
        // Enter sends a message as well as it takes a row.
        let rows = picker.rows(&host.theme(), host.depth);
        if !wait_for_quiet(host, reader, None, &mut |idle| {
            draw_choice(host, picker.title(), &rows, &[], idle)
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
                let chosen = question_key(key, &mut picker, host);
                host.cancellation.check()?;
                if let Some(chosen) = chosen {
                    answers.push(chosen);
                    break;
                }
            }
            draw_choice(
                host,
                picker.title(),
                &picker.rows(&host.theme(), host.depth),
                &[],
                idle,
            )?;
        }
    }
    Ok(Answer::Chosen(answers))
}

/// Keeps the full question and option descriptions available in scrollback.
fn question_lines(question: &Question, width: usize) -> Vec<String> {
    std::iter::once(question.text.clone())
        .chain(question.options.iter().map(|option| {
            option.description.as_ref().map_or_else(
                || option.label.clone(),
                |description| format!("{}: {description}", option.label),
            )
        }))
        .flat_map(|line| rune_term::width::wrap(&transcript::sanitize(&line), width.max(1)))
        .collect()
}

fn question_key(
    key: KeyAction,
    picker: &mut rune_term::picker::Picker,
    host: &SessionHost,
) -> Option<usize> {
    match key {
        KeyAction::Suspend => {
            rune_term::modes::suspend();
            None
        }
        KeyAction::Submit => picker.selected().map(|_| picker.cursor()),
        KeyAction::Up => {
            picker.up();
            None
        }
        KeyAction::Down => {
            picker.down();
            None
        }
        KeyAction::Escape | KeyAction::Cancel | KeyAction::Interrupt => {
            host.interrupt();
            None
        }
        KeyAction::Complete
        | KeyAction::Ignored
        | KeyAction::CycleReasoning
        | KeyAction::ModeCycle
        | KeyAction::TogglePlan
        | KeyAction::EffortCycle
        | KeyAction::ModelCycle
        | KeyAction::Help
        | KeyAction::PasteImage
        | KeyAction::ExpandChip
        | KeyAction::PullQueued
        | KeyAction::Agents
        | KeyAction::Queue
        | KeyAction::Transcript
        | KeyAction::HistorySearch
        | KeyAction::ExternalEditor => None,
    }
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
        let (requests, pending) = mpsc::channel();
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
            let (requests, pending) = mpsc::channel();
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

    #[test]
    fn question_choices_keep_indices_and_sanitize_displayed_text() {
        let mut question = fixture_question();
        question.text.push_str("\u{1b}[2JTAIL-END");
        question.options[0].label = "Beta".to_owned();
        question.options[1].description = Some("\u{1b}]52;c;clipboard\u{7}details".to_owned());
        let lines = question_lines(&question, 12);
        assert!(!lines.join("").contains('\u{1b}'));
        assert!(lines.join("").contains("TAIL-END"));
        assert!(lines.join("").contains("details"));
        assert!(
            lines
                .iter()
                .all(|line| rune_term::width::str_width(line) <= 12)
        );
        let mut picker = rune_term::picker::Picker::new(
            "question",
            question
                .options
                .iter()
                .map(|option| option.label.clone())
                .collect(),
            2,
        );
        let host = test_host();
        assert_eq!(question_key(KeyAction::Down, &mut picker, &host), None);
        assert_eq!(question_key(KeyAction::Ignored, &mut picker, &host), None);
        assert_eq!(question_key(KeyAction::Submit, &mut picker, &host), Some(1));
        assert!(!host.cancellation.is_cancelled());
    }

    #[test]
    fn a_question_that_cannot_be_displayed_requires_input() {
        let host = test_host();
        let mut reader = rune_term::input::KeyReader::new();
        let error = collect_questions(&[fixture_question()], &host, &mut reader)
            .expect_err("cannot display the question");
        assert_eq!(error.code(), ErrorCode::InputRequired);
    }
}

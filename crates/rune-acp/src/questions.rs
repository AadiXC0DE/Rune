//! The model's questions as a form of the client.

use std::io::Write;
use std::sync::Arc;

use rune_agent::Cancellation;
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_tools::ask_user::{Answer, Answerer, Question};
use rune_tools::contract::ExecutionContext;
use serde_json::{Map, Value, json};

use crate::server::{NoAnswer, Server};

/// Asks the person at the client of one turn.
pub(crate) struct Form<W: Write + Send + 'static> {
    pub server: Arc<Server<W>>,
    pub session: String,
    pub cancellation: Cancellation,
}

impl<W: Write + Send + 'static> Answerer for Form<W> {
    fn ask(&self, questions: &[Question], _context: &ExecutionContext) -> Result<Answer> {
        let answer = self
            .server
            .ask(
                "elicitation/create",
                form(&self.session, questions),
                &self.cancellation,
            )
            .map_err(|why| match why {
                NoAnswer::TimedOut(limit) => RuneError::new(
                    ErrorCode::Timeout,
                    format!(
                        "nobody answered the question within {limit} ms \
                         (`acp_permission_timeout_ms`)"
                    ),
                ),
                NoAnswer::None if self.cancellation.is_cancelled() => {
                    RuneError::new(ErrorCode::Cancelled, "the turn was cancelled")
                }
                NoAnswer::None => {
                    RuneError::new(ErrorCode::InputRequired, "the client did not show it")
                }
            })?;
        read(questions, &answer)
    }
}

/// Builds the request: one field per question, each a choice of its options.
fn form(session: &str, questions: &[Question]) -> Value {
    let mut fields = Map::new();
    for (number, question) in (1..).zip(questions) {
        let options: Vec<Value> = question
            .options
            .iter()
            .map(|option| {
                let mut shown = json!({"const": option.label, "title": option.label});
                if let Some(what) = &option.description {
                    shown["description"] = what.as_str().into();
                }
                shown
            })
            .collect();
        fields.insert(
            field(number),
            json!({
                "type": "string",
                "title": format!("Question {number}"),
                "description": question.text,
                "oneOf": options,
            }),
        );
    }
    let message = match questions {
        [only] => only.text.clone(),
        several => format!("Rune has {} questions", several.len()),
    };
    json!({
        "sessionId": session,
        "mode": "form",
        "message": message,
        "requestedSchema": {
            "type": "object",
            "required": fields.keys().collect::<Vec<_>>(),
            "properties": fields,
        },
    })
}

fn field(number: usize) -> String {
    format!("question_{number}")
}

/// Reads which option was chosen for each question.
fn read(questions: &[Question], answer: &Value) -> Result<Answer> {
    if answer.get("action").and_then(Value::as_str) != Some("accept") {
        return Ok(Answer::Cancelled);
    }
    (1..)
        .zip(questions)
        .map(|(number, question)| {
            let chosen = answer.get("content")?.get(field(number))?.as_str()?;
            question
                .options
                .iter()
                .position(|option| option.label == chosen)
        })
        .collect::<Option<Vec<usize>>>()
        .map(Answer::Chosen)
        .ok_or_else(|| {
            RuneError::new(
                ErrorCode::InvalidField,
                "the client sent an answer that is none of the options",
            )
        })
}

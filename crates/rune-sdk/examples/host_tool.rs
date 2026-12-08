//! An agent with one tool this program runs, `lookup_order`, streaming its answer.
//!
//! The endpoint comes from the environment:
//!
//! - `RUNE_BASE_URL`: a chat completions base URL, default `http://127.0.0.1:11434/v1`
//!   (a model server on this machine)
//! - `RUNE_MODEL`: the model identifier (required)
//! - `RUNE_API_KEY`: the credential; leave it unset for a local server that takes none
//!
//! ```sh
//! RUNE_MODEL=<model> cargo run -p rune-sdk --example host_tool -- "Where is order A-17?"
//! ```

use std::io::Write;

use rune_agent::turn::Event;
use rune_sdk::{Agent, AgentOptions, Dialect, HostTool, HostToolResult, PromptOptions};
use serde_json::json;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let prompt = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "Where is order A-17?".to_owned());
    let api_key = std::env::var("RUNE_API_KEY").unwrap_or_default();

    let lookup_order = HostTool::new(
        "lookup_order",
        "Look an order up by its id and return where it is.",
        json!({
            "type": "object",
            "properties": {"id": {"type": "string"}},
            "required": ["id"]
        }),
        |arguments, _context| {
            let id = arguments
                .get("id")
                .and_then(|value| value.as_str())
                .unwrap_or("");
            Ok(match id {
                "A-17" => HostToolResult::text("A-17 left the warehouse on Monday."),
                "B-02" => HostToolResult::text("B-02 is waiting for stock."),
                _ => HostToolResult::failure(format!("no order {id}")),
            })
        },
    );

    let options = AgentOptions {
        api_key: api_key.clone(),
        model: std::env::var("RUNE_MODEL").ok(),
        instructions: Some(vec![
            "Answer questions about orders using lookup_order.".to_owned(),
        ]),
        tools: vec![lookup_order],
        base_url: std::env::var("RUNE_BASE_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:11434/v1".to_owned()),
        dialect: Dialect::ChatCompletions,
        fetch: None,
        auto_compact: false,
        context_window: None,
    };
    let mut agent = if api_key.is_empty() {
        Agent::new_anonymous(options)?
    } else {
        Agent::new(options)?
    };

    let mut turn = agent.prompt(&prompt, PromptOptions::default())?;
    let mut stdout = std::io::stdout().lock();
    for event in turn.events() {
        if let Event::TextDelta { delta } = event {
            write!(stdout, "{delta}")?;
            stdout.flush()?;
        }
    }
    let result = turn.result()?;
    writeln!(stdout)?;
    writeln!(stdout, "stop reason: {}", result.stop_reason.as_str())?;
    for call in &result.calls {
        writeln!(stdout, "tool call: {}", call.call.name)?;
    }
    Ok(())
}

//! The OpenAI Responses dialect.
//!
//! Used by subscription endpoints. Differs from Chat Completions in the message
//! model: instructions live in a dedicated field or a first message of their
//! own, content is a list of typed items, and reasoning is carried as an opaque
//! item that must be replayed verbatim rather than reconstructed.

use rune_core::error::{Result, RuneError};
use rune_core::id::ToolCallId;

use crate::message::{ContentPart, Message, Role};
use crate::provider::{Provider, RequestPlan};
use crate::stream::{
    FinishReason, Limit, StreamReducer, Usage, incomplete_stream, protocol_violation,
    stream_failure,
};

/// Dialect name.
pub const NAME: &str = "responses";

/// Path appended to the endpoint base URL.
pub const PATH: &str = "/responses";

/// Path listing the served models, a sibling of the responses path.
pub const MODELS_PATH: &str = "/models";

/// Default instructions when a plan carries none.
///
/// Some endpoints require them, so an empty plan still produces a valid
/// request rather than a rejection.
pub const DEFAULT_INSTRUCTIONS: &str = "You are a helpful assistant.";

/// The dialect.
#[derive(Clone, Copy, Debug, Default)]
pub struct Responses;

impl Provider for Responses {
    fn name(&self) -> &'static str {
        NAME
    }

    fn capabilities(&self) -> crate::provider::ProviderCapabilities {
        crate::provider::ProviderCapabilities {
            efforts: crate::provider::ALL_EFFORTS,
            images: true,
            tool_streaming: crate::provider::ToolStreaming::Incremental,
            fast_mode: true,
            requires_output_ceiling: false,
        }
    }

    fn request_path(&self) -> &'static str {
        PATH
    }

    fn models_path(&self) -> Option<&'static str> {
        Some(MODELS_PATH)
    }

    fn reducer(&self) -> Box<dyn StreamReducer> {
        Box::new(Reducer::new())
    }

    fn reducer_for(&self, plan: &RequestPlan) -> Box<dyn StreamReducer> {
        let mut reducer = Reducer::new();
        reducer.fast = plan.fast_mode;
        Box::new(reducer)
    }

    fn replay_is_signed(&self, replay: &str) -> bool {
        let Ok(serde_json::Value::Array(items)) = serde_json::from_str(replay) else {
            return false;
        };
        items.iter().any(|item| {
            item.get("encrypted_content")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|content| !content.is_empty())
        })
    }

    fn build_request(&self, plan: &RequestPlan) -> Result<serde_json::Value> {
        let instructions = if plan.instructions.is_empty() {
            DEFAULT_INSTRUCTIONS.to_owned()
        } else {
            plan.instructions.clone()
        };

        let mut body = serde_json::Map::new();
        body.insert("model".to_owned(), serde_json::json!(plan.model));
        body.insert("store".to_owned(), serde_json::json!(false));
        body.insert("stream".to_owned(), serde_json::json!(true));

        // Only at the vendor itself. A gateway or a local server that speaks
        // this dialect may know the field and not the role.
        let mut input: Vec<serde_json::Value> = Vec::new();
        if plan.compat.system_role == crate::compat::SystemRole::Developer
            && crate::compat::instructions_come_last(&plan.model)
        {
            input.push(serde_json::json!({
                "type": "message",
                "role": "developer",
                "content": [{ "type": "input_text", "text": instructions }],
            }));
        } else {
            body.insert("instructions".to_owned(), serde_json::json!(instructions));
        }
        // The effort beside the conversation is part of what is cached, so it stays
        // the one the conversation began with, and each later one stands where it
        // began.
        let mut opening = None;
        for message in &plan.messages {
            match message.effort.filter(|_| inside(plan)) {
                Some(level) if opening.is_some() => {
                    if let Some(effort) = level_wire(level, plan) {
                        input.push(serde_json::json!({
                            "type": "configuration_update",
                            "reasoning": { "effort": effort },
                        }));
                    }
                }
                Some(level) => opening = Some(level),
                None => {}
            }
            encode_message(message, plan, &mut input)?;
        }

        body.insert(
            "prompt_cache_key".to_owned(),
            serde_json::json!(plan.cache_key.clone().unwrap_or_else(|| {
                crate::provider::prefix_cache_key(&instructions, &plan.tools)
            })),
        );
        body.insert("input".to_owned(), serde_json::Value::Array(input));
        body.insert(
            "include".to_owned(),
            serde_json::json!(["reasoning.encrypted_content"]),
        );

        let summary = plan.reasoning_summary;
        let reasoning = match level_wire(opening.unwrap_or(plan.effort), plan) {
            Some(effort) if summary => {
                Some(serde_json::json!({ "effort": effort, "summary": "auto" }))
            }
            Some(effort) => Some(serde_json::json!({ "effort": effort })),
            None if summary && plan.traits.family == crate::compat::Family::Gpt => {
                Some(serde_json::json!({ "summary": "auto" }))
            }
            None => None,
        };
        if let Some(reasoning) = reasoning {
            body.insert("reasoning".to_owned(), reasoning);
        }

        if plan.has_tools() {
            let tools: Vec<serde_json::Value> = plan
                .tools
                .iter()
                .map(|tool| {
                    serde_json::json!({
                        "type": "function",
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.input_schema,
                        "strict": false,
                    })
                })
                .collect();
            body.insert("tools".to_owned(), serde_json::Value::Array(tools));
            body.insert(
                "tool_choice".to_owned(),
                serde_json::json!(plan.tool_choice.as_str()),
            );
            body.insert(
                "parallel_tool_calls".to_owned(),
                serde_json::json!(plan.parallel_tool_calls),
            );
        }

        // The output token ceiling is deliberately not sent: the endpoint
        // chooses, and sending one has been rejected by subscription routes.

        if let Some((schema, strict)) = plan.openai_output_schema() {
            body.insert(
                "text".to_owned(),
                serde_json::json!({ "format": {
                    "type": "json_schema",
                    "name": crate::provider::OUTPUT_SCHEMA_NAME,
                    "strict": strict,
                    "schema": schema,
                }}),
            );
        }

        if plan.fast_mode {
            body.insert("service_tier".to_owned(), serde_json::json!("priority"));
        }

        Ok(serde_json::Value::Object(body))
    }
}

/// Whether another effort can be said inside the conversation of this request.
fn inside(plan: &RequestPlan) -> bool {
    plan.traits
        .effort_inside(&plan.compat, plan.effort)
        .is_some()
}

/// The word for an effort, moved to one the model takes.
fn level_wire(effort: rune_core::config::Effort, plan: &RequestPlan) -> Option<&'static str> {
    effort_wire(crate::compat::clamp_effort(
        effort,
        crate::compat::responses_dialect_efforts(&plan.model),
    ))
}

/// Encodes one message into one or more input items.
fn encode_message(
    message: &Message,
    plan: &RequestPlan,
    out: &mut Vec<serde_json::Value>,
) -> Result<()> {
    match message.role {
        Role::System => Err(RuneError::invalid_field(
            "messages",
            "system content must be supplied as instructions, not as a message",
        )),
        Role::User => {
            out.push(encode_user(message, plan));
            Ok(())
        }
        Role::Assistant => {
            encode_assistant(message, out);
            Ok(())
        }
        Role::Tool => {
            encode_tool(message, plan, out);
            Ok(())
        }
    }
}

/// Encodes a user message.
fn encode_user(message: &Message, plan: &RequestPlan) -> serde_json::Value {
    let content: Vec<serde_json::Value> = message
        .parts
        .iter()
        .filter_map(|part| match part {
            ContentPart::Text { text } => Some(serde_json::json!({
                "type": "input_text",
                "text": text,
            })),
            ContentPart::Image { image } => Some(serde_json::json!({
                "type": "input_image",
                "detail": "auto",
                "image_url": plan.image_data.get(&image.id).map_or_else(
                    || format!("image-ref:{}", image.id),
                    |data| format!("data:{};base64,{data}", image.media_type),
                ),
            })),
            _ => None,
        })
        .collect();

    serde_json::json!({ "role": "user", "content": content })
}

/// Returns the items stored in a message's replay field.
///
/// A malformed replay is ignored rather than fatal: the field holds provider
/// state this build wrote, and a request without it is still valid.
fn replay_items(message: &Message) -> Vec<serde_json::Value> {
    let Some(replay) = &message.replay else {
        return Vec::new();
    };
    serde_json::from_str::<serde_json::Value>(replay)
        .ok()
        .and_then(|value| value.as_array().cloned())
        .unwrap_or_default()
}

/// Encodes an assistant message as the items the answer came in: its reasoning,
/// its text and its calls.
///
/// The stored items say in which order they came, because a model that speaks
/// between two thoughts loses the second when its history is told differently.
/// What has changed since no longer fits them, and then the reasoning goes first,
/// as it does for an answer stored without an order.
fn encode_assistant(message: &Message, out: &mut Vec<serde_json::Value>) {
    let items = replay_items(message);
    let text = message.text();
    let mut phase = None;
    let mut said = 0_usize;
    let mut fits = true;
    for item in &items {
        if let Some(length) = spoken(item) {
            phase = item.get("phase").or(phase);
            said = said.saturating_add(length);
            fits &= text.is_char_boundary(said);
        }
    }
    fits &= said == text.len();

    let mut calls: Vec<(&str, serde_json::Value)> = message
        .tool_calls()
        .into_iter()
        .map(|(id, name, arguments)| {
            let item = serde_json::json!({
                "type": "function_call",
                "call_id": id.as_str(),
                "name": name,
                "arguments": arguments,
            });
            (id.as_str(), item)
        })
        .collect();
    let mut rest = text.as_str();
    for item in &items {
        if let Some(length) = spoken(item) {
            if fits {
                let (now, later) = rest.split_at(length);
                rest = later;
                push_message(now, item.get("phase"), out);
            }
        } else if item["type"] == CALL_PLACE {
            let at = calls.iter().position(|(id, _)| item["call_id"] == *id);
            if let Some(at) = at.filter(|_| fits) {
                out.push(calls.remove(at).1);
            }
        } else {
            out.push(item.clone());
        }
    }
    push_message(rest, phase, out);
    out.extend(calls.into_iter().map(|(_, call)| call));
}

/// The type of a stored item that says where a call stood. The call itself is a
/// part of the message, as is the text a [`TEXT_PLACE`] stands for.
const CALL_PLACE: &str = "function_call";

/// The type of a stored item that says where a piece of the text stood, how long
/// it is and which phase it was given.
const TEXT_PLACE: &str = "message";

/// The bytes of the text a stored item stands for, when it is one of these.
fn spoken(item: &serde_json::Value) -> Option<usize> {
    let length = item.get("length").filter(|_| item["type"] == TEXT_PLACE)?;
    usize::try_from(length.as_u64()?).ok()
}

/// Adds a piece of the answer's text, with the phase it came with.
fn push_message(text: &str, phase: Option<&serde_json::Value>, out: &mut Vec<serde_json::Value>) {
    if text.is_empty() {
        return;
    }
    let mut item = serde_json::json!({
        "type": "message",
        "role": "assistant",
        "status": "completed",
        "content": [{ "type": "output_text", "text": text, "annotations": [] }],
    });
    if let Some(phase) = phase {
        item["phase"] = phase.clone();
    }
    out.push(item);
}

/// Encodes tool results as function call output items.
///
/// An output item carries text only, so images attached to the results follow
/// the outputs in one user message.
fn encode_tool(message: &Message, plan: &RequestPlan, out: &mut Vec<serde_json::Value>) {
    for part in &message.parts {
        if let ContentPart::ToolResult {
            id,
            content,
            is_error,
            ..
        } = part
        {
            let output = if *is_error {
                format!("error: {content}")
            } else {
                content.clone()
            };
            out.push(serde_json::json!({
                "type": "function_call_output",
                "call_id": id.as_str(),
                "output": output,
            }));
        }
    }
    if let Some((text, images)) = crate::provider::tool_turn_images(message, plan) {
        let mut content = vec![serde_json::json!({ "type": "input_text", "text": text })];
        content.extend(images.into_iter().map(|(media_type, data)| {
            serde_json::json!({
                "type": "input_image",
                "detail": "auto",
                "image_url": format!("data:{media_type};base64,{data}"),
            })
        }));
        out.push(serde_json::json!({ "role": "user", "content": content }));
    }
}

/// Maps a reasoning effort onto the dialect's spelling, one word for one level.
///
/// Which levels a model takes is the compatibility table's business, so a level
/// is moved there, where the user can be told, and never here.
#[must_use]
pub fn effort_wire(effort: rune_core::config::Effort) -> Option<&'static str> {
    use rune_core::config::Effort;
    match effort {
        Effort::Auto => None,
        other => Some(other.as_str()),
    }
}

/// Accumulated state for one response item.
#[derive(Debug, Default)]
struct PartialCall {
    id: Option<ToolCallId>,
    arguments: String,
    ended: bool,
}

/// Reduces a Responses stream into normalized events.
#[derive(Debug)]
pub struct Reducer {
    limits: Limit,
    /// Function calls, keyed by the call identifier a result answers.
    calls: rune_core::SortedMap<String, PartialCall>,
    /// The call identifier of each function call item, keyed by item.
    ///
    /// Argument deltas name the output item, whose identifier differs from the
    /// call's own, so a delta is resolved through this map.
    item_calls: rune_core::SortedMap<String, String>,
    /// What the answer is made of, in arrival order: opaque reasoning items, and
    /// the places of its text and its calls.
    items: Vec<serde_json::Value>,
    content: String,
    /// How much of the content stands in `items`.
    placed: usize,
    usage: Usage,
    /// Whether the answer is charged as fast: what was asked for, until the
    /// answer names the tier it was given, which can be the ordinary one.
    fast: bool,
    terminal: Option<FinishReason>,
    completed: bool,
    event_count: usize,
    /// Set when a `response.failed` or `error` event was seen.
    failure: Option<RuneError>,
}

impl Default for Reducer {
    fn default() -> Self {
        Self::new()
    }
}

impl Reducer {
    /// Creates a reducer.
    #[must_use]
    pub fn new() -> Self {
        Self {
            limits: Limit::default(),
            calls: rune_core::SortedMap::new(),
            item_calls: rune_core::SortedMap::new(),
            items: Vec::new(),
            content: String::new(),
            placed: 0,
            usage: Usage::default(),
            fast: false,
            terminal: None,
            completed: false,
            event_count: 0,
            failure: None,
        }
    }

    /// Sets the stream bounds.
    #[must_use]
    pub fn with_limits(mut self, limits: Limit) -> Self {
        self.limits = limits;
        self
    }

    /// Applies one decoded frame.
    fn apply_frame(
        &mut self,
        payload: &str,
        out: &mut Vec<crate::stream::ProviderEvent>,
    ) -> Result<()> {
        let value: serde_json::Value = serde_json::from_str(payload)
            .map_err(|err| protocol_violation(format!("stream frame is not valid JSON: {err}")))?;

        let kind = value
            .get("type")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| protocol_violation("a stream frame carried no event type"))?;

        match kind {
            "response.created" | "response.in_progress" | "response.queued" => Ok(()),
            "response.output_text.delta" => self.apply_text_delta(&value, out),
            "response.reasoning_summary_text.delta" => Self::apply_reasoning_delta(&value, out),
            "response.output_item.added" => self.apply_item_added(&value, out),
            "response.function_call_arguments.delta" => self.apply_arguments_delta(&value, out),
            "response.output_item.done" => self.apply_item_done(&value, out),
            "response.completed" | "response.incomplete" => self.apply_terminal(&value, kind),
            "response.failed" => {
                let error = value
                    .get("response")
                    .and_then(|response| response.get("error"))
                    .unwrap_or(&serde_json::Value::Null);
                Err(self.fail(stream_failure(error, "the provider reported a failure")))
            }
            "error" => {
                // Routes differ on whether the failure is described inline or
                // under its own `error` object.
                let error = value
                    .get("error")
                    .filter(|error| error.is_object())
                    .unwrap_or(&value);
                Err(self.fail(stream_failure(error, "the provider reported an error")))
            }
            // Usage may arrive as its own event on some routes.
            "response.usage" => {
                if let Some(usage) = value.get("usage") {
                    self.record_usage(usage, out);
                }
                Ok(())
            }
            // Unknown event types are ignored, because the vocabulary grows and
            // an old client must not break on a new event.
            _ => Ok(()),
        }
    }

    /// Appends a text delta.
    fn apply_text_delta(
        &mut self,
        value: &serde_json::Value,
        out: &mut Vec<crate::stream::ProviderEvent>,
    ) -> Result<()> {
        let Some(delta) = value.get("delta").and_then(serde_json::Value::as_str) else {
            return Ok(());
        };
        if delta.is_empty() {
            return Ok(());
        }
        self.content.push_str(delta);
        if self.content.len() > self.limits.max_content_bytes {
            return Err(RuneError::too_large(
                "stream.content",
                self.content.len(),
                self.limits.max_content_bytes,
            ));
        }
        out.push(crate::stream::ProviderEvent::TextDelta {
            delta: delta.to_owned(),
        });
        Ok(())
    }

    /// Appends a reasoning summary delta.
    fn apply_reasoning_delta(
        value: &serde_json::Value,
        out: &mut Vec<crate::stream::ProviderEvent>,
    ) -> Result<()> {
        let Some(delta) = value
            .get("delta")
            .and_then(serde_json::Value::as_str)
            .filter(|delta| !delta.is_empty())
        else {
            return Ok(());
        };
        out.push(crate::stream::ProviderEvent::ReasoningDelta {
            delta: delta.to_owned(),
        });
        Ok(())
    }

    /// Handles a newly added output item.
    fn apply_item_added(
        &mut self,
        value: &serde_json::Value,
        out: &mut Vec<crate::stream::ProviderEvent>,
    ) -> Result<()> {
        let Some(item) = value.get("item") else {
            return Ok(());
        };
        let item_type = item.get("type").and_then(serde_json::Value::as_str);

        match item_type {
            Some("function_call") => {
                let Some(call_id) = item.get("call_id").and_then(serde_json::Value::as_str) else {
                    return Err(protocol_violation(
                        "a function call item carried no call identifier",
                    ));
                };
                let Some(name) = item.get("name").and_then(serde_json::Value::as_str) else {
                    return Err(protocol_violation("a function call item carried no name"));
                };

                if self.calls.contains_key(call_id) {
                    return Err(protocol_violation(format!(
                        "function call `{call_id}` was declared twice"
                    )));
                }
                if self.calls.len() >= self.limits.max_tool_calls {
                    return Err(RuneError::too_many(
                        "stream.tool_calls",
                        self.calls.len().saturating_add(1),
                        self.limits.max_tool_calls,
                        "tool calls",
                    ));
                }

                let id = ToolCallId::new(call_id)?;
                self.calls.insert(
                    call_id.to_owned(),
                    PartialCall {
                        id: Some(id.clone()),
                        arguments: String::new(),
                        ended: false,
                    },
                );
                if let Some(item_id) = item.get("id").and_then(serde_json::Value::as_str) {
                    self.item_calls
                        .insert(item_id.to_owned(), call_id.to_owned());
                }
                out.push(crate::stream::ProviderEvent::ToolCallStart {
                    id,
                    name: name.to_owned(),
                });

                // An existing arguments string may arrive with the item.
                if let Some(arguments) = item
                    .get("arguments")
                    .and_then(serde_json::Value::as_str)
                    .filter(|arguments| !arguments.is_empty())
                {
                    self.append_arguments(call_id, arguments, out)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// Appends a function call argument fragment.
    fn apply_arguments_delta(
        &mut self,
        value: &serde_json::Value,
        out: &mut Vec<crate::stream::ProviderEvent>,
    ) -> Result<()> {
        let Some(item_id) = value.get("item_id").and_then(serde_json::Value::as_str) else {
            return Ok(());
        };
        let Some(delta) = value.get("delta").and_then(serde_json::Value::as_str) else {
            return Ok(());
        };
        if delta.is_empty() {
            return Ok(());
        }
        let call_id = self.call_for_item(item_id);
        self.append_arguments(&call_id, delta, out)
    }

    /// Returns the call identifier for an output item.
    ///
    /// An item announced without an identifier of its own can only be
    /// addressed by its call identifier, so an unmapped item is taken as one.
    fn call_for_item(&self, item_id: &str) -> String {
        self.item_calls
            .get(item_id)
            .map_or_else(|| item_id.to_owned(), Clone::clone)
    }

    /// Appends an argument fragment to a call, checking the bound.
    fn append_arguments(
        &mut self,
        call_id: &str,
        fragment: &str,
        out: &mut Vec<crate::stream::ProviderEvent>,
    ) -> Result<()> {
        let Some(slot) = self.calls.get_mut(call_id) else {
            return Err(protocol_violation(format!(
                "arguments arrived for unknown function call `{call_id}`"
            )));
        };
        slot.arguments.push_str(fragment);
        if slot.arguments.len() > self.limits.max_tool_arguments_bytes {
            return Err(RuneError::too_large(
                "stream.tool_arguments",
                slot.arguments.len(),
                self.limits.max_tool_arguments_bytes,
            ));
        }
        let id = slot
            .id
            .clone()
            .ok_or_else(|| protocol_violation("a function call has no identifier"))?;
        out.push(crate::stream::ProviderEvent::ToolCallDelta {
            id,
            delta: fragment.to_owned(),
        });
        Ok(())
    }

    /// Completes an output item.
    fn apply_item_done(
        &mut self,
        value: &serde_json::Value,
        out: &mut Vec<crate::stream::ProviderEvent>,
    ) -> Result<()> {
        let Some(item) = value.get("item") else {
            return Ok(());
        };
        match item.get("type").and_then(serde_json::Value::as_str) {
            // Taken when it finishes rather than when it is announced, because
            // only the finished item carries the encrypted content a replay
            // needs.
            Some("reasoning") => {
                self.keep_reasoning(item, usize::MAX);
                return Ok(());
            }
            Some(TEXT_PLACE) => {
                let length = self.content.len().saturating_sub(self.placed);
                self.placed = self.content.len();
                let mut place = serde_json::json!({ "type": TEXT_PLACE, "length": length });
                if let Some(phase) = item.get("phase").filter(|phase| phase.is_string()) {
                    place["phase"] = phase.clone();
                }
                self.items.push(place);
                return Ok(());
            }
            _ => {}
        }
        let call_id = match item.get("call_id").and_then(serde_json::Value::as_str) {
            Some(call_id) => call_id.to_owned(),
            None => match item.get("id").and_then(serde_json::Value::as_str) {
                Some(item_id) => self.call_for_item(item_id),
                None => return Ok(()),
            },
        };
        let Some(slot) = self.calls.get_mut(&call_id) else {
            return Ok(());
        };
        if slot.ended {
            return Ok(());
        }
        slot.ended = true;
        let id = slot
            .id
            .clone()
            .ok_or_else(|| protocol_violation("a function call has no identifier"))?;
        self.items
            .push(serde_json::json!({ "type": CALL_PLACE, "call_id": id.as_str() }));
        out.push(crate::stream::ProviderEvent::ToolCallEnd {
            id,
            arguments: slot.arguments.clone(),
        });
        Ok(())
    }

    /// Records a failure the provider reported, so the stream cannot finish as
    /// a success afterwards.
    fn fail(&mut self, error: RuneError) -> RuneError {
        self.failure = Some(error.clone());
        error
    }

    /// Retains a reasoning item verbatim for replay, one not seen before at `place`.
    ///
    /// The same item is reported when it finishes and again in the completed
    /// response, and a replay that carries it twice is rejected, so a later
    /// copy replaces the earlier one rather than being added beside it.
    fn keep_reasoning(&mut self, item: &serde_json::Value, place: usize) {
        let id = item.get("id").and_then(serde_json::Value::as_str);
        let existing = self.items.iter_mut().find(|kept| match id {
            Some(id) => kept.get("id").and_then(serde_json::Value::as_str) == Some(id),
            None => *kept == item,
        });
        match existing {
            Some(existing) => existing.clone_from(item),
            None => self.items.insert(place.min(self.items.len()), item.clone()),
        }
    }

    /// Records usage from a value.
    fn record_usage(
        &mut self,
        usage: &serde_json::Value,
        out: &mut Vec<crate::stream::ProviderEvent>,
    ) {
        let parsed = Usage {
            fast: self.fast,
            ..parse_usage(usage)
        };
        self.usage = self.usage.merge_max(parsed);
        out.push(crate::stream::ProviderEvent::Usage(parsed));
    }

    /// Handles the terminal completion event.
    fn apply_terminal(&mut self, value: &serde_json::Value, kind: &str) -> Result<()> {
        let response = value.get("response");

        if let Some(tier) = response
            .and_then(|response| response.get("service_tier"))
            .and_then(serde_json::Value::as_str)
        {
            self.fast = matches!(tier, "priority" | "fast");
        }
        if let Some(usage) = response.and_then(|response| response.get("usage")) {
            let parsed = parse_usage(usage);
            self.usage = self.usage.merge_max(parsed);
        }

        // Preserve any reasoning item the completion reports, which is the
        // authoritative copy for replay.
        if let Some(items) = response
            .and_then(|response| response.get("output"))
            .and_then(serde_json::Value::as_array)
        {
            for (place, item) in items.iter().enumerate() {
                if item
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|kind| kind == "reasoning")
                {
                    self.keep_reasoning(item, place);
                }
            }
        }

        let filtered = response
            .and_then(|response| response.pointer("/incomplete_details/reason"))
            .and_then(serde_json::Value::as_str)
            == Some("content_filter");
        let reason = if filtered {
            FinishReason::ContentFilter
        } else if kind == "response.incomplete" {
            FinishReason::MaxTokens
        } else {
            match response
                .and_then(|response| response.get("status"))
                .and_then(serde_json::Value::as_str)
            {
                Some("incomplete") => FinishReason::MaxTokens,
                Some("failed") => {
                    let error = response
                        .and_then(|response| response.get("error"))
                        .unwrap_or(&serde_json::Value::Null);
                    return Err(self.fail(stream_failure(
                        error,
                        "the provider reported a failed response",
                    )));
                }
                _ => {
                    // A completion whose output contains a function call is a
                    // tool turn, regardless of the reported status.
                    if self.calls.is_empty() {
                        FinishReason::Stop
                    } else {
                        FinishReason::ToolCalls
                    }
                }
            }
        };

        self.terminal = Some(reason);
        self.completed = true;
        Ok(())
    }

    /// Emits completion events for any call not already closed.
    fn close_remaining(&mut self, out: &mut Vec<crate::stream::ProviderEvent>) -> Result<()> {
        let ids: Vec<String> = self.calls.keys().cloned().collect();
        for key in ids {
            let Some(slot) = self.calls.get_mut(&key) else {
                continue;
            };
            if slot.ended {
                continue;
            }
            slot.ended = true;
            let id = slot
                .id
                .clone()
                .ok_or_else(|| protocol_violation("a function call has no identifier"))?;
            let arguments = slot.arguments.clone();
            out.push(crate::stream::ProviderEvent::ToolCallEnd { id, arguments });
        }
        Ok(())
    }
}

impl StreamReducer for Reducer {
    fn apply(
        &mut self,
        payload: Option<&str>,
        out: &mut Vec<crate::stream::ProviderEvent>,
    ) -> Result<()> {
        let Some(payload) = payload else {
            return Ok(());
        };
        if payload.trim() == "[DONE]" {
            return Ok(());
        }

        self.event_count = self.event_count.saturating_add(1);
        self.limits.check_events(self.event_count)?;

        self.apply_frame(payload, out)?;

        // Close calls as soon as the terminal event has been seen, so the
        // caller sees a complete set of events.
        if self.completed && self.terminal == Some(FinishReason::ToolCalls) {
            self.close_remaining(out)?;
        }
        Ok(())
    }

    fn is_finished(&self) -> bool {
        self.completed
    }

    fn usage(&self) -> Usage {
        Usage {
            fast: self.fast,
            ..self.usage
        }
    }

    fn replay(&self) -> Option<String> {
        // Reasoning, then text, then calls is the order an answer is sent back in
        // anyway. Where nothing else is to be told, only the reasoning is kept.
        let rank = |item: &serde_json::Value| match item["type"].as_str() {
            Some(TEXT_PLACE) => 1,
            Some(CALL_PLACE) => 2,
            _ => 0,
        };
        let told = self.items.iter().any(|item| item.get("phase").is_some())
            || !self.items.is_sorted_by_key(rank);
        let kept: Vec<&serde_json::Value> = self
            .items
            .iter()
            .filter(|item| told || rank(item) == 0)
            .collect();
        if kept.is_empty() {
            return None;
        }
        serde_json::to_string(&kept).ok()
    }

    fn finish(&self) -> Result<FinishReason> {
        if let Some(error) = &self.failure {
            return Err(error.clone());
        }
        if !self.completed {
            return Err(incomplete_stream());
        }
        self.terminal
            .ok_or_else(|| protocol_violation("the stream ended without a status"))
    }
}

/// Reads a usage object.
fn parse_usage(value: &serde_json::Value) -> Usage {
    let field = |name: &str| value.get(name).and_then(serde_json::Value::as_u64);
    Usage {
        input_tokens: field("input_tokens"),
        output_tokens: field("output_tokens"),
        cache_read_tokens: value
            .get("input_tokens_details")
            .and_then(|details| details.get("cached_tokens"))
            .and_then(serde_json::Value::as_u64),
        cache_write_tokens: value
            .get("input_tokens_details")
            .and_then(|details| details.get("cache_write_tokens"))
            .and_then(serde_json::Value::as_u64),
        reasoning_tokens: value
            .get("output_tokens_details")
            .and_then(|details| details.get("reasoning_tokens"))
            .and_then(serde_json::Value::as_u64),
        ..Usage::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::ToolSpec;
    use crate::stream::ProviderEvent;
    use rune_core::error::ErrorCode;

    fn plan_with_user(text: &str) -> RequestPlan {
        let mut plan = RequestPlan::new("test/model");
        plan.instructions = "be helpful".to_owned();
        plan.messages = vec![Message::user(text)];
        plan
    }

    #[test]
    fn the_request_uses_the_responses_shape() {
        let body = Responses
            .build_request(&plan_with_user("hi"))
            .expect("build");
        assert_eq!(body["model"], "test/model");
        assert_eq!(body["store"], false);
        assert_eq!(body["stream"], true);
        assert_eq!(body["instructions"], "be helpful");
        assert_eq!(body["input"][0]["role"], "user");
        assert_eq!(body["input"][0]["content"][0]["type"], "input_text");
        assert_eq!(body["include"][0], "reasoning.encrypted_content");
    }

    #[test]
    fn instructions_are_the_first_message_where_their_field_comes_last() {
        const OPENAI: &str = "https://api.openai.com/v1";
        let body = |url: &str, model: &str| {
            let mut plan = plan_with_user("hi");
            plan.model = model.to_owned();
            (plan.compat, plan.traits) = crate::compat::resolve("openai", Some(url), model);
            Responses.build_request(&plan).expect("build")
        };
        for model in ["gpt-6.2-sol", "gpt-6.3-astra", "gpt-7", "nova"] {
            let body = body(OPENAI, model);
            assert!(body.get("instructions").is_none(), "{model}");
            assert_eq!(
                body["input"][0],
                serde_json::json!({
                    "type": "message",
                    "role": "developer",
                    "content": [{ "type": "input_text", "text": "be helpful" }],
                })
            );
            assert_eq!(body["input"][1]["role"], "user");
        }
        for (url, model) in [
            (OPENAI, "gpt-6.1-sol"),
            (OPENAI, "gpt-5.6-astra"),
            ("https://gateway.example.test/v1", "gpt-6.3-astra"),
            ("http://127.0.0.1:8080/v1", "gpt-6.3-astra"),
        ] {
            let body = body(url, model);
            assert_eq!(body["instructions"], "be helpful", "{url} {model}");
            assert_eq!(body["input"][0]["role"], "user", "{url} {model}");
        }
    }

    #[test]
    fn the_cache_key_follows_the_prefix_and_ignores_the_conversation() {
        let first = Responses
            .build_request(&plan_with_user("hi"))
            .expect("build");
        let later = Responses
            .build_request(&plan_with_user("a different question"))
            .expect("build");
        let key = first["prompt_cache_key"].as_str().expect("key");
        assert!(key.starts_with("rune-") && key.len() == 37, "{key}");
        assert_eq!(first["prompt_cache_key"], later["prompt_cache_key"]);

        let mut changed = plan_with_user("hi");
        changed.instructions = "be brief".to_owned();
        let changed = Responses.build_request(&changed).expect("build");
        assert_ne!(first["prompt_cache_key"], changed["prompt_cache_key"]);
    }

    #[test]
    fn a_plan_without_instructions_gets_a_default() {
        let mut plan = RequestPlan::new("m");
        plan.messages = vec![Message::user("hi")];
        let body = Responses.build_request(&plan).expect("build");
        assert_eq!(body["instructions"], DEFAULT_INSTRUCTIONS);
    }

    #[test]
    fn output_tokens_are_deliberately_not_sent() {
        let mut plan = plan_with_user("hi");
        plan.max_output_tokens = Some(4096);
        let body = Responses.build_request(&plan).expect("build");
        assert!(body.get("max_output_tokens").is_none());
    }

    #[test]
    fn fast_mode_sets_the_priority_tier() {
        let mut plan = plan_with_user("hi");
        plan.fast_mode = true;
        let body = Responses.build_request(&plan).expect("build");
        assert_eq!(body["service_tier"], "priority");
    }

    #[test]
    fn an_answer_is_charged_as_the_tier_it_was_given() {
        let fast = |asked: bool, tier: Option<&str>| {
            let mut plan = plan_with_user("hi");
            plan.fast_mode = asked;
            let mut reducer = Responses.reducer_for(&plan);
            let mut response =
                serde_json::json!({ "status": "completed", "usage": { "input_tokens": 1 } });
            if let Some(tier) = tier {
                response["service_tier"] = serde_json::json!(tier);
            }
            let frame = serde_json::json!({ "type": "response.completed", "response": response });
            reducer
                .apply(Some(&frame.to_string()), &mut Vec::new())
                .expect("applied");
            reducer.usage().fast
        };
        assert!(fast(true, Some("priority")) && fast(true, Some("fast")));
        // Under load a request is answered, and charged, as an ordinary one.
        assert!(!fast(true, Some("default")));
        // A project can make it the default for requests that do not ask.
        assert!(fast(false, Some("priority")));
        // An endpoint that does not say gave what was asked for.
        assert!(fast(true, None) && !fast(false, None));
    }

    #[test]
    fn tools_use_the_flat_function_shape() {
        let mut plan = plan_with_user("hi");
        plan.tools = vec![ToolSpec {
            name: "read_file".to_owned(),
            description: "Read a file".to_owned(),
            input_schema: serde_json::json!({ "type": "object" }),
        }];
        let body = Responses.build_request(&plan).expect("build");
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["tools"][0]["name"], "read_file");
        assert!(body["tools"][0].get("function").is_none());
    }

    #[test]
    fn one_call_mode_is_explicitly_serialized() {
        let mut plan = plan_with_user("hi");
        plan.tools = vec![ToolSpec {
            name: "read_file".to_owned(),
            description: "Read a file".to_owned(),
            input_schema: serde_json::json!({ "type": "object" }),
        }];
        for parallel in [true, false] {
            plan.parallel_tool_calls = parallel;
            let body = Responses.build_request(&plan).expect("build");
            assert_eq!(body["parallel_tool_calls"], parallel);
            assert_eq!(body["tool_choice"], "auto");
        }

        plan.tools.clear();
        let body = Responses.build_request(&plan).expect("build without tools");
        assert!(body.get("parallel_tool_calls").is_none());
    }

    #[test]
    fn an_assistant_tool_call_becomes_a_function_call_item() {
        let mut plan = RequestPlan::new("m");
        plan.messages = vec![
            Message::assistant(vec![ContentPart::ToolCall {
                id: ToolCallId::new("call_1").expect("id"),
                name: "read_file".to_owned(),
                arguments: "{\"path\":\"a\"}".to_owned(),
            }]),
            Message {
                role: Role::Tool,
                parts: vec![ContentPart::ToolResult {
                    id: ToolCallId::new("call_1").expect("id"),
                    name: "read_file".to_owned(),
                    content: "contents".to_owned(),
                    is_error: false,
                }],
                replay: None,
                origin: None,
                effort: None,
            },
        ];
        let body = Responses.build_request(&plan).expect("build");
        assert_eq!(body["input"][0]["type"], "function_call");
        assert_eq!(body["input"][0]["call_id"], "call_1");
        assert_eq!(body["input"][0]["name"], "read_file");
        assert_eq!(body["input"][1]["type"], "function_call_output");
        assert_eq!(body["input"][1]["output"], "contents");
    }

    #[test]
    fn a_failed_tool_result_is_marked_in_the_output() {
        let mut plan = RequestPlan::new("m");
        plan.messages = vec![Message {
            role: Role::Tool,
            parts: vec![ContentPart::ToolResult {
                id: ToolCallId::new("c").expect("id"),
                name: "read_file".to_owned(),
                content: "not found".to_owned(),
                is_error: true,
            }],
            replay: None,
            origin: None,
            effort: None,
        }];
        let body = Responses.build_request(&plan).expect("build");
        assert_eq!(body["input"][0]["output"], "error: not found");
    }

    #[test]
    fn replayed_reasoning_items_are_sent_back_verbatim() {
        let item = serde_json::json!({
            "type": "reasoning",
            "id": "rs_1",
            "summary": [],
            "encrypted_content": "opaque-blob",
        });
        let mut message = Message::assistant(vec![ContentPart::Text {
            text: "answer".to_owned(),
        }]);
        message.replay = Some(serde_json::to_string(&vec![item.clone()]).expect("encode"));

        let mut plan = RequestPlan::new("m");
        plan.messages = vec![message];
        let body = Responses.build_request(&plan).expect("build");
        assert_eq!(body["input"][0], item);
        assert_eq!(body["input"][1]["type"], "message");
    }

    fn tool_turn(parts: Vec<ContentPart>) -> RequestPlan {
        let mut plan = RequestPlan::new("m");
        plan.messages = vec![Message {
            role: Role::Tool,
            parts,
            replay: None,
            origin: None,
            effort: None,
        }];
        plan
    }

    fn result(id: &str, content: &str) -> ContentPart {
        ContentPart::ToolResult {
            id: ToolCallId::new(id).expect("id"),
            name: "read_file".to_owned(),
            content: content.to_owned(),
            is_error: false,
        }
    }

    fn image(id: u64) -> ContentPart {
        ContentPart::Image {
            image: crate::message::ImageRef {
                id,
                media_type: "image/png".to_owned(),
                encoded_bytes: 4,
            },
        }
    }

    #[test]
    fn a_tool_image_follows_the_tool_messages_as_a_user_message() {
        let mut plan = tool_turn(vec![
            result("call_1", "image a.png attached"),
            image(1),
            result("call_2", "contents"),
        ]);
        plan.image_data.insert(1, "QUJD".into());
        let body = Responses.build_request(&plan).expect("build");
        let input = body["input"].as_array().expect("array");
        assert_eq!(input.len(), 3);
        assert_eq!(input[0]["type"], "function_call_output");
        assert_eq!(input[0]["output"], "image a.png attached");
        assert_eq!(input[1]["call_id"], "call_2");
        assert_eq!(
            input[2],
            serde_json::json!({
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "Images from the tool results above."},
                    {"type": "input_image", "detail": "auto", "image_url": "data:image/png;base64,QUJD"},
                ],
            })
        );
    }

    #[test]
    fn a_tool_turn_without_images_is_encoded_as_before() {
        let plan = tool_turn(vec![result("call_1", "contents")]);
        let body = Responses.build_request(&plan).expect("build");
        assert_eq!(
            body["input"],
            serde_json::json!([{
                "type": "function_call_output",
                "call_id": "call_1",
                "output": "contents",
            }])
        );
    }

    #[test]
    fn a_missing_image_is_left_out() {
        let plan = tool_turn(vec![result("call_1", "image a.png attached"), image(1)]);
        let body = Responses.build_request(&plan).expect("build");
        assert_eq!(
            body["input"][1]["content"],
            serde_json::json!([{
                "type": "input_text",
                "text": "Images from the tool results above are no longer available.",
            }])
        );
        assert!(!body.to_string().contains("image-ref"));
    }

    #[test]
    fn an_image_becomes_an_input_image_part() {
        let mut plan = RequestPlan::new("m");
        plan.messages = vec![Message::user_parts(vec![
            ContentPart::Text {
                text: "look".to_owned(),
            },
            ContentPart::Image {
                image: crate::message::ImageRef {
                    id: 3,
                    media_type: "image/png".to_owned(),
                    encoded_bytes: 10,
                },
            },
        ])];
        let body = Responses.build_request(&plan).expect("build");
        assert_eq!(body["input"][0]["content"][1]["type"], "input_image");
    }

    #[test]
    fn auto_effort_preserves_provider_defaults() {
        let body = Responses
            .build_request(&plan_with_user("hi"))
            .expect("build");
        assert!(body.get("reasoning").is_none());
    }

    #[test]
    fn explicit_efforts_are_serialized_in_the_request() {
        use rune_core::config::Effort;
        for (effort, wire) in [
            (Effort::None, "low"),
            (Effort::Minimal, "low"),
            (Effort::Low, "low"),
            (Effort::Medium, "medium"),
            (Effort::High, "high"),
            (Effort::Xhigh, "xhigh"),
            (Effort::Max, "xhigh"),
        ] {
            let mut plan = plan_with_user("hi");
            plan.effort = effort;
            let body = Responses.build_request(&plan).expect("build");
            assert_eq!(
                body["reasoning"],
                serde_json::json!({ "effort": wire, "summary": "auto" }),
                "{effort}"
            );
        }
    }

    #[test]
    fn a_new_effort_stands_before_the_message_it_begins_with() {
        use rune_core::config::Effort;
        let body = |model: &str, efforts: [Option<Effort>; 3], now: Effort| {
            let mut plan = RequestPlan::new(model);
            let url = Some("https://api.openai.com/v1");
            (plan.compat, plan.traits) = crate::compat::resolve("openai", url, model);
            plan.effort = now;
            for (text, effort) in ["one", "two", "three"].into_iter().zip(efforts) {
                let mut message = Message::user(text);
                message.effort = effort;
                plan.messages.push(message);
            }
            let body = Responses.build_request(&plan).expect("build");
            let told: Vec<String> = body["input"]
                .as_array()
                .expect("items")
                .iter()
                .map(|item| match item["type"].as_str() {
                    Some("configuration_update") => item["reasoning"]["effort"].to_string(),
                    _ => item["content"][0]["text"].to_string(),
                })
                .collect();
            let top = body["reasoning"]["effort"].as_str().unwrap_or("-");
            format!("{top}: {}", told.join(" ")).replace('"', "")
        };
        let (low, high) = (Some(Effort::Low), Some(Effort::High));
        // A conversation begun without one keeps to none beside it.
        assert_eq!(
            body("gpt-6.1-sol", [Some(Effort::Auto), high, low], Effort::Low),
            "-: one high two low three"
        );
        assert_eq!(
            body("gpt-6.1-sol", [high, None, None], Effort::High),
            "high: one two three"
        );
        // A model that does not take one there is asked at the last one.
        assert_eq!(
            body("gpt-5.5", [high, None, low], Effort::Low),
            "low: one two three"
        );
        // Without any it holds for the whole request.
        assert_eq!(
            body("gpt-6-luna", [high, None, low], Effort::None),
            "none: one two three"
        );
    }

    #[test]
    fn a_reasoning_summary_is_requested() {
        use rune_core::config::Effort;
        let mut plan = plan_with_user("hi");
        plan.traits.family = crate::compat::Family::Gpt;
        let body = Responses.build_request(&plan).expect("build");
        assert_eq!(body["reasoning"], serde_json::json!({ "summary": "auto" }));

        plan.effort = Effort::None;
        let body = Responses.build_request(&plan).expect("build");
        assert_eq!(
            body["reasoning"],
            serde_json::json!({ "effort": "low", "summary": "auto" })
        );

        plan.reasoning_summary = false;
        let body = Responses.build_request(&plan).expect("build");
        assert_eq!(body["reasoning"], serde_json::json!({ "effort": "low" }));
        plan.effort = Effort::Auto;
        let body = Responses.build_request(&plan).expect("build");
        assert!(body.get("reasoning").is_none());
    }

    #[test]
    fn a_supplied_cache_key_wins_over_the_prefix_hash() {
        let mut plan = plan_with_user("hi");
        plan.cache_key = Some("session-key".to_owned());
        let body = Responses.build_request(&plan).expect("build");
        assert_eq!(body["prompt_cache_key"], "session-key");
    }

    #[test]
    fn effort_maps_minimal_onto_low() {
        use rune_core::config::Effort;
        assert_eq!(effort_wire(Effort::Auto), None);
        assert_eq!(effort_wire(Effort::Minimal), Some("minimal"));
        assert_eq!(effort_wire(Effort::None), Some("none"));
        assert_eq!(effort_wire(Effort::High), Some("high"));
        assert_eq!(effort_wire(Effort::Max), Some("max"));
    }

    /// Runs a reducer over frames.
    fn reduce(frames: &[&str]) -> (Vec<ProviderEvent>, Reducer) {
        let mut reducer = Reducer::new();
        let mut events = Vec::new();
        for frame in frames {
            reducer.apply(Some(frame), &mut events).expect("apply");
        }
        (events, reducer)
    }

    #[test]
    fn text_deltas_accumulate() {
        let (events, reducer) = reduce(&[
            r#"{"type":"response.output_text.delta","delta":"Hello"}"#,
            r#"{"type":"response.output_text.delta","delta":" world"}"#,
            r#"{"type":"response.completed","response":{"status":"completed","output":[]}}"#,
        ]);
        assert_eq!(reducer.finish().expect("finished"), FinishReason::Stop);
        let text: String = events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::TextDelta { delta } => Some(delta.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "Hello world");
    }

    #[test]
    fn a_function_call_item_produces_start_delta_and_end() {
        let (events, reducer) = reduce(&[
            r#"{"type":"response.output_item.added","item":{"type":"function_call","call_id":"call_1","name":"read_file","arguments":""}}"#,
            r#"{"type":"response.function_call_arguments.delta","item_id":"call_1","delta":"{\"path\":"}"#,
            r#"{"type":"response.function_call_arguments.delta","item_id":"call_1","delta":"\"a.rs\"}"}"#,
            r#"{"type":"response.output_item.done","item":{"type":"function_call","call_id":"call_1","name":"read_file"}}"#,
            r#"{"type":"response.completed","response":{"status":"completed","output":[]}}"#,
        ]);
        assert_eq!(reducer.finish().expect("finished"), FinishReason::ToolCalls);
        let end = events
            .iter()
            .find_map(|event| match event {
                ProviderEvent::ToolCallEnd { arguments, .. } => Some(arguments.clone()),
                _ => None,
            })
            .expect("completed call");
        assert_eq!(end, "{\"path\":\"a.rs\"}");
    }

    #[test]
    fn argument_deltas_addressed_by_item_reach_their_call() {
        // The endpoint names a function call item `fc_...` and its call
        // `call_...`, and an argument delta carries only the item identifier.
        let (events, reducer) = reduce(&[
            r#"{"type":"response.output_item.added","output_index":0,"item":{"id":"fc_1","type":"function_call","status":"in_progress","call_id":"call_1","name":"read_file","arguments":""}}"#,
            r#"{"type":"response.function_call_arguments.delta","item_id":"fc_1","output_index":0,"delta":"{\"path\":"}"#,
            r#"{"type":"response.function_call_arguments.delta","item_id":"fc_1","output_index":0,"delta":"\"a.rs\"}"}"#,
            r#"{"type":"response.function_call_arguments.done","item_id":"fc_1","output_index":0,"arguments":"{\"path\":\"a.rs\"}"}"#,
            r#"{"type":"response.output_item.done","output_index":0,"item":{"id":"fc_1","type":"function_call","status":"completed","call_id":"call_1","name":"read_file","arguments":"{\"path\":\"a.rs\"}"}}"#,
            r#"{"type":"response.completed","response":{"status":"completed","output":[]}}"#,
        ]);
        assert_eq!(reducer.finish().expect("finished"), FinishReason::ToolCalls);
        let ends: Vec<(String, String)> = events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::ToolCallEnd { id, arguments } => {
                    Some((id.as_str().to_owned(), arguments.clone()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            ends,
            vec![("call_1".to_owned(), "{\"path\":\"a.rs\"}".to_owned())],
            "the call is completed once, under the identifier its result answers"
        );
    }

    #[test]
    fn a_completion_without_an_item_done_still_closes_its_calls() {
        let (events, reducer) = reduce(&[
            r#"{"type":"response.output_item.added","item":{"type":"function_call","call_id":"c","name":"t","arguments":"{}"}}"#,
            r#"{"type":"response.completed","response":{"status":"completed","output":[]}}"#,
        ]);
        assert_eq!(reducer.finish().expect("finished"), FinishReason::ToolCalls);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, ProviderEvent::ToolCallEnd { .. }))
        );
    }

    #[test]
    fn a_reasoning_item_is_retained_for_replay() {
        let (_, reducer) = reduce(&[
            r#"{"type":"response.output_item.done","item":{"type":"reasoning","id":"rs_1","encrypted_content":"opaque"}}"#,
            r#"{"type":"response.completed","response":{"status":"completed","output":[]}}"#,
        ]);
        let replay = reducer.replay().expect("replay");
        assert!(replay.contains("opaque"));
    }

    #[test]
    fn a_reasoning_item_reported_several_times_is_replayed_once() {
        // Announced without its content, finished with it, and restated by
        // the completion: the endpoint rejects a replay carrying it twice.
        let (_, reducer) = reduce(&[
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":"rs_1","summary":[]}}"#,
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"opaque"}}"#,
            r#"{"type":"response.completed","response":{"status":"completed","output":[{"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"opaque"}]}}"#,
        ]);
        let replay: Vec<serde_json::Value> =
            serde_json::from_str(&reducer.replay().expect("replay")).expect("an array");
        assert_eq!(replay.len(), 1, "{replay:?}");
        assert_eq!(replay[0]["id"], "rs_1");
        assert_eq!(replay[0]["encrypted_content"], "opaque");
    }

    #[test]
    fn a_completion_reporting_output_items_retains_reasoning_from_it() {
        let (_, reducer) = reduce(&[
            r#"{"type":"response.completed","response":{"status":"completed","output":[{"type":"reasoning","id":"rs_2","encrypted_content":"from-output"}]}}"#,
        ]);
        let replay = reducer.replay().expect("replay");
        assert!(replay.contains("from-output"));
    }

    #[test]
    fn replay_is_absent_without_reasoning() {
        let (_, reducer) = reduce(&[
            r#"{"type":"response.completed","response":{"status":"completed","output":[]}}"#,
        ]);
        assert!(reducer.replay().is_none());
    }

    #[test]
    fn items_go_back_in_the_order_and_the_phase_they_came_in() {
        let thought = |id: &str| serde_json::json!({ "type": "reasoning", "id": id, "summary": [], "encrypted_content": id });
        let done = |item: &serde_json::Value| {
            serde_json::json!({ "type": "response.output_item.done", "item": item }).to_string()
        };
        let spoke = |text: &str, phase: Option<&str>| {
            let mut item = serde_json::json!({ "type": "message", "id": text });
            if let Some(phase) = phase {
                item["phase"] = serde_json::json!(phase);
            }
            let delta = serde_json::json!({ "type": "response.output_text.delta", "delta": text });
            [delta.to_string(), done(&item)]
        };
        let call = serde_json::json!({ "type": "function_call", "id": "fc_1", "call_id": "c1", "name": "t", "arguments": "{}" });
        let added =
            serde_json::json!({ "type": "response.output_item.added", "item": call }).to_string();
        let end = r#"{"type":"response.completed","response":{"status":"completed"}}"#.to_owned();
        let sent = |frames: &[String], parts: Vec<ContentPart>| {
            let frames: Vec<&str> = frames.iter().map(String::as_str).collect();
            let (_, reducer) = reduce(&frames);
            let mut message = Message::assistant(parts);
            message.replay = reducer.replay();
            let mut plan = RequestPlan::new("m");
            plan.messages = vec![message];
            let body = Responses.build_request(&plan).expect("build");
            let items = body["input"].as_array().expect("items").clone();
            let seen: Vec<String> = items
                .iter()
                .map(|item| {
                    let what = item["id"]
                        .as_str()
                        .or_else(|| item["content"][0]["text"].as_str())
                        .or_else(|| item["call_id"].as_str());
                    let phase = item["phase"].as_str().unwrap_or_default();
                    format!("{}{phase}", what.expect("an item"))
                })
                .collect();
            (seen, reducer.replay())
        };
        let text = |text: &str| ContentPart::Text {
            text: text.to_owned(),
        };
        let called = || ContentPart::ToolCall {
            id: ToolCallId::new("c1").expect("id"),
            name: "t".to_owned(),
            arguments: "{}".to_owned(),
        };
        let mut frames = vec![done(&thought("rs_a"))];
        frames.extend(spoke("Lesen: ä. ", Some("commentary")));
        frames.push(done(&thought("rs_b")));
        frames.extend(spoke("Now.", None));
        frames.extend([added.clone(), done(&call), end.clone()]);
        let (seen, _) = sent(&frames, vec![text("Lesen: ä. Now."), called()]);
        assert_eq!(seen, ["rs_a", "Lesen: ä. commentary", "rs_b", "Now.", "c1"]);
        // Text that is no longer the one that came has no place in between.
        let (seen, _) = sent(&frames, vec![text("Now."), called()]);
        assert_eq!(seen, ["rs_a", "rs_b", "Now.commentary", "c1"]);
        // A call that was taken out leaves nothing.
        let (seen, _) = sent(&frames, vec![text("Lesen: ä. Now.")]);
        assert_eq!(seen, ["rs_a", "Lesen: ä. commentary", "rs_b", "Now."]);

        // An answer in the usual order, of a server without phases, is stored and
        // sent back as before.
        let mut frames = vec![done(&thought("rs_a"))];
        frames.extend(spoke("Now.", None));
        frames.extend([added, done(&call), end]);
        let (seen, stored) = sent(&frames, vec![text("Now."), called()]);
        assert_eq!(seen, ["rs_a", "Now.", "c1"]);
        let only = serde_json::to_string(&[thought("rs_a")]).expect("text");
        assert_eq!(stored, Some(only));
    }

    #[test]
    fn replay_is_signed_for_encrypted_reasoning_only() {
        let signed = r#"[{"type":"reasoning","id":"rs_1","encrypted_content":"opaque"}]"#;
        let plain = r#"[{"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":""}]"#;
        assert!(Responses.replay_is_signed(signed));
        assert!(!Responses.replay_is_signed(plain));
        assert!(!Responses.replay_is_signed("not json"));
    }

    #[test]
    fn usage_is_read_from_the_completion() {
        let (_, reducer) = reduce(&[
            r#"{"type":"response.completed","response":{"status":"completed","output":[],"usage":{"input_tokens":100,"output_tokens":50,"input_tokens_details":{"cached_tokens":20},"output_tokens_details":{"reasoning_tokens":10}}}}"#,
        ]);
        let usage = reducer.usage();
        assert_eq!(usage.input_tokens, Some(100));
        assert_eq!(usage.output_tokens, Some(50));
        assert_eq!(usage.cache_read_tokens, Some(20));
        assert_eq!(usage.reasoning_tokens, Some(10));
    }

    #[test]
    fn an_incomplete_response_maps_to_the_token_limit() {
        let (_, reducer) = reduce(&[
            r#"{"type":"response.incomplete","response":{"status":"incomplete","output":[]}}"#,
        ]);
        assert_eq!(reducer.finish().expect("finished"), FinishReason::MaxTokens);
    }

    #[test]
    fn a_response_cut_by_a_content_filter_is_not_the_token_limit() {
        let (_, reducer) = reduce(&[
            r#"{"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"content_filter"},"output":[]}}"#,
        ]);
        assert_eq!(
            reducer.finish().expect("finished"),
            FinishReason::ContentFilter
        );
    }

    #[test]
    fn a_failure_on_policy_grounds_is_a_refusal_and_not_retried() {
        let (err, _) = fail_with(
            r#"{"type":"response.failed","response":{"status":"failed","error":{"code":"invalid_prompt","message":"Your prompt was flagged as potentially violating our usage policy."}}}"#,
        );
        assert!(!err.is_retryable());
        assert!(crate::error::is_refusal(&err.to_rune_error()));
    }

    #[test]
    fn a_truncated_stream_is_incomplete() {
        let (_, reducer) = reduce(&[r#"{"type":"response.output_text.delta","delta":"half"}"#]);
        assert_eq!(
            reducer.finish().expect_err("truncated").code(),
            ErrorCode::IncompleteStream
        );
    }

    /// Applies one frame that must fail, returning the failure as the
    /// transport sees it along with the reducer.
    fn fail_with(frame: &str) -> (crate::error::NetError, Reducer) {
        let mut reducer = Reducer::new();
        let mut events = Vec::new();
        let err = reducer
            .apply(Some(frame), &mut events)
            .expect_err("rejected");
        (crate::error::NetError::from(err), reducer)
    }

    #[test]
    fn a_failed_response_is_a_provider_failure() {
        let (err, reducer) = fail_with(
            r#"{"type":"response.failed","response":{"status":"failed","error":{"code":"invalid_prompt","message":"bad"}}}"#,
        );
        assert!(!err.is_retryable());
        assert!(err.message().contains("bad"));
        assert!(reducer.finish().is_err(), "a failed stream finished");
    }

    #[test]
    fn a_response_failed_by_the_server_is_retried() {
        let (err, reducer) = fail_with(
            r#"{"type":"response.failed","response":{"status":"failed","error":{"code":"server_error","message":"try again"}}}"#,
        );
        assert!(err.is_retryable(), "{err}");
        let finished = crate::error::NetError::from(reducer.finish().expect_err("failed"));
        assert!(finished.is_retryable());
    }

    #[test]
    fn an_error_event_is_a_provider_failure() {
        let (err, _) = fail_with(r#"{"type":"error","message":"unavailable"}"#);
        assert!(err.message().contains("unavailable"));
    }

    #[test]
    fn a_rate_limit_error_event_is_retried() {
        let (inline, _) = fail_with(
            r#"{"type":"error","code":"rate_limit_exceeded","message":"slow down","param":null}"#,
        );
        assert!(inline.is_retryable(), "{inline}");
        let (nested, _) = fail_with(
            r#"{"type":"error","error":{"type":"server_error","code":"server_error","message":"busy"}}"#,
        );
        assert!(nested.is_retryable(), "{nested}");
        assert_eq!(nested.message(), "busy");
    }

    #[test]
    fn a_completion_reporting_failure_is_classified_by_its_error() {
        let (err, _) = fail_with(
            r#"{"type":"response.completed","response":{"status":"failed","output":[],"error":{"code":"server_error","message":"lost"}}}"#,
        );
        assert!(err.is_retryable(), "{err}");
    }

    #[test]
    fn an_unknown_event_type_is_ignored() {
        let mut reducer = Reducer::new();
        let mut events = Vec::new();
        reducer
            .apply(
                Some(r#"{"type":"response.something_new","payload":1}"#),
                &mut events,
            )
            .expect("accepted");
        assert!(events.is_empty());
    }

    #[test]
    fn a_frame_without_a_type_is_rejected() {
        let mut reducer = Reducer::new();
        let mut events = Vec::new();
        let err = reducer
            .apply(Some(r#"{"delta":"x"}"#), &mut events)
            .expect_err("rejected");
        assert_eq!(err.code(), ErrorCode::ProtocolViolation);
    }

    #[test]
    fn arguments_for_an_unknown_call_are_rejected() {
        let mut reducer = Reducer::new();
        let mut events = Vec::new();
        let err = reducer
            .apply(
                Some(r#"{"type":"response.function_call_arguments.delta","item_id":"missing","delta":"{}"}"#),
                &mut events,
            )
            .expect_err("rejected");
        assert_eq!(err.code(), ErrorCode::ProtocolViolation);
        assert!(err.message().contains("missing"));
    }

    #[test]
    fn a_duplicate_call_declaration_is_rejected() {
        let mut reducer = Reducer::new();
        let mut events = Vec::new();
        let frame = r#"{"type":"response.output_item.added","item":{"type":"function_call","call_id":"c","name":"t","arguments":""}}"#;
        reducer.apply(Some(frame), &mut events).expect("first");
        let err = reducer
            .apply(Some(frame), &mut events)
            .expect_err("rejected");
        assert!(err.message().contains("declared twice"));
    }

    #[test]
    fn a_call_without_a_name_is_rejected() {
        let mut reducer = Reducer::new();
        let mut events = Vec::new();
        let err = reducer
            .apply(
                Some(r#"{"type":"response.output_item.added","item":{"type":"function_call","call_id":"c"}}"#),
                &mut events,
            )
            .expect_err("rejected");
        assert!(err.message().contains("no name"));
    }

    #[test]
    fn exceeding_the_argument_bound_is_rejected() {
        let mut reducer = Reducer::new().with_limits(Limit {
            max_tool_arguments_bytes: 4,
            ..Limit::default()
        });
        let mut events = Vec::new();
        reducer
            .apply(
                Some(r#"{"type":"response.output_item.added","item":{"type":"function_call","call_id":"c","name":"t","arguments":""}}"#),
                &mut events,
            )
            .expect("start");
        let err = reducer
            .apply(
                Some(r#"{"type":"response.function_call_arguments.delta","item_id":"c","delta":"far too long"}"#),
                &mut events,
            )
            .expect_err("rejected");
        assert_eq!(err.code(), ErrorCode::TooLarge);
    }

    #[test]
    fn done_is_accepted_and_ignored() {
        let mut reducer = Reducer::new();
        let mut events = Vec::new();
        reducer
            .apply(Some("[DONE]"), &mut events)
            .expect("accepted");
        assert!(events.is_empty());
    }
}

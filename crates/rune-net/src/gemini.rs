//! Native Gemini Generate Content requests and SSE responses.
//!
//! Wire reference: <https://ai.google.dev/api/generate-content>. Model content
//! is replayed verbatim so thought signatures stay attached to their parts.

use rune_core::config::Effort;
use rune_core::error::{ErrorCode, Result, RuneError};
use rune_core::id::ToolCallId;
use serde_json::{Value, json};

use crate::message::{ContentPart, Message, Role};
use crate::provider::{Provider, RequestPlan, ToolChoice};
use crate::stream::{
    FinishReason, Limit, ProviderEvent, StreamReducer, Usage, incomplete_stream,
    protocol_violation, stream_failure,
};

/// The native Gemini dialect, with a base URL ending in `/v1beta`.
#[derive(Clone, Copy, Debug, Default)]
pub struct Gemini;

impl Provider for Gemini {
    fn name(&self) -> &'static str {
        "gemini"
    }

    fn capabilities(&self) -> crate::provider::ProviderCapabilities {
        crate::provider::ProviderCapabilities {
            efforts: crate::provider::ALL_EFFORTS,
            images: true,
            tool_streaming: crate::provider::ToolStreaming::CompleteCalls,
            fast_mode: false,
            requires_output_ceiling: false,
        }
    }

    fn request_path(&self) -> &'static str {
        "/models"
    }

    fn completion_path(&self, plan: &RequestPlan) -> Result<String> {
        let model = plan.model.strip_prefix("models/").unwrap_or(&plan.model);
        if model.is_empty()
            || !model
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
            || matches!(model, "." | "..")
        {
            return Err(RuneError::invalid_field(
                "model",
                "invalid Gemini model identifier",
            ));
        }
        Ok(format!("/models/{model}:streamGenerateContent?alt=sse"))
    }

    fn models_path(&self) -> Option<&'static str> {
        Some("/models")
    }

    fn reducer(&self) -> Box<dyn StreamReducer> {
        Box::new(Reducer::default())
    }

    fn replay_is_signed(&self, replay: &str) -> bool {
        let Ok(value) = serde_json::from_str::<Value>(replay) else {
            return false;
        };
        value
            .get("gemini_parts")
            .and_then(Value::as_array)
            .is_some_and(|parts| {
                parts.iter().any(|part| {
                    part.get("thoughtSignature")
                        .and_then(Value::as_str)
                        .is_some_and(|signature| !signature.is_empty())
                })
            })
    }

    fn build_request(&self, plan: &RequestPlan) -> Result<Value> {
        self.validate(plan)?;
        self.completion_path(plan)?;
        let mut instructions = Vec::new();
        if !plan.instructions.is_empty() {
            instructions.push(json!({"text": plan.instructions}));
        }
        let mut contents: Vec<Value> = Vec::new();
        // Match tool results to native IDs, which are optional on the wire.
        let mut call_ids = std::collections::HashMap::new();
        for message in &plan.messages {
            if message.role == Role::System {
                instructions.push(json!({"text": message.text()}));
                continue;
            }
            let parts = encode_parts(message, plan, &mut call_ids)?;
            if parts.is_empty() {
                continue;
            }
            let role = if message.role == Role::Assistant {
                "model"
            } else {
                "user"
            };
            // Several tool result messages belong to one native user turn.
            if let Some(last) = contents.last_mut()
                && last["role"] == role
                && let Some(previous) = last["parts"].as_array_mut()
            {
                previous.extend(parts);
            } else {
                contents.push(json!({"role": role, "parts": parts}));
            }
        }
        let mut body = json!({"contents": contents});
        if !instructions.is_empty() {
            body["systemInstruction"] = json!({"parts": instructions});
        }
        let mut generation = serde_json::Map::new();
        if let Some(max) = plan.max_output_tokens {
            generation.insert("maxOutputTokens".to_owned(), json!(max));
        }
        if let Some(thinking) = thinking_config(&plan.model, plan.effort) {
            generation.insert("thinkingConfig".to_owned(), thinking);
        }
        if let Some(temperature) = plan.sampling.temperature {
            generation.insert("temperature".to_owned(), json!(temperature));
        }
        if let Some(top_p) = plan.sampling.top_p {
            generation.insert("topP".to_owned(), json!(top_p));
        }
        if let Some(top_k) = plan.sampling.top_k {
            generation.insert("topK".to_owned(), json!(top_k));
        }
        // Models before Gemini 3 refuse one beside tools.
        if let Some(schema) = &plan.output_schema
            && (!plan.has_tools()
                || gemini_version(&plan.model).is_none_or(|version| version >= (3, 0)))
        {
            generation.insert("responseMimeType".to_owned(), json!("application/json"));
            generation.insert("responseJsonSchema".to_owned(), json!(schema.as_ref()));
        }
        if !generation.is_empty() {
            body["generationConfig"] = Value::Object(generation);
        }
        if plan.has_tools() {
            let declarations: Vec<_> = plan
                .tools
                .iter()
                .map(|tool| {
                    json!({
                        "name": tool.name,
                        "description": tool.description,
                        "parametersJsonSchema": crate::schema::sanitize(
                            &tool.input_schema,
                            crate::compat::SchemaRules::Gemini,
                            false,
                        ),
                    })
                })
                .collect();
            body["tools"] = json!([{"functionDeclarations": declarations}]);
            let mode = match plan.tool_choice {
                ToolChoice::Auto => "AUTO",
                ToolChoice::None => "NONE",
                ToolChoice::Required => "ANY",
            };
            body["toolConfig"] = json!({"functionCallingConfig": {"mode": mode}});
        }
        Ok(body)
    }
}

/// Reads the `<major>.<minor>` or `<major>` version after `gemini-` in a model id.
/// What a prompt or an answer was blocked for: the rated category when one says
/// it blocked, else the reason itself, unless that says nothing.
fn blocked_for(blocked: &Value, reason: &str) -> Option<String> {
    let rated = blocked
        .get("safetyRatings")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|rating| rating.get("blocked").and_then(Value::as_bool) == Some(true))
        .and_then(|rating| rating.get("category"))
        .and_then(Value::as_str)
        .map(|category| category.trim_start_matches("HARM_CATEGORY_"));
    let name = rated.or_else(|| Some(reason).filter(|reason| *reason != "OTHER"))?;
    Some(name.to_ascii_lowercase().replace('_', " "))
}

fn gemini_version(model: &str) -> Option<(u32, u32)> {
    let model = model.to_ascii_lowercase();
    let (_, rest) = model.split_once("gemini-")?;
    let mut numbers = rest
        .split(|c: char| !c.is_ascii_digit() && c != '.')
        .next()?
        .split('.');
    let major = numbers.next()?.parse().ok()?;
    let minor = match numbers.next() {
        Some(minor) => minor.parse().ok()?,
        None => 0,
    };
    Some((major, minor))
}

/// Maps an effort onto `thinkingConfig`: a level from Gemini 3, a token
/// budget on 2.5, nothing on models that do not think.
fn thinking_config(model: &str, effort: Effort) -> Option<Value> {
    let version = gemini_version(model);
    if version.is_some_and(|version| version < (2, 5)) {
        return None;
    }
    let id = model.to_ascii_lowercase();
    let mut config = json!({"includeThoughts": true});
    if effort == Effort::Auto {
        return Some(config);
    }
    if version.is_none_or(|version| version >= (3, 0)) {
        let accepted = crate::compat::gemini_dialect_efforts(model);
        let level = match crate::compat::clamp_effort(effort, accepted) {
            Effort::Low => "LOW",
            Effort::Medium => "MEDIUM",
            Effort::High => "HIGH",
            Effort::Xhigh | Effort::Max => "XHIGH",
            Effort::Auto | Effort::None | Effort::Minimal => "MINIMAL",
        };
        config["thinkingLevel"] = json!(level);
    } else {
        let pro = id.contains("pro");
        let budget = match effort {
            Effort::None if pro => 128,
            Effort::Auto | Effort::None => 0,
            Effort::Minimal => 1024,
            Effort::Low => 2048,
            Effort::Medium => 8192,
            Effort::High => 16384,
            Effort::Xhigh | Effort::Max if pro => 32768,
            Effort::Xhigh | Effort::Max => 24576,
        };
        config["thinkingBudget"] = json!(budget);
    }
    Some(config)
}

/// Stands for the signature of a call another model made. A step of the running
/// turn whose first call has none is refused, and this is the one the vendor names
/// for a conversation that comes from elsewhere.
const FOREIGN_CALL: &str = "skip_thought_signature_validator";

/// Whether the model refuses a call without a signature, as all from Gemini 3 on.
fn wants_signatures(model: &str) -> bool {
    model.to_ascii_lowercase().contains("gemini")
        && gemini_version(model).is_none_or(|version| version >= (3, 0))
}

fn encode_parts(
    message: &Message,
    plan: &RequestPlan,
    call_ids: &mut std::collections::HashMap<String, Option<String>>,
) -> Result<Vec<Value>> {
    if message.role == Role::Assistant
        && let Some(replay) = &message.replay
    {
        let replay: Value = serde_json::from_str(replay)?;
        if let Some(parts) = replay.get("gemini_parts").and_then(Value::as_array) {
            let native_calls: Vec<_> = parts
                .iter()
                .filter_map(|part| part.get("functionCall"))
                .collect();
            let calls = message.tool_calls();
            if native_calls.len() != calls.len() {
                return Err(protocol_violation(
                    "Gemini replay has mismatched tool calls",
                ));
            }
            for ((id, name, _), call) in calls.iter().zip(native_calls) {
                if call["name"] != *name {
                    return Err(protocol_violation(
                        "Gemini replay has a mismatched tool name",
                    ));
                }
                call_ids.insert(
                    id.as_str().to_owned(),
                    call.get("id").and_then(Value::as_str).map(str::to_owned),
                );
            }
            return Ok(parts.clone());
        }
    }
    let mut parts = Vec::new();
    for part in &message.parts {
        match part {
            ContentPart::Text { text } => parts.push(json!({"text": text})),
            ContentPart::Reasoning { .. } => {}
            ContentPart::ToolCall {
                id,
                name,
                arguments,
            } => {
                // The tool refused what was no object; the endpoint would too.
                let args = serde_json::from_str::<Value>(arguments)
                    .ok()
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({}));
                // Without native replay, assign a wire ID that the response
                // can match even when several calls have the same name.
                call_ids.insert(id.as_str().to_owned(), Some(id.as_str().to_owned()));
                let mut call =
                    json!({"functionCall": {"id": id.as_str(), "name": name, "args": args}});
                // In every turn, not only the running one, so that what is sent
                // later begins with what was sent before.
                if wants_signatures(&plan.model)
                    && !parts.iter().any(|part| part.get("functionCall").is_some())
                {
                    call["thoughtSignature"] = json!(FOREIGN_CALL);
                }
                parts.push(call);
            }
            ContentPart::ToolResult {
                id,
                name,
                content,
                is_error,
            } => {
                let response = if *is_error {
                    json!({"error": content})
                } else {
                    json!({"output": content})
                };
                let mut call = json!({"name": name, "response": response});
                if let Some(Some(native_id)) = call_ids.get(id.as_str()) {
                    call["id"] = json!(native_id);
                }
                parts.push(json!({"functionResponse": call}));
            }
            ContentPart::Image { image } => {
                let data = plan.image_data.get(&image.id).ok_or_else(|| {
                    RuneError::new(
                        ErrorCode::Unsupported,
                        "Gemini image references require inline bytes from the image store",
                    )
                })?;
                parts.push(
                    json!({"inlineData": {"mimeType": image.media_type, "data": data.as_ref()}}),
                );
            }
        }
    }
    Ok(parts)
}

/// Reduces native `GenerateContentResponse` chunks, accepting complete calls.
#[derive(Debug, Default)]
pub struct Reducer {
    limits: Limit,
    parts: Vec<Value>,
    ids: std::collections::HashSet<String>,
    usage: Usage,
    reason: Option<FinishReason>,
    /// What a block was for, as the endpoint named it.
    refusal: Option<String>,
    finished: bool,
    events: usize,
    total_bytes: usize,
    content_bytes: usize,
}

impl Reducer {
    /// Sets stream bounds for a host or fixture.
    #[must_use]
    pub fn with_limits(mut self, limits: Limit) -> Self {
        self.limits = limits;
        self
    }

    fn part(&mut self, part: &Value, out: &mut Vec<ProviderEvent>) -> Result<()> {
        if let Some(text) = part.get("text").and_then(Value::as_str) {
            self.content_bytes = self.content_bytes.saturating_add(text.len());
            if self.content_bytes > self.limits.max_content_bytes {
                return Err(RuneError::too_large(
                    "stream.content",
                    self.content_bytes,
                    self.limits.max_content_bytes,
                ));
            }
            if !text.is_empty() {
                out.push(if part["thought"] == true {
                    ProviderEvent::ReasoningDelta {
                        delta: text.to_owned(),
                    }
                } else {
                    ProviderEvent::TextDelta {
                        delta: text.to_owned(),
                    }
                });
            }
        }
        if let Some(call) = part.get("functionCall") {
            self.limits
                .check_tool_calls(self.ids.len().saturating_add(1))?;
            let name = call
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .ok_or_else(|| protocol_violation("Gemini function call has no name"))?;
            // What is no object is refused by the tool, which the model hears of.
            let args = call.get("args").cloned().unwrap_or_else(|| json!({}));
            let arguments = serde_json::to_string(&args)?;
            if arguments.len() > self.limits.max_tool_arguments_bytes {
                return Err(RuneError::too_large(
                    "stream.tool_arguments",
                    arguments.len(),
                    self.limits.max_tool_arguments_bytes,
                ));
            }
            let raw_id = call.get("id").and_then(Value::as_str).map_or_else(
                || format!("gemini_call_{}", rune_core::id::SessionId::generate()),
                str::to_owned,
            );
            if !self.ids.insert(raw_id.clone()) {
                return Err(protocol_violation(
                    "Gemini repeated a function call identifier",
                ));
            }
            let id = ToolCallId::new(raw_id)?;
            out.push(ProviderEvent::ToolCallStart {
                id: id.clone(),
                name: name.to_owned(),
            });
            out.push(ProviderEvent::ToolCallDelta {
                id: id.clone(),
                delta: arguments.clone(),
            });
            out.push(ProviderEvent::ToolCallEnd { id, arguments });
        }
        self.parts.push(part.clone());
        Ok(())
    }
}

impl StreamReducer for Reducer {
    fn apply(&mut self, payload: Option<&str>, out: &mut Vec<ProviderEvent>) -> Result<()> {
        let Some(payload) = payload else {
            if !self.finished {
                let reason = self.finish()?;
                self.finished = true;
                out.push(ProviderEvent::Finish { reason });
            }
            return Ok(());
        };
        if self.finished {
            return Err(protocol_violation("Gemini frame arrived after completion"));
        }
        self.limits.check_event(payload.len())?;
        self.total_bytes = self.total_bytes.saturating_add(payload.len());
        self.limits.check_total(self.total_bytes)?;
        self.events = self.events.saturating_add(1);
        self.limits.check_events(self.events)?;
        let value: Value = serde_json::from_str(payload)
            .map_err(|error| protocol_violation(format!("invalid Gemini stream JSON: {error}")))?;
        if let Some(error) = value.get("error") {
            return Err(stream_failure(error, "Gemini reported an error"));
        }
        if let Some(usage) = value.get("usageMetadata") {
            let count = |name| usage.get(name).and_then(Value::as_u64);
            let usage = Usage {
                input_tokens: count("promptTokenCount"),
                output_tokens: match (count("candidatesTokenCount"), count("thoughtsTokenCount")) {
                    (None, None) => None,
                    (answer, thoughts) => {
                        Some(answer.unwrap_or(0).saturating_add(thoughts.unwrap_or(0)))
                    }
                },
                cache_read_tokens: count("cachedContentTokenCount"),
                cache_write_tokens: None,
                reasoning_tokens: count("thoughtsTokenCount"),
                ..Usage::default()
            };
            self.usage = self.usage.merge_max(usage);
            out.push(ProviderEvent::Usage(usage));
        }
        if let Some(feedback) = value.get("promptFeedback")
            && let Some(reason) = feedback
                .get("blockReason")
                .and_then(Value::as_str)
                .filter(|reason| *reason != "BLOCK_REASON_UNSPECIFIED")
        {
            self.reason = Some(FinishReason::ContentFilter);
            self.refusal = blocked_for(feedback, reason);
        }
        if let Some(candidates) = value.get("candidates").and_then(Value::as_array) {
            for candidate in candidates {
                if candidate.get("index").and_then(Value::as_u64).unwrap_or(0) != 0 {
                    continue;
                }
                if self.reason.is_some() {
                    return Err(protocol_violation(
                        "Gemini candidate arrived after its finish reason",
                    ));
                }
                if let Some(parts) = candidate
                    .get("content")
                    .and_then(|content| content.get("parts"))
                    .and_then(Value::as_array)
                {
                    for part in parts {
                        self.part(part, out)?;
                    }
                }
                if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str) {
                    self.reason = Some(match reason {
                        "STOP" if !self.ids.is_empty() => FinishReason::ToolCalls,
                        "MAX_TOKENS" => FinishReason::MaxTokens,
                        "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII"
                        | "IMAGE_SAFETY" => FinishReason::ContentFilter,
                        "MALFORMED_FUNCTION_CALL"
                        | "MALFORMED_RESPONSE"
                        | "UNEXPECTED_TOOL_CALL" => {
                            return Err(crate::stream::spoiled(format!(
                                "the model's answer could not be read ({reason})"
                            )));
                        }
                        "FINISH_REASON_UNSPECIFIED" => {
                            return Err(protocol_violation(
                                "Gemini reported an unspecified finish reason",
                            ));
                        }
                        _ => FinishReason::Stop,
                    });
                    if self.reason == Some(FinishReason::ContentFilter) {
                        self.refusal = blocked_for(candidate, reason);
                    }
                }
            }
        }
        Ok(())
    }

    fn is_finished(&self) -> bool {
        self.finished
    }
    fn usage(&self) -> Usage {
        self.usage
    }
    fn replay(&self) -> Option<String> {
        if self.parts.is_empty() {
            None
        } else {
            Some(json!({"gemini_parts": self.parts}).to_string())
        }
    }
    fn refusal(&self) -> Option<String> {
        self.refusal.clone()
    }

    fn finish(&self) -> Result<FinishReason> {
        self.reason.ok_or_else(incomplete_stream)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(reducer: &mut Reducer, frame: &Value, out: &mut Vec<ProviderEvent>) -> Result<()> {
        reducer.apply(Some(&frame.to_string()), out)
    }

    #[test]
    fn replay_is_signed_for_parts_with_a_thought_signature_only() {
        let signed = json!({"gemini_parts": [
            {"text": "thinking", "thought": true, "thoughtSignature": "signature"},
            {"text": "answer"},
        ]})
        .to_string();
        let plain =
            json!({"gemini_parts": [{"text": "answer", "thoughtSignature": ""}]}).to_string();
        assert!(Gemini.replay_is_signed(&signed));
        assert!(!Gemini.replay_is_signed(&plain));
        assert!(!Gemini.replay_is_signed("not json"));
    }

    #[test]
    fn generated_call_ids_are_unique_across_responses() {
        let frame = json!({"candidates": [{"content": {"parts": [
            {"functionCall": {"name": "lookup", "args": {}}},
            {"functionCall": {"name": "lookup", "args": {}}}
        ]}, "finishReason": "STOP"}]});
        let mut ids = std::collections::HashSet::new();
        for _ in 0..3 {
            let mut reducer = Reducer::default();
            let mut events = Vec::new();
            feed(&mut reducer, &frame, &mut events).expect("response");
            for event in events {
                if let ProviderEvent::ToolCallStart { id, .. } = event {
                    assert!(ids.insert(id));
                }
            }
            let replay: Value =
                serde_json::from_str(&reducer.replay().expect("replay")).expect("JSON");
            assert!(
                replay["gemini_parts"][0]["functionCall"]
                    .get("id")
                    .is_none()
            );
        }
        assert_eq!(ids.len(), 6);
    }

    #[test]
    fn paths_accept_native_model_names_and_refuse_url_injection() {
        for model in ["gemini-fixture", "models/gemini-fixture"] {
            assert_eq!(
                Gemini
                    .completion_path(&RequestPlan::new(model))
                    .expect("path"),
                "/models/gemini-fixture:streamGenerateContent?alt=sse"
            );
        }
        for model in [
            "",
            "..",
            "../other",
            "model?key=secret",
            "model#fragment",
            "model/other",
            "model%2Fother",
            " model",
        ] {
            assert!(
                Gemini.build_request(&RequestPlan::new(model)).is_err(),
                "{model}"
            );
        }
    }

    #[test]
    fn native_tool_choices_and_system_lane_are_encoded() {
        let mut plan = RequestPlan::new("gemini-fixture");
        plan.instructions = "first".to_owned();
        plan.messages = vec![Message::system("second"), Message::user("hello")];
        plan.tools = vec![crate::message::ToolSpec {
            name: "lookup".to_owned(),
            description: "Look up a key".to_owned(),
            input_schema: json!({"type": "object"}),
        }];
        for (choice, mode) in [
            (ToolChoice::Auto, "AUTO"),
            (ToolChoice::None, "NONE"),
            (ToolChoice::Required, "ANY"),
        ] {
            plan.tool_choice = choice;
            let body = Gemini.build_request(&plan).expect("body");
            assert_eq!(body["toolConfig"]["functionCallingConfig"]["mode"], mode);
            assert_eq!(
                body["systemInstruction"]["parts"],
                json!([{"text": "first"}, {"text": "second"}])
            );
            assert_eq!(body["contents"].as_array().expect("contents").len(), 1);
        }
        plan.tools.clear();
        let body = Gemini.build_request(&plan).expect("body without tools");
        assert!(body.get("tools").is_none());
        assert!(body.get("toolConfig").is_none());
        plan.provider_order = vec!["google".to_owned()];
        assert_eq!(
            Gemini
                .build_request(&plan)
                .expect_err("routing unsupported")
                .field(),
            Some("provider_order")
        );
    }

    #[test]
    fn unsupported_generation_controls_are_rejected() {
        let mut plan = RequestPlan::new("gemini-fixture");
        for effort in crate::provider::ALL_EFFORTS {
            plan.effort = *effort;
            assert!(Gemini.build_request(&plan).is_ok(), "{effort:?}");
        }
        plan.effort = Effort::Auto;
        plan.fast_mode = true;
        assert_eq!(
            Gemini
                .build_request(&plan)
                .expect_err("speed unsupported")
                .code(),
            ErrorCode::Unsupported
        );
    }

    fn thinking(model: &str, effort: Effort) -> Value {
        let mut plan = RequestPlan::new(model);
        plan.effort = effort;
        let body = Gemini.build_request(&plan).expect("body");
        body["generationConfig"]["thinkingConfig"].clone()
    }

    #[test]
    fn effort_maps_to_a_thinking_level_on_gemini_3() {
        for (effort, level) in [
            (Effort::None, "MINIMAL"),
            (Effort::Minimal, "MINIMAL"),
            (Effort::Low, "LOW"),
            (Effort::Medium, "MEDIUM"),
            (Effort::High, "HIGH"),
            (Effort::Xhigh, "HIGH"),
            (Effort::Max, "HIGH"),
        ] {
            assert_eq!(
                thinking("gemini-3.6-flash", effort),
                json!({"includeThoughts": true, "thinkingLevel": level}),
                "{effort:?}"
            );
        }
        assert_eq!(
            thinking("models/gemini-3.6-flash", Effort::Auto),
            json!({"includeThoughts": true})
        );
        assert_eq!(
            thinking("gemini-fixture", Effort::Low),
            json!({"includeThoughts": true, "thinkingLevel": "LOW"})
        );
        assert_eq!(
            gemini_version("models/Gemini-3.1-pro-preview"),
            Some((3, 1))
        );
        assert_eq!(gemini_version("gemini-3-pro-preview"), Some((3, 0)));
        assert_eq!(gemini_version("gemini-fixture"), None);
    }

    #[test]
    fn effort_maps_to_a_budget_on_gemini_2_5() {
        for (effort, pro, flash) in [
            (Effort::None, 128, 0),
            (Effort::Minimal, 1024, 1024),
            (Effort::Low, 2048, 2048),
            (Effort::Medium, 8192, 8192),
            (Effort::High, 16384, 16384),
            (Effort::Xhigh, 32768, 24576),
            (Effort::Max, 32768, 24576),
        ] {
            assert_eq!(
                thinking("gemini-2.5-pro", effort),
                json!({"includeThoughts": true, "thinkingBudget": pro}),
                "{effort:?}"
            );
            assert_eq!(
                thinking("gemini-2.5-flash", effort),
                json!({"includeThoughts": true, "thinkingBudget": flash}),
                "{effort:?}"
            );
        }
        assert_eq!(
            thinking("gemini-2.5-flash-lite", Effort::Auto),
            json!({"includeThoughts": true})
        );
        let mut plan = RequestPlan::new("gemini-2.0-flash");
        for effort in [Effort::Auto, Effort::High] {
            plan.effort = effort;
            let body = Gemini.build_request(&plan).expect("body");
            assert!(body.get("generationConfig").is_none(), "{effort:?}");
        }
    }

    #[test]
    fn levels_are_clamped_to_what_the_model_accepts() {
        for (model, effort, level) in [
            ("gemini-3-pro-preview", Effort::Medium, "HIGH"),
            ("gemini-3-pro-preview", Effort::Minimal, "LOW"),
            ("gemini-3-pro-preview", Effort::Low, "LOW"),
            ("gemini-3.1-pro-preview", Effort::None, "LOW"),
            ("gemini-3.1-pro-preview", Effort::Medium, "MEDIUM"),
            ("gemini-4-argon", Effort::Minimal, "LOW"),
            ("gemini-4-carbon", Effort::Minimal, "LOW"),
            ("gemini-3.8-flash", Effort::None, "LOW"),
            ("gemini-3.8-flash", Effort::High, "HIGH"),
            ("gemini-3.5-flash-lite", Effort::Minimal, "MINIMAL"),
            ("gemini-3-flash-preview", Effort::None, "MINIMAL"),
        ] {
            assert_eq!(
                thinking(model, effort)["thinkingLevel"],
                level,
                "{model} {effort:?}"
            );
        }
    }

    #[test]
    fn gemini_sampling_goes_into_the_generation_config() {
        let mut plan = RequestPlan::new("gemini-3.8-flash");
        let (_, traits) = crate::compat::resolve("gemini", None, "gemini-3.8-flash");
        plan.sampling = traits.sampling;
        let body = Gemini.build_request(&plan).expect("body");
        let generation = &body["generationConfig"];
        assert_eq!(generation["temperature"], 1.0);
        assert_eq!(generation["topP"], 0.95);
        assert_eq!(generation["topK"], 64);
        assert!(body.get("temperature").is_none());
    }

    #[test]
    fn thinking_config_merges_with_the_output_ceiling() {
        let mut plan = RequestPlan::new("gemini-3.8-flash");
        plan.max_output_tokens = Some(4096);
        plan.effort = Effort::High;
        let body = Gemini.build_request(&plan).expect("body");
        assert_eq!(
            body["generationConfig"],
            json!({
                "maxOutputTokens": 4096,
                "thinkingConfig": {"includeThoughts": true, "thinkingLevel": "HIGH"},
            })
        );
    }

    #[test]
    fn thought_tokens_count_as_output() {
        let mut out = Vec::new();
        for (usage, output, reasoning) in [
            (
                json!({"promptTokenCount": 5, "candidatesTokenCount": 10, "thoughtsTokenCount": 90}),
                Some(100),
                Some(90),
            ),
            (json!({"thoughtsTokenCount": 7}), Some(7), Some(7)),
            (json!({"candidatesTokenCount": 3}), Some(3), None),
            (json!({"promptTokenCount": 5}), None, None),
        ] {
            let mut reducer = Reducer::default();
            feed(&mut reducer, &json!({"usageMetadata": usage}), &mut out).expect("usage");
            assert_eq!(reducer.usage().output_tokens, output, "{usage}");
            assert_eq!(reducer.usage().reasoning_tokens, reasoning, "{usage}");
        }
    }

    #[test]
    fn calls_of_another_model_carry_the_stand_in_for_a_signature() {
        let call = |id: &str| ContentPart::ToolCall {
            id: ToolCallId::new(id).expect("id"),
            name: "lookup".to_owned(),
            arguments: "{}".to_owned(),
        };
        let signatures = |model: &str| -> Vec<Option<String>> {
            let mut plan = RequestPlan::new(model);
            let text = ContentPart::Text {
                text: "Both.".to_owned(),
            };
            let result = |id: &str| ContentPart::ToolResult {
                id: ToolCallId::new(id).expect("id"),
                name: "lookup".to_owned(),
                content: "found".to_owned(),
                is_error: false,
            };
            let mut results = Message::user("");
            results.role = Role::Tool;
            results.parts = vec![result("a"), result("b")];
            plan.messages = vec![
                Message::user("look"),
                Message::assistant(vec![text, call("a"), call("b")]),
                results,
            ];
            let body = Gemini.build_request(&plan).expect("request");
            let parts = body["contents"][1]["parts"].as_array().expect("parts");
            let signature = |part: &Value| part["thoughtSignature"].as_str().map(str::to_owned);
            parts.iter().map(signature).collect()
        };
        let stand_in = Some(FOREIGN_CALL.to_owned());
        for model in ["gemini-3.8-flash", "gemini-4-neon", "gemini-helium"] {
            assert_eq!(signatures(model), [None, stand_in.clone(), None], "{model}");
        }
        // There it is optional, and nothing says that a stand-in is taken.
        assert_eq!(signatures("gemini-2.5-pro"), [None, None, None]);
    }

    #[test]
    fn tool_failures_and_consecutive_results_use_native_user_content() {
        let id = ToolCallId::new("local-call").expect("id");
        let mut plan = RequestPlan::new("gemini-fixture");
        plan.messages = vec![
            Message::assistant(vec![ContentPart::ToolCall {
                id: id.clone(),
                name: "lookup".to_owned(),
                arguments: "{}".to_owned(),
            }]),
            Message {
                role: Role::Tool,
                parts: vec![ContentPart::ToolResult {
                    id,
                    name: "lookup".to_owned(),
                    content: "missing key".to_owned(),
                    is_error: true,
                }],
                replay: None,
                origin: None,
                effort: None,
            },
            Message::user("try another"),
        ];
        let body = Gemini.build_request(&plan).expect("request");
        assert_eq!(
            body["contents"][0]["parts"][0]["functionCall"]["id"],
            "local-call"
        );
        assert_eq!(body["contents"][1]["role"], "user");
        assert_eq!(
            body["contents"][1]["parts"][0]["functionResponse"],
            json!({"id": "local-call", "name": "lookup", "response": {"error": "missing key"}})
        );
        assert_eq!(body["contents"][1]["parts"][1]["text"], "try another");
    }

    #[test]
    fn missing_terminal_reason_is_incomplete_and_usage_absence_stays_absent() {
        let mut reducer = Reducer::default();
        let mut out = Vec::new();
        feed(
            &mut reducer,
            &json!({"candidates": [{"content": {"parts": [{"text": "partial"}]}}]}),
            &mut out,
        )
        .expect("partial");
        assert_eq!(
            reducer
                .apply(None, &mut out)
                .expect_err("incomplete")
                .code(),
            ErrorCode::IncompleteStream
        );
        assert!(reducer.usage().is_empty());
        assert!(
            !out.iter()
                .any(|event| matches!(event, ProviderEvent::Finish { .. }))
        );
    }

    #[test]
    fn reasoning_and_finish_reasons_are_normalized() {
        for (reason, expected) in [
            ("STOP", FinishReason::Stop),
            ("MAX_TOKENS", FinishReason::MaxTokens),
            ("SAFETY", FinishReason::ContentFilter),
        ] {
            let mut reducer = Reducer::default();
            let mut out = Vec::new();
            feed(&mut reducer, &json!({"candidates": [{"content": {"parts": [{"text": "thinking", "thought": true, "thoughtSignature": "signature"}]}, "finishReason": reason}]}), &mut out).expect("frame");
            reducer.apply(None, &mut out).expect("EOF");
            assert_eq!(reducer.finish().expect("reason"), expected);
            assert!(reducer.is_finished());
            assert!(
                matches!(out.first(), Some(ProviderEvent::ReasoningDelta { delta }) if delta == "thinking")
            );
            assert!(reducer.replay().expect("replay").contains("signature"));
            assert!(reducer.apply(Some("{}"), &mut out).is_err());
        }
        let mut reducer = Reducer::default();
        let mut out = Vec::new();
        feed(&mut reducer, &json!({"promptFeedback": {"blockReason": "SAFETY"}, "usageMetadata": {"promptTokenCount": 0}}), &mut out).expect("blocked");
        reducer.apply(None, &mut out).expect("EOF");
        assert_eq!(
            reducer.finish().expect("reason"),
            FinishReason::ContentFilter
        );
        assert_eq!(reducer.usage().input_tokens, Some(0));
        assert_eq!(reducer.usage().output_tokens, None);
        assert_eq!(reducer.refusal().as_deref(), Some("safety"));
    }

    #[test]
    fn a_block_names_the_category_that_was_rated() {
        for (rated, expected) in [(true, "dangerous content"), (false, "safety")] {
            let mut reducer = Reducer::default();
            let mut out = Vec::new();
            let ratings = json!([
                {"category": "HARM_CATEGORY_HARASSMENT", "probability": "LOW"},
                {"category": "HARM_CATEGORY_DANGEROUS_CONTENT", "blocked": rated},
            ]);
            let frame =
                json!({"candidates": [{"finishReason": "SAFETY", "safetyRatings": ratings}]});
            feed(&mut reducer, &frame, &mut out).expect("frame");
            assert_eq!(reducer.refusal().as_deref(), Some(expected));
        }
        assert_eq!(blocked_for(&json!({}), "OTHER"), None);
    }

    #[test]
    fn malformed_frames_and_duplicate_ids_are_refused() {
        for frame in [
            "{",
            r#"{"error":{"status":"UNAVAILABLE","message":"overloaded"}}"#,
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"args":{}}}]}}]}"#,
            r#"{"candidates":[{"finishReason":"MALFORMED_FUNCTION_CALL"}]}"#,
            r#"{"candidates":[{"finishReason":"MALFORMED_RESPONSE"}]}"#,
        ] {
            assert!(
                Reducer::default()
                    .apply(Some(frame), &mut Vec::new())
                    .is_err()
            );
        }
        let frame = json!({"candidates": [{"content": {"parts": [{"functionCall": {"id": "duplicate", "name": "lookup", "args": {}}}]}}]});
        let mut reducer = Reducer::default();
        feed(&mut reducer, &frame, &mut Vec::new()).expect("first call");
        assert_eq!(
            feed(&mut reducer, &frame, &mut Vec::new())
                .expect_err("duplicate")
                .code(),
            ErrorCode::ProtocolViolation
        );
    }

    #[test]
    fn all_native_stream_bounds_are_enforced() {
        let text = json!({"candidates": [{"content": {"parts": [{"text": "long text"}]}}]});
        let call = json!({"candidates": [{"content": {"parts": [{"functionCall": {"name": "lookup", "args": {"key": "alpha"}}}]}}]});
        let cases = [
            (
                Limit {
                    max_event_bytes: 1,
                    ..Limit::default()
                },
                text.clone(),
            ),
            (
                Limit {
                    max_total_bytes: 1,
                    ..Limit::default()
                },
                text.clone(),
            ),
            (
                Limit {
                    max_events: 0,
                    ..Limit::default()
                },
                text.clone(),
            ),
            (
                Limit {
                    max_content_bytes: 1,
                    ..Limit::default()
                },
                text,
            ),
            (
                Limit {
                    max_tool_calls: 0,
                    ..Limit::default()
                },
                call.clone(),
            ),
            (
                Limit {
                    max_tool_arguments_bytes: 1,
                    ..Limit::default()
                },
                call,
            ),
        ];
        for (limits, frame) in cases {
            let error = feed(
                &mut Reducer::default().with_limits(limits),
                &frame,
                &mut Vec::new(),
            )
            .expect_err("bounded");
            assert_eq!(error.code(), ErrorCode::TooLarge);
        }
    }
}

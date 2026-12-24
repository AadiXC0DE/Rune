//! Prompt validation and the images a session's prompts attach.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use camino::Utf8Path;
use rune_agent::history::History;
use rune_core::error::{Result, RuneError};
use rune_net::message::{ContentPart, ImageRef, Message};
use rune_net::provider::{Provider, RequestPlan};
use serde_json::Value;

use crate::jsonrpc::{MAX_FRAME_BYTES, RpcError};

const MAX_IMAGES: usize = 16;

/// Most encoded image bytes a session keeps for its prompts.
pub(crate) const MAX_SESSION_IMAGE_BYTES: usize = 64 * 1024 * 1024;

/// A prompt as the client sent it. Its images carry ids local to the prompt
/// until [`SessionImages::adopt`] gives them ids of the session.
#[derive(Default)]
pub(crate) struct Prompt {
    pub text: String,
    /// The part of the text the person wrote, without the files they attached.
    pub typed: String,
    /// What the client is shown of the prompt again: the blocks as it sent them,
    /// by which it knows its own, without the contents of files and images.
    pub shown: Vec<Value>,
    /// Which parts are such files, and what the client calls each.
    attached: Vec<(usize, String)>,
    parts: Vec<ContentPart>,
    data: BTreeMap<u64, Arc<str>>,
}

impl Prompt {
    pub fn parse(params: &Value, provider: &dyn Provider) -> std::result::Result<Self, RpcError> {
        let blocks = params
            .get("prompt")
            .ok_or_else(|| RpcError::from_rune(&RuneError::missing_field("prompt")))?;
        let blocks = blocks.as_array().ok_or_else(|| {
            RpcError::from_rune(&RuneError::invalid_field(
                "prompt",
                "must be an array of content blocks",
            ))
        })?;
        let mut prompt = Self::default();
        let mut encoded_bytes = 0_usize;
        for (index, block) in blocks.iter().enumerate() {
            match block.get("type").and_then(Value::as_str) {
                Some("text") => {
                    let text = block.get("text").and_then(Value::as_str).ok_or_else(|| {
                        RpcError::invalid_params(format!("`prompt[{index}].text` must be a string"))
                    })?;
                    prompt.push_text(text);
                    append(&mut prompt.typed, text);
                    prompt.shown.push(block.clone());
                }
                // A file, a folder or anything else the person pointed at. What is
                // in it is for the tools to read; its address is the person's word.
                Some("resource_link") => {
                    let uri = block.get("uri").and_then(Value::as_str).ok_or_else(|| {
                        RpcError::invalid_params(format!("`prompt[{index}].uri` must be a string"))
                    })?;
                    let name = block.get("name").and_then(Value::as_str).unwrap_or(uri);
                    prompt.push_text(&format!("[{name}]({uri})"));
                    append(&mut prompt.typed, uri);
                    prompt.shown.push(block.clone());
                }
                Some("resource") => {
                    let field = |name: &str| block.get("resource")?.get(name)?.as_str();
                    let uri = field("uri").unwrap_or_default();
                    if let Some(text) = field("text") {
                        prompt.attached.push((prompt.parts.len(), uri.to_owned()));
                        prompt.push_text(text);
                    } else if !uri.is_empty() {
                        // Not text, so only a tool could make something of it.
                        prompt.push_text(&format!("[{uri}]({uri})"));
                    }
                }
                Some("image") => {
                    // Use the same capability validation as actual provider requests.
                    // Refuse unsupported dialects before copying any image bytes.
                    let mut plan = RequestPlan::new("");
                    plan.messages
                        .push(Message::user_parts(vec![ContentPart::Image {
                            image: ImageRef {
                                id: 0,
                                media_type: String::new(),
                                encoded_bytes: 0,
                            },
                        }]));
                    provider
                        .capabilities()
                        .validate(provider.name(), &plan)
                        .map_err(|err| RpcError::from_rune(&err))?;
                    if prompt.data.len() >= MAX_IMAGES {
                        return Err(RpcError::from_rune(&RuneError::invalid_field(
                            "prompt",
                            "at most 16 image blocks are accepted",
                        )));
                    }
                    let field = |name: &str| -> std::result::Result<&str, RpcError> {
                        block.get(name).and_then(Value::as_str).ok_or_else(|| {
                            RpcError::from_rune(&RuneError::invalid_field(
                                format!("prompt[{index}].{name}"),
                                "must be a string",
                            ))
                        })
                    };
                    let mime = field("mimeType")?;
                    if !matches!(
                        mime,
                        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
                    ) {
                        return Err(RpcError::from_rune(&RuneError::invalid_field(
                            format!("prompt[{index}].mimeType"),
                            "must be image/png, image/jpeg, image/gif, or image/webp",
                        )));
                    }
                    let data = field("data")?;
                    encoded_bytes = encoded_bytes.saturating_add(data.len());
                    if encoded_bytes > MAX_FRAME_BYTES {
                        return Err(RpcError::from_rune(&RuneError::too_large(
                            "prompt images",
                            encoded_bytes,
                            MAX_FRAME_BYTES,
                        )));
                    }
                    let size = base64_size(data).map_err(|err| RpcError::from_rune(&err))?;
                    let id = (prompt.data.len() as u64).saturating_add(1);
                    prompt.parts.push(ContentPart::Image {
                        image: ImageRef {
                            id,
                            media_type: mime.to_owned(),
                            encoded_bytes: size as u64,
                        },
                    });
                    prompt.data.insert(id, Arc::from(data));
                }
                Some(other) => {
                    return Err(RpcError::invalid_params(format!(
                        "this server does not accept `{other}` content in a prompt"
                    )));
                }
                None => {
                    return Err(RpcError::invalid_params(
                        "a prompt block must declare its type",
                    ));
                }
            }
        }
        if prompt.text.trim().is_empty() {
            if prompt.data.is_empty() {
                return Err(RpcError::from_rune(&RuneError::invalid_field(
                    "prompt",
                    "must contain some text",
                )));
            }
            "[Image attached]".clone_into(&mut prompt.text);
            prompt.shown.push(crate::session::text_block(&prompt.text));
            if prompt.attached.is_empty() {
                prompt.typed.clone_from(&prompt.text);
            }
        }
        Ok(prompt)
    }

    /// Replaces the secrets of the attached files, before the prompt is sent,
    /// recorded or shown. What the person typed is masked where it is recorded.
    pub fn mask_attached(&mut self, workspace: &Utf8Path) {
        for (index, name) in &self.attached {
            if let Some(ContentPart::Text { text }) = self.parts.get_mut(*index) {
                *text = rune_core::secrets::mask_attached(workspace, name, text);
            }
        }
        let mut whole = String::new();
        for part in &self.parts {
            if let ContentPart::Text { text } = part {
                append(&mut whole, text);
            }
        }
        if !self.attached.is_empty() && !whole.trim().is_empty() {
            self.text = whole;
        }
    }

    fn push_text(&mut self, text: &str) {
        append(&mut self.text, text);
        self.parts.push(ContentPart::Text {
            text: text.to_owned(),
        });
    }
}

/// Adds a block of a prompt to the text before it.
fn append(whole: &mut String, text: &str) {
    if !whole.is_empty() {
        whole.push_str("\n\n");
    }
    whole.push_str(text);
}

/// The images a session's prompts attached, kept for the life of the session.
///
/// An image stays in the conversation, and is sent with every request, until a
/// compaction removes the turn that holds it. Dropping it any earlier would
/// change bytes an earlier request already sent, which a provider's prompt
/// cache charges for again from that point on. The bytes live in memory only;
/// the session log keeps each prompt's text.
#[derive(Debug, Default)]
pub(crate) struct SessionImages {
    state: Mutex<ImageState>,
}

#[derive(Debug, Default)]
struct ImageState {
    /// Ids handed out so far.
    issued: u64,
    data: BTreeMap<u64, Arc<str>>,
}

impl SessionImages {
    /// Builds the user turn for `prompt`: `text` followed by its images, which
    /// take ids no other image of the session has.
    ///
    /// Images whose turns `history` no longer holds are released first. The
    /// prompt is refused when the images still held and its own would pass
    /// [`MAX_SESSION_IMAGE_BYTES`].
    pub fn adopt(
        &self,
        prompt: Prompt,
        text: String,
        history: &History,
    ) -> Result<Vec<ContentPart>> {
        self.adopt_within(prompt, text, history, MAX_SESSION_IMAGE_BYTES)
    }

    /// [`Self::adopt`] with the byte bound given.
    fn adopt_within(
        &self,
        prompt: Prompt,
        text: String,
        history: &History,
        cap: usize,
    ) -> Result<Vec<ContentPart>> {
        if prompt.data.is_empty() {
            return Ok(vec![ContentPart::Text { text }]);
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let held = image_ids(history.turns().iter().flat_map(|turn| &turn.parts));
        state.data.retain(|id, _| held.contains(id));
        let kept: usize = state.data.values().map(|data| data.len()).sum();
        let added: usize = prompt.data.values().map(|data| data.len()).sum();
        let total = kept.saturating_add(added);
        if total > cap {
            return Err(RuneError::too_large("session images", total, cap)
                .with_hint("start a new session, or compact this one to release earlier images"));
        }
        let mut parts = in_order(&prompt.text, prompt.parts, text);
        for part in &mut parts {
            let ContentPart::Image { image } = part else {
                continue;
            };
            let Some(data) = prompt.data.get(&image.id) else {
                continue;
            };
            state.issued = state.issued.saturating_add(1);
            image.id = state.issued;
            state.data.insert(image.id, Arc::clone(data));
        }
        Ok(parts)
    }

    /// Takes in an image a tool returned and gives the part that follows the
    /// tool's result. The oldest images make room for it.
    pub fn attach(&self, image: &rune_tools::contract::ToolImage) -> ContentPart {
        let encoded = rune_tools::contract::base64_encode(&image.bytes);
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut held: usize = state.data.values().map(|data| data.len()).sum();
        while held.saturating_add(encoded.len()) > MAX_SESSION_IMAGE_BYTES {
            let Some((_, oldest)) = state.data.pop_first() else {
                break;
            };
            held = held.saturating_sub(oldest.len());
        }
        state.issued = state.issued.saturating_add(1);
        let id = state.issued;
        state.data.insert(id, Arc::from(encoded));
        ContentPart::Image {
            image: ImageRef {
                id,
                media_type: image.media_type.to_owned(),
                encoded_bytes: image.bytes.len() as u64,
            },
        }
    }

    /// Supplies the bytes of every image the request holds.
    ///
    /// An image the session holds no bytes for, as a conversation carried over
    /// from elsewhere can, becomes a line saying so rather than a reference the
    /// provider cannot resolve.
    pub fn hydrate(&self, plan: &mut RequestPlan) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for message in &mut plan.messages {
            for part in &mut message.parts {
                let ContentPart::Image { image } = part else {
                    continue;
                };
                match state.data.get(&image.id) {
                    Some(data) => {
                        plan.image_data.insert(image.id, Arc::clone(data));
                    }
                    None if !plan.image_data.contains_key(&image.id) => {
                        *part = ContentPart::Text {
                            text: format!("[image {} is no longer available]", image.id),
                        };
                    }
                    None => {}
                }
            }
        }
    }

    /// Encoded bytes held, for tests.
    #[cfg(test)]
    fn held_bytes(&self) -> usize {
        self.state
            .lock()
            .map(|state| state.data.values().map(|data| data.len()).sum())
            .unwrap_or_default()
    }
}

/// The turn for a prompt whose blocks are `parts`, read as `raw`, now that
/// the text the model reads is `text`.
///
/// The client's order of text and images is kept, since a prompt can say
/// "compare this one with that one". A note put before the prompt, such as the
/// plan mode note, goes first. When the text itself changed, as a custom
/// command's expansion changes it, the new text replaces the prompt's text
/// blocks and the images follow it in their order.
fn in_order(raw: &str, parts: Vec<ContentPart>, text: String) -> Vec<ContentPart> {
    let has_text = parts
        .iter()
        .any(|part| matches!(part, ContentPart::Text { .. }));
    if text == raw && has_text {
        return parts;
    }
    if has_text && let Some(note) = text.strip_suffix(raw) {
        let mut turn = vec![ContentPart::Text {
            text: note.trim_end().to_owned(),
        }];
        turn.extend(parts);
        return turn;
    }
    let mut turn = vec![ContentPart::Text { text }];
    turn.extend(
        parts
            .into_iter()
            .filter(|part| matches!(part, ContentPart::Image { .. })),
    );
    turn
}

/// The ids of the images among `parts`.
fn image_ids<'a>(parts: impl Iterator<Item = &'a ContentPart>) -> BTreeSet<u64> {
    parts
        .filter_map(|part| match part {
            ContentPart::Image { image } => Some(image.id),
            _ => None,
        })
        .collect()
}

/// Validate canonical, padded standard base64 without a decoding allocation.
fn base64_size(data: &str) -> Result<usize> {
    let invalid = || {
        RuneError::invalid_field(
            "image.data",
            "must be nonempty standard base64 with valid padding",
        )
    };
    if data.is_empty() || !data.len().is_multiple_of(4) {
        return Err(invalid());
    }
    let padding = data.bytes().rev().take_while(|byte| *byte == b'=').count();
    if padding > 2 {
        return Err(invalid());
    }
    let mut last = 0;
    for byte in data.bytes().take(data.len().saturating_sub(padding)) {
        last = match byte {
            b'A'..=b'Z' => byte.saturating_sub(b'A'),
            b'a'..=b'z' => byte.saturating_sub(b'a').saturating_add(26),
            b'0'..=b'9' => byte.saturating_sub(b'0').saturating_add(52),
            b'+' => 62,
            b'/' => 63,
            _ => return Err(invalid()),
        };
    }
    if (padding == 1 && last & 3 != 0) || (padding == 2 && last & 15 != 0) {
        return Err(invalid());
    }
    Ok((data.len() / 4).saturating_mul(3).saturating_sub(padding))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune_net::chat_completions::ChatCompletions;
    use rune_net::stream::StreamReducer;
    use serde_json::json;

    struct NoImages;

    impl Provider for NoImages {
        fn name(&self) -> &'static str {
            "no_images_fixture"
        }
        fn request_path(&self) -> &'static str {
            "/unsupported"
        }
        fn build_request(&self, _plan: &RequestPlan) -> Result<Value> {
            panic!("must reject before serialization")
        }
        fn reducer(&self) -> Box<dyn StreamReducer> {
            ChatCompletions.reducer()
        }
    }

    #[test]
    fn an_unsupported_dialect_returns_a_named_error_before_reading_payloads() {
        let provider = NoImages;
        assert!(!provider.capabilities().images);
        let error = Prompt::parse(
            &json!({"prompt": [{"type": "text", "text": "valid"}, {"type": "image"}]}),
            &provider,
        )
        .err()
        .expect("unsupported");
        assert_eq!(error.data.expect("named error")["code"], "unsupported");
        assert!(error.message.contains("no_images_fixture"));
        assert!(error.message.contains("images"));
    }

    #[test]
    fn base64_validation_checks_alphabet_padding_and_trailing_bits() {
        for (data, size) in [
            ("AA==", 1),
            ("AAA=", 2),
            ("AAAA", 3),
            ("/w==", 1),
            ("//8=", 2),
        ] {
            assert_eq!(base64_size(data).expect("valid base64"), size);
        }
        for data in [
            "", "A", "AA", "AAA", "====", "A===", "AA=A", "AA==AA==", "A!==", "AB==", "AAB=",
            "AA\n=", "__8=", "é==",
        ] {
            assert!(base64_size(data).is_err(), "{data}");
        }
    }

    #[test]
    fn count_and_aggregate_encoded_bytes_are_bounded() {
        let image = json!({"type": "image", "mimeType": "image/png", "data": "AA=="});
        assert!(
            Prompt::parse(
                &json!({"prompt": vec![image.clone(); MAX_IMAGES]}),
                &ChatCompletions
            )
            .is_ok()
        );
        let error = Prompt::parse(
            &json!({"prompt": vec![image; MAX_IMAGES + 1]}),
            &ChatCompletions,
        )
        .err()
        .expect("count cap");
        assert_eq!(error.data.expect("code")["code"], "invalid_field");
        let image = json!({"type": "image", "mimeType": "image/png", "data": "A".repeat(MAX_FRAME_BYTES / 2 + 4)});
        let error = Prompt::parse(&json!({"prompt": [image.clone(), image]}), &ChatCompletions)
            .err()
            .expect("aggregate cap");
        assert_eq!(error.data.expect("code")["code"], "too_large");
    }

    fn image_prompt(text: &str, images: &[&str]) -> Prompt {
        let mut blocks = vec![json!({"type": "text", "text": text})];
        blocks.extend(
            images
                .iter()
                .map(|data| json!({"type": "image", "mimeType": "image/png", "data": data})),
        );
        Prompt::parse(&json!({ "prompt": blocks }), &ChatCompletions).expect("image prompt")
    }

    fn images_of(parts: &[ContentPart]) -> Vec<u64> {
        parts
            .iter()
            .filter_map(|part| match part {
                ContentPart::Image { image } => Some(image.id),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn images_stay_in_the_conversation_with_ids_unique_to_the_session() {
        let images = SessionImages::default();
        let mut history = History::new();
        let first = images
            .adopt(
                image_prompt("one", &["AA==", "AAA="]),
                "one".to_owned(),
                &history,
            )
            .expect("first prompt");
        assert_eq!(
            first[0],
            ContentPart::Text {
                text: "one".to_owned()
            }
        );
        assert_eq!(images_of(&first), vec![1, 2]);
        history.push_user_parts(first);
        history.push_assistant(vec![ContentPart::Text {
            text: "seen".to_owned(),
        }]);
        let second = images
            .adopt(image_prompt("two", &["AAAA"]), "two".to_owned(), &history)
            .expect("second prompt");
        assert_eq!(images_of(&second), vec![3]);
        history.push_user_parts(second);

        // Every request carries every image the conversation still holds.
        let mut plan = RequestPlan::new("selected");
        plan.messages = history.to_messages();
        images.hydrate(&mut plan);
        assert_eq!(
            plan.image_data.keys().copied().collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert_eq!(plan.image_data[&2].as_ref(), "AAA=");
        assert_eq!(images_of(&plan.messages[0].parts), vec![1, 2]);
    }

    #[test]
    fn the_turn_keeps_the_clients_order_and_adds_notes_and_expansions_as_text() {
        let image = |id| ContentPart::Image {
            image: ImageRef {
                id,
                media_type: "image/png".to_owned(),
                encoded_bytes: 3,
            },
        };
        let text = |text: &str| ContentPart::Text {
            text: text.to_owned(),
        };
        let blocks = vec![image(1), text("compare"), image(2)];
        assert_eq!(
            in_order("compare", blocks.clone(), "compare".to_owned()),
            blocks
        );
        assert_eq!(
            in_order("compare", blocks.clone(), "NOTE\n\ncompare".to_owned()),
            vec![text("NOTE"), image(1), text("compare"), image(2)]
        );
        assert_eq!(
            in_order(
                "/review",
                vec![text("/review"), image(1)],
                "expanded".to_owned()
            ),
            vec![text("expanded"), image(1)]
        );
        assert_eq!(
            in_order(
                "[Image attached]",
                vec![image(1)],
                "[Image attached]".to_owned()
            ),
            vec![text("[Image attached]"), image(1)]
        );
    }

    #[test]
    fn images_a_compaction_removed_are_released() {
        let images = SessionImages::default();
        let mut history = History::new();
        let parts = images
            .adopt(image_prompt("one", &["AAAA"]), "one".to_owned(), &history)
            .expect("first prompt");
        history.push_user_parts(parts);
        assert_eq!(images.held_bytes(), 4);
        // A conversation that no longer holds the turn, as after a compaction.
        let compacted = History::new();
        images
            .adopt(image_prompt("two", &["AA=="]), "two".to_owned(), &compacted)
            .expect("second prompt");
        assert_eq!(images.held_bytes(), 4, "only the new image is held");
    }

    #[test]
    fn a_prompt_that_would_hold_too_many_image_bytes_is_refused_whole() {
        let images = SessionImages::default();
        let mut history = History::new();
        let parts = images
            .adopt_within(
                image_prompt("one", &["AAAA"]),
                "one".to_owned(),
                &history,
                8,
            )
            .expect("within the bound");
        history.push_user_parts(parts);
        let error = images
            .adopt_within(
                image_prompt("two", &["AAAA", "AAAA"]),
                "two".to_owned(),
                &history,
                8,
            )
            .expect_err("over the bound");
        assert_eq!(error.code(), rune_core::error::ErrorCode::TooLarge);
        assert!(error.to_string().contains("session images"), "{error}");
        assert_eq!(
            images.held_bytes(),
            4,
            "nothing of the refused prompt is kept"
        );
        let text_only = images
            .adopt_within(image_prompt("three", &[]), "three".to_owned(), &history, 8)
            .expect("text needs no room");
        assert_eq!(text_only.len(), 1);
    }

    #[test]
    fn an_image_without_bytes_becomes_a_line_rather_than_a_dangling_reference() {
        let images = SessionImages::default();
        let mut plan = RequestPlan::new("selected");
        plan.messages.push(Message::user_parts(vec![
            ContentPart::Text {
                text: "look".to_owned(),
            },
            ContentPart::Image {
                image: ImageRef {
                    id: 9,
                    media_type: "image/png".to_owned(),
                    encoded_bytes: 3,
                },
            },
        ]));
        images.hydrate(&mut plan);
        assert_eq!(
            plan.messages[0].parts[1],
            ContentPart::Text {
                text: "[image 9 is no longer available]".to_owned()
            }
        );
        let body = ChatCompletions
            .build_request(&plan)
            .expect("a body")
            .to_string();
        assert!(!body.contains("image-ref:"), "{body}");
    }
}

//! The model catalog.
//!
//! What a model can do determines what a request may contain: whether an image
//! can be attached, whether a reasoning effort is accepted, and how much input
//! fits. Capability is reported as unknown when the model is not in a loaded
//! catalog, and unknown is treated as the conservative answer rather than as
//! permission.

use rune_core::config::Effort;
use serde::{Deserialize, Serialize};

/// What a model supports.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub struct Capabilities {
    /// The model accepts function tools.
    pub tools: bool,
    /// The model accepts images natively.
    pub vision: bool,
    /// The model accepts file input.
    pub file_input: bool,
    /// The model accepts a reasoning effort.
    pub reasoning: bool,
    /// The model supports a fast mode.
    pub fast_mode: bool,
    /// The endpoint reports prompt cache usage.
    pub cache_reporting: bool,
}

impl Capabilities {
    /// The answer used for a model that is not in a loaded catalog.
    ///
    /// Everything that changes request shape is false, because assuming a
    /// capability a model lacks produces a rejected request.
    #[must_use]
    pub const fn unknown() -> Self {
        Self {
            tools: true,
            vision: false,
            file_input: false,
            reasoning: false,
            fast_mode: false,
            cache_reporting: false,
        }
    }

    /// Returns true when an image can be sent inline rather than described.
    #[must_use]
    pub const fn native_vision(self) -> bool {
        self.vision && self.file_input
    }
}

/// One entry in the catalog.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct ModelMetadata {
    /// Identifier sent to the endpoint.
    pub id: String,
    /// Name shown in a picker. Falls back to the identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Input capacity, when the catalog reports one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// Field or fallback that supplied an imported Ollama context window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_source: Option<String>,
    /// Output ceiling, when the catalog reports one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    /// Published prices, when a catalog lists them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prices: Option<crate::models_dev::Prices>,
    /// Whether the endpoint itself says so, which is what it asks for.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub prices_listed: bool,
    /// Reasoning efforts the model accepts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasoning_efforts: Vec<String>,
    /// What the model supports.
    #[serde(default = "Capabilities::unknown")]
    pub capabilities: Capabilities,
}

impl ModelMetadata {
    /// Builds an entry with capabilities that change nothing about a request.
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            display_name: None,
            context_window: None,
            context_source: None,
            max_output_tokens: None,
            prices: None,
            prices_listed: false,
            reasoning_efforts: Vec::new(),
            capabilities: Capabilities::unknown(),
        }
    }

    /// Returns the name to show for this model.
    #[must_use]
    pub fn label(&self) -> &str {
        self.display_name.as_deref().unwrap_or(&self.id)
    }

    /// Returns true when the given effort is accepted.
    #[must_use]
    pub fn accepts_effort(&self, effort: Effort) -> bool {
        if !self.capabilities.reasoning {
            return false;
        }
        if effort == Effort::Auto {
            return true;
        }
        self.reasoning_efforts.is_empty()
            || self
                .reasoning_efforts
                .iter()
                .any(|name| name == effort.as_str())
    }

    /// Returns the effort to request, downgrading one the model does not accept.
    ///
    /// A model without reasoning support receives no effort at all, and a model
    /// that lists efforts receives the nearest one it does support rather than
    /// an error.
    #[must_use]
    pub fn resolve_effort(&self, requested: Effort) -> Option<Effort> {
        if requested == Effort::Auto || !self.capabilities.reasoning {
            return None;
        }
        if self.accepts_effort(requested) {
            return Some(requested);
        }
        // Pick the largest listed effort not exceeding the request.
        let order = [
            Effort::None,
            Effort::Minimal,
            Effort::Low,
            Effort::Medium,
            Effort::High,
            Effort::Xhigh,
            Effort::Max,
        ];
        let target = order.iter().position(|candidate| *candidate == requested)?;
        order
            .iter()
            .take(target.saturating_add(1))
            .rev()
            .find(|candidate| self.accepts_effort(**candidate))
            .copied()
    }

    /// Returns the input capacity, falling back to a conservative default.
    #[must_use]
    pub fn usable_context(&self) -> u64 {
        self.context_window.unwrap_or(DEFAULT_CONTEXT_WINDOW)
    }
}

/// Input capacity assumed when a catalog does not report one.
///
/// Re-exported from the configuration crate so the number a report prints and
/// the number a session budgets against cannot drift apart.
pub use rune_core::config::DEFAULT_CONTEXT_WINDOW;

/// A loaded catalog for one provider.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Catalog {
    /// Provider the catalog describes.
    pub provider: String,
    /// Explicit endpoint used to import a local Ollama catalog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// Entries, in the order the endpoint reported them.
    pub models: Vec<ModelMetadata>,
    /// Whether the entries came from the endpoint or a compiled fallback.
    pub source: CatalogSource,
}

/// Where a catalog came from.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogSource {
    /// Fetched from the endpoint.
    #[default]
    Endpoint,
    /// The endpoint could not be reached, so a local table was used.
    LocalFallback,
    /// Derived from the models configured for a named connection.
    Configured,
}

impl Catalog {
    /// Builds an empty catalog.
    #[must_use]
    pub fn new(provider: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            endpoint: None,
            models: Vec::new(),
            source: CatalogSource::Endpoint,
        }
    }

    /// Looks up a model by exact identifier.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&ModelMetadata> {
        self.models.iter().find(|model| model.id == id)
    }

    /// Returns the metadata for a model, or a conservative placeholder.
    ///
    /// A model the catalog does not describe is still usable: the user may know
    /// about a model released after this build. It is treated as having only
    /// the capabilities that cannot break a request.
    #[must_use]
    pub fn metadata_or_default(&self, id: &str) -> ModelMetadata {
        self.get(id)
            .cloned()
            .unwrap_or_else(|| ModelMetadata::new(id))
    }

    /// Resolves a partial identifier to the entries it matches.
    ///
    /// Used by a picker, where an unambiguous prefix is a convenience and an
    /// ambiguous one must be reported rather than guessed.
    #[must_use]
    pub fn resolve(&self, query: &str) -> Vec<&ModelMetadata> {
        let query = query.trim().to_ascii_lowercase();
        if query.is_empty() {
            return Vec::new();
        }
        if let Some(exact) = self.models.iter().find(|model| model.id == query) {
            return vec![exact];
        }
        self.models
            .iter()
            .filter(|model| {
                let id = model.id.to_ascii_lowercase();
                let label = model.label().to_ascii_lowercase();
                id.contains(&query) || label.contains(&query)
            })
            .collect()
    }

    /// Returns the catalog as the value printed by `models --json`.
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        // Through the text, as they are saved: another way to write a model would take four
        // kilobytes of the program.
        let models = serde_json::to_string(&self.models)
            .and_then(|text| serde_json::from_str(&text))
            .unwrap_or_default();
        let mut value = serde_json::json!({
            "provider": self.provider,
            "source": self.source,
        });
        value["models"] = models;
        if let Some(endpoint) = &self.endpoint {
            value["endpoint"] = serde_json::Value::String(endpoint.clone());
        }
        value
    }
}

/// Result of resolving a model name a user typed.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ModelChoice {
    /// Exactly one model matched.
    One(String),
    /// Several matched, so the caller must disambiguate.
    Ambiguous(Vec<String>),
    /// Nothing matched.
    None,
}

impl Catalog {
    /// Resolves a user-provided model name.
    #[must_use]
    pub fn choose(&self, query: &str) -> ModelChoice {
        // An exact identifier always wins, including one the catalog lacks.
        if self.get(query).is_some() {
            return ModelChoice::One(query.to_owned());
        }
        let matches = self.resolve(query);
        match matches.len() {
            0 => {
                // A well-formed identifier is accepted even when unknown, so a
                // model released after this build remains usable.
                if looks_like_model_id(query) {
                    ModelChoice::One(query.to_owned())
                } else {
                    ModelChoice::None
                }
            }
            1 => matches.first().map_or(ModelChoice::None, |model| {
                ModelChoice::One(model.id.clone())
            }),
            _ => {
                let mut ids: Vec<String> = matches
                    .iter()
                    .map(|model| model.id.clone())
                    .take(10)
                    .collect();
                ids.sort_unstable();
                ModelChoice::Ambiguous(ids)
            }
        }
    }
}

/// Returns true when a string is plausibly an endpoint model identifier.
///
/// Accepts the letters, digits, and separators that appear in real identifiers,
/// including an optional nonempty `:tag` suffix, and rejects anything with
/// whitespace or a shell metacharacter. A key is not one either: it would be sent as
/// the name of a model, and written down as that.
#[must_use]
pub fn looks_like_model_id(value: &str) -> bool {
    let value = value.trim();
    if value.is_empty() || value.len() > 256 || rune_core::secrets::holds_key(value) {
        return false;
    }
    let clean_segment = |segment: &str| {
        !segment.is_empty()
            && segment
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    };
    let name = if let Some((name, tag)) = value.split_once(':') {
        if !clean_segment(tag) {
            return false;
        }
        name
    } else {
        value
    };
    name.split('/').all(clean_segment)
}

/// Builds the catalog for a named connection from its declared model list.
///
/// A named endpoint does not expose a catalog, so the models it may serve are
/// exactly the ones the connection declares.
#[must_use]
pub fn from_configured_models(
    provider: &str,
    models: &rune_core::SortedMap<String, serde_json::Value>,
) -> Catalog {
    let mut catalog = Catalog::new(provider);
    catalog.source = CatalogSource::Configured;
    for (id, metadata) in models {
        let mut entry = ModelMetadata::new(id);
        if let Some(window) = metadata
            .get("context_window")
            .and_then(serde_json::Value::as_u64)
        {
            entry.context_window = Some(window);
        }
        if let Some(max) = metadata
            .get("max_output_tokens")
            .and_then(serde_json::Value::as_u64)
        {
            entry.max_output_tokens = Some(max);
        }
        if let Some(tools) = metadata
            .get("supports_tool_use")
            .and_then(serde_json::Value::as_bool)
        {
            entry.capabilities.tools = tools;
        }
        if let Some(vision) = metadata
            .get("supports_vision")
            .and_then(serde_json::Value::as_bool)
        {
            entry.capabilities.vision = vision;
            entry.capabilities.file_input = vision;
        }
        catalog.models.push(entry);
    }
    catalog
}

/// Builds a catalog from an endpoint's model listing.
///
/// The OpenAI-shaped listing, which the compatible-server ecosystem shares, is
/// an object with a `data` array whose entries carry an `id`. Only the
/// identifier is taken: the rest of an entry is vendor decoration, and reading
/// a capability out of it that the vendor did not state would be a guess
/// presented as a fact. An entry without an identifier is skipped rather than
/// listed as an empty name.
#[must_use]
pub fn from_endpoint_listing(provider: &str, body: &str) -> Option<Catalog> {
    let parsed: serde_json::Value = serde_json::from_str(body).ok()?;
    let on_a_plan = crate::chatgpt::is_plan(provider);
    let entries = parsed
        .get("data")
        .filter(|_| !on_a_plan)
        .or_else(|| parsed.get("models"))
        .and_then(serde_json::Value::as_array)?;

    let mut catalog = Catalog::new(provider);
    catalog.source = CatalogSource::Endpoint;
    let unit = unit_of_prices(provider, entries);
    for entry in entries {
        let native_gemini = matches!(rune_core::config::account_of(provider), "gemini" | "google");
        if native_gemini
            && entry
                .get("supportedGenerationMethods")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|methods| !methods.iter().any(|method| method == "generateContent"))
        {
            continue;
        }
        // A plan's list also names models that are not meant to be offered.
        if on_a_plan && entry.get("visibility").is_none_or(|shown| shown != "list") {
            continue;
        }
        let id = entry
            .get(if on_a_plan { "slug" } else { "id" })
            .or_else(|| entry.get("name"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .trim();
        if id.is_empty() {
            continue;
        }
        let id = if native_gemini {
            id.strip_prefix("models/").unwrap_or(id)
        } else {
            id
        };
        let mut model = ModelMetadata::new(id);
        // An endpoint that states a capacity is believed. Discarding it left
        // every session budgeting against a compiled default, which understates
        // a large model so badly that a million-token model reported as nearly
        // full before anything had been said.
        // A server of the user's own may load a model with a smaller window than
        // the model was trained for, and that is the one that counts, so what says
        // it by name comes first: a llama.cpp router gave the trained length as
        // `context_length` beside it. A field for the trained length alone is not
        // read: it would let a conversation outgrow what is loaded.
        model.context_window = entry
            .get("meta")
            .and_then(|meta| number(meta, &["n_ctx"]))
            .or_else(|| {
                number(
                    entry,
                    &[
                        "loaded_context_length",
                        "context_window",
                        "context_length",
                        "context",
                        "max_input_tokens",
                        "max_model_len",
                    ],
                )
            });
        model.max_output_tokens =
            number(entry, &["max_output_tokens", "max_tokens", "output_tokens"]);
        model.display_name = entry
            .get("display_name")
            .or_else(|| entry.get("name"))
            .and_then(serde_json::Value::as_str)
            .filter(|name| *name != id)
            .map(str::to_owned);
        if states_no_tools(entry) {
            model.capabilities.tools = false;
        }
        if !on_a_plan {
            model.prices = listed_prices(entry, unit);
            model.prices_listed = model.prices.is_some();
        }
        if native_gemini {
            model.context_window = number(entry, &["inputTokenLimit"]).or(model.context_window);
            model.max_output_tokens =
                number(entry, &["outputTokenLimit"]).or(model.max_output_tokens);
            model.display_name = entry
                .get("displayName")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .or(model.display_name);
        }
        catalog.models.push(model);
    }
    Some(catalog)
}

/// More than one token of any model costs, in dollars. A list with such a number in it
/// writes the price of a million.
const TOO_MUCH_FOR_A_TOKEN: f64 = 0.001;

/// Reads a price beside a listed model, as a number or as text.
fn dollars(entry: &serde_json::Value, key: &str) -> Option<f64> {
    let value = entry.get("pricing")?.get(key)?;
    match value.as_str() {
        Some(text) => text.trim().parse().ok(),
        None => value.as_f64(),
    }
}

/// What turns a listed price into that of a million tokens, by which the rest of the
/// program counts. Some gateways write the price of one token, some that of a million
/// under the same names, and none says which. `None` when a list looks like both.
fn unit_of_prices(provider: &str, entries: &[serde_json::Value]) -> Option<f64> {
    const OF_A_TOKEN: f64 = 1e6;
    const OF_A_MILLION: f64 = 1.0;
    if rune_core::config::account_of(provider) == "openrouter" {
        return Some(OF_A_TOKEN);
    }
    let prices: Vec<f64> = entries
        .iter()
        .flat_map(|entry| [dollars(entry, "prompt"), dollars(entry, "completion")])
        .flatten()
        .filter(|dollars| *dollars > 0.0)
        .collect();
    let high = |dollars: &&f64| **dollars >= TOO_MUCH_FOR_A_TOKEN;
    match prices.iter().filter(high).count() {
        0 => Some(OF_A_TOKEN),
        all if all == prices.len() => Some(OF_A_MILLION),
        _ => None,
    }
}

/// Reads what a gateway says its model costs. A price that depends on the request is given
/// as a negative number and is none, and so is one that no model has.
fn listed_prices(
    entry: &serde_json::Value,
    unit: Option<f64>,
) -> Option<crate::models_dev::Prices> {
    let unit = unit?;
    let price = |key: &str| {
        let million = dollars(entry, key)? * unit;
        crate::models_dev::micros(million).filter(|_| million < TOO_MUCH_FOR_A_TOKEN * 1e6)
    };
    Some(crate::models_dev::Prices {
        input: price("prompt")?,
        output: price("completion")?,
        cache_read: price("input_cache_read"),
        cache_write: price("input_cache_write"),
        ..crate::models_dev::Prices::default()
    })
}

/// Returns whether a listing entry says its model cannot call tools.
///
/// Reads only what the gateways that describe their models state: a list of
/// request parameters without `tools`, a tool capability set to false, or a
/// kind of model that does not answer in text. An entry that says nothing is
/// not one of them.
fn states_no_tools(entry: &serde_json::Value) -> bool {
    use serde_json::Value;

    let parameters = entry.get("supported_parameters").and_then(Value::as_array);
    if parameters.is_some_and(|list| !list.iter().any(|name| name == "tools")) {
        return true;
    }
    let capabilities = entry.get("capabilities");
    let stated = [
        capabilities.and_then(|value| value.get("function_calling")),
        capabilities.and_then(|value| value.get("tools")),
        capabilities
            .and_then(|value| value.get("tools"))
            .and_then(|value| value.get("supported")),
    ];
    if stated
        .into_iter()
        .flatten()
        .any(|value| value == &Value::Bool(false))
    {
        return true;
    }
    entry
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| {
            matches!(
                kind,
                "embedding"
                    | "image"
                    | "realtime"
                    | "reranking"
                    | "speech"
                    | "transcription"
                    | "video"
            )
        })
}

/// Reads the first present numeric field among `keys`.
///
/// A provider is free to name its capacity field, so the shapes seen in the
/// wild are all accepted rather than only the one this program would have
/// chosen. A value of zero is treated as absent, because a window of nothing
/// would make every request look oversized.
fn number(entry: &serde_json::Value, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .find_map(|key| entry.get(*key).and_then(serde_json::Value::as_u64))
        .filter(|value| *value > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plan_offers_the_models_marked_for_it_in_the_order_given() {
        let body = r#"{"models":[
            {"slug":"b","display_name":"Model B","visibility":"list"},
            {"slug":"hidden","display_name":"Hidden","visibility":"hide"},
            {"slug":"unmarked","display_name":"Unmarked"},
            {"slug":"a","display_name":"Model A","visibility":"list"}
        ]}"#;
        let catalog = from_endpoint_listing("chatgpt", body).expect("a list");
        let shown: Vec<(&str, &str)> = catalog
            .models
            .iter()
            .map(|model| (model.id.as_str(), model.label()))
            .collect();
        assert_eq!(shown, [("b", "Model B"), ("a", "Model A")]);
    }

    #[test]
    fn a_price_beside_a_model_is_read_and_one_that_varies_is_not() {
        let body = r#"{"data":[
            {"id":"a/new","pricing":{"prompt":"0.000003","completion":"0.000015",
             "input_cache_read":"0.0000003"}},
            {"id":"a/free","pricing":{"prompt":"0","completion":"0"}},
            {"id":"a/router","pricing":{"prompt":"-1","completion":"-1"}},
            {"id":"a/odd","pricing":{"prompt":"soon"}},
            {"id":"a/none"}
        ]}"#;
        let catalog = from_endpoint_listing("openrouter", body).expect("a list");
        let prices = |id: &str| catalog.get(id).expect("listed").prices;
        let new = prices("a/new").expect("a price");
        assert_eq!((new.input, new.output), (3_000_000, 15_000_000));
        assert_eq!((new.cache_read, new.cache_write), (Some(300_000), None));
        assert_eq!(
            prices("a/free").map(|free| (free.input, free.output)),
            Some((0, 0))
        );
        for id in ["a/router", "a/odd", "a/none"] {
            assert_eq!(prices(id), None, "{id}");
        }
    }

    /// The names are the same and the numbers differ by a million.
    #[test]
    fn a_price_is_read_in_the_unit_its_list_uses_or_not_at_all() {
        let read = |provider: &str, prices: &[&str]| {
            let entries: Vec<String> = prices
                .iter()
                .enumerate()
                .map(|(at, pricing)| format!(r#"{{"id":"m{at}","pricing":{pricing}}}"#))
                .collect();
            let body = format!(r#"{{"data":[{}]}}"#, entries.join(","));
            let catalog = from_endpoint_listing(provider, &body).expect("a list");
            (0..prices.len())
                .map(|at| {
                    let prices = catalog.get(&format!("m{at}")).expect("listed").prices;
                    prices.map(|prices| (prices.input, prices.output))
                })
                .collect::<Vec<_>>()
        };
        // As https://llm.chutes.ai/v1/models wrote it on 2026-12-27.
        let million = r#"{"prompt":0.04,"completion":0.146,"input_cache_read":0.0108}"#;
        let free = r#"{"prompt":0,"completion":0}"#;
        assert_eq!(
            read("chutes", &[million, free]),
            [Some((40_000, 146_000)), Some((0, 0))]
        );
        let token = r#"{"prompt":"0.0000002","completion":"0.0000008"}"#;
        assert_eq!(read("house", &[token]), [Some((200_000, 800_000))]);
        // A list that looks like both is not believed, and neither is a price that no
        // model has.
        assert_eq!(read("house", &[million, token]), [None, None]);
        assert_eq!(
            read("openrouter", &[million, token]),
            [None, Some((200_000, 800_000))]
        );
        let odd = r#"{"prompt":2.0,"completion":146000.0}"#;
        assert_eq!(read("house", &[million, odd])[1], None);
    }

    #[test]
    fn a_servers_loaded_window_is_read_and_its_trained_length_is_not() {
        for (entry, window) in [
            (r#"{"id":"m","max_model_len":32768}"#, Some(32_768)),
            (
                r#"{"id":"m","meta":{"n_ctx":8192,"n_ctx_train":131072}}"#,
                Some(8_192),
            ),
            (r#"{"id":"m","meta":{"n_ctx_train":131072}}"#, None),
            (
                r#"{"id":"m","context_length":131072,"meta":{"n_ctx":8192,"n_ctx_train":131072}}"#,
                Some(8192),
            ),
            (r#"{"id":"m","meta":null}"#, None),
            (
                r#"{"id":"m","loaded_context_length":4096,"max_context_length":131072}"#,
                Some(4_096),
            ),
            (r#"{"id":"m","max_context_length":131072}"#, None),
        ] {
            let body = format!(r#"{{"data":[{entry}]}}"#);
            let catalog = from_endpoint_listing("chat_completions", &body).expect("a listing");
            assert_eq!(catalog.models[0].context_window, window, "{entry}");
        }
    }

    #[test]
    fn native_gemini_listing_keeps_reported_windows_and_generation_models() {
        let body = serde_json::json!({"models": [
            {"name": "models/gemini-fixture", "displayName": "Gemini Fixture", "inputTokenLimit": 1_000_000, "outputTokenLimit": 8192, "supportedGenerationMethods": ["generateContent", "countTokens"]},
            {"name": "models/embedding-fixture", "supportedGenerationMethods": ["embedContent"]}
        ]}).to_string();
        let catalog = from_endpoint_listing("gemini", &body).expect("catalog");
        assert_eq!(catalog.models.len(), 1);
        let model = catalog.get("gemini-fixture").expect("generation model");
        assert_eq!(model.display_name.as_deref(), Some("Gemini Fixture"));
        assert_eq!(model.context_window, Some(1_000_000));
        assert_eq!(model.max_output_tokens, Some(8192));
    }

    fn catalog_with(entries: Vec<ModelMetadata>) -> Catalog {
        Catalog {
            provider: "test".to_owned(),
            endpoint: None,
            models: entries,
            source: CatalogSource::Endpoint,
        }
    }

    fn capable() -> ModelMetadata {
        ModelMetadata {
            id: "vendor/full".to_owned(),
            display_name: Some("Full".to_owned()),
            context_window: Some(200_000),
            context_source: None,
            max_output_tokens: Some(8192),
            prices: None,
            prices_listed: false,
            reasoning_efforts: vec!["low".to_owned(), "medium".to_owned(), "high".to_owned()],
            capabilities: Capabilities {
                tools: true,
                vision: true,
                file_input: true,
                reasoning: true,
                fast_mode: true,
                cache_reporting: true,
            },
        }
    }

    #[test]
    fn an_endpoint_listing_becomes_a_catalog() {
        let body = r#"{"object":"list","data":[
            {"id":"alpha","object":"model","owned_by":"vendor"},
            {"id":"beta","object":"model","owned_by":"vendor"}
        ]}"#;
        let catalog = from_endpoint_listing("zen", body).expect("parsed");
        assert_eq!(catalog.provider, "zen");
        assert_eq!(catalog.source, CatalogSource::Endpoint);
        assert_eq!(
            catalog
                .models
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha", "beta"]
        );
    }

    #[test]
    fn an_entry_without_an_identifier_is_skipped() {
        // A nameless entry would be listed as a blank model, which a user
        // cannot select and which would be sent as an empty identifier.
        let body = r#"{"data":[{"id":"real"},{"object":"model"},{"id":"  "}]}"#;
        let catalog = from_endpoint_listing("p", body).expect("parsed");
        assert_eq!(
            catalog
                .models
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            vec!["real"]
        );
    }

    #[test]
    fn a_listing_under_models_is_also_read() {
        // Some compatible servers name the array `models` rather than `data`.
        let body = r#"{"models":[{"name":"gamma"}]}"#;
        let catalog = from_endpoint_listing("p", body).expect("parsed");
        assert_eq!(catalog.models.len(), 1);
        assert_eq!(catalog.models[0].id, "gamma");
    }

    #[test]
    fn an_unrecognized_body_is_not_a_catalog() {
        // A failure and an empty list are different answers, so a body that is
        // not a listing returns nothing rather than an empty catalog.
        assert!(from_endpoint_listing("p", "<html>error</html>").is_none());
        assert!(from_endpoint_listing("p", "{}").is_none());
        assert!(from_endpoint_listing("p", "").is_none());
    }

    #[test]
    fn a_reported_context_window_is_kept() {
        // The figure is what a session budgets against. Reading the identifier
        // and dropping everything beside it left every session against the
        // compiled default, so a model that serves a million tokens looked as
        // though it held a hundred and twenty-eight thousand.
        let body = r#"{"data":[
            {"id":"big","context_window":1000000},
            {"id":"small","context_window":200000}
        ]}"#;
        let catalog = from_endpoint_listing("p", body).expect("parsed");
        assert_eq!(catalog.models[0].context_window, Some(1_000_000));
        assert_eq!(catalog.models[1].context_window, Some(200_000));
    }

    #[test]
    fn the_capacity_field_is_read_under_any_of_its_usual_names() {
        // Providers disagree about the key, so the shapes seen in the wild are
        // all accepted rather than only the one this program would have picked.
        for body in [
            r#"{"data":[{"id":"m","context_window":4096}]}"#,
            r#"{"data":[{"id":"m","context_length":4096}]}"#,
            r#"{"data":[{"id":"m","context":4096}]}"#,
            r#"{"data":[{"id":"m","max_input_tokens":4096}]}"#,
        ] {
            let catalog = from_endpoint_listing("p", body).expect("parsed");
            assert_eq!(catalog.models[0].context_window, Some(4096), "{body}");
        }
    }

    #[test]
    fn an_entry_that_says_it_takes_no_tools_is_believed() {
        let body = r#"{"data":[
            {"id":"silent"},
            {"id":"router","supported_parameters":["max_tokens","tools"]},
            {"id":"router-bare","supported_parameters":["max_tokens"]},
            {"id":"flag","capabilities":{"function_calling":false}},
            {"id":"nested","capabilities":{"tools":{"supported":false}}},
            {"id":"nested-yes","capabilities":{"tools":{"supported":true}}},
            {"id":"vectors","type":"embedding"},
            {"id":"chat","type":"model"}
        ]}"#;
        let catalog = from_endpoint_listing("p", body).expect("parsed");
        let with_tools: Vec<&str> = catalog
            .models
            .iter()
            .filter(|model| model.capabilities.tools)
            .map(|model| model.id.as_str())
            .collect();
        assert_eq!(with_tools, ["silent", "router", "nested-yes", "chat"]);
    }

    #[test]
    fn a_zero_or_absent_capacity_is_unknown_rather_than_zero() {
        // A window of nothing would make every request look oversized, so a
        // missing or zero figure stays absent and the compiled default applies.
        let body = r#"{"data":[{"id":"a","context_window":0},{"id":"b"}]}"#;
        let catalog = from_endpoint_listing("p", body).expect("parsed");
        assert_eq!(catalog.models[0].context_window, None);
        assert_eq!(catalog.models[1].context_window, None);
        assert_eq!(catalog.models[0].usable_context(), DEFAULT_CONTEXT_WINDOW);
    }

    #[test]
    fn an_output_ceiling_is_kept_under_its_usual_names() {
        for body in [
            r#"{"data":[{"id":"m","max_output_tokens":8192}]}"#,
            r#"{"data":[{"id":"m","max_tokens":8192}]}"#,
        ] {
            let catalog = from_endpoint_listing("p", body).expect("parsed");
            assert_eq!(catalog.models[0].max_output_tokens, Some(8192), "{body}");
        }
    }

    #[test]
    fn a_display_name_is_kept_but_an_id_repeated_as_a_name_is_not() {
        // A picker shows the friendlier name when there is one, and showing the
        // identifier twice would be noise.
        let body = r#"{"data":[
            {"id":"m","name":"A Friendlier Name"},
            {"id":"plain","name":"plain"}
        ]}"#;
        let catalog = from_endpoint_listing("p", body).expect("parsed");
        assert_eq!(
            catalog.models[0].display_name.as_deref(),
            Some("A Friendlier Name")
        );
        assert_eq!(catalog.models[0].label(), "A Friendlier Name");
        assert_eq!(catalog.models[1].display_name, None);
        assert_eq!(catalog.models[1].label(), "plain");
    }

    #[test]
    fn an_unknown_model_is_conservative_about_request_shape() {
        let capabilities = Capabilities::unknown();
        assert!(!capabilities.native_vision());
        assert!(!capabilities.reasoning);
        assert!(!capabilities.fast_mode);
        // Tools are assumed present because every usable coding model has them,
        // and the tool list is filtered by the policy layer anyway.
        assert!(capabilities.tools);
    }

    #[test]
    fn native_vision_requires_both_vision_and_file_input() {
        let mut capabilities = Capabilities::unknown();
        capabilities.vision = true;
        assert!(!capabilities.native_vision());
        capabilities.file_input = true;
        assert!(capabilities.native_vision());
    }

    #[test]
    fn an_absent_model_falls_back_to_the_identifier() {
        let catalog = Catalog::new("test");
        let metadata = catalog.metadata_or_default("vendor/new-model");
        assert_eq!(metadata.id, "vendor/new-model");
        assert_eq!(metadata.label(), "vendor/new-model");
        assert!(!metadata.capabilities.native_vision());
    }

    #[test]
    fn an_absent_model_uses_a_conservative_context_window() {
        let catalog = Catalog::new("test");
        assert_eq!(
            catalog.metadata_or_default("unknown").usable_context(),
            DEFAULT_CONTEXT_WINDOW
        );
    }

    #[test]
    fn a_reported_context_window_is_used() {
        let catalog = catalog_with(vec![capable()]);
        assert_eq!(
            catalog.metadata_or_default("vendor/full").usable_context(),
            200_000
        );
    }

    #[test]
    fn an_exact_model_identifier_is_found() {
        let catalog = catalog_with(vec![capable()]);
        assert!(catalog.get("vendor/full").is_some());
        assert!(catalog.get("vendor/other").is_none());
    }

    #[test]
    fn resolution_matches_a_substring_case_insensitively() {
        let catalog = catalog_with(vec![capable()]);
        let matches = catalog.resolve("FULL");
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].id, "vendor/full");
    }

    #[test]
    fn resolution_prefers_an_exact_match() {
        let catalog = catalog_with(vec![ModelMetadata::new("a/full"), capable()]);
        let matches = catalog.resolve("vendor/full");
        assert_eq!(matches.len(), 1);
    }

    #[test]
    fn an_empty_query_matches_nothing() {
        let catalog = catalog_with(vec![capable()]);
        assert!(catalog.resolve("").is_empty());
        assert_eq!(catalog.choose(""), ModelChoice::None);
    }

    #[test]
    fn a_well_formed_unknown_identifier_is_accepted() {
        let catalog = Catalog::new("test");
        assert_eq!(
            catalog.choose("vendor/released-later"),
            ModelChoice::One("vendor/released-later".to_owned())
        );
    }

    #[test]
    fn a_bare_unknown_name_is_accepted_when_it_is_clean() {
        let catalog = Catalog::new("test");
        assert_eq!(
            catalog.choose("local-llama"),
            ModelChoice::One("local-llama".to_owned())
        );
    }

    #[test]
    fn unknown_tagged_identifiers_are_accepted_verbatim() {
        let catalog = catalog_with(vec![ModelMetadata::new("qwen3:8b")]);
        for id in ["qwen3:latest", "vendor/Qwen3:Q4_K-M", "org/team/model:1.2"] {
            assert!(catalog.get(id).is_none());
            assert_eq!(catalog.choose(id), ModelChoice::One(id.to_owned()));
        }
    }

    #[test]
    fn malformed_unknown_tagged_identifiers_are_refused() {
        let catalog = Catalog::new("test");
        for id in [
            "",
            " ",
            ":latest",
            "qwen3:",
            "qwen3::latest",
            "qwen3:bad tag",
            "qwen3:tag/extra",
            "vendor//qwen3:latest",
            "qwen3:$(id)",
        ] {
            assert_eq!(catalog.choose(id), ModelChoice::None, "{id:?}");
        }
    }

    #[test]
    fn a_name_with_spaces_is_not_a_model_identifier() {
        let catalog = Catalog::new("test");
        assert_eq!(catalog.choose("not a model"), ModelChoice::None);
    }

    #[test]
    fn a_name_with_a_shell_metacharacter_is_not_a_model_identifier() {
        let catalog = Catalog::new("test");
        for query in ["vendor/x;rm -rf /", "vendor/$(whoami)", "vendor/`id`"] {
            assert_eq!(catalog.choose(query), ModelChoice::None, "{query}");
        }
    }

    #[test]
    fn an_empty_segment_is_not_a_model_identifier() {
        let catalog = Catalog::new("test");
        assert_eq!(catalog.choose("vendor//x"), ModelChoice::None);
        assert_eq!(catalog.choose("/leading"), ModelChoice::None);
    }

    #[test]
    fn an_ambiguous_query_lists_the_candidates() {
        let catalog = catalog_with(vec![
            ModelMetadata::new("vendor/alpha-one"),
            ModelMetadata::new("vendor/alpha-two"),
        ]);
        match catalog.choose("alpha") {
            ModelChoice::Ambiguous(ids) => {
                assert_eq!(ids.len(), 2);
                assert!(ids.contains(&"vendor/alpha-one".to_owned()));
            }
            other => panic!("expected ambiguous, got {other:?}"),
        }
    }

    #[test]
    fn an_exact_identifier_beats_an_ambiguous_substring() {
        let catalog = catalog_with(vec![
            ModelMetadata::new("vendor/alpha-one"),
            ModelMetadata::new("vendor/alpha"),
        ]);
        assert_eq!(
            catalog.choose("vendor/alpha"),
            ModelChoice::One("vendor/alpha".to_owned())
        );
    }

    #[test]
    fn effort_is_absent_for_a_model_without_reasoning() {
        let metadata = ModelMetadata::new("plain");
        assert_eq!(metadata.resolve_effort(Effort::High), None);
        assert!(!metadata.accepts_effort(Effort::High));
    }

    #[test]
    fn effort_is_absent_when_auto_is_requested() {
        let metadata = capable();
        assert_eq!(metadata.resolve_effort(Effort::Auto), None);
    }

    #[test]
    fn a_supported_effort_is_passed_through() {
        let metadata = capable();
        assert_eq!(metadata.resolve_effort(Effort::High), Some(Effort::High));
    }

    #[test]
    fn an_unsupported_effort_is_downgraded_to_the_nearest_listed_one() {
        let metadata = capable();
        // `xhigh` is not listed, so the largest listed value below it is used.
        assert_eq!(metadata.resolve_effort(Effort::Xhigh), Some(Effort::High));
        assert_eq!(metadata.resolve_effort(Effort::Max), Some(Effort::High));
    }

    #[test]
    fn a_model_listing_no_efforts_accepts_every_effort() {
        let mut metadata = capable();
        metadata.reasoning_efforts = Vec::new();
        assert_eq!(metadata.resolve_effort(Effort::Max), Some(Effort::Max));
    }

    #[test]
    fn a_request_below_the_lowest_listed_effort_finds_nothing() {
        let mut metadata = capable();
        metadata.reasoning_efforts = vec!["high".to_owned()];
        // Nothing at or below `low` is listed.
        assert_eq!(metadata.resolve_effort(Effort::Low), None);
        assert_eq!(metadata.resolve_effort(Effort::High), Some(Effort::High));
    }

    #[test]
    fn a_configured_connection_builds_a_catalog_from_its_declared_models() {
        let models = rune_core::SortedMap::from([(
            "local/llama".to_owned(),
            serde_json::json!({
                "context_window": 32768,
                "supports_tool_use": true,
                "supports_vision": false,
            }),
        )]);
        let catalog = from_configured_models("my-endpoint", &models);
        assert_eq!(catalog.source, CatalogSource::Configured);
        let entry = catalog.get("local/llama").expect("present");
        assert_eq!(entry.context_window, Some(32768));
        assert!(entry.capabilities.tools);
        assert!(!entry.capabilities.vision);
    }

    #[test]
    fn vision_implies_file_input_for_a_configured_model() {
        let models = rune_core::SortedMap::from([(
            "m".to_owned(),
            serde_json::json!({ "supports_vision": true }),
        )]);
        let catalog = from_configured_models("p", &models);
        let entry = catalog.get("m").expect("present");
        assert!(entry.capabilities.native_vision());
    }

    #[test]
    fn the_json_view_carries_the_source() {
        let catalog = catalog_with(vec![capable()]);
        let json = catalog.to_json();
        assert_eq!(json["provider"], "test");
        assert_eq!(json["source"], "endpoint");
        assert_eq!(json["models"].as_array().expect("array").len(), 1);
    }

    #[test]
    fn a_catalog_round_trips_through_json() {
        let catalog = catalog_with(vec![capable()]);
        let text = serde_json::to_string(&catalog).expect("serialize");
        let parsed: Catalog = serde_json::from_str(&text).expect("deserialize");
        assert_eq!(parsed.models.len(), 1);
        assert_eq!(parsed.models[0], capable());
    }
}

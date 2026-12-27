//! What a model server run by the user really loaded.
//!
//! A server of the user's own often loads a model with a smaller window than
//! the model was trained for, and some then drop whatever does not fit without
//! a word. The window that counts is therefore the one the server reports for
//! the model as it is loaded, and each kind of server says it in its own place.
//!
//! Only the endpoint already in use is asked, and only at addresses its own
//! documentation names.

use std::time::Duration;

use serde_json::Value;

use crate::catalog::from_endpoint_listing;
use crate::error::{FailureKind, NetError, NetResult};
use crate::fetch::{Fetch, FetchRequest};
use crate::transport::{self, Endpoint};

/// Largest answer read from a server that describes itself.
const MAX_BODY_BYTES: u64 = 1024 * 1024;

/// The window Ollama documents for a model nobody configured. Assumed for a
/// version too old to say what it loaded.
const OLLAMA_DEFAULT_WINDOW: u64 = 4096;

/// Which kind of server answered.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Server {
    /// Ollama.
    Ollama,
    /// LM Studio.
    LmStudio,
    /// Any server that refuses a prompt which is too long, such as vLLM or
    /// llama.cpp.
    Strict,
}

impl Server {
    /// Whether it drops what does not fit instead of refusing the request.
    #[must_use]
    pub const fn cuts_silently(self) -> bool {
        matches!(self, Self::Ollama | Self::LmStudio)
    }

    /// Its name, for a message.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Ollama => "Ollama",
            Self::LmStudio => "LM Studio",
            Self::Strict => "the server",
        }
    }

    /// How a user gives a model a longer window on it.
    #[must_use]
    pub const fn how_to_raise(self) -> &'static str {
        match self {
            Self::Ollama => {
                "for a longer window, choose the model again with /model, which offers a copy with one, or set the context length in the Ollama app, or start it with OLLAMA_CONTEXT_LENGTH=64000"
            }
            Self::LmStudio => {
                "for a longer window, load the model with a larger context length in LM Studio, or with `lms load <model> --context-length 64000`"
            }
            Self::Strict => "for a longer window, start the server with a larger context size",
        }
    }
}

/// The window a server loaded a model with.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Served {
    /// The kind of server.
    pub server: Server,
    /// The window in tokens.
    pub tokens: u64,
    /// The address and field that said so.
    pub source: String,
}

/// How long the questions may take.
#[derive(Clone, Copy, Debug)]
pub struct Patience {
    /// For a question the server answers from memory.
    pub quick: Duration,
    /// For one that first loads the model, which the next request would
    /// otherwise wait for.
    pub load: Duration,
}

/// Asks the server at `endpoint` which window it loaded `model` with.
///
/// `provider` is the preset name; a name that is no local preset is asked for
/// its model list, and at a local address also in the ways of the local
/// servers, because an address typed by hand may be any of them. `None` means
/// the server does not say. A server that is not loaded with the model yet is
/// made to load it, exactly as the next request would.
///
/// # Errors
///
/// Fails when the server does not answer, or refuses.
pub fn ask(
    client: &dyn Fetch,
    endpoint: &Endpoint,
    provider: &str,
    model: &str,
    patience: Patience,
    cancel: &dyn Fn() -> bool,
) -> NetResult<Option<Served>> {
    if endpoint.offline && !transport::is_loopback_url(&endpoint.base_url) {
        return Ok(None);
    }
    let asked = Question {
        client,
        endpoint,
        model,
        patience,
        cancel,
    };
    match provider {
        "ollama" => asked.ollama().map(Some),
        "lmstudio" => asked.lm_studio(),
        "llamacpp" => match asked.llama_cpp() {
            Ok(Some(served)) => Ok(Some(served)),
            Ok(None) | Err(_) => asked.listing(),
        },
        _ => {
            let listed = asked.listing()?;
            if listed.is_some() || !transport::is_own_network_url(&endpoint.base_url) {
                return Ok(listed);
            }
            asked.probe()
        }
    }
}

/// One model on one server.
struct Question<'a> {
    client: &'a dyn Fetch,
    endpoint: &'a Endpoint,
    model: &'a str,
    patience: Patience,
    cancel: &'a dyn Fn() -> bool,
}

impl Question<'_> {
    /// The server's address without the path of its OpenAI-compatible half.
    fn root(&self) -> &str {
        let base = self.endpoint.base_url.trim_end_matches('/');
        base.strip_suffix("/v1").unwrap_or(base)
    }

    fn get(&self, path: &str) -> NetResult<Value> {
        let request = FetchRequest::get(format!("{}{path}", self.root()));
        self.send(request, self.patience.quick)
    }

    fn post(&self, path: &str, body: &Value, timeout: Duration) -> NetResult<Value> {
        let request = FetchRequest::post(
            format!("{}{path}", self.root()),
            body.to_string().into_bytes(),
        )
        .with_header("content-type", "application/json");
        self.send(request, timeout)
    }

    fn send(&self, request: FetchRequest, timeout: Duration) -> NetResult<Value> {
        describe(
            self.client,
            self.endpoint,
            request,
            timeout,
            "the server's description",
            self.cancel,
        )
    }

    /// The window in the model list, which vLLM and the gateways state.
    fn listing(&self) -> NetResult<Option<Served>> {
        let body = transport::list_models(
            self.client,
            self.endpoint,
            &crate::chat_completions::ChatCompletions,
            self.patience.quick,
        )?;
        Ok(from_endpoint_listing("listing", &body)
            .and_then(|catalog| catalog.get(self.model)?.context_window)
            .map(|tokens| Served {
                server: Server::Strict,
                tokens,
                source: "endpoint:models".to_owned(),
            }))
    }

    /// Tries the ways of the local servers in turn. One that is not that kind
    /// of server answers with an error or with something else.
    fn probe(&self) -> NetResult<Option<Served>> {
        if self
            .get("/api/ps")
            .is_ok_and(|answer| answer.get("models").is_some_and(Value::is_array))
        {
            return self.ollama().map(Some);
        }
        if self.get("/api/v1/models").is_ok_and(|answer| {
            answer
                .pointer("/models/0/loaded_instances")
                .is_some_and(Value::is_array)
        }) {
            return self.lm_studio();
        }
        if let Ok(Some(served)) = self.llama_cpp() {
            return Ok(Some(served));
        }
        // Text Generation Inference names its limits here and not in its list.
        Ok(self.get("/info").ok().and_then(|info| {
            let limit = |name| info.get(name).and_then(Value::as_u64);
            let (field, tokens) = ["max_input_tokens", "max_total_tokens"]
                .into_iter()
                .find_map(|field| Some((field, limit(field).filter(|tokens| *tokens > 0)?)))?;
            Some(Served {
                server: Server::Strict,
                tokens,
                source: format!("/info:{field}"),
            })
        }))
    }

    /// Ollama keeps a model loaded with the window of whoever asked last, and
    /// a chat request loads it again with the server's own. So the model is
    /// loaded the way a chat request does, with an empty message list, and only
    /// then is the window read.
    fn ollama(&self) -> NetResult<Served> {
        let empty = serde_json::json!({ "model": self.model, "messages": [], "stream": false });
        self.post("/api/chat", &empty, self.patience.load)?;
        let running = self.get("/api/ps")?;
        let entry = crate::ollama::running(&running, self.model);
        if let Some(tokens) = entry.and_then(crate::ollama::loaded_window) {
            return Ok(Served {
                server: Server::Ollama,
                tokens,
                source: crate::ollama::LOADED_SOURCE.to_owned(),
            });
        }
        let show = self.post(
            "/api/show",
            &serde_json::json!({ "model": self.model }),
            self.patience.quick,
        )?;
        let (stated, source) = crate::ollama::context_window(&show);
        // A model that runs here is limited by what was loaded, and only the
        // model's own `num_ctx` says that. One that does not is served
        // elsewhere, with the longest window it has.
        let stated = stated.filter(|_| entry.is_none() || source.ends_with("num_ctx"));
        Ok(stated.map_or_else(
            || Served {
                server: Server::Ollama,
                tokens: OLLAMA_DEFAULT_WINDOW,
                source: "ollama:documented default".to_owned(),
            },
            |tokens| Served {
                server: Server::Ollama,
                tokens,
                source,
            },
        ))
    }

    /// LM Studio lists the instances it loaded, each with its window. A model
    /// that is not loaded is loaded by the first request to it, so the smallest
    /// possible one is made.
    fn lm_studio(&self) -> NetResult<Option<Served>> {
        if let Some(served) = self.lm_studio_loaded()? {
            return Ok(Some(served));
        }
        let smallest = serde_json::json!({
            "model": self.model,
            "messages": [{ "role": "user", "content": "hi" }],
            "max_tokens": 1,
            "stream": false,
        });
        self.post("/v1/chat/completions", &smallest, self.patience.load)?;
        self.lm_studio_loaded()
    }

    fn lm_studio_loaded(&self) -> NetResult<Option<Served>> {
        let served = |tokens, source: &str| Served {
            server: Server::LmStudio,
            tokens,
            source: source.to_owned(),
        };
        match self.get("/api/v1/models") {
            Ok(list) => Ok(lm_studio_window(&list, self.model)
                .map(|tokens| served(tokens, "lmstudio:/api/v1/models:context_length"))),
            // An older version has only the earlier form of the same list.
            Err(err) if err.status() == Some(404) => {
                let list = self.get("/api/v0/models")?;
                Ok(from_endpoint_listing("lmstudio", &list.to_string())
                    .and_then(|catalog| catalog.get(self.model)?.context_window)
                    .map(|tokens| served(tokens, "lmstudio:/api/v0/models:loaded_context_length")))
            }
            Err(err) => Err(err),
        }
    }

    /// llama.cpp divides its context among its slots, and one conversation gets
    /// one slot, whose size its properties state. A router serving several
    /// models is asked for this one, without loading it.
    fn llama_cpp(&self) -> NetResult<Option<Served>> {
        let model = transport::percent_encode_query(self.model);
        let props = self.get(&format!("/props?model={model}&autoload=false"))?;
        Ok(props
            .pointer("/default_generation_settings/n_ctx")
            .and_then(Value::as_u64)
            .filter(|tokens| *tokens > 0)
            .map(|tokens| Served {
                server: Server::Strict,
                tokens,
                source: "llamacpp:/props:n_ctx".to_owned(),
            }))
    }
}

/// The window of the loaded instance of `model` a request goes to: the one it
/// names, or the smallest when it names a model that is loaded more than once.
fn lm_studio_window(list: &Value, model: &str) -> Option<u64> {
    let mut windows = Vec::new();
    for entry in list.get("models")?.as_array()? {
        let named = entry.get("key").and_then(Value::as_str) == Some(model);
        for instance in entry
            .get("loaded_instances")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(window) = instance
                .pointer("/config/context_length")
                .and_then(Value::as_u64)
                .filter(|window| *window > 0)
            else {
                continue;
            };
            if instance.get("id").and_then(Value::as_str) == Some(model) {
                return Some(window);
            }
            if named {
                windows.push(window);
            }
        }
    }
    windows.into_iter().min()
}

/// Sends one request to a server about itself and reads the JSON it answers
/// with. `what` names the answer in an error.
pub(crate) fn describe(
    client: &dyn Fetch,
    endpoint: &Endpoint,
    request: FetchRequest,
    timeout: Duration,
    what: &str,
    cancel: &dyn Fn() -> bool,
) -> NetResult<Value> {
    use std::io::Read as _;

    if timeout.is_zero() {
        return Err(NetError::new(
            FailureKind::Timeout,
            format!("{what} did not arrive in time"),
        ));
    }
    let mut request = endpoint.authenticate(
        request
            .with_header("accept", "application/json")
            .with_timeout(Some(timeout))
            .with_redirects(false),
    )?;
    for (name, value) in &endpoint.headers {
        request = request.with_header(name, value);
    }
    let response = transport::send(client, request, cancel)?;
    let mut body = String::new();
    response
        .body
        .take(MAX_BODY_BYTES.saturating_add(1))
        .read_to_string(&mut body)
        .map_err(|err| NetError::new(FailureKind::Decode, format!("{what}: {err}")))?;
    if body.len() as u64 > MAX_BODY_BYTES {
        return Err(NetError::new(
            FailureKind::ProtocolViolation,
            format!("{what} exceeds one MiB"),
        ));
    }
    if response.status >= 400 {
        return Err(NetError::classify_status(
            response.status,
            &crate::redact::redact(&body),
        ));
    }
    if !(200..300).contains(&response.status) {
        return Err(NetError::new(
            FailureKind::ProtocolViolation,
            format!("{what} requires a successful response without redirects"),
        ));
    }
    serde_json::from_str(&body)
        .map_err(|err| NetError::new(FailureKind::ProtocolViolation, format!("{what}: {err}")))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::fetch::{FetchResponse, Method};

    const PATIENCE: Patience = Patience {
        quick: Duration::from_secs(2),
        load: Duration::from_secs(60),
    };

    /// Answers by path. A path it does not know is a 404, as on a real server.
    struct Fake {
        answers: Vec<(&'static str, &'static str)>,
        seen: Mutex<Vec<String>>,
    }

    impl Fake {
        fn new(answers: &[(&'static str, &'static str)]) -> Self {
            Self {
                answers: answers.to_vec(),
                seen: Mutex::new(Vec::new()),
            }
        }

        fn seen(&self) -> Vec<String> {
            self.seen.lock().expect("seen").clone()
        }
    }

    impl Fetch for Fake {
        fn send(&self, request: FetchRequest) -> NetResult<FetchResponse> {
            let path = request
                .url
                .strip_prefix("http://127.0.0.1:9")
                .or_else(|| request.url.strip_prefix("https://models.example.com"))
                .expect("only the endpoint in use is asked")
                .to_owned();
            // A server that changes once the model is loaded answers under
            // `loaded:<path>` from then on.
            let loaded = self
                .seen()
                .iter()
                .any(|seen| seen.starts_with("POST") && seen.contains("chat"));
            let method = if request.method == Method::Get {
                "GET"
            } else {
                "POST"
            };
            self.seen
                .lock()
                .expect("seen")
                .push(format!("{method} {path}"));
            let find = |wanted: &str| {
                self.answers
                    .iter()
                    .find(|(known, _)| *known == wanted)
                    .map(|(_, body)| *body)
            };
            let found = loaded
                .then(|| find(&format!("loaded:{path}")))
                .flatten()
                .or_else(|| find(&path));
            Ok(FetchResponse {
                status: if found.is_some() { 200 } else { 404 },
                content_type: "application/json".to_owned(),
                retry_after: None,
                retry_after_ms: None,
                date: None,
                should_retry: None,
                location: None,
                body: Box::new(std::io::Cursor::new(
                    found.unwrap_or("not found").as_bytes(),
                )),
            })
        }
    }

    fn local() -> Endpoint {
        Endpoint::anonymous("http://127.0.0.1:9/v1/").expect("endpoint")
    }

    fn asked(fake: &Fake, provider: &str, model: &str) -> Option<Served> {
        ask(fake, &local(), provider, model, PATIENCE, &|| false).expect("an answer")
    }

    #[test]
    fn ollama_is_loaded_the_way_a_chat_loads_it_before_its_window_is_read() {
        let fake = Fake::new(&[
            ("/api/chat", r#"{"done_reason":"load"}"#),
            // Another program had it loaded with a window of its own.
            (
                "/api/ps",
                r#"{"models":[{"name":"qwen3:latest","context_length":64000}]}"#,
            ),
            (
                "loaded:/api/ps",
                r#"{"models":[{"name":"other:latest","context_length":9},{"name":"qwen3:latest","context_length":4096}]}"#,
            ),
        ]);
        let served = asked(&fake, "ollama", "qwen3").expect("a window");
        assert_eq!((served.server, served.tokens), (Server::Ollama, 4096));
        assert_eq!(served.source, "ollama:/api/ps:context_length");
        assert_eq!(fake.seen(), ["POST /api/chat", "GET /api/ps"]);
    }

    #[test]
    fn an_ollama_that_does_not_say_is_taken_at_its_documented_default() {
        const SHOW: &str =
            r#"{"model_info":{"general.architecture":"q","q.context_length":131072}}"#;
        let old = Fake::new(&[
            ("/api/chat", "{}"),
            ("/api/ps", r#"{"models":[{"name":"qwen3:latest"}]}"#),
            ("/api/show", SHOW),
        ]);
        let served = asked(&old, "ollama", "qwen3").expect("a window");
        assert_eq!(served.tokens, 4096, "never what the model was trained for");

        let own = Fake::new(&[
            ("/api/chat", "{}"),
            ("/api/ps", r#"{"models":[{"name":"qwen3:latest"}]}"#),
            ("/api/show", r#"{"parameters":"num_ctx 32768"}"#),
        ]);
        assert_eq!(asked(&own, "ollama", "qwen3").expect("own").tokens, 32_768);

        // A model that is not running here is served by Ollama's own cloud.
        let cloud = Fake::new(&[
            ("/api/chat", "{}"),
            ("/api/ps", r#"{"models":[]}"#),
            ("/api/show", SHOW),
        ]);
        let served = asked(&cloud, "ollama", "qwen3:cloud").expect("cloud");
        assert_eq!(served.tokens, 131_072);
    }

    #[test]
    fn lm_studio_reads_the_loaded_instance_and_loads_a_model_that_is_not() {
        const LOADED: &str = r#"{"models":[{"key":"a/b","max_context_length":262144,"loaded_instances":[
            {"id":"a/b","config":{"context_length":8192}},{"id":"a/b:2","config":{"context_length":4096}}]}]}"#;
        let fake = Fake::new(&[("/api/v1/models", LOADED)]);
        assert_eq!(asked(&fake, "lmstudio", "a/b").expect("named").tokens, 8192);
        assert_eq!(
            asked(&fake, "lmstudio", "a/b:2").expect("second").tokens,
            4096
        );

        let idle = Fake::new(&[
            (
                "/api/v1/models",
                r#"{"models":[{"key":"a/b","max_context_length":262144,"loaded_instances":[]}]}"#,
            ),
            ("/v1/chat/completions", "{}"),
            ("loaded:/api/v1/models", LOADED),
        ]);
        let served = asked(&idle, "lmstudio", "a/b").expect("after loading");
        assert_eq!((served.server, served.tokens), (Server::LmStudio, 8192));
        assert_eq!(
            idle.seen(),
            [
                "GET /api/v1/models",
                "POST /v1/chat/completions",
                "GET /api/v1/models"
            ]
        );

        let old = Fake::new(&[(
            "/api/v0/models",
            r#"{"data":[{"id":"a/b","state":"loaded","max_context_length":32768,"loaded_context_length":4096}]}"#,
        )]);
        assert_eq!(asked(&old, "lmstudio", "a/b").expect("old").tokens, 4096);
    }

    #[test]
    fn llama_cpp_answers_with_the_size_of_one_slot() {
        let fake = Fake::new(&[(
            "/props?model=org%2Fm%3AQ4&autoload=false",
            r#"{"default_generation_settings":{"n_ctx":16384},"total_slots":4}"#,
        )]);
        let served = asked(&fake, "llamacpp", "org/m:Q4").expect("a window");
        assert_eq!((served.server, served.tokens), (Server::Strict, 16_384));

        // A router says it in the list when the model is not loaded yet.
        let router = Fake::new(&[(
            "/v1/models",
            r#"{"data":[{"id":"org/m:Q4","context_length":4096}]}"#,
        )]);
        assert_eq!(
            asked(&router, "llamacpp", "org/m:Q4").expect("list").tokens,
            4096
        );
    }

    #[test]
    fn a_server_typed_by_hand_is_recognised_at_a_local_address_only() {
        const LIST: (&str, &str) = ("/v1/models", r#"{"data":[{"id":"m"}]}"#);
        let vllm = Fake::new(&[(
            "/v1/models",
            r#"{"data":[{"id":"m","max_model_len":32768}]}"#,
        )]);
        let served = asked(&vllm, "chat_completions", "m").expect("vllm");
        assert_eq!((served.server, served.tokens), (Server::Strict, 32_768));
        assert_eq!(vllm.seen(), ["GET /v1/models"], "nothing else is asked");

        let ollama = Fake::new(&[
            LIST,
            ("/api/chat", "{}"),
            (
                "/api/ps",
                r#"{"models":[{"name":"m:latest","context_length":4096}]}"#,
            ),
        ]);
        let served = asked(&ollama, "chat_completions", "m").expect("ollama");
        assert_eq!((served.server, served.tokens), (Server::Ollama, 4096));

        // Text Generation Inference says it beside its list.
        for (info, tokens) in [
            (r#"{"max_input_tokens":3000,"max_total_tokens":4096}"#, 3000),
            (r#"{"max_total_tokens":4096}"#, 4096),
        ] {
            let served = asked(
                &Fake::new(&[LIST, ("/info", info)]),
                "chat_completions",
                "m",
            )
            .expect("inference server");
            assert_eq!((served.server, served.tokens), (Server::Strict, tokens));
        }

        let silent = Fake::new(&[LIST]);
        assert_eq!(asked(&silent, "chat_completions", "m"), None);

        let remote = Fake::new(&[LIST]);
        let endpoint = Endpoint::new("https://models.example.com/v1", "key");
        let answer = ask(
            &remote,
            &endpoint,
            "chat_completions",
            "m",
            PATIENCE,
            &|| false,
        );
        assert_eq!(answer.expect("an answer"), None);
        assert_eq!(remote.seen(), ["GET /v1/models"]);
    }

    #[test]
    fn nothing_is_asked_offline_or_after_a_cancellation() {
        let fake = Fake::new(&[]);
        let remote = Endpoint::new("https://models.example.com/v1", "key").offline(true);
        assert_eq!(
            ask(&fake, &remote, "mine", "m", PATIENCE, &|| false).expect("offline"),
            None
        );
        assert!(ask(&fake, &local(), "ollama", "m", PATIENCE, &|| true).is_err());
        assert!(fake.seen().is_empty());
    }
}

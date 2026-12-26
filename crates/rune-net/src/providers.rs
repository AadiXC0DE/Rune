//! The providers a user can connect, and what connecting one needs.
//!
//! One table rather than a list in the command and another in the credential
//! layer. A provider's endpoint, the variable its key is read from, and the
//! dialect that speaks to it are facts about the provider, so they are stated
//! once and both the connection command and the transport read them here.
//!
//! The table is what a fresh install can offer. A provider the user names
//! themselves is not in it, because an endpoint nobody has written down cannot
//! be guessed.

use rune_core::config::{ACCOUNT_SEPARATOR, Provider, account_of, is_account};

/// How a connection to a provider is authenticated.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CredentialKind {
    /// A key the provider issues, pasted by the user.
    ApiKey,
    /// An explicitly selected local provider, without a credential.
    AnonymousLoopback,
    /// A sign-in in the browser, renewed for as long as it is used.
    SignIn,
}

/// One provider a user can connect.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct KnownProvider {
    /// Name the user types, which is also the configuration value.
    pub name: &'static str,
    /// One line describing what it is.
    pub summary: &'static str,
    /// Endpoint used when the user does not give one.
    ///
    /// `None` where a dialect is served by many hosts, so an endpoint has to be
    /// named rather than guessed.
    pub base_url: Option<&'static str>,
    /// Variable a credential is read from when the user does not store one.
    pub key_variable: Option<&'static str>,
    /// How a connection is authenticated.
    pub credential: CredentialKind,
    /// Whether the provider speaks a dialect this build implements.
    pub implemented: bool,
    /// Headers every request to this provider carries.
    ///
    /// A gateway that routes by conversation needs one to keep a conversation
    /// where its prompt cache is, and one of them refuses a request without it,
    /// so it is part of connecting rather than an optimization.
    pub required_headers: &'static [(&'static str, &'static str)],
    /// Small model the provider publishes, used to review actions in `auto`
    /// mode when requests go to `base_url` itself.
    ///
    /// `None` where the endpoint serves models nobody can name in advance, so
    /// the session model reviews instead.
    pub review_model: Option<&'static str>,
    /// Model a new connection starts on when the user has not chosen one.
    ///
    /// The one place to change when a vendor moves on: a current general model
    /// that calls tools, spelled as the endpoint lists it, which is also its key
    /// in the published catalog. An account that does not list it gets the first
    /// listed model that takes tools instead. `None` only where the endpoint
    /// serves whatever its operator installed.
    pub default_model: Option<&'static str>,
    /// Key of this provider in the published models.dev catalog.
    ///
    /// `None` where the endpoint serves whatever its operator installed, so no
    /// published catalog describes it.
    pub models_dev_key: Option<&'static str>,
    /// Page where people make a key, for the ones that could be confirmed.
    pub key_page: Option<&'static str>,
    /// Group the provider is listed under.
    pub group: ProviderGroup,
}

/// Where a provider's models are served from, which is how the choices are
/// grouped when they are listed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ProviderGroup {
    /// The vendor that trains the models serves them.
    Direct,
    /// One key reaches models from many vendors.
    Gateway,
    /// Any endpoint that speaks a dialect, named by the user.
    Compatible,
    /// A model server on this machine.
    Local,
}

impl ProviderGroup {
    /// Returns the heading the group is listed under.
    #[must_use]
    pub const fn heading(self) -> &'static str {
        match self {
            Self::Direct => "Direct from the model vendor",
            Self::Gateway => "Gateways",
            Self::Compatible => "Any compatible endpoint",
            Self::Local => "Local servers",
        }
    }
}

/// A header value that stands for the conversation. The endpoint is built with
/// [`conversation_id`] in its place, and a request that names its own
/// conversation carries that instead.
pub const CONVERSATION: &str = "{conversation}";

/// A random identifier for this process, the same on every request it makes
/// that belongs to no conversation of its own.
/// Not derived from anything about the user or the workspace.
#[must_use]
pub fn conversation_id() -> &'static str {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ID.get_or_init(|| format!("rune-{}", rune_core::id::SessionId::generate().as_str()))
}

/// The name a gateway sees for a conversation, made from the session's own.
///
/// The same for the whole session, also after it is resumed, and different for
/// every other. The session name itself is not sent: it names files here.
#[must_use]
pub fn conversation_named(session: &str) -> String {
    use sha2::{Digest as _, Sha256};
    use std::fmt::Write as _;

    let digest = Sha256::digest(format!("rune conversation {session}"));
    let mut name = String::from("rune-");
    for byte in digest.iter().take(16) {
        let _ = write!(name, "{byte:02x}");
    }
    name
}

impl KnownProvider {
    /// Returns the provider identity this entry selects.
    #[must_use]
    pub fn provider(self) -> Provider {
        rune_core::config::parse_provider(self.name)
    }

    /// Returns how to name the credential when prompting for it.
    #[must_use]
    pub fn credential_label(self) -> &'static str {
        match self.credential {
            CredentialKind::ApiKey => "API key",
            CredentialKind::AnonymousLoopback => "no credential (loopback only)",
            CredentialKind::SignIn => "sign-in in the browser",
        }
    }
}

/// Providers a fresh install offers, in the order they are shown.
///
/// The position in this table is the number a choice is printed with, and the
/// entries of a group are contiguous: vendors serving their own models first,
/// then gateways, then the generic OpenAI-compatible dialect, which needs an
/// endpoint, and finally local servers, which use anonymous loopback mode.
pub const KNOWN_PROVIDERS: &[KnownProvider] = &[
    KnownProvider {
        name: "anthropic",
        summary: "a Claude API key, from Anthropic",
        base_url: Some("https://api.anthropic.com"),
        key_variable: Some("ANTHROPIC_API_KEY"),
        credential: CredentialKind::ApiKey,
        implemented: true,
        required_headers: &[],
        review_model: Some("claude-haiku-5-5"),
        default_model: Some("claude-sonnet-5-6"),
        models_dev_key: Some("anthropic"),
        key_page: Some("https://platform.claude.com/settings/keys"),
        group: ProviderGroup::Direct,
    },
    KnownProvider {
        name: "openai",
        summary: "an OpenAI API key (GPT models)",
        base_url: Some("https://api.openai.com/v1"),
        key_variable: Some("OPENAI_API_KEY"),
        credential: CredentialKind::ApiKey,
        implemented: true,
        required_headers: &[],
        review_model: Some("gpt-6-luna"),
        default_model: Some("gpt-6.1-sol"),
        models_dev_key: Some("openai"),
        key_page: Some("https://platform.openai.com/api-keys"),
        group: ProviderGroup::Direct,
    },
    KnownProvider {
        name: crate::chatgpt::NAME,
        summary: "a ChatGPT Plus or Pro plan: Continue with ChatGPT",
        base_url: Some("https://api.openai.com/v1"),
        key_variable: None,
        credential: CredentialKind::SignIn,
        implemented: true,
        required_headers: &[],
        review_model: None,
        default_model: Some("gpt-6.1-sol"),
        // For context windows. Its prices are for requests with a key.
        models_dev_key: Some("openai"),
        key_page: None,
        group: ProviderGroup::Direct,
    },
    KnownProvider {
        name: "gemini",
        summary: "a Google Gemini API key",
        base_url: Some("https://generativelanguage.googleapis.com/v1beta"),
        key_variable: Some("GEMINI_API_KEY"),
        credential: CredentialKind::ApiKey,
        implemented: true,
        required_headers: &[],
        review_model: Some("gemini-3.5-flash-lite"),
        default_model: Some("gemini-3.8-flash"),
        models_dev_key: Some("google"),
        key_page: Some("https://aistudio.google.com/apikey"),
        group: ProviderGroup::Direct,
    },
    KnownProvider {
        name: "deepseek",
        summary: "a DeepSeek API key",
        base_url: Some("https://api.deepseek.com"),
        key_variable: Some("DEEPSEEK_API_KEY"),
        credential: CredentialKind::ApiKey,
        implemented: true,
        required_headers: &[],
        review_model: Some("deepseek-flash"),
        default_model: Some("deepseek-flash"),
        models_dev_key: Some("deepseek"),
        key_page: Some("https://platform.deepseek.com/api_keys"),
        group: ProviderGroup::Direct,
    },
    KnownProvider {
        name: "zai",
        summary: "a Z.ai API key (GLM models)",
        base_url: Some("https://api.z.ai/api/paas/v4"),
        key_variable: Some("ZAI_API_KEY"),
        credential: CredentialKind::ApiKey,
        implemented: true,
        required_headers: &[],
        review_model: None,
        default_model: Some("glm-5.3"),
        models_dev_key: Some("zai"),
        key_page: Some("https://z.ai/manage-apikey/apikey-list"),
        group: ProviderGroup::Direct,
    },
    KnownProvider {
        name: "moonshot",
        summary: "a Moonshot AI API key (Kimi models)",
        base_url: Some("https://api.moonshot.ai/v1"),
        key_variable: Some("MOONSHOT_API_KEY"),
        credential: CredentialKind::ApiKey,
        implemented: true,
        required_headers: &[],
        review_model: None,
        default_model: Some("kimi-k3.1-pro"),
        models_dev_key: Some("moonshotai"),
        key_page: Some("https://platform.kimi.ai/console/api-keys"),
        group: ProviderGroup::Direct,
    },
    KnownProvider {
        name: "minimax",
        summary: "a MiniMax API key",
        base_url: Some("https://api.minimax.io/v1"),
        key_variable: Some("MINIMAX_API_KEY"),
        credential: CredentialKind::ApiKey,
        implemented: true,
        required_headers: &[],
        review_model: None,
        default_model: Some("MiniMax-M3.1-Flash"),
        models_dev_key: Some("minimax"),
        key_page: Some("https://platform.minimax.io/console/keys"),
        group: ProviderGroup::Direct,
    },
    KnownProvider {
        name: "xai",
        summary: "an xAI API key (Grok models)",
        base_url: Some("https://api.x.ai/v1"),
        key_variable: Some("XAI_API_KEY"),
        credential: CredentialKind::ApiKey,
        implemented: true,
        required_headers: &[],
        review_model: None,
        default_model: Some("grok-4.7"),
        models_dev_key: Some("xai"),
        key_page: Some("https://console.x.ai"),
        group: ProviderGroup::Direct,
    },
    KnownProvider {
        name: "groq",
        summary: "a Groq API key (open models)",
        base_url: Some("https://api.groq.com/openai/v1"),
        key_variable: Some("GROQ_API_KEY"),
        credential: CredentialKind::ApiKey,
        implemented: true,
        required_headers: &[],
        review_model: None,
        default_model: Some("openai/gpt-oss-120b"),
        models_dev_key: Some("groq"),
        key_page: Some("https://console.groq.com/keys"),
        group: ProviderGroup::Direct,
    },
    KnownProvider {
        name: "mistral",
        summary: "a Mistral API key",
        base_url: Some("https://api.mistral.ai/v1"),
        key_variable: Some("MISTRAL_API_KEY"),
        credential: CredentialKind::ApiKey,
        implemented: true,
        required_headers: &[],
        review_model: None,
        default_model: Some("mistral-large-latest"),
        models_dev_key: Some("mistral"),
        key_page: Some("https://console.mistral.ai/api-keys"),
        group: ProviderGroup::Direct,
    },
    KnownProvider {
        name: "openrouter",
        summary: "an OpenRouter API key (models from many vendors)",
        base_url: Some("https://openrouter.ai/api/v1"),
        key_variable: Some("OPENROUTER_API_KEY"),
        credential: CredentialKind::ApiKey,
        implemented: true,
        required_headers: &[("x-session-id", CONVERSATION)],
        review_model: None,
        default_model: Some("anthropic/claude-sonnet-5.5"),
        models_dev_key: Some("openrouter"),
        key_page: Some("https://openrouter.ai/settings/keys"),
        group: ProviderGroup::Gateway,
    },
    KnownProvider {
        name: "vercel",
        summary: "a Vercel AI Gateway API key (models from many vendors)",
        base_url: Some("https://ai-gateway.vercel.sh/v1"),
        key_variable: Some("AI_GATEWAY_API_KEY"),
        credential: CredentialKind::ApiKey,
        implemented: true,
        required_headers: &[("x-session-id", CONVERSATION)],
        review_model: None,
        default_model: Some("anthropic/claude-sonnet-5.5"),
        models_dev_key: Some("vercel"),
        key_page: None,
        group: ProviderGroup::Gateway,
    },
    KnownProvider {
        name: "opencode",
        summary: "an OpenCode Zen API key, paid per use",
        base_url: Some("https://opencode.ai/zen/v1"),
        key_variable: Some("OPENCODE_API_KEY"),
        credential: CredentialKind::ApiKey,
        implemented: true,
        required_headers: &[
            ("user-agent", USER_AGENT),
            ("x-opencode-session", CONVERSATION),
        ],
        review_model: None,
        default_model: Some("kimi-k3.1-pro"),
        models_dev_key: Some("opencode"),
        key_page: Some("https://opencode.ai/auth"),
        group: ProviderGroup::Gateway,
    },
    KnownProvider {
        name: "opencode-go",
        summary: "an OpenCode Go subscription and its API key",
        base_url: Some("https://opencode.ai/zen/go/v1"),
        key_variable: Some("OPENCODE_API_KEY"),
        credential: CredentialKind::ApiKey,
        implemented: true,
        // Go routes by conversation and refuses a request without this rather
        // than degrading, so it is sent with every request rather than on the
        // ones that happen to carry a session.
        required_headers: &[
            ("user-agent", USER_AGENT),
            ("x-opencode-session", CONVERSATION),
        ],
        review_model: None,
        default_model: Some("kimi-k3.1-pro"),
        models_dev_key: Some("opencode-go"),
        key_page: Some("https://opencode.ai/auth"),
        group: ProviderGroup::Gateway,
    },
    KnownProvider {
        name: "chat_completions",
        summary: "the address of any other OpenAI-compatible service",
        base_url: None,
        key_variable: Some("OPENAI_API_KEY"),
        credential: CredentialKind::ApiKey,
        implemented: true,
        required_headers: &[],
        review_model: None,
        default_model: None,
        models_dev_key: None,
        key_page: None,
        group: ProviderGroup::Compatible,
    },
    KnownProvider {
        name: "ollama",
        summary: "models on this machine, with Ollama",
        base_url: Some("http://127.0.0.1:11434/v1"),
        key_variable: None,
        credential: CredentialKind::AnonymousLoopback,
        implemented: true,
        required_headers: &[],
        review_model: None,
        default_model: None,
        models_dev_key: None,
        key_page: None,
        group: ProviderGroup::Local,
    },
    KnownProvider {
        name: "lmstudio",
        summary: "models on this machine, with LM Studio",
        base_url: Some("http://127.0.0.1:1234/v1"),
        key_variable: None,
        credential: CredentialKind::AnonymousLoopback,
        implemented: true,
        required_headers: &[],
        review_model: None,
        default_model: None,
        models_dev_key: None,
        key_page: None,
        group: ProviderGroup::Local,
    },
    KnownProvider {
        name: "llamacpp",
        summary: "models on this machine, with llama.cpp (llama-server)",
        base_url: Some("http://127.0.0.1:8080/v1"),
        key_variable: None,
        credential: CredentialKind::AnonymousLoopback,
        implemented: true,
        required_headers: &[],
        review_model: None,
        default_model: None,
        models_dev_key: None,
        key_page: None,
        group: ProviderGroup::Local,
    },
    KnownProvider {
        name: "vllm",
        summary: "models on this machine, with vLLM",
        base_url: Some("http://127.0.0.1:8000/v1"),
        key_variable: None,
        credential: CredentialKind::AnonymousLoopback,
        implemented: true,
        required_headers: &[],
        review_model: None,
        default_model: None,
        models_dev_key: None,
        key_page: None,
        group: ProviderGroup::Local,
    },
    KnownProvider {
        name: "sglang",
        summary: "models on this machine, with SGLang",
        base_url: Some("http://127.0.0.1:30000/v1"),
        key_variable: None,
        credential: CredentialKind::AnonymousLoopback,
        implemented: true,
        required_headers: &[],
        review_model: None,
        default_model: None,
        models_dev_key: None,
        key_page: None,
        group: ProviderGroup::Local,
    },
    KnownProvider {
        name: "jan",
        summary: "models on this machine, with Jan",
        base_url: Some("http://127.0.0.1:1337/v1"),
        key_variable: None,
        credential: CredentialKind::AnonymousLoopback,
        implemented: true,
        required_headers: &[],
        review_model: None,
        default_model: None,
        models_dev_key: None,
        key_page: None,
        group: ProviderGroup::Local,
    },
];

/// The providers a person who is new to this most likely has, in the order they
/// are offered. The rest of the table is one step further, so a first choice is
/// short enough to read.
pub const COMMON_PROVIDERS: [&str; 7] = [
    "anthropic",
    "openai",
    crate::chatgpt::NAME,
    "gemini",
    "openrouter",
    "deepseek",
    "ollama",
];

/// Returns the entries of [`COMMON_PROVIDERS`].
pub fn common() -> impl Iterator<Item = &'static KnownProvider> {
    COMMON_PROVIDERS.iter().filter_map(|name| lookup(name))
}

/// Agent name sent when a provider asks its clients to identify themselves.
///
/// A provider that routes or rate-limits by client asks for a name of its own
/// rather than one shared with every HTTP library, so requests from this harness
/// are attributable to it.
pub const USER_AGENT: &str = concat!("rune/", env!("CARGO_PKG_VERSION"));

/// Returns the entry for a provider name as the user wrote it.
///
/// Matching is on the names a provider is known by, so `openai` and
/// `responses` both find the OpenAI entry. A named account finds the entry of
/// its provider, whose name is then not that of the connection.
#[must_use]
pub fn lookup(name: &str) -> Option<&'static KnownProvider> {
    let wanted = name.trim().to_ascii_lowercase();
    let wanted = account_of(&wanted);
    KNOWN_PROVIDERS
        .iter()
        .find(|entry| entry.name == wanted || aliases(entry.name).contains(&wanted))
}

/// Returns the entry a named account is connected with: that of its provider
/// under the account's own name, and without the variable, whose key is the
/// provider's unnamed account's. `None` when the provider is not in the table
/// or is not one people have accounts with.
#[must_use]
pub fn account(name: &str) -> Option<&'static KnownProvider> {
    let name = name.trim().to_ascii_lowercase();
    let account = name.strip_prefix(account_of(&name))?.get(1..)?;
    let entry = lookup(&name)
        .filter(|entry| matches!(entry.group, ProviderGroup::Direct | ProviderGroup::Gateway))?;
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte);
    if account.len() > MAX_ACCOUNT_NAME || !account.bytes().all(plain) {
        return None;
    }
    Some(named(
        format!("{}{ACCOUNT_SEPARATOR}{account}", entry.name),
        entry,
    ))
}

/// The entry `like` under another name and without its variable.
fn named(name: String, like: &KnownProvider) -> &'static KnownProvider {
    static NAMED: std::sync::Mutex<Vec<&'static KnownProvider>> = std::sync::Mutex::new(Vec::new());

    let mut named = NAMED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(known) = named.iter().find(|known| known.name == name) {
        return known;
    }
    // Kept for the process, as the table is: one for each name a person types.
    let made: &'static KnownProvider = Box::leak(Box::new(KnownProvider {
        name: Box::leak(name.into_boxed_str()),
        key_variable: None,
        ..*like
    }));
    named.push(made);
    made
}

/// Longest name of an account, in bytes.
pub const MAX_ACCOUNT_NAME: usize = 32;

/// Returns the provider that issues keys of a kind
/// [`rune_core::secrets::token_kind`] names, where only one does.
#[must_use]
pub fn issuer(kind: &str) -> Option<&'static KnownProvider> {
    lookup(match kind {
        "Anthropic key" => "anthropic",
        "OpenAI key" => "openai",
        "OpenRouter key" => "openrouter",
        "Google API key" => "gemini",
        "Groq key" => "groq",
        "xAI key" => "xai",
        _ => return None,
    })
}

/// Whether a token of this kind is what some provider gives people as a key.
#[must_use]
pub fn is_provider_key(kind: &str) -> bool {
    kind == PLAIN_KEY || issuer(kind).is_some()
}

/// What [`rune_core::secrets::token_kind`] calls a key of a shape that several
/// services give theirs.
pub const PLAIN_KEY: &str = "API key";

/// Whether a provider may have issued a key of this kind: its keys have that shape,
/// or both the key and the provider have none of their own.
#[must_use]
pub fn may_issue(entry: &KnownProvider, kind: &str) -> bool {
    let name = account_of(entry.name);
    match issuer(kind) {
        Some(issuer) => issuer.name == name,
        None => {
            kind == PLAIN_KEY
                && entry.credential == CredentialKind::ApiKey
                // Theirs are always told apart. OpenAI's older ones are not.
                && !["anthropic", "openrouter", "gemini", "groq", "xai"].contains(&name)
        }
    }
}

/// Returns an entry for a server the user gave a name of its own: what
/// `chat_completions` is, under that name and without the variable.
#[must_use]
pub fn own_server(name: &str) -> &'static KnownProvider {
    named(
        name.to_owned(),
        &KnownProvider {
            base_url: None,
            ..*lookup("chat_completions").unwrap_or(&KNOWN_PROVIDERS[0])
        },
    )
}

/// Returns the other names a provider answers to.
///
/// Present because the provider identity accepts several spellings, and a user
/// who typed one of them should find the same entry rather than be told the
/// provider is unknown.
#[must_use]
pub fn aliases(name: &str) -> &'static [&'static str] {
    rune_core::config::PROVIDER_ALIASES
        .iter()
        .find(|(preset, _)| *preset == name)
        .map_or(&[], |(_, aliases)| aliases)
}

/// Returns the presets whose name or alias resembles an unknown one, nearest
/// first and at most three.
///
/// A name resembles another when it is a likely misspelling of it, or is the
/// start of it.
#[must_use]
pub fn similar(name: &str) -> Vec<&'static str> {
    let wanted = name.trim().to_ascii_lowercase();
    if wanted.is_empty() {
        return Vec::new();
    }
    let mut found: Vec<(usize, &'static str)> = KNOWN_PROVIDERS
        .iter()
        .filter_map(|entry| {
            std::iter::once(entry.name)
                .chain(aliases(entry.name).iter().copied())
                .filter_map(|known| {
                    if wanted.len() >= 3 && known.starts_with(&wanted) {
                        return Some(0);
                    }
                    // Two edits turn a two-letter alias into anything, so
                    // half of a short name has to survive.
                    rune_core::config::typo_distance(&wanted, known)
                        .filter(|distance| distance.saturating_mul(2) <= known.len())
                })
                .min()
                .map(|distance| (distance, entry.name))
        })
        .collect();
    rune_core::sort::by_key(&mut found, |(distance, _)| *distance);
    found.into_iter().take(3).map(|(_, name)| name).collect()
}

/// Returns the endpoint of a known provider, when it has one.
#[must_use]
pub fn base_url(name: &str) -> Option<&'static str> {
    lookup(name).and_then(|entry| entry.base_url)
}

/// The address Ollama was told to serve at, in the variable it reads itself, as
/// an address of this machine: `OLLAMA_HOST` may name a port alone, or every
/// address of the machine. Absent for another machine, which nobody chose here.
#[must_use]
pub fn ollama_address(host: &str) -> Option<String> {
    let host = host.trim().trim_end_matches('/');
    let (scheme, rest) = host.split_once("://").unwrap_or(("http", host));
    let usual = |scheme: &str| match scheme {
        "https" => 443,
        // With a scheme and no port it is that of the scheme.
        "http" if host.contains("://") => 80,
        _ => 11434,
    };
    let (name, port) = match rest.rsplit_once(':') {
        Some((name, port)) if !port.contains(']') => (name, port.parse::<u16>().ok()?),
        _ => (rest, usual(scheme)),
    };
    let name = match name.trim_matches(['[', ']']) {
        "" | "0.0.0.0" | "::" | "localhost" | "127.0.0.1" => "127.0.0.1",
        "::1" => "[::1]",
        _ => return None,
    };
    (scheme == "http").then(|| format!("http://{name}:{port}/v1"))
}

/// Whether an address is that of a vendor or a gateway in the table, and not of
/// a server somebody set up themselves.
#[must_use]
pub fn is_hosted(url: &str) -> bool {
    let host = crate::compat::host_from_url(url);
    KNOWN_PROVIDERS
        .iter()
        .filter(|entry| entry.group != ProviderGroup::Local)
        .filter_map(|entry| entry.base_url)
        .any(|known| crate::compat::host_from_url(known) == host)
}

/// Where a provider that lists its models to anybody says something about the key in use,
/// by its own documentation: a wrong key is refused there, and nothing is charged.
#[must_use]
pub fn key_check(name: &str) -> Option<&'static str> {
    match account_of(name) {
        "openrouter" => Some("/key"),
        "vercel" => Some("/credits"),
        _ => None,
    }
}

/// Returns the variable a credential for a provider is read from.
///
/// Falls back to the credential layer for a provider that is not in the table,
/// so a name the user made up still reads a variable if one is configured for
/// it. A named account has none: what is exported is the unnamed one's.
#[must_use]
pub fn key_variable(name: &str) -> Option<&'static str> {
    lookup(name)
        .filter(|_| !is_account(name))
        .and_then(|entry| entry.key_variable)
        .or_else(|| crate::auth::default_variables(name).first().copied())
}

/// Selects the wire dialect used for this provider's requests and diagnostics.
#[must_use]
pub fn dialect_for(provider: &Provider) -> Box<dyn crate::provider::Provider> {
    match provider.dialect() {
        "anthropic" => Box::new(crate::anthropic::Anthropic),
        "responses" if crate::chatgpt::is_plan(provider.as_str()) => Box::new(crate::chatgpt::Plan),
        "responses" => Box::new(crate::responses::Responses),
        "gemini" => Box::new(crate::gemini::Gemini),
        _ => Box::new(crate::chat_completions::ChatCompletions),
    }
}

/// Returns how a provider expects its credential to be presented.
///
/// Anthropic reads the key from its own header and refuses a bearer token for
/// it. Gemini uses `x-goog-api-key`; other dialects take a bearer token.
#[must_use]
pub fn auth_style(provider: &Provider) -> crate::transport::AuthStyle {
    match provider.dialect() {
        "anthropic" => crate::transport::AuthStyle::ApiKeyHeader,
        "gemini" => crate::transport::AuthStyle::GoogleApiKeyHeader,
        _ => crate::transport::AuthStyle::Bearer,
    }
}

/// Builds the endpoint a request is sent to, with the headers its provider needs.
///
/// A provider that routes by conversation or asks its clients to identify
/// themselves states that in the provider table, so the headers are applied here
/// rather than at each call site. A caller that builds its own endpoint would
/// otherwise reach the provider without them and be refused. The credential is
/// presented the way [`auth_style`] says, for the same reason. The user's
/// `configured` headers follow, so a value for a required name replaces it.
#[must_use]
pub fn endpoint(
    provider: &Provider,
    base_url: &str,
    credential: &str,
    offline: bool,
    configured: &[(String, String)],
) -> crate::transport::Endpoint {
    let name = provider.as_str();
    let mut endpoint = crate::transport::Endpoint::new(base_url.to_owned(), credential.to_owned())
        .with_auth(auth_style(provider))
        .offline(offline);
    if let Some(account) = name.strip_prefix(account_of(name)) {
        account.clone_into(&mut endpoint.account);
    }
    for (header, value) in lookup(name)
        .map(|entry| entry.required_headers)
        .unwrap_or_default()
    {
        if !configured
            .iter()
            .any(|(own, _)| own.eq_ignore_ascii_case(header))
        {
            let value = if *value == CONVERSATION {
                conversation_id()
            } else {
                value
            };
            endpoint = endpoint.with_header(*header, value);
        }
    }
    for (header, value) in configured {
        endpoint = endpoint.with_header(header.clone(), value.clone());
    }
    endpoint
}

/// Renders the providers a user can connect.
///
/// Each line names the provider and what it needs, so a user can choose without
/// reading documentation. The credential variable is shown because a user who
/// already has it exported can skip storing one. Entries are listed under the
/// heading of their group and numbered by their position in the table, which
/// is the number a choice accepts.
#[must_use]
pub fn render_choices() -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    // The generic entry's long name runs past the column rather than pushing
    // every other summary to the right.
    let width = KNOWN_PROVIDERS
        .iter()
        .filter(|entry| entry.group != ProviderGroup::Compatible)
        .map(|entry| entry.name.len())
        .max()
        .unwrap_or(0);
    let mut group = None;
    for (position, entry) in KNOWN_PROVIDERS.iter().enumerate() {
        if group != Some(entry.group) {
            group = Some(entry.group);
            let _ = writeln!(out, "{}", entry.group.heading());
        }
        let number = position.saturating_add(1);
        let _ = writeln!(
            out,
            "{number:>3}. {:<width$}  {}",
            entry.name, entry.summary
        );
        let second = if entry.group == ProviderGroup::Local {
            Some("no key needed (loopback only)".to_owned())
        } else if entry.credential == CredentialKind::SignIn {
            Some("no key needed, you sign in in the browser".to_owned())
        } else {
            let mut needs = Vec::new();
            if entry.base_url.is_none() {
                needs.push("an endpoint");
            }
            if let Some(variable) = entry.key_variable {
                needs.push(variable);
            }
            (!needs.is_empty()).then(|| format!("needs {}", needs.join(", ")))
        };
        if let Some(second) = second {
            let _ = writeln!(out, "     {:<width$}  {second}", "");
        }
    }
    out.trim_end().to_owned()
}

/// Renders the providers most people have, each with the number it is chosen
/// by. They are numbered as they are shown, so an answer is a number of this list.
#[must_use]
pub fn render_common() -> String {
    use std::fmt::Write as _;

    let width = common().map(|entry| entry.name.len()).max().unwrap_or(0);
    let mut out = String::new();
    for (position, entry) in common().enumerate() {
        let number = position.saturating_add(1);
        let _ = writeln!(
            out,
            "{number:>3}. {:<width$}  {}",
            entry.name, entry.summary
        );
    }
    out.trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_short_list_names_real_entries_and_counts_them() {
        assert_eq!(common().count(), COMMON_PROVIDERS.len());
        let rendered = render_common();
        assert_eq!(rendered.lines().count(), COMMON_PROVIDERS.len());
        for ((at, row), entry) in rendered.lines().enumerate().zip(common()) {
            let begins = format!("{:>3}. {}", at + 1, entry.name);
            assert!(row.starts_with(&begins), "{rendered}");
        }
    }

    #[test]
    fn every_named_provider_is_unique_and_implemented() {
        let mut seen = std::collections::HashSet::new();
        for entry in KNOWN_PROVIDERS {
            assert!(seen.insert(entry.name), "duplicate {}", entry.name);
            assert!(
                entry.implemented,
                "{} is offered but not implemented",
                entry.name
            );
            assert!(
                !entry.summary.is_empty(),
                "{} has no summary to show",
                entry.name
            );
        }
    }

    #[test]
    fn a_provider_is_found_by_every_name_it_answers_to() {
        for entry in KNOWN_PROVIDERS {
            assert!(
                lookup(entry.name).is_some_and(|found| found.name == entry.name),
                "{} was not found by its own name",
                entry.name
            );
            for alias in aliases(entry.name) {
                assert!(
                    lookup(alias).is_some_and(|found| found.name == entry.name),
                    "`{alias}` did not find {}",
                    entry.name
                );
            }
        }
    }

    /// What depends on who the provider is holds for its accounts, and the
    /// exported key does not.
    #[test]
    fn a_named_account_is_all_its_provider_is_but_for_the_key() {
        for entry in KNOWN_PROVIDERS {
            let name = format!("{}@work", entry.name);
            let direct = matches!(entry.group, ProviderGroup::Direct | ProviderGroup::Gateway);
            let Some(account) = account(&name) else {
                assert!(!direct, "{name}");
                continue;
            };
            assert!(direct, "{name}");
            assert_eq!(account.name, name);
            assert_eq!(account.key_variable, None);
            assert_eq!(key_variable(&name), None);
            assert!(crate::auth::default_variables(&name).is_empty());
            let (own, other) = (entry.provider(), account.provider());
            assert_eq!(other.as_str(), name);
            assert_eq!(own.dialect(), other.dialect(), "{name}");
            assert_eq!(auth_style(&own), auth_style(&other), "{name}");
            assert_eq!(base_url(&name), entry.base_url);
            assert_eq!(crate::models_dev::catalog_key(&name), entry.models_dev_key);
            assert_eq!(crate::compat::canonical_preset(&name), entry.name);
            assert_eq!(
                crate::chatgpt::is_plan(&name),
                crate::chatgpt::is_plan(entry.name)
            );
            assert_eq!(
                endpoint(&other, "https://a.test", "", false, &[]).account,
                "@work"
            );
            assert_eq!(endpoint(&own, "https://a.test", "", false, &[]).account, "");
        }
        // An alias is the provider's name, and the same account is made once.
        let kimi = account("Kimi@Work").expect("an account");
        assert_eq!(kimi.name, "moonshot@work");
        assert!(std::ptr::eq(kimi, account("moonshot@work").expect("known")));
        for none in [
            "anthropic",
            "anthropic@",
            "@work",
            "anthropic@a b",
            "mine@work",
        ] {
            assert!(account(none).is_none(), "{none}");
        }
        assert!(account(&format!("anthropic@{}", "x".repeat(33))).is_none());
    }

    #[test]
    fn an_unknown_name_is_not_invented() {
        assert!(lookup("some-local-server").is_none());
        assert!(base_url("some-local-server").is_none());
    }

    #[test]
    fn a_provider_without_an_endpoint_says_so() {
        let entry = lookup("chat_completions").expect("known");
        assert!(
            entry.base_url.is_none(),
            "a compatible endpoint has no home"
        );
        let rendered = render_choices();
        assert!(
            rendered.contains("needs an endpoint"),
            "the choice does not say an endpoint is required: {rendered}"
        );
    }

    #[test]
    fn the_table_agrees_with_the_transport() {
        // The endpoint and the variable are read from here by the connection
        // command, so a disagreement with the credential layer would prompt for
        // a variable the transport never reads.
        assert_eq!(base_url("anthropic"), Some("https://api.anthropic.com"));
        assert_eq!(key_variable("anthropic"), Some("ANTHROPIC_API_KEY"));
        assert_eq!(key_variable("openai"), Some("OPENAI_API_KEY"));
        assert_eq!(key_variable("chat_completions"), Some("OPENAI_API_KEY"));
    }

    #[test]
    fn the_two_opencode_tiers_are_distinct_endpoints() {
        // One is a pay-per-use gateway and the other a subscription. They share
        // a key but not a base URL, so a connection that selected the wrong one
        // would reach a tier the user had not paid for.
        assert_eq!(base_url("opencode"), Some("https://opencode.ai/zen/v1"));
        assert_eq!(
            base_url("opencode-go"),
            Some("https://opencode.ai/zen/go/v1")
        );
        assert_ne!(base_url("opencode"), base_url("opencode-go"));
    }

    #[test]
    fn a_provider_that_requires_a_header_declares_both_parts() {
        for entry in KNOWN_PROVIDERS {
            for (name, value) in entry.required_headers {
                assert!(!name.is_empty(), "{} has an empty header name", entry.name);
                assert!(
                    !value.is_empty(),
                    "{} sends an empty value for {name}, which a gateway treats as absent",
                    entry.name
                );
            }
        }
    }

    #[test]
    fn each_gateway_gets_the_session_header_it_documents_and_nobody_else_one() {
        for entry in KNOWN_PROVIDERS {
            let expected = match entry.name {
                "opencode" | "opencode-go" => Some("x-opencode-session"),
                "openrouter" | "vercel" => Some("x-session-id"),
                _ => None,
            };
            let sent = entry
                .required_headers
                .iter()
                .find(|(_, value)| *value == CONVERSATION)
                .map(|(name, _)| *name);
            assert_eq!(sent, expected, "{}", entry.name);
        }
    }

    #[test]
    fn a_conversation_is_named_the_same_after_a_resume_and_hides_the_session() {
        let name = conversation_named("abc123");
        assert_eq!(name, conversation_named("abc123"));
        assert_ne!(name, conversation_named("abc124"));
        assert!(!name.contains("abc123"), "{name}");
        assert!(name.len() <= 256, "{name}");
    }

    #[test]
    fn the_conversation_value_is_random_per_process_and_stable_within_it() {
        let first = conversation_id();
        assert!(first.starts_with("rune-"), "{first}");
        assert!(first.len() > "rune-".len() + 8, "{first}");
        assert_eq!(conversation_id(), first);
        assert_ne!(first, CONVERSATION);
    }

    #[test]
    fn a_client_identifies_itself_rather_than_looking_like_a_library() {
        assert!(USER_AGENT.starts_with("rune/"), "{USER_AGENT}");
        let entry = lookup("opencode").expect("known");
        assert!(
            entry
                .required_headers
                .iter()
                .any(|(name, _)| *name == "user-agent")
        );
    }

    #[test]
    fn every_preset_has_a_catalog_key_or_says_none() {
        for entry in KNOWN_PROVIDERS {
            let undescribed =
                entry.name == "chat_completions" || entry.group == ProviderGroup::Local;
            assert_eq!(
                entry.models_dev_key.is_none(),
                undescribed,
                "{} has the wrong catalog key",
                entry.name
            );
        }
    }

    #[test]
    fn the_new_presets_reach_their_published_endpoints() {
        let expect = |name: &str, url: &str, variable: Option<&str>| {
            let entry = lookup(name).expect("known");
            assert_eq!(entry.base_url, Some(url), "{name}");
            assert_eq!(entry.key_variable, variable, "{name}");
            assert_eq!(
                crate::auth::default_variables(name).first().copied(),
                variable,
                "{name}"
            );
        };
        expect(
            "deepseek",
            "https://api.deepseek.com",
            Some("DEEPSEEK_API_KEY"),
        );
        expect("zai", "https://api.z.ai/api/paas/v4", Some("ZAI_API_KEY"));
        expect(
            "moonshot",
            "https://api.moonshot.ai/v1",
            Some("MOONSHOT_API_KEY"),
        );
        expect(
            "minimax",
            "https://api.minimax.io/v1",
            Some("MINIMAX_API_KEY"),
        );
        expect("xai", "https://api.x.ai/v1", Some("XAI_API_KEY"));
        expect(
            "groq",
            "https://api.groq.com/openai/v1",
            Some("GROQ_API_KEY"),
        );
        expect(
            "mistral",
            "https://api.mistral.ai/v1",
            Some("MISTRAL_API_KEY"),
        );
        expect(
            "openrouter",
            "https://openrouter.ai/api/v1",
            Some("OPENROUTER_API_KEY"),
        );
        expect(
            "vercel",
            "https://ai-gateway.vercel.sh/v1",
            Some("AI_GATEWAY_API_KEY"),
        );
        expect("lmstudio", "http://127.0.0.1:1234/v1", None);
        expect("llamacpp", "http://127.0.0.1:8080/v1", None);
        expect("vllm", "http://127.0.0.1:8000/v1", None);
        expect("sglang", "http://127.0.0.1:30000/v1", None);
        expect("jan", "http://127.0.0.1:1337/v1", None);
        assert_eq!(
            crate::auth::default_variables("zai"),
            &["ZAI_API_KEY", "ZHIPU_API_KEY"]
        );
        for local in ["lmstudio", "llamacpp"] {
            let entry = lookup(local).expect("known");
            assert_eq!(entry.credential, CredentialKind::AnonymousLoopback);
        }
    }

    #[test]
    fn every_preset_with_known_models_has_a_default_that_calls_tools() {
        for entry in KNOWN_PROVIDERS {
            let Some(key) = entry.models_dev_key else {
                assert_eq!(entry.default_model, None, "{}", entry.name);
                continue;
            };
            let model = entry
                .default_model
                .unwrap_or_else(|| panic!("{} has no default model", entry.name));
            let listed = crate::models_dev::built_in(key)
                .unwrap_or_else(|| panic!("the built-in table has no {key}"));
            for model in [Some(model), entry.review_model].into_iter().flatten() {
                let described = listed.get(model).unwrap_or_else(|| {
                    panic!("no {key} {model} in the built-in table; run cargo xtask prices")
                });
                assert_eq!(described.tools, Some(true), "{key} {model}");
                assert!(described.context.is_some(), "{key} {model}");
                assert!(described.prices.is_some(), "{key} {model}");
            }
        }
    }

    #[test]
    fn a_choice_says_what_the_user_has_rather_than_a_protocol() {
        for entry in KNOWN_PROVIDERS {
            for jargon in ["Messages API", "Responses", "Generate Content", "route"] {
                assert!(
                    !entry.summary.contains(jargon),
                    "{}: {}",
                    entry.name,
                    entry.summary
                );
            }
        }
    }

    #[test]
    fn a_mistyped_name_finds_the_ones_it_resembles() {
        assert_eq!(similar("antropic"), ["anthropic"]);
        assert_eq!(similar("open-router"), ["openrouter"]);
        assert_eq!(similar("openia").first(), Some(&"openai"));
        assert_eq!(similar("deep"), ["deepseek"]);
        assert_eq!(similar("Grock"), ["xai", "groq"]);
        assert!(similar("foo").is_empty(), "{:?}", similar("foo"));
        assert!(similar("nosuch").is_empty(), "{:?}", similar("nosuch"));
        assert!(similar("").is_empty());
    }

    #[test]
    fn only_a_service_of_the_table_is_hosted() {
        for url in [
            "https://api.openai.com/v1",
            "https://eu.api.openai.com/v1",
            "https://OPENROUTER.ai/api/v1/",
            "https://api.deepseek.com/beta",
        ] {
            assert!(is_hosted(url), "{url}");
        }
        for url in [
            "http://127.0.0.1:11434/v1",
            "http://localhost:1234/v1",
            "https://models.example.test/v1",
            "http://127.0.0.1:8080/api.openai.com",
        ] {
            assert!(!is_hosted(url), "{url}");
        }
    }

    #[test]
    fn ollama_is_found_where_it_was_told_to_serve() {
        for (host, address) in [
            ("0.0.0.0", Some("http://127.0.0.1:11434/v1")),
            ("0.0.0.0:5000", Some("http://127.0.0.1:5000/v1")),
            (":5000", Some("http://127.0.0.1:5000/v1")),
            ("127.0.0.1", Some("http://127.0.0.1:11434/v1")),
            ("localhost:11500", Some("http://127.0.0.1:11500/v1")),
            ("http://localhost:11500/", Some("http://127.0.0.1:11500/v1")),
            ("http://localhost", Some("http://127.0.0.1:80/v1")),
            ("[::1]:5000", Some("http://[::1]:5000/v1")),
            ("[::]:5000", Some("http://127.0.0.1:5000/v1")),
            // Somebody else's machine, or nothing that can be used.
            ("192.168.1.20:11434", None),
            ("models.example.test", None),
            ("https://localhost:11434", None),
            ("localhost:port", None),
        ] {
            assert_eq!(ollama_address(host).as_deref(), address, "{host}");
        }
    }

    #[test]
    fn choices_are_grouped_and_numbered() {
        let rendered = render_choices();
        assert_eq!(KNOWN_PROVIDERS.len(), 22);
        let lines: Vec<&str> = rendered.lines().collect();
        let headings = [
            "Direct from the model vendor",
            "Gateways",
            "Any compatible endpoint",
            "Local servers",
        ];
        let at: Vec<usize> = headings
            .iter()
            .map(|heading| {
                lines
                    .iter()
                    .position(|line| line == heading)
                    .unwrap_or_else(|| panic!("no `{heading}` heading: {rendered}"))
            })
            .collect();
        assert!(at.windows(2).all(|pair| pair[0] < pair[1]), "{rendered}");

        assert!(
            rendered.contains("  1. anthropic    a Claude API key, from Anthropic\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains(&format!("\n{}needs ANTHROPIC_API_KEY\n", " ".repeat(18))),
            "{rendered}"
        );
        assert!(rendered.contains("\n  5. deepseek "), "{rendered}");
        assert!(rendered.contains("\n 12. openrouter   "), "{rendered}");
        assert!(
            rendered.contains("\n 16. chat_completions  the address"),
            "{rendered}"
        );
        assert!(
            rendered.contains("\n 17. ollama       models on this machine"),
            "{rendered}"
        );
        assert!(rendered.contains("\n 19. llamacpp "), "{rendered}");

        for (position, entry) in KNOWN_PROVIDERS.iter().enumerate() {
            let prefix = format!("{:>3}. {} ", position.saturating_add(1), entry.name);
            let line = lines
                .iter()
                .position(|line| line.starts_with(&prefix))
                .unwrap_or_else(|| panic!("`{prefix}` is not listed: {rendered}"));
            let heading = at
                .iter()
                .rposition(|start| *start < line)
                .expect("under a heading");
            assert_eq!(
                headings[heading],
                entry.group.heading(),
                "{} is under the wrong heading",
                entry.name
            );
            if entry.group == ProviderGroup::Local {
                assert_eq!(
                    lines.get(line.saturating_add(1)).map(|next| next.trim()),
                    Some("no key needed (loopback only)"),
                    "{}",
                    entry.name
                );
            }
        }
    }

    #[test]
    fn every_choice_renders_one_line_per_provider() {
        let rendered = render_choices();
        for entry in KNOWN_PROVIDERS {
            assert!(
                rendered.contains(entry.name),
                "{} is missing from the choices",
                entry.name
            );
        }
    }
}

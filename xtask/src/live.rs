//! One tiny paid request to each model Rune picks on its own, before a release.
//!
//! A vendor can change what a new model version accepts without a word, and
//! the scripted tests cannot know. This sends each vendor whose key is exported
//! one request shaped as Rune shapes it, with a tool and the least reasoning
//! the model takes, and says who refused.
//!
//! It costs money, so it says the most it can cost first, sends nothing without
//! `--yes`, and never runs in CI.

use std::fmt::Write as _;
use std::time::Duration;

use rune_core::config::Effort;
use rune_net::compat::explain;
use rune_net::fetch::Fetch;
use rune_net::models_dev;
use rune_net::provider::RequestPlan;
use rune_net::providers::{self, CredentialKind, KnownProvider};
use rune_net::transport::{self, RequestTimeouts};

/// Longest answer asked for. Reasoning counts towards it at every vendor.
const ANSWER_TOKENS: u64 = 64;

/// Tokens a vendor may add to a request of its own, such as for its tools.
const ADDED_TOKENS: u64 = 1_000;

/// The most a run may cost, in millionths of a dollar: five cents.
const MOST_MICROS: u64 = 50_000;

/// How long one vendor has to answer.
const PATIENCE: Duration = Duration::from_secs(90);

/// Where the published prices come from.
const PRICES_URL: &str = "https://models.dev/api.json";

/// What the command was asked to do.
#[derive(Debug, Default, PartialEq, Eq)]
struct Options {
    /// Send the requests, rather than say what they would cost.
    yes: bool,
    /// Providers to try; all of them when empty.
    only: Vec<String>,
}

fn parse(args: &[String]) -> Result<Options, String> {
    let mut options = Options::default();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--yes" => options.yes = true,
            "--only" => {
                let name = args.next().ok_or("--only takes a provider name")?;
                let entry = providers::lookup(name)
                    .ok_or_else(|| format!("`{name}` is not a provider Rune knows"))?;
                options.only.push(entry.name.to_owned());
            }
            other => {
                return Err(format!(
                    "`{other}` is not a flag; live-models takes --yes and --only <provider>"
                ));
            }
        }
    }
    Ok(options)
}

/// Runs the task.
pub fn run(args: &[String]) -> Result<(), String> {
    let options = parse(args)?;
    let variable = |name: &str| {
        std::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
    };
    refuse_in_ci(&variable)?;
    let prices = transport::fetch_url(PRICES_URL, "application/json", Duration::from_secs(30))
        .map_err(|err| format!("no prices, so the cost cannot be stated: {}", err.message()))?;
    let prices = String::from_utf8(prices.body)
        .map_err(|_| "the price list is not UTF-8, so the cost cannot be stated".to_owned())?;
    check(
        &options,
        &variable,
        &prices,
        &|entry| entry.base_url.unwrap_or_default().to_owned(),
        &transport::agent(),
        &mut |line| println!("{line}"),
    )
}

/// Paid requests on every push would be an open tap, and a key on a build
/// machine is one more place to lose it.
fn refuse_in_ci(variable: &dyn Fn(&str) -> Option<String>) -> Result<(), String> {
    if variable("CI").is_some() {
        return Err("live-models sends paid requests and does not run in CI".to_owned());
    }
    Ok(())
}

/// One request that is ready to be sent.
struct Probe {
    entry: &'static KnownProvider,
    plan: RequestPlan,
    /// The request as it goes out.
    body: String,
    base_url: String,
    key: String,
    prices: models_dev::Prices,
    /// The most it can cost, in millionths of a dollar.
    most: u64,
}

/// Says what can be tried and what it can cost at most, then tries it when told
/// to. Fails when a vendor refused, or when the cost has no safe bound.
fn check(
    options: &Options,
    variable: &dyn Fn(&str) -> Option<String>,
    prices: &str,
    base_url: &dyn Fn(&KnownProvider) -> String,
    client: &dyn Fetch,
    say: &mut dyn FnMut(String),
) -> Result<(), String> {
    let mut probes = Vec::new();
    for entry in providers::KNOWN_PROVIDERS {
        if entry.credential != CredentialKind::ApiKey
            || !(options.only.is_empty() || options.only.iter().any(|name| name == entry.name))
        {
            continue;
        }
        let mut skip = |why: &str| say(format!("skipped  {:<17}{why}", entry.name));
        let mut models: Vec<&str> = entry.default_model.into_iter().collect();
        models.extend(entry.review_model.filter(|model| !models.contains(model)));
        if models.is_empty() {
            skip("no model of its own");
            continue;
        }
        let names = rune_net::auth::default_variables(entry.name);
        let Some(key) = names.iter().find_map(|name| variable(name)) else {
            skip(&format!("{} is not set", names.join(" or ")));
            continue;
        };
        let known = entry
            .models_dev_key
            .and_then(|name| models_dev::parse(prices, name));
        for model in models {
            let Some(prices) = known
                .as_ref()
                .and_then(|known| known.get(model))
                .and_then(|limits| limits.prices)
            else {
                skip(&format!("{model} has no published price to bound its cost"));
                continue;
            };
            let base_url = base_url(entry);
            let plan = request(entry, &base_url, model);
            let body = body(entry, &plan)?;
            let most = most_it_can_cost(&body, &prices);
            probes.push(Probe {
                entry,
                plan,
                body,
                base_url,
                key: key.clone(),
                prices,
                most,
            });
        }
    }
    let most = probes
        .iter()
        .fold(0_u64, |total, probe| total.saturating_add(probe.most));
    say(format!(
        "{} requests of at most {ANSWER_TOKENS} answer tokens each can cost at most ${} together",
        probes.len(),
        models_dev::dollars(most)
    ));
    if most > MOST_MICROS {
        return Err(format!(
            "that is over the ${} this may spend; name fewer providers with --only",
            models_dev::dollars(MOST_MICROS)
        ));
    }
    if probes.is_empty() {
        return Ok(());
    }
    if !options.yes {
        for probe in &probes {
            say(format!(
                "would try {:<16}{}",
                probe.entry.name, probe.plan.model
            ));
        }
        say("nothing was sent; add --yes to send them".to_owned());
        return Ok(());
    }
    let mut spent = 0_u64;
    let mut refused = Vec::new();
    for probe in &probes {
        match send(client, probe) {
            Ok(cost) => {
                spent = spent.saturating_add(cost);
                say(format!(
                    "ok       {:<17}{} (effort {})",
                    probe.entry.name,
                    probe.plan.model,
                    probe.plan.effort.as_str()
                ));
            }
            Err(why) => {
                say(format!(
                    "REFUSED  {:<17}{} (effort {}): {why}",
                    probe.entry.name,
                    probe.plan.model,
                    probe.plan.effort.as_str()
                ));
                refused.push(probe.plan.model.clone());
            }
        }
    }
    say(format!("spent about ${}", models_dev::dollars(spent)));
    if refused.is_empty() {
        Ok(())
    } else {
        Err(format!("refused by {}", refused.join(", ")))
    }
}

/// Builds the request as Rune builds one, only smaller: a tool is listed, since
/// its schema is part of what a vendor checks, and the reasoning is the least
/// the model takes, since turning it down is what a new version last refused.
fn request(entry: &KnownProvider, base_url: &str, model: &str) -> RequestPlan {
    let resolved = explain(entry.name, Some(base_url), model);
    let dialect = providers::dialect_for(&entry.provider());
    let mut plan = RequestPlan::new(model);
    "Answer in one word.".clone_into(&mut plan.instructions);
    plan.messages = transport::one_shot_messages("Say ok.");
    plan.tools = vec![rune_net::ToolSpec {
        name: "look_up".to_owned(),
        description: "Look up a word.".to_owned(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": { "word": { "type": "string" } },
            "required": ["word"],
        }),
    }];
    plan.max_output_tokens = Some(ANSWER_TOKENS);
    plan.effort = [
        Effort::None,
        Effort::Minimal,
        Effort::Low,
        Effort::Medium,
        Effort::High,
    ]
    .into_iter()
    .find(|effort| {
        resolved.model.efforts.contains(effort) && dialect.capabilities().efforts.contains(effort)
    })
    .unwrap_or(Effort::Auto);
    plan.compat = resolved.endpoint;
    plan.traits = resolved.model;
    if rune_net::compat::accepts_sampling(&plan.traits, plan.effort, &plan.compat) {
        plan.sampling = plan.traits.sampling;
    }
    plan
}

/// Writes the request the way its dialect does.
///
/// Rune leaves the answer limit out of the Responses dialect. Here the answer
/// has to be bounded for the cost to be, so it is put in.
fn body(entry: &KnownProvider, plan: &RequestPlan) -> Result<String, String> {
    let dialect = providers::dialect_for(&entry.provider());
    let mut body = dialect
        .build_request(plan)
        .map_err(|err| format!("{}: {}", plan.model, err.message()))?;
    if dialect.name() == "responses" {
        body["max_output_tokens"] = serde_json::json!(ANSWER_TOKENS);
    }
    Ok(body.to_string())
}

/// Bounds the cost of a request: no token is shorter than a byte, so its length
/// is more tokens than it can have, and every one is taken at the dearest rate.
fn most_it_can_cost(body: &str, prices: &models_dev::Prices) -> u64 {
    let input = u64::try_from(body.len())
        .unwrap_or(u64::MAX)
        .saturating_add(ADDED_TOKENS);
    let dearest = prices.input.max(prices.cache_write.unwrap_or_default());
    let micros = u128::from(input)
        .saturating_mul(u128::from(dearest))
        .saturating_add(u128::from(ANSWER_TOKENS).saturating_mul(u128::from(prices.output)))
        .div_ceil(1_000_000);
    u64::try_from(micros).unwrap_or(u64::MAX)
}

/// Sends one request, once, and returns what it cost. A reply cut off by the
/// answer limit is as good as any: the request was accepted.
fn send(client: &dyn Fetch, probe: &Probe) -> Result<u64, String> {
    let provider = probe.entry.provider();
    let endpoint = providers::endpoint(&provider, &probe.base_url, &probe.key, false, &[]);
    let outcome = transport::stream_completion_encoded(
        client,
        &endpoint,
        providers::dialect_for(&provider).as_ref(),
        &probe.plan,
        Some(probe.body.clone()),
        RequestTimeouts {
            head: PATIENCE,
            idle: PATIENCE,
            total: Some(PATIENCE),
        },
        &|| false,
        &mut |_| {},
    )
    .map_err(|err| {
        let mut why = err.message().to_owned();
        if let Some(status) = err.status() {
            let _ = write!(why, " (HTTP {status})");
        }
        // A vendor may quote the key it refused.
        why.replace(&probe.key, "[key]")
    })?;
    Ok(models_dev::cost_of(
        Some(probe.prices),
        &outcome.usage,
        transport::now_timestamp(),
    )
    .unwrap_or(probe.most))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::indexing_slicing)]

    use super::*;
    use rune_testkit::routes::{Asked, Reply, RouteServer};
    use serde_json::json;

    const KEY: &str = "sk-live-0123456789abcdef";

    /// A price list naming every model Rune picks, at these dollars a million.
    fn prices(input: f64, output: f64) -> String {
        let mut list = serde_json::Map::new();
        for entry in providers::KNOWN_PROVIDERS {
            // A plan has the vendor's entry and none of these prices.
            let priced = entry.credential == CredentialKind::ApiKey;
            let Some(key) = entry.models_dev_key.filter(|_| priced) else {
                continue;
            };
            let models: serde_json::Map<String, serde_json::Value> = entry
                .default_model
                .into_iter()
                .chain(entry.review_model)
                .map(|model| {
                    (
                        model.to_owned(),
                        json!({"cost": {"input": input, "output": output}, "limit": {"context": 1000, "output": 100}}),
                    )
                })
                .collect();
            list.insert(key.to_owned(), json!({ "models": models }));
        }
        serde_json::Value::Object(list).to_string()
    }

    /// Answers every dialect with one word, except the models in `refuses`.
    fn vendors(refuses: &'static [&'static str]) -> RouteServer {
        RouteServer::start(move |asked| {
            if refuses.iter().any(|model| asked.body.contains(model)) {
                return Reply::error(
                    400,
                    &json!({"error": {"message": format!("thinking.type is not supported (request of {KEY})")}}),
                );
            }
            if asked.path.ends_with("/messages") {
                return Reply::events(&[
                    json!({"type":"message_start","message":{"id":"m","role":"assistant","content":[],
                        "usage":{"input_tokens":300,"output_tokens":1}}}),
                    json!({"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"output_tokens":64}}),
                    json!({"type":"message_stop"}),
                ]);
            }
            if asked.path.ends_with("/responses") {
                return Reply::events(&[
                    json!({"type":"response.output_text.delta","delta":"ok"}),
                    json!({"type":"response.completed","response":{"status":"completed","output":[]}}),
                ]);
            }
            if asked.path.contains("generateContent") || asked.path.contains("GenerateContent") {
                return Reply::events(&[json!({"candidates":[{"content":{"role":"model",
                    "parts":[{"text":"ok"}]},"finishReason":"STOP"}]})]);
            }
            Reply::chat(
                &["ok"],
                &json!({"prompt_tokens": 300, "completion_tokens": 2}),
            )
        })
    }

    struct Ran {
        result: Result<(), String>,
        said: String,
        asked: Vec<Asked>,
    }

    /// Runs the check against a fake, with a key in each of `keys`.
    fn ran(args: &[&str], keys: &[&str], prices: &str, refuses: &'static [&'static str]) -> Ran {
        let server = vendors(refuses);
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        let mut said = String::new();
        let result = check(
            &parse(&args).expect("options"),
            &|name| keys.contains(&name).then(|| KEY.to_owned()),
            prices,
            &|entry| format!("{}/{}/v1", server.address(), entry.name),
            &transport::agent(),
            &mut |line| {
                said.push_str(&line);
                said.push('\n');
            },
        );
        Ran {
            result,
            said,
            asked: server.asked(),
        }
    }

    /// Every variable any provider reads its key from.
    fn all_keys() -> Vec<&'static str> {
        providers::KNOWN_PROVIDERS
            .iter()
            .flat_map(|entry| {
                rune_net::auth::default_variables(entry.name)
                    .iter()
                    .copied()
            })
            .collect()
    }

    #[test]
    fn a_vendor_without_a_key_is_skipped_by_name() {
        let ran = ran(&["--yes"], &["DEEPSEEK_API_KEY"], &prices(1.0, 2.0), &[]);
        assert_eq!(ran.result, Ok(()), "{}", ran.said);
        for entry in providers::KNOWN_PROVIDERS {
            let skipped = ran
                .said
                .lines()
                .any(|line| line.starts_with(&format!("skipped  {} ", entry.name)));
            let expected = entry.credential == CredentialKind::ApiKey && entry.name != "deepseek";
            assert_eq!(skipped, expected, "{}: {}", entry.name, ran.said);
        }
        assert!(
            ran.said.contains("ANTHROPIC_API_KEY is not set"),
            "{}",
            ran.said
        );
        assert_eq!(ran.asked.len(), 1);
        assert!(ran.said.contains("ok       deepseek"), "{}", ran.said);
    }

    #[test]
    fn the_cost_is_stated_first_and_nothing_is_sent_without_a_yes() {
        let ran = ran(&[], &["ANTHROPIC_API_KEY"], &prices(1.0, 5.0), &[]);
        assert_eq!(ran.result, Ok(()));
        assert!(ran.said.contains("can cost at most $0.00"), "{}", ran.said);
        assert!(ran.said.contains("nothing was sent"), "{}", ran.said);
        assert!(ran.asked.is_empty(), "{:?}", ran.asked);
    }

    #[test]
    fn every_family_is_sent_one_small_request_and_a_refusal_fails_the_check() {
        let ran = ran(
            &["--yes"],
            &all_keys(),
            &prices(0.5, 2.0),
            &["claude-sonnet-5-6"],
        );
        let refused = ran.result.expect_err("one refused");
        assert_eq!(refused, "refused by claude-sonnet-5-6");
        assert!(ran.said.contains("REFUSED  anthropic"), "{}", ran.said);
        assert!(!ran.said.contains(KEY), "a key was printed: {}", ran.said);

        let models: usize = providers::KNOWN_PROVIDERS
            .iter()
            // Without a key there is nothing to ask with.
            .filter(|entry| entry.credential == CredentialKind::ApiKey)
            .map(|entry| {
                usize::from(entry.default_model.is_some())
                    + usize::from(
                        entry
                            .review_model
                            .is_some_and(|model| Some(model) != entry.default_model),
                    )
            })
            .sum();
        assert_eq!(ran.asked.len(), models, "each once, a refusal too");
        for asked in &ran.asked {
            assert!(asked.body.len() < 1000, "{}", asked.body);
            assert!(asked.body.contains("look_up"), "{}", asked.body);
            let body = asked.json();
            let limit = [
                "/max_tokens",
                "/max_completion_tokens",
                "/max_output_tokens",
                "/generationConfig/maxOutputTokens",
            ]
            .into_iter()
            .find_map(|field| body.pointer(field));
            assert_eq!(limit, Some(&json!(64)), "no answer limit: {body}");
        }
    }

    #[test]
    fn a_run_that_could_cost_more_than_five_cents_is_refused() {
        let ran = ran(&["--yes"], &all_keys(), &prices(30.0, 150.0), &[]);
        let why = ran.result.expect_err("too dear");
        assert!(why.contains("$0.050000"), "{why}");
        assert!(why.contains("--only"), "{why}");
        assert!(ran.asked.is_empty());
    }

    #[test]
    fn a_model_without_a_price_is_not_tried() {
        let ran = ran(&["--yes"], &["XAI_API_KEY"], "{}", &[]);
        assert_eq!(ran.result, Ok(()));
        assert!(ran.said.contains("no published price"), "{}", ran.said);
        assert!(ran.asked.is_empty());
    }

    #[test]
    fn it_never_runs_in_ci_and_no_workflow_calls_it() {
        assert!(refuse_in_ci(&|name| (name == "CI").then(|| "true".to_owned())).is_err());
        assert!(refuse_in_ci(&|_| None).is_ok());
        let workflows =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../.github/workflows");
        for file in std::fs::read_dir(workflows).expect("workflows").flatten() {
            let text = std::fs::read_to_string(file.path()).expect("workflow");
            assert!(!text.contains("live-models"), "{}", file.path().display());
        }
    }

    #[test]
    fn flags_are_checked() {
        let strings = |args: &[&str]| args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            parse(&strings(&["--only", "kimi", "--yes"])),
            Ok(Options {
                yes: true,
                only: vec!["moonshot".to_owned()],
            })
        );
        assert!(parse(&strings(&["--only", "nobody"])).is_err());
        assert!(parse(&strings(&["--all"])).is_err());
    }
}

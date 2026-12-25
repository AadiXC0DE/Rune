//! The table of prices and context windows compiled into the binary.
//!
//! It answers for the models a new user starts on before the published catalog
//! was ever downloaded, and where it cannot be. The table is written from that
//! catalog by this command, never by hand, and holds only what
//! `rune_net::models_dev` reads, in the catalog's own shape.

use std::path::Path;
use std::time::Duration;

use serde_json::{Map, Value, json};

/// Where the published catalog is served.
const CATALOG_URL: &str = "https://models.dev/api.json";

/// The table, from the workspace root.
const TABLE: &str = "crates/rune-net/src/models.json";

/// Longest wait for the catalog.
const TIMEOUT: Duration = Duration::from_secs(60);

/// Writes the table from the published catalog, or from a saved copy given with
/// `--from`. With `--check` nothing is written and a table that differs fails.
pub fn run(root: &Path, args: &[String]) -> Result<(), String> {
    let mut check = false;
    let mut saved = None;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--check" => check = true,
            "--from" => saved = Some(rest.next().ok_or("--from needs a file")?),
            other => return Err(format!("prices: unexpected argument `{other}`")),
        }
    }
    let catalog = match saved {
        Some(path) => {
            std::fs::read_to_string(path).map_err(|err| format!("could not read {path}: {err}"))?
        }
        None => download()?,
    };
    let table = table(&catalog)?;
    let path = root.join(TABLE);
    let current = std::fs::read_to_string(&path)
        .unwrap_or_default()
        .replace("\r\n", "\n");
    if current == table {
        println!("{TABLE} matches the published catalog");
        return Ok(());
    }
    if check {
        return Err(format!(
            "{TABLE} differs from the published catalog; run `cargo xtask prices` and commit it"
        ));
    }
    std::fs::write(&path, &table).map_err(|err| format!("could not write {TABLE}: {err}"))?;
    println!("{TABLE} written, {} bytes", table.len());
    Ok(())
}

fn download() -> Result<String, String> {
    let fetched = rune_net::transport::fetch_url(CATALOG_URL, "application/json", TIMEOUT)
        .map_err(|err| format!("could not download {CATALOG_URL}: {}", err.message()))?;
    if fetched.status != 200 {
        return Err(format!("{CATALOG_URL} answered {}", fetched.status));
    }
    String::from_utf8(fetched.body).map_err(|_| format!("{CATALOG_URL} is not UTF-8"))
}

/// Cuts the catalog down to the models Rune picks by itself: each provider's
/// default and the small one that reviews actions.
///
/// A model that is missing, has no price or cannot call tools is an error, since
/// it means a default has to be chosen again.
fn table(catalog: &str) -> Result<String, String> {
    let catalog: Value =
        serde_json::from_str(catalog).map_err(|err| format!("the catalog is not JSON: {err}"))?;
    // Two providers can have the prices of one: OpenAI with a key and with a plan.
    let mut wanted: Vec<(&str, Vec<&str>)> = Vec::new();
    for provider in rune_net::KNOWN_PROVIDERS {
        let Some(key) = provider.models_dev_key else {
            continue;
        };
        let at = wanted
            .iter()
            .position(|(known, _)| *known == key)
            .unwrap_or_else(|| {
                wanted.push((key, Vec::new()));
                wanted.len().saturating_sub(1)
            });
        for id in [provider.default_model, provider.review_model]
            .into_iter()
            .flatten()
        {
            if !wanted[at].1.contains(&id) {
                wanted[at].1.push(id);
            }
        }
    }
    let mut providers = Vec::new();
    for (key, ids) in wanted {
        let models = ids
            .into_iter()
            .map(|id| {
                let entry = &catalog[key]["models"][id];
                entry_of(entry)
                    .map(|entry| format!("{}:{entry}", json!(id)))
                    .ok_or_else(|| {
                        format!("the catalog has no price, window and tools for {key} {id}")
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;
        providers.push(format!(
            "{}:{{\"models\":{{\n{}}}}}",
            json!(key),
            models.join(",\n")
        ));
    }
    Ok(format!("{{{}}}\n", providers.join(",\n")))
}

/// Keeps what is read of one model.
fn entry_of(entry: &Value) -> Option<Value> {
    let numbers = |object: &Value, names: &[&str]| {
        let kept: Map<String, Value> = names
            .iter()
            .filter_map(|name| Some(((*name).to_owned(), object.get(name)?.clone())))
            .collect();
        Value::Object(kept)
    };
    let (limit, cost) = (entry.get("limit")?, entry.get("cost")?);
    for (object, required) in [(limit, "context"), (cost, "input"), (cost, "output")] {
        object.get(required)?.as_f64()?;
    }
    if entry["tool_call"] != json!(true) {
        return None;
    }
    let images = entry["modalities"]["input"]
        .as_array()?
        .iter()
        .filter(|input| *input == "image")
        .collect::<Vec<_>>();
    let priced = ["input", "output", "cache_read", "cache_write"];
    let mut kept = numbers(cost, &priced);
    // A long prompt costs more at some models.
    let tiers: Vec<Value> = cost["tiers"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|tier| numbers(tier, &[&priced[..], &["tier"]].concat()))
        .collect();
    if !tiers.is_empty() {
        kept["tiers"] = Value::Array(tiers);
    }
    Some(json!({
        "limit": numbers(limit, &["context", "output"]),
        "cost": kept,
        "modalities": { "input": images },
        "tool_call": true,
    }))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;

    /// A catalog that lists every model the table needs, all alike.
    fn catalog() -> Value {
        let mut catalog = json!({});
        for provider in rune_net::KNOWN_PROVIDERS {
            let Some(key) = provider.models_dev_key else {
                continue;
            };
            for id in [provider.default_model, provider.review_model]
                .into_iter()
                .flatten()
            {
                catalog[key]["models"][id] = json!({
                    "name": "left out",
                    "tool_call": true,
                    "modalities": { "input": ["text", "image", "pdf"] },
                    "limit": { "context": 1000, "input": 900, "output": 100 },
                    "cost": { "input": 0.5, "output": 2, "tiers": [
                        { "input": 1, "output": 3, "note": "left out",
                          "tier": { "type": "context", "size": 700 } }
                    ] },
                });
            }
            catalog[key]["models"]["another"] = json!({ "name": "left out" });
        }
        catalog
    }

    #[test]
    fn the_table_holds_what_is_read_and_nothing_else() {
        let table = table(&catalog().to_string()).expect("table");
        assert!(!table.contains("left out"), "{table}");
        let read = rune_net::models_dev::parse(&table, "anthropic").expect("readable");
        let provider = rune_net::providers::lookup("anthropic").expect("known");
        assert_eq!(read.len(), 2);
        let model = read
            .get(provider.default_model.expect("default"))
            .expect("listed");
        assert_eq!(model.context, Some(1000));
        assert_eq!(model.vision, Some(true));
        let prices = model.prices.expect("prices");
        assert_eq!(prices.input, 500_000);
        let long = prices.tiers[0].expect("a tier");
        assert_eq!((long.over, long.input), (700, 1_000_000));
    }

    #[test]
    fn every_model_a_provider_starts_with_is_read_back() {
        let table = table(&catalog().to_string()).expect("table");
        for provider in rune_net::KNOWN_PROVIDERS {
            let Some(key) = provider.models_dev_key else {
                continue;
            };
            let read = rune_net::models_dev::parse(&table, key).expect("readable");
            for id in [provider.default_model, provider.review_model]
                .into_iter()
                .flatten()
            {
                assert!(read.get(id).is_some(), "{key} {id}");
            }
        }
    }

    #[test]
    fn a_default_the_catalog_does_not_price_stops_the_table() {
        let mut catalog = catalog();
        let id = rune_net::providers::lookup("openai")
            .and_then(|provider| provider.default_model)
            .expect("default");
        catalog["openai"]["models"][id]["cost"] = Value::Null;
        let err = table(&catalog.to_string()).expect_err("no price");
        assert!(err.contains(id), "{err}");
    }

    #[test]
    fn a_check_fails_on_a_stale_table_and_writes_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let saved = dir.path().join("api.json");
        std::fs::write(&saved, catalog().to_string()).expect("catalog");
        let table = dir.path().join(TABLE);
        std::fs::create_dir_all(table.parent().expect("parent")).expect("directory");
        std::fs::write(&table, "{}\n").expect("table");
        let from = ["--from".to_owned(), saved.to_string_lossy().into_owned()];
        let check = [&from[..], &["--check".to_owned()]].concat();

        assert!(run(dir.path(), &check).is_err());
        assert_eq!(std::fs::read_to_string(&table).expect("read"), "{}\n");
        run(dir.path(), &from).expect("written");
        run(dir.path(), &check).expect("now it matches");
    }
}

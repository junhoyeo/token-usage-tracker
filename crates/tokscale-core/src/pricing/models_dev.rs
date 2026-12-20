use super::litellm::ModelPricing;
use super::{cache, fetch};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

pub(super) const CACHE_FILENAME: &str = "pricing-models-dev.json";
const PARSER_VERSION: u32 = 1;
const MODELS_DEV_URL: &str = "https://models.dev/api.json";
const PER_MILLION: f64 = 1_000_000.0;

#[derive(Deserialize)]
struct Provider {
    #[serde(default)]
    models: HashMap<String, Model>,
}

#[derive(Deserialize)]
struct Model {
    id: Option<String>,
    cost: Option<ModelCost>,
}

#[derive(Deserialize)]
struct ModelCost {
    input: Option<f64>,
    output: Option<f64>,
    cache_read: Option<f64>,
    cache_write: Option<f64>,
    // Keep each raw entry isolated until mapping. Catalog providers can add a
    // new tier shape independently, and one such entry must not make serde
    // reject every model in the shared dataset.
    #[serde(default)]
    tiers: Vec<serde_json::Value>,
}

/// The rates of a tier entry. Which card the entry is comes from its `tier`
/// object, read separately by [`TierHeader`].
#[derive(Deserialize)]
struct ModelCostTier {
    input: Option<f64>,
    output: Option<f64>,
    cache_read: Option<f64>,
    cache_write: Option<f64>,
}

#[derive(Deserialize)]
struct ContextTier {
    #[serde(rename = "type")]
    kind: String,
    size: u64,
}

/// Just the `tier` object of a tier entry, so an entry can be recognised as
/// the 100K context card even when its rates do not decode.
#[derive(Deserialize)]
struct TierHeader {
    tier: ContextTier,
}

/// Whether a raw tier entry advertises the `> 100,000` context card. models.dev
/// spells that boundary both as `size: 100000` and as `size: 100001`.
fn is_100k_context_tier(entry: &serde_json::Value) -> bool {
    serde_json::from_value::<TierHeader>(entry.clone()).is_ok_and(|header| {
        header.tier.kind == "context" && matches!(header.tier.size, 100_000 | 100_001)
    })
}

/// A 100K context card this crate can price: input and output are usable
/// rates, and any cache rate it states is usable too.
fn readable_100k_tier(entry: &serde_json::Value) -> Option<ModelCostTier> {
    let tier: ModelCostTier = serde_json::from_value(entry.clone()).ok()?;
    let stated_rate_is_usable =
        |rate: Option<f64>| rate.is_none_or(|rate| per_token(rate).is_some());
    (tier.input.and_then(per_token).is_some()
        && tier.output.and_then(per_token).is_some()
        && stated_rate_is_usable(tier.cache_read)
        && stated_rate_is_usable(tier.cache_write))
    .then_some(tier)
}

pub type PricingDataset = HashMap<String, ModelPricing>;

#[derive(Serialize, Deserialize)]
struct CatalogCache<T> {
    timestamp: u64,
    data: T,
    #[serde(default)]
    parser_version: u32,
}

pub(super) fn save_cached(data: &PricingDataset) -> std::io::Result<()> {
    cache::write_cache_record(CACHE_FILENAME, |timestamp| CatalogCache {
        timestamp,
        data,
        parser_version: PARSER_VERSION,
    })
}

pub fn load_cached() -> Option<PricingDataset> {
    let cached =
        cache::read_cache_record(CACHE_FILENAME, false, |c: &CatalogCache<PricingDataset>| {
            c.timestamp
        })?;
    // Older parsers discarded the 272K card. Re-fetch only if this cache
    // could be affected. A new parser may legitimately keep a base-only row.
    if cached.parser_version < PARSER_VERSION
        && cached.data.iter().any(|(key, p)| {
            uses_kunavo_272k_card(key)
                && (p.input_cost_per_token_above_272k_tokens.is_none()
                    || p.output_cost_per_token_above_272k_tokens.is_none()
                    || p.cache_read_input_token_cost_above_272k_tokens.is_none())
        })
    {
        return None;
    }
    Some(cached.data)
}

// Offline reports and failed fetches may still use the old base prices.
pub fn load_cached_any_age() -> Option<PricingDataset> {
    cache::load_cache_any_age(CACHE_FILENAME)
}

pub(crate) fn parse_dataset(content: &str) -> Result<PricingDataset, serde_json::Error> {
    let providers: HashMap<String, Provider> = serde_json::from_str(content)?;
    Ok(map_providers(providers))
}

pub(super) async fn fetch_uncached() -> Result<PricingDataset, String> {
    fetch_inner(MODELS_DEV_URL, false).await
}

pub async fn fetch() -> Result<PricingDataset, String> {
    fetch_inner(MODELS_DEV_URL, true).await
}

/// `use_disk_cache` governs both the read below and the write at the end. See
/// the same function in `litellm.rs` for why the write is gated on the caller's
/// flag rather than on tests remembering to redirect `TOKSCALE_CONFIG_DIR`.
async fn fetch_inner(url: &str, use_disk_cache: bool) -> Result<PricingDataset, String> {
    if use_disk_cache {
        if let Some(cached) = load_cached() {
            return Ok(cached);
        }
    }

    let client = fetch::pricing_client()?;
    let body = fetch::get_with_retry(&client, url, "models.dev").await?;
    let content = String::from_utf8_lossy(&body);
    let data = parse_dataset(&content)
        .map_err(|error| format!("models.dev JSON parse failed: {error}"))?;
    if data.is_empty() {
        return Err("models.dev returned no usable pricing rows".to_string());
    }
    if use_disk_cache {
        if let Err(e) = save_cached(&data) {
            crate::tui_signal::emit_or_defer_stderr(format!(
                "[tokscale] Warning: Failed to cache models.dev pricing at {}: {}",
                cache::get_cache_path(CACHE_FILENAME).display(),
                e
            ));
        }
    }
    Ok(data)
}

fn map_providers(providers: HashMap<String, Provider>) -> PricingDataset {
    let mut result = HashMap::new();

    for (provider_id, provider) in providers {
        for (model_key, model) in provider.models {
            let model_id = model.id.as_deref().unwrap_or(&model_key);
            let key = format!("{provider_id}/{model_id}").to_lowercase();
            let Some(pricing) = model.cost.and_then(|cost| cost_to_pricing(&key, cost)) else {
                continue;
            };
            result.insert(key, pricing);
        }
    }

    result
}

// These provider-specific IDs have a documented whole-request threshold.
// https://kunavo.com/pricing and https://kunavo.com/pricing.json
pub(super) fn uses_kunavo_272k_card(key: &str) -> bool {
    matches!(
        key,
        "kunavo/gpt-5-5"
            | "kunavo/gpt-5-6-sol"
            | "kunavo/gpt-5-6-terra"
            | "kunavo/gpt-6-astra"
            | "kunavo/gpt-6-sol"
            | "kunavo/gpt-6-luna"
            | "kunavo/gpt-6-1-sol"
            | "kunavo/gpt-6-1-terra"
            | "kunavo/gpt-6-2-astra"
            | "kunavo/gpt-6-2-sol"
    )
}

// Validate the optional card as a unit so a malformed tier cannot erase the
// base quote or leave a partially populated set of long-context rates.
fn kunavo_272k_rates(tiers: &[serde_json::Value], base: &ModelPricing) -> Option<(f64, f64, f64)> {
    let [raw] = tiers else { return None };
    let header: TierHeader = serde_json::from_value(raw.clone()).ok()?;
    if header.tier.kind != "context" || header.tier.size != 272_000 {
        return None;
    }
    let tier: ModelCostTier = serde_json::from_value(raw.clone()).ok()?;
    let high_input = per_token(tier.input?)?;
    // This calculator derives long cache writes from the input ratio.
    let derived =
        base.cache_creation_input_token_cost? * (high_input / base.input_cost_per_token?);
    let listed = per_token(tier.cache_write?)?;
    if !derived.is_finite() || (derived - listed).abs() > listed * 1e-9 {
        return None;
    }
    Some((
        high_input,
        per_token(tier.output?)?,
        per_token(tier.cache_read?)?,
    ))
}

fn cost_to_pricing(key: &str, cost: ModelCost) -> Option<ModelPricing> {
    let mut pricing = ModelPricing {
        input_cost_per_token: Some(per_token(cost.input?)?),
        output_cost_per_token: Some(per_token(cost.output?)?),
        cache_read_input_token_cost: cost.cache_read.and_then(per_token),
        cache_creation_input_token_cost: cost.cache_write.and_then(per_token),
        ..Default::default()
    };
    if uses_kunavo_272k_card(key) {
        if let Some((input, output, read)) = kunavo_272k_rates(&cost.tiers, &pricing) {
            pricing.input_cost_per_token_above_272k_tokens = Some(input);
            pricing.output_cost_per_token_above_272k_tokens = Some(output);
            pricing.cache_read_input_token_cost_above_272k_tokens = Some(read);
        }
        return Some(pricing);
    }

    // models.dev currently encodes the same `> 100,000` boundary both as
    // `size: 100000` and `size: 100001`, depending on the provider row. The
    // Anthropic-specific pricing path decides the actual exclusive boundary;
    // this mapping only preserves either spelling of the published rate card.
    //
    // Entries are decoded one at a time, so an unrelated or unknown tier is
    // ignored locally instead of rejecting the provider dataset.
    let advertised_100k: Vec<&serde_json::Value> = cost
        .tiers
        .iter()
        .filter(|entry| is_100k_context_tier(entry))
        .collect();
    let above_100k = advertised_100k
        .iter()
        .find_map(|entry| readable_100k_tier(entry));
    if !advertised_100k.is_empty() && above_100k.is_none() {
        // The row advertises a long-context card whose rates cannot be read.
        // Keeping its flat rates would price long requests at the base card,
        // the silent under-billing the 100K handling exists to prevent, so the
        // row is left out and other sources, or an incomplete result, apply.
        return None;
    }

    Some(ModelPricing {
        input_cost_per_token_above_100k_tokens: above_100k
            .as_ref()
            .and_then(|tier| tier.input)
            .and_then(per_token),
        output_cost_per_token_above_100k_tokens: above_100k
            .as_ref()
            .and_then(|tier| tier.output)
            .and_then(per_token),
        cache_read_input_token_cost_above_100k_tokens: above_100k
            .as_ref()
            .and_then(|tier| tier.cache_read)
            .and_then(per_token),
        cache_creation_input_token_cost_above_100k_tokens: above_100k
            .as_ref()
            .and_then(|tier| tier.cache_write)
            .and_then(per_token),
        ..pricing
    })
}

fn per_token(value: f64) -> Option<f64> {
    value
        .is_finite()
        .then_some(value)
        .filter(|v| *v >= 0.0)
        .map(|v| v / PER_MILLION)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::test_env::EnvGuard;
    use serial_test::serial;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;
    use tempfile::TempDir;

    fn retryable_status_server(status_line: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());

        thread::spawn(move || {
            for _ in 0..3 {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut buffer = [0; 1024];
                let _ = stream.read(&mut buffer);
                let response =
                    format!("{status_line}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                let _ = stream.write_all(response.as_bytes());
            }
        });

        url
    }

    fn response_server(body: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());

        thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut buffer = [0; 1024];
            let _ = stream.read(&mut buffer);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
        });

        url
    }

    #[tokio::test]
    #[serial]
    async fn legacy_kunavo_cache_refreshes_only_if_a_tier_may_have_been_lost() {
        let temp = TempDir::new().unwrap();
        let mut env = EnvGuard::capture(&["TOKSCALE_CONFIG_DIR"]);
        env.set("TOKSCALE_CONFIG_DIR", temp.path());
        let key = "kunavo/gpt-6-2-sol";
        let base = ModelPricing {
            input_cost_per_token: Some(0.8e-6),
            output_cost_per_token: Some(4e-6),
            ..Default::default()
        };
        let mut old = HashMap::from([("other/gpt-6-2-sol".to_string(), base.clone())]);
        cache::save_cache(CACHE_FILENAME, &old).unwrap();
        assert!(load_cached().unwrap().contains_key("other/gpt-6-2-sol"));

        old.insert(key.to_owned(), base);
        cache::save_cache(CACHE_FILENAME, &old).unwrap();
        let path = cache::get_cache_path(CACHE_FILENAME);
        let original = std::fs::read(&path).unwrap();
        assert!(
            load_cached().is_none(),
            "the old flat rate must not prevent a refresh"
        );
        let invalid = response_server("{}");
        assert!(fetch_inner(&invalid, true).await.is_err());
        let fallback = load_cached_any_age().unwrap();
        assert_eq!(fallback.len(), 2);
        assert_eq!(fallback[key].input_cost_per_token, Some(0.8e-6));
        assert!(fallback[key]
            .input_cost_per_token_above_272k_tokens
            .is_none());
        assert_eq!(std::fs::read(&path).unwrap(), original);

        let url = response_server(
            r#"{"kunavo":{"models":{
            "gpt-6-2-sol":{"cost":{"input":0.8,"output":4,"cache_read":0.04,"cache_write":1,
              "tiers":[{"tier":{"type":"context","size":272000},"input":1.6,"output":6,"cache_read":0.08,"cache_write":2}]}},
            "gpt-6-sol":{"cost":{"input":0.8,"output":4}}
        }}}"#,
        );
        fetch_inner(&url, true).await.unwrap();
        // A row parsed as flat by this version is not a reason to refresh on every run.
        let refreshed = load_cached().unwrap();
        assert_eq!(
            refreshed[key].input_cost_per_token_above_272k_tokens,
            Some(1.6e-6)
        );
        assert!(refreshed["kunavo/gpt-6-sol"]
            .input_cost_per_token_above_272k_tokens
            .is_none());
        // Old readers still see the original timestamp/data shape.
        let compatible: PricingDataset = cache::load_cache(CACHE_FILENAME).unwrap();
        assert_eq!(compatible.len(), 2);
        let complete = HashMap::from([(key.to_owned(), refreshed[key].clone())]);
        cache::save_cache(CACHE_FILENAME, &complete).unwrap();
        assert!(load_cached().is_some());
    }

    #[tokio::test]
    async fn malformed_utf8_keeps_models_dev_response_lossily_decoded() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept models.dev request");
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request).unwrap();
            let mut body = br#"{"test-provider":{"models":{"bad-"#.to_vec();
            body.push(0xff);
            body.extend_from_slice(br#"model":{"cost":{"input":1,"output":2}}}}}"#);
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(header.as_bytes()).unwrap();
            stream.write_all(&body).unwrap();
        });

        let data = fetch_inner(&url, false)
            .await
            .expect("invalid UTF-8 must retain its replacement characters");
        assert_eq!(data.len(), 1);
        assert_eq!(
            data.values().next().unwrap().input_cost_per_token,
            Some(1e-6)
        );
    }

    #[test]
    fn parses_above_100k_context_tier_rates() {
        let data = parse_dataset(
            r#"{
                "anthropic": {
                    "models": {
                        "claude-haiku-5-5": {
                            "cost": {
                                "input": 0.1,
                                "output": 0.5,
                                "cache_read": 0.01,
                                "cache_write": 0.125,
                                "tiers": [{
                                    "input": 0.5,
                                    "output": 2.5,
                                    "cache_read": 0.05,
                                    "cache_write": 0.625,
                                    "tier": {"type": "context", "size": 100000}
                                }]
                            }
                        }
                    }
                }
            }"#,
        )
        .unwrap();
        let pricing = data.get("anthropic/claude-haiku-5-5").unwrap();

        let assert_rate = |actual: Option<f64>, expected: f64| {
            let actual = actual.expect("the tier rate must be preserved");
            assert!((actual - expected).abs() < 1e-18, "rate was {actual}");
        };
        assert_rate(pricing.input_cost_per_token_above_100k_tokens, 5e-7);
        assert_rate(pricing.output_cost_per_token_above_100k_tokens, 2.5e-6);
        assert_rate(pricing.cache_read_input_token_cost_above_100k_tokens, 5e-8);
        assert_rate(
            pricing.cache_creation_input_token_cost_above_100k_tokens,
            6.25e-7,
        );
        assert_eq!(
            pricing.cache_creation_input_token_cost_above_1hr_above_100k_tokens, None,
            "models.dev does not publish a separate 1-hour cache-write rate"
        );
    }

    #[test]
    fn malformed_tier_entries_do_not_drop_flat_rates_or_other_models() {
        let data = parse_dataset(
            r#"{
                "mixed-provider": {
                    "models": {
                        "malformed-tiers": {
                            "cost": {
                                "input": 1,
                                "output": 2,
                                "tiers": [
                                    null,
                                    {"input": 5, "output": 6},
                                    {"input": 5, "output": 6, "tier": "context"},
                                    {"input": 5, "output": 6, "tier": {"type": 1, "size": 100000}},
                                    {"input": 5, "output": 6, "tier": {"type": "context", "size": "100000"}},
                                    {"input": 5, "output": 6, "tier": {"type": "latency", "size": 100000}},
                                    {"input": 5, "output": 6, "tier": {"type": "context", "size": 128000}}
                                ]
                            }
                        },
                        "unreadable-100k-rate": {
                            "cost": {
                                "input": 1,
                                "output": 2,
                                "tiers": [
                                    {"input": "not-a-rate", "output": 6, "tier": {"type": "context", "size": 100000}}
                                ]
                            }
                        },
                        "100k-card-without-output": {
                            "cost": {
                                "input": 1,
                                "output": 2,
                                "tiers": [
                                    {"input": 5, "tier": {"type": "context", "size": 100001}}
                                ]
                            }
                        },
                        "one-readable-100k-card": {
                            "cost": {
                                "input": 1,
                                "output": 2,
                                "tiers": [
                                    {"input": "not-a-rate", "output": 6, "tier": {"type": "context", "size": 100000}},
                                    {"input": 5, "output": 6, "tier": {"type": "context", "size": 100000}}
                                ]
                            }
                        },
                        "claude-haiku-5-5": {
                            "cost": {
                                "input": 0.1,
                                "output": 0.5,
                                "cache_read": 0.01,
                                "cache_write": 0.125,
                                "tiers": [{
                                    "input": 0.5,
                                    "output": 2.5,
                                    "cache_read": 0.05,
                                    "cache_write": 0.625,
                                    "tier": {"type": "context", "size": 100001}
                                }]
                            }
                        },
                        "unrelated-model": {
                            "cost": {"input": 3, "output": 15}
                        }
                    }
                }
            }"#,
        )
        .expect("one malformed tier entry must not reject the provider dataset");

        let assert_rate = |actual: Option<f64>, expected: f64| {
            let actual = actual.expect("the expected rate must be preserved");
            assert!((actual - expected).abs() < 1e-18, "rate was {actual}");
        };

        let malformed = data
            .get("mixed-provider/malformed-tiers")
            .expect("the malformed tier row must keep its flat pricing");
        assert_rate(malformed.input_cost_per_token, 1e-6);
        assert_rate(malformed.output_cost_per_token, 2e-6);
        assert_eq!(malformed.input_cost_per_token_above_100k_tokens, None);
        assert_eq!(malformed.output_cost_per_token_above_100k_tokens, None);

        let haiku = data
            .get("mixed-provider/claude-haiku-5-5")
            .expect("a valid tiered model beside the malformed row must survive");
        assert_rate(haiku.input_cost_per_token_above_100k_tokens, 5e-7);
        assert_rate(haiku.output_cost_per_token_above_100k_tokens, 2.5e-6);
        assert_rate(haiku.cache_read_input_token_cost_above_100k_tokens, 5e-8);
        assert_rate(
            haiku.cache_creation_input_token_cost_above_100k_tokens,
            6.25e-7,
        );

        let unrelated = data
            .get("mixed-provider/unrelated-model")
            .expect("an unrelated flat model must survive the malformed tier");
        assert_rate(unrelated.input_cost_per_token, 3e-6);
        assert_rate(unrelated.output_cost_per_token, 15e-6);

        // A row that advertises the 100K card but whose card cannot be read
        // fails closed: it is left out rather than priced at its flat rates
        // for long requests.
        assert!(!data.contains_key("mixed-provider/unreadable-100k-rate"));
        assert!(!data.contains_key("mixed-provider/100k-card-without-output"));

        // One readable 100K card among unreadable ones is enough.
        let readable = data
            .get("mixed-provider/one-readable-100k-card")
            .expect("a readable 100K card keeps the row");
        assert_rate(readable.input_cost_per_token_above_100k_tokens, 5e-6);
        assert_rate(readable.output_cost_per_token_above_100k_tokens, 6e-6);
    }

    #[tokio::test]
    async fn fetch_returns_error_after_retryable_http_statuses() {
        let url = retryable_status_server("HTTP/1.1 503 Service Unavailable");

        let result = fetch_inner(&url, false).await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn malformed_and_empty_datasets_are_fetch_errors() {
        let malformed = fetch_inner(&response_server("not json"), false).await;
        assert!(malformed
            .unwrap_err()
            .contains("models.dev JSON parse failed"));

        let empty = fetch_inner(&response_server("{}"), false).await;
        assert!(empty.unwrap_err().contains("no usable pricing rows"));
    }

    /// models.dev carried the same defect as LiteLLM: `use_disk_cache` gated
    /// only the read, so `malformed_and_empty_datasets_are_fetch_errors` above
    /// was one successful-parse fixture away from overwriting the developer's
    /// real `pricing-models-dev.json`. See the sibling test in `litellm.rs` for
    /// why the assertion redirects `TOKSCALE_CONFIG_DIR` rather than probing
    /// the developer's home directory.
    #[tokio::test]
    #[serial]
    async fn a_fetch_with_caching_disabled_writes_no_cache_file() {
        let temp_config = TempDir::new().unwrap();
        let mut env = EnvGuard::capture(&["TOKSCALE_CONFIG_DIR"]);
        env.set("TOKSCALE_CONFIG_DIR", temp_config.path());

        let cache_path = cache::get_cache_path(CACHE_FILENAME);
        assert!(
            cache_path.starts_with(temp_config.path()),
            "the config-dir redirect must be in effect or this test proves nothing: {}",
            cache_path.display()
        );

        let url = response_server(
            r#"{"anthropic":{"models":{"claude":{"cost":{"input":3,"output":15}}}}}"#,
        );
        let data = fetch_inner(&url, false)
            .await
            .expect("the fixture serves one priced model");
        assert!(
            data.contains_key("anthropic/claude"),
            "the fetch itself must succeed"
        );
        assert_eq!(
            cache::get_cache_path(CACHE_FILENAME),
            cache_path,
            "the redirect moved while the fetch ran, so the assertion below would check a path the fetch never targeted"
        );

        assert!(
            !cache_path.exists(),
            "a fetch that opted out of the cache must not write it, but {} was created",
            cache_path.display()
        );
    }
}

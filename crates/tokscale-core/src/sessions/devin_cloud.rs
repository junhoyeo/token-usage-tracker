//! Devin Cloud usage, read from the cache `tokscale devin-cloud sync` writes.
//!
//! Devin Cloud sessions do not write token records to the user's machine. The
//! Analytics API can return exact token rows for teams with granular token
//! billing; rows without a `tokens` object are retained in the cache but are
//! not converted into token history because ACUs and credits are not tokens.

use super::UnifiedMessage;
use crate::{provider_identity::inferred_provider_from_model_delimited, TokenBreakdown};
use chrono::{NaiveDate, NaiveTime};
use serde::de::{IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Deserializer as _, Serialize};
use sha2::{Digest, Sha256};
use std::fmt;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

pub const CLIENT_ID: &str = "devin-cloud";
const DEVIN_API_KEY_ENV: &str = "DEVIN_API_KEY";
const IDENTITY_SCAN_LIMIT: u64 = 64 * 1024;
const IDENTITY_READER_CAPACITY: usize = 4 * 1024;
const DAY_BUCKET_MIDPOINT_MS: i64 = 12 * 60 * 60 * 1000;

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DevinCloudCredentials {
    pub api_key: String,
    #[serde(default)]
    pub user_ids: Vec<String>,
    pub created_at: String,
}

impl std::fmt::Debug for DevinCloudCredentials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DevinCloudCredentials")
            .field("api_key", &"[REDACTED]")
            .field("user_ids", &self.user_ids)
            .field("created_at", &self.created_at)
            .finish()
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DevinCloudUsageCache {
    #[serde(default)]
    items: Vec<DevinCloudUsageRow>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
struct DevinCloudUsageRow {
    timestamp: Option<String>,
    session_id: Option<String>,
    user_id: Option<String>,
    user_email: Option<String>,
    model_uid: Option<String>,
    #[serde(default)]
    tokens: Option<DevinCloudTokens>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
struct DevinCloudTokens {
    #[serde(default, deserialize_with = "lenient_count")]
    input_tokens: i64,
    #[serde(default, deserialize_with = "lenient_count")]
    cache_read_tokens: i64,
    #[serde(default, deserialize_with = "lenient_count")]
    cache_write_tokens: i64,
    #[serde(default, deserialize_with = "lenient_count")]
    output_tokens: i64,
}

fn lenient_count<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(match value {
        serde_json::Value::Number(number) => number
            .as_i64()
            .or_else(|| {
                number
                    .as_f64()
                    .filter(|value| value.is_finite())
                    .map(|value| value.round() as i64)
            })
            .unwrap_or(0)
            .max(0),
        _ => 0,
    })
}

pub fn load_credentials(cache_dir: &Path) -> Option<(DevinCloudCredentials, &'static str)> {
    let saved = std::fs::read_to_string(cache_dir.join("credentials.json"))
        .ok()
        .and_then(|content| serde_json::from_str(&content).ok());
    if let Some(credentials) = saved {
        return Some((credentials, "saved"));
    }
    std::env::var(DEVIN_API_KEY_ENV)
        .ok()
        .map(|key| key.trim().to_string())
        .filter(|key| !key.is_empty())
        .map(|api_key| {
            (
                DevinCloudCredentials {
                    api_key,
                    user_ids: Vec::new(),
                    created_at: String::new(),
                },
                "env",
            )
        })
}

pub fn credentials_identity(credentials: &DevinCloudCredentials) -> String {
    let mut user_ids = credentials.user_ids.clone();
    user_ids.sort();
    let mut hasher = Sha256::new();
    hasher.update(credentials.api_key.trim().as_bytes());
    for user_id in user_ids {
        hasher.update([0]);
        hasher.update(user_id.as_bytes());
    }
    let digest = hasher.finalize();
    digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

struct DevinCloudUsageIdentityVisitor<'a> {
    identity: &'a mut Option<String>,
}

impl<'de> Visitor<'de> for DevinCloudUsageIdentityVisitor<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a Devin Cloud usage cache object with identity before items")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "identity" => {
                    *self.identity = map
                        .next_value::<Option<String>>()?
                        .filter(|identity| !identity.trim().is_empty());
                    return Err(serde::de::Error::custom("Devin Cloud identity captured"));
                }
                "items" => {
                    return Err(serde::de::Error::custom(
                        "Devin Cloud items reached before identity",
                    ));
                }
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(())
    }
}

fn usage_cache_identity_from_reader<R: Read>(reader: R) -> Option<String> {
    let limited = reader.take(IDENTITY_SCAN_LIMIT);
    let buffered = BufReader::with_capacity(IDENTITY_READER_CAPACITY, limited);
    let mut deserializer = serde_json::Deserializer::from_reader(buffered);
    let mut identity = None;
    let _ = deserializer.deserialize_map(DevinCloudUsageIdentityVisitor {
        identity: &mut identity,
    });
    identity
}

pub fn usage_cache_identity(path: &Path) -> Option<String> {
    usage_cache_identity_from_reader(File::open(path).ok()?)
}

pub fn cache_identity_is_eligible(
    cache_identity: Option<&str>,
    credentials: Option<&DevinCloudCredentials>,
) -> bool {
    credentials.is_none_or(|credentials| {
        cache_identity == Some(credentials_identity(credentials).as_str())
    })
}

pub fn usage_cache_is_eligible(path: &Path) -> bool {
    let Some(cache_dir) = path.parent() else {
        return false;
    };
    let Some((credentials, _)) = load_credentials(cache_dir) else {
        return true;
    };
    cache_identity_is_eligible(usage_cache_identity(path).as_deref(), Some(&credentials))
}

pub fn report_scope_identity(path: &Path) -> String {
    let active = path
        .parent()
        .and_then(load_credentials)
        .map(|(credentials, _)| credentials_identity(&credentials));
    let cached = usage_cache_identity(path);
    match active {
        Some(active) if cached.as_deref() == Some(active.as_str()) => {
            format!("active:{active}:eligible")
        }
        Some(active) => format!("active:{active}:ineligible"),
        None => match cached {
            Some(cached) => {
                let digest = Sha256::digest(cached.as_bytes());
                format!(
                    "retained:{:02x}{:02x}{:02x}{:02x}",
                    digest[0], digest[1], digest[2], digest[3]
                )
            }
            None => "retained:unscoped".to_string(),
        },
    }
}

pub fn parse_devin_cloud_file(path: &Path) -> Vec<UnifiedMessage> {
    if !usage_cache_is_eligible(path) {
        return Vec::new();
    }
    let Ok(content) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(cache) = serde_json::from_str::<DevinCloudUsageCache>(&content) else {
        return Vec::new();
    };
    cache.items.iter().filter_map(row_to_message).collect()
}

fn row_to_message(row: &DevinCloudUsageRow) -> Option<UnifiedMessage> {
    let tokens = row.tokens.as_ref()?;
    let breakdown = TokenBreakdown {
        input: tokens.input_tokens,
        output: tokens.output_tokens,
        cache_read: tokens.cache_read_tokens,
        cache_write: tokens.cache_write_tokens,
        cache_write_1h: 0,
        reasoning: 0,
    };
    if breakdown.total() <= 0 {
        return None;
    }

    let date = row.timestamp.as_deref()?.trim();
    let date = NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    let midnight = date.and_time(NaiveTime::MIN).and_utc().timestamp_millis();
    let timestamp = midnight + DAY_BUCKET_MIDPOINT_MS;

    let session_id = row
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|session| !session.is_empty())?;
    let model = row
        .model_uid
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())?;
    let provider = inferred_provider_from_model_delimited(model)
        .unwrap_or(CLIENT_ID)
        .to_string();

    let mut message = UnifiedMessage::new(
        CLIENT_ID, model, provider, session_id, timestamp, breakdown, 0.0,
    );
    let user = row
        .user_id
        .as_deref()
        .or(row.user_email.as_deref())
        .unwrap_or("-");
    let interval_key = serde_json::to_string(&(date, session_id, user, model))
        .expect("Devin Cloud dedup tuple is serializable");
    message.dedup_key = Some(format!("devin-cloud:{interval_key}"));
    Some(message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::io::{Cursor, Read, Write};
    use std::rc::Rc;

    fn parse_json(json: &str) -> Vec<UnifiedMessage> {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(json.as_bytes()).unwrap();
        parse_devin_cloud_file(file.path())
    }

    #[test]
    fn token_rows_become_daily_messages() {
        let messages = parse_json(
            r#"{"version":1,"items":[{
                "timestamp":"2026-11-14","session_id":"sess-1","model_uid":"claude-opus-4-6",
                "consumption":{"message_count":4},
                "tokens":{"input_tokens":100,"cache_read_tokens":700,"cache_write_tokens":80,"output_tokens":20}
            }]}"#,
        );
        assert_eq!(messages.len(), 1);
        let message = &messages[0];
        assert_eq!(message.client.as_ref(), CLIENT_ID);
        assert_eq!(message.session_id.as_ref(), "sess-1");
        assert_eq!(message.model_id.as_ref(), "claude-opus-4-6");
        assert_eq!(message.tokens.input, 100);
        assert_eq!(message.tokens.cache_read, 700);
        assert_eq!(message.tokens.cache_write, 80);
        assert_eq!(message.tokens.output, 20);
        assert!(message.dedup_key.is_some());
    }

    #[test]
    fn rows_without_tokens_or_required_dimensions_are_skipped() {
        let messages = parse_json(
            r#"{"items":[
                {"timestamp":"2026-11-14","session_id":"sess-1","model_uid":"gpt-5","consumption":{"billed_acus":2.5}},
                {"timestamp":"2026-11-14","session_id":"sess-1","model_uid":"gpt-5","tokens":{"input_tokens":0,"cache_read_tokens":0,"cache_write_tokens":0,"output_tokens":0}},
                {"timestamp":"2026-11-14","session_id":"sess-1","tokens":{"input_tokens":1,"cache_read_tokens":0,"cache_write_tokens":0,"output_tokens":1}},
                {"timestamp":"2026-11-14","session_id":"valid-control","model_uid":"gpt-5","tokens":{"input_tokens":1,"cache_read_tokens":0,"cache_write_tokens":0,"output_tokens":1}}
            ]}"#,
        );
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].session_id.as_ref(), "valid-control");
    }

    #[test]
    fn huge_cache_counts_saturate_instead_of_overflowing() {
        let messages = parse_json(
            r#"{"items":[{"timestamp":"2026-11-14","session_id":"sess-1","model_uid":"gpt-5",
                "tokens":{"input_tokens":0,"cache_read_tokens":1e300,"cache_write_tokens":1e300,"output_tokens":1}}]}"#,
        );
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.cache_read, i64::MAX);
        assert_eq!(messages[0].tokens.cache_write, i64::MAX);
    }

    #[test]
    fn unprefixed_provider_inference_respects_family_boundaries() {
        for model in ["megpt-1", "groker-1"] {
            let messages = parse_json(&format!(
                r#"{{"items":[{{"timestamp":"2026-11-14","session_id":"sess-1","model_uid":"{model}",
                    "tokens":{{"input_tokens":1,"output_tokens":1}}}}]}}"#
            ));
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].provider_id.as_ref(), CLIENT_ID, "{model}");
        }
        let messages = parse_json(
            r#"{"items":[{"timestamp":"2026-11-14","session_id":"sess-1","model_uid":"gpt-5.5",
                "tokens":{"input_tokens":1,"output_tokens":1}}]}"#,
        );
        assert_eq!(messages[0].provider_id.as_ref(), "openai");
    }

    struct CountingReader<R> {
        inner: R,
        bytes_read: Rc<Cell<usize>>,
    }

    impl<R: Read> Read for CountingReader<R> {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let read = self.inner.read(buffer)?;
            self.bytes_read.set(self.bytes_read.get() + read);
            Ok(read)
        }
    }

    #[test]
    fn identity_reader_stops_before_large_items_array() {
        let padding = "x".repeat(2 * 1024 * 1024);
        let json = format!(
            r#"{{"version":1,"syncedAt":"synthetic","userIds":[],"identity":"scope-a","items":[{{"padding":"{padding}"}}]}}"#
        );
        let bytes_read = Rc::new(Cell::new(0));
        let reader = CountingReader {
            inner: Cursor::new(json.as_bytes()),
            bytes_read: Rc::clone(&bytes_read),
        };

        assert_eq!(
            usage_cache_identity_from_reader(reader).as_deref(),
            Some("scope-a")
        );
        assert!(json.len() > 2 * 1024 * 1024);
        assert!(
            bytes_read.get() <= IDENTITY_READER_CAPACITY,
            "identity lookup read {} bytes from a {} byte cache",
            bytes_read.get(),
            json.len()
        );
    }
}

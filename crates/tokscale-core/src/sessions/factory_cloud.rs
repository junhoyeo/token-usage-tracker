//! Factory Cloud usage, read from the cache `tokscale factory-cloud sync` writes.
//!
//! Factory's Analytics API exposes raw model tokens only for usage on
//! organization-owned provider keys (BYOK). Managed-inference usage is reported
//! as Factory Standard Credits, which are billing units rather than tokens, so
//! credit-only rows are retained in the cache but never converted into token
//! history. The API aggregates rows by UTC day and model rather than by session.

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

pub const CLIENT_ID: &str = "factory-cloud";
const FACTORY_API_KEY_ENV: &str = "FACTORY_API_KEY";
const IDENTITY_SCAN_LIMIT: u64 = 64 * 1024;
const IDENTITY_READER_CAPACITY: usize = 4 * 1024;
const DAY_BUCKET_MIDPOINT_MS: i64 = 12 * 60 * 60 * 1000;

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FactoryCloudCredentials {
    pub api_key: String,
    #[serde(default)]
    pub user_ids: Vec<String>,
    pub created_at: String,
}

impl std::fmt::Debug for FactoryCloudCredentials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FactoryCloudCredentials")
            .field("api_key", &"[REDACTED]")
            .field("user_ids", &self.user_ids)
            .field("created_at", &self.created_at)
            .finish()
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FactoryCloudUsageCache {
    #[serde(default)]
    items: Vec<FactoryCloudUsageRow>,
    #[serde(default)]
    subscription_items: Vec<FactoryCloudSubscriptionRow>,
}

/// Daily subscription consumption written from Factory's agent-effectiveness
/// usage endpoint. `billable_tokens` is the same metered unit the
/// subscription allowance is measured in — cache reads included at their
/// discounted billing weight — so it is deliberately smaller than raw model
/// tokens and must never be price-multiplied.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
struct FactoryCloudSubscriptionRow {
    date: Option<String>,
    #[serde(default, deserialize_with = "lenient_optional_count")]
    billable_tokens: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
struct FactoryCloudUsageRow {
    date: Option<String>,
    group_key: Option<String>,
    #[serde(default, deserialize_with = "lenient_optional_count")]
    input_tokens: Option<i64>,
    #[serde(default, deserialize_with = "lenient_optional_count")]
    cache_read_tokens: Option<i64>,
    #[serde(default, deserialize_with = "lenient_optional_count")]
    cache_write_tokens: Option<i64>,
    #[serde(default, deserialize_with = "lenient_optional_count")]
    output_tokens: Option<i64>,
}

fn lenient_optional_count<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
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
            .map(|count| count.max(0)),
        _ => None,
    })
}

pub fn load_credentials(cache_dir: &Path) -> Option<(FactoryCloudCredentials, &'static str)> {
    let saved = std::fs::read_to_string(cache_dir.join("credentials.json"))
        .ok()
        .and_then(|content| serde_json::from_str(&content).ok());
    if let Some(credentials) = saved {
        return Some((credentials, "saved"));
    }
    std::env::var(FACTORY_API_KEY_ENV)
        .ok()
        .map(|key| key.trim().to_string())
        .filter(|key| !key.is_empty())
        .map(|api_key| {
            (
                FactoryCloudCredentials {
                    api_key,
                    user_ids: Vec::new(),
                    created_at: String::new(),
                },
                "env",
            )
        })
}

pub fn credentials_identity(credentials: &FactoryCloudCredentials) -> String {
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

/// Identity fields of a usage cache. `identity` scopes the analytics (`items`)
/// section — the API key fingerprint, or the session identity for session-only
/// caches — while `subscription_identity` records the session the
/// `subscriptionItems` rows were fetched under. The two are independent: a
/// cache written with both sources carries the key fingerprint in `identity`
/// and the Droid session in `subscriptionIdentity`.
#[derive(Default)]
struct UsageCacheIdentities {
    identity: Option<String>,
    subscription_identity: Option<String>,
}

struct FactoryCloudUsageIdentityVisitor<'a> {
    identities: &'a mut UsageCacheIdentities,
    seen_identity: bool,
    seen_subscription_identity: bool,
}

impl<'de> Visitor<'de> for FactoryCloudUsageIdentityVisitor<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a Factory Cloud usage cache object with identity before items")
    }

    fn visit_map<A>(mut self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        // Key order is not guaranteed: the CLI writes `subscriptionIdentity`
        // before `items`, but a cache round-tripped through a sorted-key
        // serializer orders them the other way, so the scan cannot stop at
        // `items` — it skips values wholesale instead. Everything is still
        // bounded by IDENTITY_SCAN_LIMIT; a `subscriptionIdentity` hidden
        // behind more than that much `items` data is simply not found, which
        // fails closed (subscription rows stay rejected).
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "identity" => {
                    self.identities.identity = map
                        .next_value::<Option<String>>()?
                        .filter(|identity| !identity.trim().is_empty());
                    self.seen_identity = true;
                }
                "subscriptionIdentity" => {
                    self.identities.subscription_identity = map
                        .next_value::<Option<String>>()?
                        .filter(|identity| !identity.trim().is_empty());
                    self.seen_subscription_identity = true;
                }
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
            if self.seen_identity && self.seen_subscription_identity {
                return Err(serde::de::Error::custom(
                    "Factory Cloud identities captured",
                ));
            }
        }
        Ok(())
    }
}

fn usage_cache_identities_from_reader<R: Read>(reader: R) -> UsageCacheIdentities {
    let limited = reader.take(IDENTITY_SCAN_LIMIT);
    let buffered = BufReader::with_capacity(IDENTITY_READER_CAPACITY, limited);
    let mut deserializer = serde_json::Deserializer::from_reader(buffered);
    let mut identities = UsageCacheIdentities::default();
    let _ = deserializer.deserialize_map(FactoryCloudUsageIdentityVisitor {
        identities: &mut identities,
        seen_identity: false,
        seen_subscription_identity: false,
    });
    identities
}

fn usage_cache_identities(path: &Path) -> UsageCacheIdentities {
    File::open(path)
        .ok()
        .map(usage_cache_identities_from_reader)
        .unwrap_or_default()
}

pub fn usage_cache_identity(path: &Path) -> Option<String> {
    usage_cache_identities(path).identity
}

/// Freshness must cover both lanes when a Droid session and analytics key
/// coexist. The outer analytics fingerprint does not change on a Droid switch.
pub fn usage_cache_matches_scope(
    path: &Path,
    cache_identity: &str,
    subscription_identity: Option<&str>,
) -> bool {
    let identities = usage_cache_identities(path);
    identities.identity.as_deref() == Some(cache_identity)
        && subscription_identity.is_none_or(|active| {
            subscription_provenance(
                identities.identity.as_deref(),
                identities.subscription_identity.as_deref(),
            ) == Some(active)
        })
}

pub fn cache_identity_is_eligible(
    cache_identity: Option<&str>,
    credentials: Option<&FactoryCloudCredentials>,
) -> bool {
    credentials.is_none_or(|credentials| {
        cache_identity == Some(credentials_identity(credentials).as_str())
    })
}

/// Last Droid user/org identity recorded by a CLI report. This sidecar is a
/// local compatibility hint, not authority to publish subscription usage.
pub fn active_identity_sidecar(cache_dir: &Path) -> Option<String> {
    let content = std::fs::read_to_string(cache_dir.join("active-identity")).ok()?;
    Some(content.trim().to_string())
}

/// Session identity the subscription rows were fetched under. Caches written
/// before the `subscriptionIdentity` field existed carry no explicit stamp;
/// session-only caches from that version are still recognized through their
/// `user:` file identity. Mixed caches from that version (key fingerprint,
/// subscription rows, no stamp) cannot prove their rows' provenance, so their
/// subscription rows stay rejected until the next sync rewrites the cache.
pub fn subscription_provenance<'a>(
    cache_identity: Option<&'a str>,
    subscription_identity: Option<&'a str>,
) -> Option<&'a str> {
    subscription_identity.or_else(|| cache_identity.filter(|id| id.starts_with("user:")))
}

/// Analytics rows (`items`) are admitted when the cache identity matches the
/// fingerprint of the analytics credential present in the cache dir or the
/// environment. With no credential at all there is nothing to compare
/// against, so rows are admitted as before (legacy behavior), except that
/// session-only (`user:`) identities cannot authorize analytics rows.
fn analytics_rows_admitted(cache_dir: &Path, cache_identity: Option<&str>) -> bool {
    if cache_identity.is_some_and(|id| id.starts_with("user:")) {
        return false;
    }
    let credentials = load_credentials(cache_dir).map(|(credentials, _)| credentials);
    cache_identity_is_eligible(cache_identity, credentials.as_ref())
}

#[derive(Clone, Copy)]
pub(crate) enum SubscriptionScope<'a> {
    LocalSidecar,
    /// The active session verified for this operation. `None` never falls
    /// back to the sidecar: it may still name a signed-out session.
    Verified(Option<&'a str>),
}

impl SubscriptionScope<'_> {
    fn admits(self, cache_dir: &Path, provenance: Option<&str>) -> bool {
        let Some(provenance) = provenance else {
            return false;
        };
        let matches_provenance = |active: &str| !active.is_empty() && active == provenance;
        match self {
            Self::LocalSidecar => active_identity_sidecar(cache_dir)
                .as_deref()
                .is_some_and(matches_provenance),
            Self::Verified(active) => active.is_some_and(matches_provenance),
        }
    }
}

/// The two sections of a cache are scoped independently: `items` by the
/// analytics credential comparison, `subscriptionItems` by the session
/// sidecar. A file is eligible when either section admits rows.
pub fn usage_cache_is_eligible(path: &Path) -> bool {
    usage_cache_is_eligible_with_scope(path, SubscriptionScope::LocalSidecar)
}

/// Check both cache lanes using a freshly verified session, without trusting
/// the sidecar. `None` does not affect otherwise eligible analytics rows.
pub fn usage_cache_is_eligible_for_session(path: &Path, verified_session: Option<&str>) -> bool {
    usage_cache_is_eligible_with_scope(path, SubscriptionScope::Verified(verified_session))
}

fn usage_cache_is_eligible_with_scope(
    path: &Path,
    subscription_scope: SubscriptionScope<'_>,
) -> bool {
    let Some(cache_dir) = path.parent() else {
        return false;
    };
    let identities = usage_cache_identities(path);
    let provenance = subscription_provenance(
        identities.identity.as_deref(),
        identities.subscription_identity.as_deref(),
    );
    subscription_scope.admits(cache_dir, provenance)
        || analytics_rows_admitted(cache_dir, identities.identity.as_deref())
}

pub fn report_scope_identity(path: &Path) -> String {
    let active = path
        .parent()
        .and_then(load_credentials)
        .map(|(credentials, _)| credentials_identity(&credentials));
    let identities = usage_cache_identities(path);
    let cached = identities.identity;
    let mut scope = match active {
        Some(active) if cached.as_deref() == Some(active.as_str()) => {
            format!("active:{active}:eligible")
        }
        Some(active) => format!("active:{active}:ineligible"),
        None => match cached.as_deref() {
            Some(cached) => {
                let digest = Sha256::digest(cached.as_bytes());
                format!(
                    "retained:{:02x}{:02x}{:02x}{:02x}",
                    digest[0], digest[1], digest[2], digest[3]
                )
            }
            None => "retained:unscoped".to_string(),
        },
    };
    // When the cache carries session-scoped subscription rows, which rows the
    // parser admits depends on the active session rather than the file
    // identity alone. Folding the sidecar into the scope forces a TUI cache
    // miss after the user signs out, signs in, or switches organization —
    // even before the next sync rewrites the cache.
    let provenance = subscription_provenance(
        cached.as_deref(),
        identities.subscription_identity.as_deref(),
    );
    if provenance.is_some() {
        if let Some(cache_dir) = path.parent() {
            let session = active_identity_sidecar(cache_dir).unwrap_or_default();
            let digest = Sha256::digest(session.as_bytes());
            scope.push_str(&format!(
                ":sess:{:02x}{:02x}{:02x}{:02x}",
                digest[0], digest[1], digest[2], digest[3]
            ));
        }
    }
    scope
}

pub fn parse_factory_cloud_file(path: &Path) -> Vec<UnifiedMessage> {
    parse_factory_cloud_file_with_scope(path, SubscriptionScope::LocalSidecar)
}

pub(crate) fn parse_factory_cloud_file_with_scope(
    path: &Path,
    subscription_scope: SubscriptionScope<'_>,
) -> Vec<UnifiedMessage> {
    let Some(cache_dir) = path.parent() else {
        return Vec::new();
    };
    let Ok(content) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    // A sync can replace the file. Read identities and rows from the same
    // contents so one version cannot authorize another version's rows.
    let identities = usage_cache_identities_from_reader(content.as_bytes());
    let provenance = subscription_provenance(
        identities.identity.as_deref(),
        identities.subscription_identity.as_deref(),
    );
    let analytics_admitted = analytics_rows_admitted(cache_dir, identities.identity.as_deref());
    let subscription_admitted = subscription_scope.admits(cache_dir, provenance);
    if !analytics_admitted && !subscription_admitted {
        return Vec::new();
    }
    let Ok(cache) = serde_json::from_str::<FactoryCloudUsageCache>(&content) else {
        return Vec::new();
    };
    let mut messages = Vec::new();
    if analytics_admitted {
        messages.extend(cache.items.iter().filter_map(row_to_message));
    }
    if let Some(owner) = provenance.filter(|_| subscription_admitted) {
        let scope = subscription_owner_hash(owner);
        messages.extend(
            cache
                .subscription_items
                .iter()
                .filter_map(|row| subscription_row_to_message(row, &scope)),
        );
    }
    messages
}

fn row_to_message(row: &FactoryCloudUsageRow) -> Option<UnifiedMessage> {
    // Factory's documented group_by=model schema carries raw BYOK usage as
    // input_tokens/output_tokens; cache_read_tokens/cache_write_tokens are
    // absent or null on those rows (unreported usage, not known zero).
    // Tokscale's breakdown cannot represent "unreported", so they import as 0
    // and rows with neither raw field are treated as credits-only.
    let (input, output) = match (row.input_tokens, row.output_tokens) {
        (Some(input), Some(output)) => (input, output),
        _ => return None,
    };
    let cache_read = row.cache_read_tokens.unwrap_or(0);
    let cache_write = row.cache_write_tokens.unwrap_or(0);
    let breakdown = TokenBreakdown {
        input,
        output,
        cache_read,
        cache_write,
        cache_write_1h: 0,
        reasoning: 0,
    };
    if breakdown.total() <= 0 {
        return None;
    }

    let date = row.date.as_deref()?.trim();
    let date = NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    let midnight = date.and_time(NaiveTime::MIN).and_utc().timestamp_millis();
    let timestamp = midnight + DAY_BUCKET_MIDPOINT_MS;

    let model = row
        .group_key
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())?;
    let provider = inferred_provider_from_model_delimited(model)
        .unwrap_or(CLIENT_ID)
        .to_string();
    let session_id = format!("factory-cloud-{date}-{model}");

    let mut message = UnifiedMessage::new(
        CLIENT_ID, model, provider, session_id, timestamp, breakdown, 0.0,
    );
    let interval_key =
        serde_json::to_string(&(date, model)).expect("Factory Cloud dedup tuple is serializable");
    message.dedup_key = Some(format!("factory-cloud:{interval_key}"));
    Some(message)
}

/// Model label for subscription rows. It matches no pricing entry on purpose:
/// billable tokens are already Factory's money-normalized metering, so a
/// cost lookup must never re-price them.
pub const SUBSCRIPTION_MODEL: &str = "factory-subscription";

pub fn subscription_owner_hash(identity: &str) -> String {
    format!("{:x}", Sha256::digest(identity.as_bytes()))
}

/// The owner attached by the parser, not a later read of the mutable sidecar.
pub fn subscription_owner(message: &UnifiedMessage) -> Option<&str> {
    if message.client.as_str() != CLIENT_ID {
        return None;
    }
    message
        .dedup_key
        .as_deref()?
        .strip_prefix("factory-cloud:subscription:")?
        .split_once(':')
        .map(|(owner, _)| owner)
}

fn subscription_row_to_message(
    row: &FactoryCloudSubscriptionRow,
    owner: &str,
) -> Option<UnifiedMessage> {
    let tokens = row.billable_tokens?;
    if tokens <= 0 {
        return None;
    }
    let date = row.date.as_deref()?.trim();
    let date = NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    let midnight = date.and_time(NaiveTime::MIN).and_utc().timestamp_millis();
    let timestamp = midnight + DAY_BUCKET_MIDPOINT_MS;
    // There is no honest input/output split for a metered aggregate; input
    // carries the total so breakdown sums stay correct, and the row-level
    // documentation explains the unit.
    let breakdown = TokenBreakdown {
        input: tokens,
        output: 0,
        cache_read: 0,
        cache_write: 0,
        cache_write_1h: 0,
        reasoning: 0,
    };
    let session_id = format!("factory-cloud-subscription-{date}");
    let mut message = UnifiedMessage::new(
        CLIENT_ID,
        SUBSCRIPTION_MODEL,
        CLIENT_ID,
        session_id,
        timestamp,
        breakdown,
        0.0,
    );
    message.dedup_key = Some(format!("factory-cloud:subscription:{owner}:{date}"));
    Some(message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn parse_json(json: &str) -> Vec<UnifiedMessage> {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(json.as_bytes()).unwrap();
        parse_factory_cloud_file(file.path())
    }

    /// Subscription rows only parse when the session they were fetched under
    /// matches the active-identity sidecar next to the cache, so subscription
    /// tests need a cache dir they fully control rather than the shared
    /// system temp dir.
    fn parse_json_with_active_session(json: &str, active_session: &str) -> Vec<UnifiedMessage> {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("usage.json");
        std::fs::write(&path, json).unwrap();
        std::fs::write(dir.path().join("active-identity"), active_session).unwrap();
        parse_factory_cloud_file(&path)
    }

    #[test]
    fn subscription_rows_become_daily_messages() {
        let json = r#"{
            "version": 1, "syncedAt": "x", "identity": null, "subscriptionIdentity": "user:test-user", "items": [],
            "subscriptionItems": [
                {"date": "2026-12-06", "billable_tokens": 633297, "sessions": 3, "billing_events": 54}
            ]
        }"#;
        let messages = parse_json_with_active_session(json, "user:test-user");
        assert_eq!(messages.len(), 1);
        let message = &messages[0];
        assert_eq!(&*message.model_id, "factory-subscription");
        assert_eq!(message.tokens.input, 633297);
        assert_eq!(message.tokens.total(), 633297);
        assert_eq!(message.tokens.output, 0);
        assert_eq!(
            &*message.session_id,
            "factory-cloud-subscription-2026-12-06"
        );
        // Dedup keys must not collide with BYOK rows of the same day.
        assert!(message
            .dedup_key
            .as_deref()
            .is_some_and(|key| key.contains("subscription")));
    }

    #[test]
    fn subscription_rows_skip_zero_and_missing_counts() {
        let json = r#"{
            "version": 1, "syncedAt": "x", "identity": null, "subscriptionIdentity": "user:test-user", "items": [],
            "subscriptionItems": [
                {"date": "2026-12-06", "billable_tokens": 0},
                {"date": "2026-12-05"},
                {"date": "not-a-date", "billable_tokens": 100},
                {"date": "2026-12-04", "billable_tokens": 100}
            ]
        }"#;
        let messages = parse_json_with_active_session(json, "user:test-user");
        assert_eq!(messages.len(), 1);
        assert_eq!(message_date(messages), 100);
    }

    #[test]
    fn subscription_rows_require_the_active_session() {
        let json = r#"{
            "version": 1, "syncedAt": "x", "identity": null, "subscriptionIdentity": "user:test-user", "items": [],
            "subscriptionItems": [
                {"date": "2026-12-06", "billable_tokens": 633297}
            ]
        }"#;
        // A different active session — or none at all — must not admit rows
        // fetched under `user:test-user`.
        assert!(parse_json_with_active_session(json, "user:other-user").is_empty());
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("usage.json");
        std::fs::write(&path, json).unwrap();
        assert!(parse_factory_cloud_file(&path).is_empty(), "no sidecar");
        std::fs::write(dir.path().join("active-identity"), "").unwrap();
        assert!(parse_factory_cloud_file(&path).is_empty(), "empty sidecar");
    }

    #[test]
    fn report_scope_identity_tracks_the_sidecar_for_session_scoped_caches() {
        // The TUI cache key must change when the active session changes even
        // before a sync rewrites the cache, or rows fetched under another
        // session would keep displaying.
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("usage.json");
        std::fs::write(
            &path,
            r#"{"identity":"user:user-a:org:org-1","items":[],"subscriptionItems":[]}"#,
        )
        .unwrap();
        let no_sidecar = report_scope_identity(&path);
        std::fs::write(dir.path().join("active-identity"), "user:user-a:org:org-1").unwrap();
        let session_a = report_scope_identity(&path);
        std::fs::write(dir.path().join("active-identity"), "user:user-b:org:org-1").unwrap();
        let session_b = report_scope_identity(&path);
        assert_ne!(no_sidecar, session_a);
        assert_ne!(session_a, session_b);
        // An absent sidecar and an empty one are the same session state
        // (signed out), so they hash identically.
        std::fs::write(dir.path().join("active-identity"), "").unwrap();
        assert_eq!(report_scope_identity(&path), no_sidecar);
    }

    #[test]
    fn report_scope_identity_ignores_the_sidecar_without_session_rows() {
        // Caches whose rows are all analytics-scoped never depend on the
        // session, so the sidecar must not churn their TUI cache key either.
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("usage.json");
        std::fs::write(&path, r#"{"identity":"0123456789abcdef","items":[]}"#).unwrap();
        let before = report_scope_identity(&path);
        std::fs::write(dir.path().join("active-identity"), "user:user-a:org:org-1").unwrap();
        assert_eq!(report_scope_identity(&path), before);
    }

    #[test]
    fn legacy_user_identity_cache_falls_back_to_file_identity() {
        // Caches written before `subscriptionIdentity` existed carry the
        // session identity in `identity` itself; that fallback keeps them
        // parsing without a rewrite.
        let json = r#"{
            "version": 1, "syncedAt": "x", "identity": "user:test-user:org:org-1",
            "items": [
                {"date": "2026-12-06", "group_key": "claude-opus-4-5", "input_tokens": 10, "output_tokens": 5}
            ],
            "subscriptionItems": [
                {"date": "2026-12-06", "billable_tokens": 633297}
            ]
        }"#;
        let messages = parse_json_with_active_session(json, "user:test-user:org:org-1");
        assert_eq!(messages.len(), 1);
        assert_eq!(&*messages[0].model_id, SUBSCRIPTION_MODEL);
        assert!(parse_json_with_active_session(json, "user:test-user:org:org-2").is_empty());
    }

    fn message_date(messages: Vec<UnifiedMessage>) -> i64 {
        messages[0].tokens.input
    }

    #[test]
    fn subscription_and_byok_rows_coexist() {
        let json = r#"{
            "version": 1, "syncedAt": "x", "identity": null, "subscriptionIdentity": "user:test-user",
            "items": [
                {"date": "2026-12-06", "group_key": "claude-opus-4-5", "input_tokens": 10, "output_tokens": 5}
            ],
            "subscriptionItems": [
                {"date": "2026-12-06", "billable_tokens": 633297}
            ]
        }"#;
        let messages = parse_json_with_active_session(json, "user:test-user");
        assert_eq!(messages.len(), 2);
        assert_ne!(messages[0].dedup_key, messages[1].dedup_key);
    }

    #[test]
    fn byok_rows_become_daily_model_messages() {
        let messages = parse_json(
            r#"{"version":1,"items":[{
                "date":"2026-11-14","group_key":"claude-opus-4-6","billable_tokens":900000,
                "input_tokens":100,"cache_read_tokens":700,"cache_write_tokens":80,"output_tokens":20
            }]}"#,
        );
        assert_eq!(messages.len(), 1);
        let message = &messages[0];
        assert_eq!(message.client.as_ref(), CLIENT_ID);
        assert_eq!(
            message.session_id.as_ref(),
            "factory-cloud-2026-11-14-claude-opus-4-6"
        );
        assert_eq!(message.model_id.as_ref(), "claude-opus-4-6");
        assert_eq!(message.tokens.input, 100);
        assert_eq!(message.tokens.cache_read, 700);
        assert_eq!(message.tokens.cache_write, 80);
        assert_eq!(message.tokens.output, 20);
        assert!(message.dedup_key.is_some());
    }

    #[test]
    fn documented_grouped_rows_with_unreported_cache_fields_import() {
        // docs.factory.com/api-reference/analytics: group_by=model rows carry
        // group_key + billable_tokens + input_tokens/output_tokens when the
        // group has BYOK usage; cache_read_tokens/cache_write_tokens are not
        // part of the grouped schema. Such rows must import with cache
        // breakdowns at zero instead of being dropped as incomplete.
        let messages = parse_json(
            r#"{"items":[
                {"date":"2026-11-02","group_key":"claude-opus-5-5","billable_tokens":900000},
                {"date":"2026-11-02","group_key":"acme-gateway-model","billable_tokens":250000,
                 "input_tokens":2400000,"output_tokens":36000}
            ]}"#,
        );
        assert_eq!(messages.len(), 1, "documented BYOK row must not be dropped");
        assert_eq!(messages[0].model_id.as_ref(), "acme-gateway-model");
        assert_eq!(messages[0].tokens.input, 2400000);
        assert_eq!(messages[0].tokens.output, 36000);
        assert_eq!(messages[0].tokens.cache_read, 0);
        assert_eq!(messages[0].tokens.cache_write, 0);
    }

    #[test]
    fn credit_only_zero_incomplete_and_dimensionless_rows_are_skipped() {
        let messages = parse_json(
            r#"{"items":[
                {"date":"2026-11-14","group_key":"claude-opus-4-6","billable_tokens":900000},
                {"date":"2026-11-14","group_key":"gpt-5","input_tokens":0,"cache_read_tokens":0,"cache_write_tokens":0,"output_tokens":0},
                {"date":"2026-11-14","input_tokens":1,"cache_read_tokens":0,"cache_write_tokens":0,"output_tokens":1},
                {"date":"2026-11-14","group_key":"gpt-5","input_tokens":1,"cache_read_tokens":0,"cache_write_tokens":0}
            ]}"#,
        );
        assert_eq!(messages.len(), 0);
    }

    #[test]
    fn null_cache_counts_with_raw_tokens_import_as_zero() {
        let messages = parse_json(
            r#"{"items":[
                {"date":"2026-11-14","group_key":"gpt-5","input_tokens":1,"cache_read_tokens":null,"cache_write_tokens":null,"output_tokens":2},
                {"date":"2026-11-14","group_key":"gpt-5","input_tokens":3,"output_tokens":4}
            ]}"#,
        );
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].tokens.input, 1);
        assert_eq!(messages[0].tokens.output, 2);
        assert_eq!(messages[0].tokens.cache_read, 0);
        assert_eq!(messages[0].tokens.cache_write, 0);
        assert_eq!(messages[1].tokens.input, 3);
        assert_eq!(messages[1].tokens.output, 4);
    }

    #[test]
    fn unprefixed_provider_inference_respects_family_boundaries() {
        for model in ["megpt-1", "groker-1"] {
            let messages = parse_json(&format!(
                r#"{{"items":[{{"date":"2026-11-14","group_key":"{model}",
                    "input_tokens":1,"cache_read_tokens":0,"cache_write_tokens":0,"output_tokens":1}}]}}"#
            ));
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].provider_id.as_ref(), CLIENT_ID, "{model}");
        }
        let messages = parse_json(
            r#"{"items":[{"date":"2026-11-14","group_key":"gpt-5.5",
                "input_tokens":1,"cache_read_tokens":0,"cache_write_tokens":0,"output_tokens":1}]}"#,
        );
        assert_eq!(messages[0].provider_id.as_ref(), "openai");
    }
}

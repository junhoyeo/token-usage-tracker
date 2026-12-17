//! Factory Cloud usage integration.
//!
//! `tokscale factory-cloud sync` reads Factory's Analytics API and stores daily
//! per-model rows under `factory-cloud-cache/`. Only raw BYOK token fields become
//! token history; Factory Standard Credits and managed-inference usage do not.

use anyhow::{Context, Result};
use chrono::{Duration, NaiveDate};
use colored::Colorize;
use fs2::FileExt;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use tokscale_core::sessions::factory_cloud::{
    credentials_identity, subscription_provenance, FactoryCloudCredentials,
};

const API_BASE: &str = "https://api.factory.ai/api/v1/analytics/tokens";
const HTTP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const FACTORY_API_KEY_ENV: &str = "FACTORY_API_KEY";
const REFRESH_WINDOW_DAYS: i64 = 89;
/// `--full` fetches the whole available history: the /tokens endpoint puts no
/// cap on the date range (docs.factory.com/api-reference/analytics), so start
/// before any possible organization existed and let the API return what it
/// has.
const FULL_SYNC_START_DATE: &str = "2015-01-01";
pub const AUTO_SYNC_FRESHNESS: std::time::Duration = std::time::Duration::from_secs(6 * 60 * 60);

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FactoryCloudUsageCache {
    version: i32,
    synced_at: String,
    /// Fingerprint of the API key whose team produced `items` — or the session
    /// identity itself when no analytics key exists. Gates the analytics rows.
    identity: Option<String>,
    /// Session identity (`user:<id>[:org:<org>]`) under which the subscription
    /// rows were fetched. Independent of `identity` because the two sources
    /// are independent: a mixed cache carries the key fingerprint in
    /// `identity` and the Droid session here.
    #[serde(default)]
    subscription_identity: Option<String>,
    #[serde(default)]
    user_ids: Vec<String>,
    #[serde(default)]
    billing_strategy: Option<String>,
    items: Vec<Value>,
    #[serde(default)]
    subscription_items: Vec<Value>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncFactoryCloudResult {
    pub synced: bool,
    pub rows: usize,
    pub token_rows: usize,
    #[serde(default)]
    pub subscription_rows: usize,
    pub billing_strategy: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct FactoryCloudStatus {
    cache_dir: String,
    credentials_path: String,
    usage_path: String,
    has_credentials: bool,
    credentials_source: Option<&'static str>,
    user_ids: Vec<String>,
    has_cache: bool,
    cache_eligible: Option<bool>,
    synced_at: Option<String>,
    rows: usize,
    token_rows: usize,
    billing_strategy: Option<String>,
    diagnostics: Vec<String>,
}

pub fn get_factory_cloud_cache_dir() -> PathBuf {
    crate::paths::get_config_dir().join("factory-cloud-cache")
}

fn credentials_path() -> PathBuf {
    get_factory_cloud_cache_dir().join("credentials.json")
}

fn usage_path() -> PathBuf {
    get_factory_cloud_cache_dir().join("usage.json")
}

fn ensure_cache_dir() -> Result<()> {
    let dir = get_factory_cloud_cache_dir();
    if !dir.exists() {
        fs::create_dir_all(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

fn write_secret_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    ensure_cache_dir()?;
    let json = serde_json::to_vec_pretty(value)?;
    crate::commands::usage::helpers::atomic_write_secret(path, &json)?;
    Ok(())
}

fn lock_usage_cache() -> Result<fs::File> {
    ensure_cache_dir()?;
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(get_factory_cloud_cache_dir().join("usage.lock"))
        .context("Failed to open Factory Cloud cache lock")?;
    lock.lock_exclusive()
        .context("Failed to lock Factory Cloud cache")?;
    Ok(lock)
}

/// After a failed sync, reports skip the automatic refresh for this long so
/// a failing endpoint does not add a 30-second stall to every report.
const SYNC_RETRY_COOLDOWN_MINUTES: i64 = 30;

fn sync_failure_marker_path() -> PathBuf {
    get_factory_cloud_cache_dir().join("sync-failed-at")
}

fn record_sync_failure(now: chrono::DateTime<chrono::Utc>, identity: &str) {
    if ensure_cache_dir().is_ok() {
        let _ = fs::write(
            sync_failure_marker_path(),
            format!("{identity}\n{}", now.to_rfc3339()),
        );
    }
}

fn clear_sync_failure() {
    let _ = fs::remove_file(sync_failure_marker_path());
}

/// `Some` while the last failure recorded BY THIS CREDENTIAL is inside the
/// retry cooldown; a marker from another API key must not block a new key.
fn recent_sync_failure(now: chrono::DateTime<chrono::Utc>, identity: &str) -> Option<String> {
    let content = fs::read_to_string(sync_failure_marker_path()).ok()?;
    let (marker_identity, timestamp) = content.split_once('\n')?;
    if marker_identity.trim() != identity {
        return None;
    }
    let failure = chrono::DateTime::parse_from_rfc3339(timestamp.trim()).ok()?;
    let elapsed = now.signed_duration_since(failure);
    (elapsed < chrono::Duration::minutes(SYNC_RETRY_COOLDOWN_MINUTES)).then(|| failure.to_rfc3339())
}

fn env_api_key() -> Option<String> {
    std::env::var(FACTORY_API_KEY_ENV)
        .ok()
        .map(|key| key.trim().to_string())
        .filter(|key| !key.is_empty())
}

fn load_credentials() -> Option<(FactoryCloudCredentials, &'static str)> {
    tokscale_core::sessions::factory_cloud::load_credentials(&get_factory_cloud_cache_dir())
}

/// The credentials and selected Droid session observed for this invocation.
/// A failed or skipped sync cannot make the durable sidecar authoritative.
pub(crate) struct SyncInputs {
    analytics: Option<FactoryCloudCredentials>,
    user_auth: Option<crate::factory_auth::AuthV2>,
}

fn load_current_user_auth() -> Option<crate::factory_auth::AuthV2> {
    crate::factory_auth::factory_home_dir()
        .and_then(|home| crate::factory_auth::load_current_auth_v2(&home))
}

/// Read the current local scope without a token refresh, cache write, or sync.
pub(crate) fn verified_local_subscription_identity() -> Option<String> {
    verified_subscription_identity(load_current_user_auth().as_ref())
}

fn verified_subscription_identity(auth: Option<&crate::factory_auth::AuthV2>) -> Option<String> {
    auth.filter(|auth| auth.token_matches_active_organization())
        .and_then(session_identity)
}

impl SyncInputs {
    pub(crate) fn load() -> Self {
        Self {
            user_auth: load_current_user_auth(),
            analytics: load_credentials().map(|(credentials, _)| credentials),
        }
    }

    pub(crate) fn has_credentials(&self) -> bool {
        self.analytics.is_some() || self.user_auth.is_some()
    }

    pub(crate) fn verified_subscription_identity(&self) -> Option<String> {
        verified_subscription_identity(self.user_auth.as_ref())
    }

    pub(crate) fn has_reportable_usage_cache(&self) -> bool {
        let path = usage_path();
        path.is_file()
            && tokscale_core::sessions::factory_cloud::usage_cache_is_eligible_for_session(
                &path,
                self.verified_subscription_identity().as_deref(),
            )
    }

    fn cache_identity(&self, subscription: Option<&str>) -> String {
        self.analytics
            .as_ref()
            .map(credentials_identity)
            .or_else(|| subscription.map(str::to_owned))
            .unwrap_or_else(|| "unscoped".to_string())
    }
}

fn load_usage_cache() -> Option<FactoryCloudUsageCache> {
    let content = fs::read_to_string(usage_path()).ok()?;
    serde_json::from_str(&content).ok()
}

fn usage_cache_age() -> Option<std::time::Duration> {
    fs::metadata(usage_path())
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
}

fn http_client() -> Result<reqwest::Client> {
    tokscale_core::http::client_builder()
        .timeout(HTTP_TIMEOUT)
        .build()
        .context("Failed to build Factory Cloud HTTP client")
}

fn row_token_count(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| {
            value
                .as_f64()
                .filter(|count| count.is_finite())
                .map(|count| count.round() as i64)
        })
        .map(|count| count.max(0))
}

/// Raw-token total for a row under Factory's documented grouped schema:
/// input_tokens/output_tokens must both be present (BYOK usage); cache
/// fields are unreported on those rows and count as zero. `None` when the
/// row is credits-only or lacks a raw field.
fn row_token_total(row: &Value) -> Option<i64> {
    // Mirror row_to_message: a row only imports with a valid date and a
    // non-empty group_key, so the summary never counts rows the parser drops.
    row_date(row)?;
    let model = row.get("group_key")?.as_str()?.trim();
    if model.is_empty() {
        return None;
    }
    let input = row.get("input_tokens").and_then(row_token_count)?;
    let output = row.get("output_tokens").and_then(row_token_count)?;
    let cache_read = row
        .get("cache_read_tokens")
        .and_then(row_token_count)
        .unwrap_or(0);
    let cache_write = row
        .get("cache_write_tokens")
        .and_then(row_token_count)
        .unwrap_or(0);
    Some(
        input
            .saturating_add(output)
            .saturating_add(cache_read)
            .saturating_add(cache_write),
    )
}

fn cache_token_rows(items: &[Value]) -> usize {
    items
        .iter()
        .filter(|row| row_token_total(row).is_some_and(|total| total > 0))
        .count()
}

async fn fetch_rows(
    client: &reqwest::Client,
    api_key: &str,
    start: NaiveDate,
    end: NaiveDate,
) -> Result<Vec<Value>> {
    let response = client
        .get(API_BASE)
        .bearer_auth(api_key)
        .header("Accept", "application/json")
        .query(&[
            ("startDate", start.to_string()),
            ("endDate", end.to_string()),
            ("group_by", "model".to_string()),
        ])
        .send()
        .await
        .context("Factory Cloud token analytics request failed")?;
    let status = response.status();
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        anyhow::bail!(
            "Factory Cloud rejected the API key, or the caller is not an Enterprise Manager/Owner with Analytics access ({status})"
        );
    }
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        anyhow::bail!("Factory Cloud Analytics API rate limit exceeded; retry later");
    }
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        let snippet: String = body.chars().take(300).collect();
        anyhow::bail!("Factory Cloud Analytics API returned {status}: {snippet}");
    }
    let page = response
        .json::<Value>()
        .await
        .context("Factory Cloud Analytics API returned invalid JSON")?;
    let rows = page
        .get("data")
        .and_then(Value::as_array)
        .context("Factory Cloud token analytics response has no `data` array")?;
    Ok(rows.clone())
}

const AEF_USAGE_URL: &str = "https://api.factory.ai/api/organization/agent-effectiveness/usage";

/// One day of subscription consumption from the agent-effectiveness usage
/// endpoint. Multi-day ranges only return aggregated totals, so daily series
/// are built one POST per day; per-day sums match the range totals exactly.
async fn fetch_subscription_day(
    client: &reqwest::Client,
    token: &str,
    date: NaiveDate,
) -> Result<Value> {
    let response = client
        .post(AEF_USAGE_URL)
        .bearer_auth(token)
        .header("Accept", "application/json")
        .json(&serde_json::json!({
            "startDate": date.to_string(),
            "endDate": date.to_string(),
        }))
        .send()
        .await
        .context("Factory subscription usage request failed")?;
    let status = response.status();
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        anyhow::bail!("unauthorized");
    }
    if !status.is_success() {
        anyhow::bail!("HTTP {status}");
    }
    response
        .json::<Value>()
        .await
        .context("Factory subscription usage returned invalid JSON")
}

/// Billable tokens for one day. This deliberately reads `totalUsage` rather
/// than the per-user `codingUsage` rows: those rows only measure interactive
/// effectiveness metrics and report zero `billableTokens` for usage billed to
/// the subscription — including every remote Factory computer session — while
/// the day-sum of `totalUsage.billableTokens` reproduces the subscription
/// meter's `userTokens` almost exactly. Self-serve Factory orgs are
/// single-user, so the org total is the user's consumption; in multi-user
/// orgs the rows are org-wide and the documentation says so.
fn billable_tokens(body: &Value) -> Option<i64> {
    body.get("totalUsage")
        .and_then(|total| total.get("billableTokens"))
        .and_then(Value::as_i64)
}

fn subscription_row(date: NaiveDate, body: &Value) -> Option<Value> {
    billable_tokens(body).map(|tokens| {
        serde_json::json!({
            "date": date.to_string(),
            "billable_tokens": tokens,
        })
    })
}

/// In-flight day fetches during a subscription sync. The rolling window is
/// ~90 one-POST-per-day requests, which serialize into minutes on the report
/// path; a small bounded fan-out keeps wall time down without hammering the
/// endpoint.
const SUBSCRIPTION_FETCH_CONCURRENCY: usize = 6;
/// Individual day fetches are allowed to fail, but only a few: more failed
/// days than this means the endpoint is having a bad moment rather than a few
/// unlucky requests, and the whole subscription sync aborts.
const SUBSCRIPTION_FAILURE_CAP: usize = 5;

/// Fetch the daily series for the window. Days are requested with bounded
/// concurrency; individual failures are tolerated up to a total cap and
/// reported in the returned failure list, while credential rejection aborts
/// the remaining fetches immediately. A successful response with an explicit
/// zero emits a row, so a day whose consumption dropped to zero overwrites
/// its previously synced row; a response missing the total emits no row at
/// all rather than overwriting good cached data with a synthetic zero.
async fn fetch_subscription_rows(
    client: &reqwest::Client,
    token: &str,
    start: NaiveDate,
    end: NaiveDate,
) -> Result<(Vec<Value>, Vec<NaiveDate>)> {
    let mut dates = Vec::new();
    let mut date = start;
    while date <= end {
        dates.push(date);
        date += Duration::days(1);
    }
    let mut responses = futures::stream::iter(
        dates
            .into_iter()
            .map(|date| async move { (date, fetch_subscription_day(client, token, date).await) }),
    )
    .buffered(SUBSCRIPTION_FETCH_CONCURRENCY);
    let mut rows = Vec::new();
    let mut failed = Vec::new();
    // `buffered` yields responses in request order, so rows stay sorted by date.
    while let Some((date, result)) = responses.next().await {
        match result {
            Ok(body) => {
                if let Some(row) = subscription_row(date, &body) {
                    rows.push(row);
                }
            }
            Err(error) => {
                // Dropping the stream cancels the remaining in-flight days.
                if format!("{error:#}").contains("unauthorized") {
                    anyhow::bail!("Factory rejected the user session token for subscription usage");
                }
                failed.push(date);
                if failed.len() > SUBSCRIPTION_FAILURE_CAP {
                    anyhow::bail!(
                        "Factory subscription usage requests keep failing ({} days failed so far): {error:#}",
                        failed.len()
                    );
                }
            }
        }
    }
    Ok((rows, failed))
}

/// Subscription rows merge by date alone: freshly synced days overwrite the
/// previous copy of the same day, everything else passes through untouched.
/// The merge is a per-date upsert rather than a window replacement on
/// purpose: individual day fetches are allowed to fail, and dropping every
/// cached row inside the refresh window would lose those days' history
/// whenever the endpoint has a bad moment.
fn merge_subscription_rows(previous: &[Value], mut fresh: Vec<Value>) -> Vec<Value> {
    let mut by_date = HashMap::new();
    let mut rows: Vec<Value> = previous.to_vec();
    rows.append(&mut fresh);
    for row in rows {
        if let Some(date) = row.get("date").and_then(Value::as_str) {
            by_date.insert(date.to_string(), row);
        }
    }
    let mut rows: Vec<Value> = by_date.into_values().collect();
    rows.sort_by_key(|row| row.get("date").and_then(Value::as_str).map(str::to_string));
    rows
}

fn merge_subscription_cache(
    previous: Option<&FactoryCloudUsageCache>,
    fresh: Option<(String, Vec<Value>)>,
) -> (Option<String>, Vec<Value>) {
    match fresh {
        Some((identity, rows)) => {
            // The outer cache identity can match on the analytics key alone.
            // A partial fetch may only carry history from the same session.
            let previous_rows = previous
                .filter(|cache| {
                    subscription_provenance(
                        cache.identity.as_deref(),
                        cache.subscription_identity.as_deref(),
                    ) == Some(identity.as_str())
                })
                .map_or(&[][..], |cache| cache.subscription_items.as_slice());
            (Some(identity), merge_subscription_rows(previous_rows, rows))
        }
        // Keep the original provenance even when the outer identity changes.
        None => previous.map_or((None, Vec::new()), |cache| {
            let provenance = subscription_provenance(
                cache.identity.as_deref(),
                cache.subscription_identity.as_deref(),
            );
            (
                provenance.map(str::to_owned),
                cache.subscription_items.clone(),
            )
        }),
    }
}

fn merge_usage_sections(
    previous: Option<&FactoryCloudUsageCache>,
    identity: &str,
    analytics: Option<Vec<Value>>,
    subscription: Option<(String, Vec<Value>)>,
    refresh_start: NaiveDate,
) -> (Vec<Value>, Option<String>, Vec<Value>) {
    let previous_items = previous
        .filter(|cache| cache.identity.as_deref() == Some(identity))
        .map_or(&[][..], |cache| cache.items.as_slice());
    let items = match analytics {
        Some(fresh) => merge_rows(previous_items, fresh, refresh_start),
        None => previous_items.to_vec(),
    };
    let (subscription_identity, subscription_items) =
        merge_subscription_cache(previous, subscription);
    (items, subscription_identity, subscription_items)
}

fn row_date(row: &Value) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(row.get("date")?.as_str()?.trim(), "%Y-%m-%d").ok()
}

fn row_key(row: &Value) -> Option<String> {
    let date = row.get("date")?.as_str()?;
    let model = row.get("group_key").and_then(Value::as_str).unwrap_or("");
    serde_json::to_string(&(date, model)).ok()
}

fn merge_rows(previous: &[Value], mut fresh: Vec<Value>, refresh_start: NaiveDate) -> Vec<Value> {
    let mut merged: Vec<Value> = previous
        .iter()
        .filter(|row| row_date(row).is_some_and(|date| date < refresh_start))
        .cloned()
        .collect();
    merged.append(&mut fresh);
    let mut by_key = HashMap::new();
    for row in merged {
        if let Some(key) = row_key(&row) {
            by_key.insert(key, row);
        }
    }
    let mut rows: Vec<Value> = by_key.into_values().collect();
    rows.sort_by_key(row_key);
    rows
}

/// Start date for a sync: the rolling refresh window for incremental syncs,
/// or a fixed pre-Factory date for `--full` (the API caps neither).
fn sync_window_start(full: bool, end: NaiveDate) -> NaiveDate {
    if full {
        NaiveDate::parse_from_str(FULL_SYNC_START_DATE, "%Y-%m-%d")
            .expect("FULL_SYNC_START_DATE is a valid date")
    } else {
        end - Duration::days(REFRESH_WINDOW_DAYS)
    }
}

/// Analytics (BYOK) rows for the window — requires the Enterprise analytics
/// API key. Returns the raw rows; cache assembly lives in the sync driver.
async fn fetch_analytics_rows(
    client: &reqwest::Client,
    credentials: &FactoryCloudCredentials,
    start: NaiveDate,
    end: NaiveDate,
) -> Result<Vec<Value>> {
    fetch_rows(client, &credentials.api_key, start, end).await
}

/// Usage endpoints are organization-scoped. A missing or ambiguous subject
/// must not collapse multiple users into an overlapping cache identity.
fn session_identity(auth: &crate::factory_auth::AuthV2) -> Option<String> {
    fn valid_id(id: &str) -> bool {
        !id.is_empty() && !id.contains(':') && !id.contains(char::is_whitespace)
    }

    let user = auth.user_id.as_deref()?;
    if user == "unknown" || !valid_id(user) {
        return None;
    }
    match auth.organization_id.as_deref() {
        Some(org) if valid_id(org) => Some(format!("user:{user}:org:{org}")),
        Some(_) => None,
        None => Some(format!("user:{user}")),
    }
}

/// Local reports use this best-effort hint. Submission uses `SyncInputs`
/// directly so an immutable or concurrently rewritten sidecar cannot admit
/// rows from a different session.
fn write_active_identity_sidecar(identity: Option<&str>) {
    let cache_dir = get_factory_cloud_cache_dir();
    if !cache_dir.exists() {
        return;
    }
    let sidecar = cache_dir.join("active-identity");
    if crate::commands::usage::helpers::atomic_write_secret(
        &sidecar,
        identity.unwrap_or_default().as_bytes(),
    )
    .is_err()
    {
        let _ = fs::remove_file(sidecar);
    }
}

pub(crate) async fn sync_factory_cloud_cache(
    full: bool,
    inputs: &mut SyncInputs,
) -> SyncFactoryCloudResult {
    let result = sync_factory_cloud_from_inputs(full, inputs).await;
    // Also covers a standalone sync that created the cache or a failed sync
    // after Droid sign-out or an account change.
    write_active_identity_sidecar(inputs.verified_subscription_identity().as_deref());
    result
}

async fn sync_factory_cloud_from_inputs(
    full: bool,
    inputs: &mut SyncInputs,
) -> SyncFactoryCloudResult {
    let mut session_error = None;
    if let Some(auth) = inputs.user_auth.take() {
        let identity = session_identity(&auth);
        match crate::factory_auth::resolve_loaded_user_token(&auth).await {
            Ok(resolved)
                if identity.is_some()
                    && identity == session_identity(&resolved)
                    && resolved.token_matches_active_organization() =>
            {
                inputs.user_auth = Some(resolved);
            }
            Ok(_) => {
                session_error = Some("could not verify the selected Droid session".to_string())
            }
            Err(error) => session_error = Some(format!("{error:#}")),
        }
    }
    let analytics = inputs.analytics.as_ref();
    let user_auth = inputs.user_auth.as_ref();

    if analytics.is_none() && user_auth.is_none() {
        let error = match session_error {
            Some(error) => format!(
                "Factory session credentials could not be used: {error}"
            ),
            None => "Not authenticated. Run `tokscale factory-cloud login` (or set FACTORY_API_KEY), then `tokscale factory-cloud sync`."
                .to_string(),
        };
        return SyncFactoryCloudResult {
            synced: false,
            rows: 0,
            token_rows: 0,
            subscription_rows: 0,
            billing_strategy: None,
            error: Some(error),
        };
    }

    let end = chrono::Utc::now().date_naive();
    let start = sync_window_start(full, end);
    let subscription_identity = inputs.verified_subscription_identity();
    let identity = inputs.cache_identity(subscription_identity.as_deref());

    let client = match http_client() {
        Ok(client) => client,
        Err(error) => {
            return SyncFactoryCloudResult {
                synced: false,
                rows: 0,
                token_rows: 0,
                subscription_rows: 0,
                billing_strategy: None,
                error: Some(format!("{error:#}")),
            }
        }
    };

    // The two sources are independent: analytics needs the Enterprise API
    // key, subscription consumption needs the user session. Most users only
    // have one of them, and a failure in either must not lose the other.
    let mut errors: Vec<String> = Vec::new();
    // A session that exists but cannot be used (expired beyond refresh, a
    // backend that stopped decrypting) means no subscription fetch runs at
    // all and the cached rows silently go stale — surface it like any other
    // source failure instead of reporting a clean sync.
    if let Some(error) = &session_error {
        errors.push(format!("session: {error}"));
    }
    let mut analytics_rows: Option<Vec<Value>> = None;
    if let Some(credentials) = analytics {
        match fetch_analytics_rows(&client, credentials, start, end).await {
            Ok(rows) => analytics_rows = Some(rows),
            Err(error) => errors.push(format!("analytics: {error:#}")),
        }
    }
    // Subscription days are fetched one POST per day, so `--full`'s
    // 2015 start date would mean thousands of requests; billing-period
    // consumption is only meaningful over the rolling window anyway. The
    // same window bounds the merge so `--full` never drops accumulated
    // history it cannot re-fetch.
    let subscription_start = end - Duration::days(REFRESH_WINDOW_DAYS);
    let mut subscription_rows = None;
    if let (Some(auth), Some(subscription_identity)) = (user_auth, subscription_identity) {
        match fetch_subscription_rows(&client, &auth.access_token, subscription_start, end).await {
            Ok((rows, failed_days)) => {
                if !failed_days.is_empty() {
                    // The per-date upsert merge keeps the previously synced
                    // rows for days this fetch missed, so no history is lost —
                    // but those rows are now stale, and the sync must not
                    // report itself complete.
                    let dates = failed_days
                        .iter()
                        .map(|date| date.to_string())
                        .collect::<Vec<_>>()
                        .join(", ");
                    errors.push(format!(
                        "subscription: {} day(s) failed to fetch: {dates}",
                        failed_days.len()
                    ));
                }
                subscription_rows = Some((subscription_identity, rows));
            }
            Err(error) => errors.push(format!("subscription: {error:#}")),
        }
    }

    if analytics_rows.is_none() && subscription_rows.is_none() {
        record_sync_failure(chrono::Utc::now(), &identity);
        return SyncFactoryCloudResult {
            synced: false,
            rows: 0,
            token_rows: 0,
            subscription_rows: 0,
            billing_strategy: None,
            error: Some(errors.join("; ")),
        };
    }

    let write_result = lock_usage_cache().and_then(|_lock| {
        let previous = load_usage_cache();
        let (items, subscription_identity, subscription_items) = merge_usage_sections(
            previous.as_ref(),
            &identity,
            analytics_rows,
            subscription_rows,
            start,
        );
        let user_ids = analytics
            .map(|credentials| credentials.user_ids.clone())
            .unwrap_or_default();
        let cache = FactoryCloudUsageCache {
            version: 1,
            synced_at: chrono::Utc::now().to_rfc3339(),
            identity: Some(identity.clone()),
            subscription_identity,
            user_ids,
            billing_strategy: analytics.as_ref().map(|_| "byok_only".to_string()),
            items,
            subscription_items,
        };
        write_secret_json(&usage_path(), &cache)
    });

    if let Err(error) = write_result {
        record_sync_failure(chrono::Utc::now(), &identity);
        return SyncFactoryCloudResult {
            synced: false,
            rows: 0,
            token_rows: 0,
            subscription_rows: 0,
            billing_strategy: None,
            error: Some(format!("Failed to write Factory Cloud cache: {error}")),
        };
    }

    clear_sync_failure();
    let final_cache = load_usage_cache();
    let rows = final_cache
        .as_ref()
        .map(|cache| cache.items.len())
        .unwrap_or(0);
    let token_rows = final_cache
        .as_ref()
        .map(|cache| cache_token_rows(&cache.items))
        .unwrap_or(0);
    let subscription_count = final_cache
        .as_ref()
        .map(|cache| cache.subscription_items.len())
        .unwrap_or(0);
    SyncFactoryCloudResult {
        // Rows from every successful source are written either way, but a
        // sync with any failure is not "synced": automation must be able to
        // treat incomplete history as incomplete.
        synced: errors.is_empty(),
        rows,
        token_rows,
        subscription_rows: subscription_count,
        billing_strategy: analytics.as_ref().map(|_| "byok_only".to_string()),
        error: if errors.is_empty() {
            None
        } else {
            Some(errors.join("; "))
        },
    }
}

pub fn sync_failure_warning(error: &str, had_cache: bool) -> String {
    if had_cache {
        format!("  Factory Cloud sync failed; using cached data: {error}")
    } else {
        format!("  Factory Cloud sync failed; Factory Cloud usage is not included: {error}")
    }
}

pub(crate) struct LocalReportPreflight {
    pub(crate) subscription_identity: Option<String>,
    pub(crate) warning: Option<String>,
}

pub(crate) fn auto_sync_for_local_report() -> LocalReportPreflight {
    // Resolve local scope before offline, credential, freshness and cooldown
    // gates. Those gates cannot make a signed-out session's old rows current.
    let mut inputs = SyncInputs::load();
    let mut preflight = LocalReportPreflight {
        subscription_identity: inputs.verified_subscription_identity(),
        warning: None,
    };
    let subscription = preflight.subscription_identity.as_deref();
    write_active_identity_sidecar(subscription);
    if tokscale_core::network::is_offline() || !inputs.has_credentials() {
        return preflight;
    }
    let identity = inputs.cache_identity(subscription);
    if (inputs.user_auth.is_none() || subscription.is_some())
        && usage_cache_age().is_some_and(|age| age < AUTO_SYNC_FRESHNESS)
        && tokscale_core::sessions::factory_cloud::usage_cache_matches_scope(
            &usage_path(),
            &identity,
            subscription,
        )
    {
        return preflight;
    }
    if recent_sync_failure(chrono::Utc::now(), &identity).is_some() {
        // A failure was recorded moments ago; reports proceed on cached data
        // instead of stalling on the failing endpoint. Explicit
        // `tokscale factory-cloud sync` still retries and clears the marker.
        return preflight;
    }
    let result = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime.block_on(sync_factory_cloud_cache(false, &mut inputs)),
        Err(error) => SyncFactoryCloudResult {
            synced: false,
            rows: 0,
            token_rows: 0,
            subscription_rows: 0,
            billing_strategy: None,
            error: Some(format!(
                "Failed to initialize Factory Cloud sync runtime: {error}"
            )),
        },
    };
    preflight.subscription_identity = inputs.verified_subscription_identity();
    if !result.synced {
        let error = result.error.as_deref().unwrap_or("unknown error");
        preflight.warning = Some(sync_failure_warning(
            error,
            inputs.has_reportable_usage_cache(),
        ));
    }
    preflight
}

pub fn run_factory_cloud_login() -> Result<()> {
    println!("\n  {}\n", "Factory Cloud - Login".cyan());
    // No CLI key argument on purpose: secret-valued args leak via shell
    // history and process listings. FACTORY_API_KEY or the hidden prompt only.
    let api_key = match env_api_key() {
        Some(key) => key,
        None => {
            println!(
                "{}",
                "  Create a Factory API key for an Enterprise organization where you are a Manager or Owner."
                    .bright_black()
            );
            print!("  Enter Factory API key: ");
            std::io::stdout().flush()?;
            rpassword::read_password().context("Failed to read Factory API key")?
        }
    };
    let api_key = api_key.trim().to_string();
    if api_key.is_empty() {
        anyhow::bail!("Factory API key must not be empty");
    }

    let runtime = tokio::runtime::Runtime::new()?;
    let client = http_client()?;
    let today = chrono::Utc::now().date_naive();
    runtime.block_on(fetch_rows(&client, &api_key, today, today))?;

    println!(
        "{}",
        "  Factory raw tokens are BYOK-only. Managed-inference usage remains credits-only and is not imported; because the API has no session dimension, avoid counting the same BYOK usage through both `droid` and `factory-cloud`."
            .yellow()
    );
    let credentials = FactoryCloudCredentials {
        api_key,
        user_ids: Vec::new(),
        created_at: chrono::Utc::now().to_rfc3339(),
    };
    write_secret_json(&credentials_path(), &credentials)?;
    println!("{}", "  Factory API key saved.".green());
    println!(
        "{}",
        "  Run `tokscale factory-cloud sync` to cache usage (reports also refresh it automatically)."
            .bright_black()
    );
    Ok(())
}

pub fn run_factory_cloud_logout(purge_cache: bool) -> Result<()> {
    let credentials = credentials_path();
    if credentials.exists() {
        fs::remove_file(credentials)?;
    }
    if purge_cache {
        let usage = usage_path();
        if usage.exists() {
            fs::remove_file(usage)?;
        }
    }
    println!("{}", "  Factory Cloud credentials removed.".green());
    Ok(())
}

fn build_status() -> FactoryCloudStatus {
    let credentials = load_credentials();
    let cache = load_usage_cache();
    let cache_eligible = cache.as_ref().map(|cache| {
        tokscale_core::sessions::factory_cloud::cache_identity_is_eligible(
            cache.identity.as_deref(),
            credentials.as_ref().map(|(credentials, _)| credentials),
        )
    });
    let mut diagnostics = Vec::new();
    if credentials.is_none() {
        diagnostics.push("missing API key; run `tokscale factory-cloud login`".to_string());
    }
    match cache_eligible {
        None => diagnostics.push("missing usage cache; run `tokscale factory-cloud sync`".to_string()),
        Some(false) => diagnostics.push(
            "stored usage cache belongs to different credentials; run `tokscale factory-cloud sync` to replace it"
                .to_string(),
        ),
        Some(true) => {}
    }
    diagnostics.push(
        "raw token rows cover BYOK usage only; managed-inference Factory Standard Credits are not tokens"
            .to_string(),
    );
    diagnostics.push(
        "Factory Cloud rows are day/model aggregates without session ids; avoid counting the same BYOK usage through both `droid` and `factory-cloud`"
            .to_string(),
    );
    FactoryCloudStatus {
        cache_dir: get_factory_cloud_cache_dir().to_string_lossy().to_string(),
        credentials_path: credentials_path().to_string_lossy().to_string(),
        usage_path: usage_path().to_string_lossy().to_string(),
        has_credentials: credentials.is_some(),
        credentials_source: credentials.as_ref().map(|(_, source)| *source),
        user_ids: credentials
            .as_ref()
            .map(|(credentials, _)| credentials.user_ids.clone())
            .or_else(|| cache.as_ref().map(|cache| cache.user_ids.clone()))
            .unwrap_or_default(),
        has_cache: cache.is_some(),
        cache_eligible,
        synced_at: cache.as_ref().map(|cache| cache.synced_at.clone()),
        rows: cache.as_ref().map(|cache| cache.items.len()).unwrap_or(0),
        token_rows: cache
            .as_ref()
            .map(|cache| cache_token_rows(&cache.items))
            .unwrap_or(0),
        billing_strategy: cache.and_then(|cache| cache.billing_strategy),
        diagnostics,
    }
}

pub fn run_factory_cloud_status(json: bool) -> Result<()> {
    let status = build_status();
    if json {
        println!("{}", serde_json::to_string_pretty(&status)?);
        return Ok(());
    }
    println!("\n  {}", "Factory Cloud usage".cyan());
    println!(
        "  {} {}",
        "API key:".bright_black(),
        match status.credentials_source {
            Some("env") => FACTORY_API_KEY_ENV.green(),
            Some(_) => status.credentials_path.green(),
            None => "missing".yellow(),
        }
    );
    if !status.user_ids.is_empty() {
        println!(
            "  {} {}",
            "Users:".bright_black(),
            status.user_ids.join(", ")
        );
    }
    println!(
        "  {} {}",
        "Cache:".bright_black(),
        match status.cache_eligible {
            Some(true) => status.usage_path.green(),
            Some(false) => format!(
                "{} (stored, unavailable for current credentials)",
                status.usage_path
            )
            .yellow(),
            None => status.usage_path.yellow(),
        }
    );
    if let Some(synced_at) = &status.synced_at {
        println!("  {} {}", "Last sync:".bright_black(), synced_at);
    }
    if let Some(strategy) = &status.billing_strategy {
        println!("  {} {}", "Token counts:".bright_black(), strategy);
    }
    println!("  {} {}", "Consumption rows:".bright_black(), status.rows);
    println!("  {} {}", "Token rows:".bright_black(), status.token_rows);
    for diagnostic in &status.diagnostics {
        println!("{}", format!("  Warning: {diagnostic}").yellow());
    }
    println!();
    Ok(())
}

pub fn run_factory_cloud_sync(json: bool, full: bool) -> Result<()> {
    let runtime = tokio::runtime::Runtime::new()?;
    let result = runtime.block_on(sync_factory_cloud_cache(full, &mut SyncInputs::load()));
    if json {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else if result.synced {
        let mut summary = format!(
            "  Factory Cloud: synced {} consumption rows ({} with exact tokens)",
            result.rows, result.token_rows
        );
        if result.subscription_rows > 0 {
            summary.push_str(&format!(
                " + {} subscription usage days",
                result.subscription_rows
            ));
        }
        println!("{}", summary.green());
        if let Some(error) = result.error.as_deref().filter(|e| !e.is_empty()) {
            println!(
                "{}",
                format!("  Factory Cloud partial sync: {error}").yellow()
            );
        }
    }
    if result.synced {
        return Ok(());
    }
    anyhow::bail!(
        "Factory Cloud sync failed: {}",
        result.error.as_deref().unwrap_or("unknown error")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    struct EnvVarGuard {
        vars: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl EnvVarGuard {
        fn set_path(key: &'static str, value: &std::path::Path) -> Self {
            let previous = std::env::var_os(key);
            unsafe {
                std::env::set_var(key, value.to_string_lossy().as_ref());
            }
            Self {
                vars: vec![(key, previous)],
            }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            unsafe {
                for (key, previous) in self.vars.drain(..).rev() {
                    match previous {
                        Some(value) => std::env::set_var(key, value),
                        None => std::env::remove_var(key),
                    }
                }
            }
        }
    }

    fn token_row(date: &str, model: &str, input: i64) -> Value {
        serde_json::json!({
            "date": date,
            "group_key": model,
            "input_tokens": input,
            "cache_read_tokens": 0,
            "cache_write_tokens": 0,
            "output_tokens": 1
        })
    }

    #[test]
    #[serial_test::serial]
    fn sync_failure_marker_round_trips_and_expires() {
        let temp = tempfile::TempDir::new().unwrap();
        let _env = EnvVarGuard::set_path("TOKSCALE_CONFIG_DIR", temp.path());
        let now = chrono::Utc::now();

        assert!(recent_sync_failure(now, "identity_a").is_none());

        record_sync_failure(now, "identity_a");
        assert!(recent_sync_failure(now + chrono::Duration::minutes(5), "identity_a").is_some());
        // Cooldown elapsed: reports may retry.
        assert!(recent_sync_failure(now + chrono::Duration::minutes(31), "identity_a").is_none());

        clear_sync_failure();
        assert!(recent_sync_failure(now, "identity_a").is_none());
    }

    #[test]
    #[serial_test::serial]
    fn failure_marker_is_scoped_to_the_recording_credential() {
        let temp = tempfile::TempDir::new().unwrap();
        let _env = EnvVarGuard::set_path("TOKSCALE_CONFIG_DIR", temp.path());
        let now = chrono::Utc::now();

        record_sync_failure(now, "identity_a");
        assert!(recent_sync_failure(now, "identity_a").is_some());
        // A different logged-in key must not inherit the old key's cooldown.
        assert!(recent_sync_failure(now, "identity_b").is_none());
    }

    #[test]
    #[serial_test::serial]
    fn sync_failure_marker_ignores_garbage() {
        let temp = tempfile::TempDir::new().unwrap();
        let _env = EnvVarGuard::set_path("TOKSCALE_CONFIG_DIR", temp.path());
        std::fs::create_dir_all(get_factory_cloud_cache_dir()).unwrap();
        std::fs::write(sync_failure_marker_path(), "not a timestamp").unwrap();
        assert!(recent_sync_failure(chrono::Utc::now(), "identity_a").is_none());
    }

    #[test]
    fn full_sync_requests_the_whole_available_range() {
        // docs.factory.com/api-reference/analytics: /tokens startDate has "No
        // cap on the range", so --full must reach back past any fixed window
        // rather than only the last ~364 days.
        let today = NaiveDate::from_ymd_opt(2026, 12, 7).unwrap();
        let start = sync_window_start(true, today);
        assert!(
            (today - start).num_days() > 400,
            "--full must request more than a 364-day window, got {} days",
            (today - start).num_days()
        );
        let refresh = sync_window_start(false, today);
        assert_eq!((today - refresh).num_days(), REFRESH_WINDOW_DAYS);
    }

    #[test]
    fn subscription_rows_merge_by_date_with_fresh_winning() {
        let previous = vec![
            serde_json::json!({"date": "2026-12-01", "billable_tokens": 100}),
            serde_json::json!({"date": "2026-11-01", "billable_tokens": 50}),
        ];
        let fresh = vec![
            serde_json::json!({"date": "2026-12-01", "billable_tokens": 200}),
            serde_json::json!({"date": "2026-12-02", "billable_tokens": 300}),
        ];
        let merged = merge_subscription_rows(&previous, fresh);
        assert_eq!(merged.len(), 3);
        // Rows the fresh fetch did not return pass through untouched…
        let november = merged
            .iter()
            .find(|row| row["date"] == "2026-11-01")
            .unwrap();
        assert_eq!(november["billable_tokens"], 50);
        // …while overlapping rows take the fresh values.
        let december = merged
            .iter()
            .find(|row| row["date"] == "2026-12-01")
            .unwrap();
        assert_eq!(december["billable_tokens"], 200);
    }

    #[test]
    fn subscription_merge_keeps_rows_for_days_the_fresh_fetch_missed() {
        // Per-day fetch failures are tolerated; a missing day must not wipe
        // its previously synced row from the cache.
        let previous = vec![
            serde_json::json!({"date": "2026-12-01", "billable_tokens": 100}),
            serde_json::json!({"date": "2026-12-02", "billable_tokens": 150}),
        ];
        let fresh = vec![serde_json::json!({"date": "2026-12-01", "billable_tokens": 100})];
        let merged = merge_subscription_rows(&previous, fresh);
        assert_eq!(merged.len(), 2);
        assert!(merged
            .iter()
            .any(|row| row["date"] == "2026-12-02" && row["billable_tokens"] == 150));
    }

    #[test]
    fn subscription_sync_scopes_carried_rows_independently_of_analytics_key() {
        let previous_rows = vec![
            serde_json::json!({"date": "2026-07-01", "billable_tokens": 100}),
            serde_json::json!({"date": "2026-12-01", "billable_tokens": 150}),
            serde_json::json!({"date": "2026-12-02", "billable_tokens": 200}),
        ];
        let fresh_row = serde_json::json!({"date": "2026-12-02", "billable_tokens": 0});
        let active = "user:synthetic_a:org:synthetic_x";
        for (outer, stamp, keep_history) in [
            ("synthetic-key-fingerprint", Some(active), true),
            (
                "synthetic-key-fingerprint",
                Some("user:synthetic_b:org:synthetic_x"),
                false,
            ),
            (
                "synthetic-key-fingerprint",
                Some("user:synthetic_a:org:synthetic_y"),
                false,
            ),
            ("synthetic-key-fingerprint", None, false),
            (active, None, true),
        ] {
            let previous = FactoryCloudUsageCache {
                version: 1,
                synced_at: "2026-12-01T00:00:00Z".to_string(),
                identity: Some(outer.to_string()),
                subscription_identity: stamp.map(str::to_string),
                user_ids: Vec::new(),
                billing_strategy: None,
                items: Vec::new(),
                subscription_items: previous_rows.clone(),
            };
            let (identity, rows) = merge_subscription_cache(Some(&previous), None);
            assert_eq!(
                identity.as_deref(),
                stamp.or((outer == active).then_some(active))
            );
            assert_eq!(rows, previous_rows);

            let (identity, rows) = merge_subscription_cache(
                Some(&previous),
                Some((active.to_string(), vec![fresh_row.clone()])),
            );
            assert_eq!(identity.as_deref(), Some(active));
            let expected = if keep_history {
                vec![
                    previous_rows[0].clone(),
                    previous_rows[1].clone(),
                    fresh_row.clone(),
                ]
            } else {
                vec![fresh_row.clone()]
            };
            assert_eq!(rows, expected, "outer identity {outer}, stamp {stamp:?}");
        }
    }

    #[test]
    fn analytics_key_changes_keep_subscription_history_without_carrying_analytics() {
        let session = "user:synthetic_a:org:synthetic_x";
        let start = NaiveDate::from_ymd_opt(2026, 10, 1).unwrap();
        let old_usage = serde_json::json!({"date": "2026-07-01", "billable_tokens": 100});
        let fresh_usage = serde_json::json!({"date": "2026-12-01", "billable_tokens": 200});
        let fresh_analytics = token_row("2026-12-01", "new-model", 20);
        for (old_identity, old_stamp, new_identity) in [
            ("old-key", Some(session), "rotated-key"),
            (session, None, "added-key"),
            ("old-key", Some(session), session),
        ] {
            let cache = FactoryCloudUsageCache {
                version: 1,
                synced_at: "2026-12-01T00:00:00Z".to_string(),
                identity: Some(old_identity.to_string()),
                subscription_identity: old_stamp.map(str::to_string),
                user_ids: Vec::new(),
                billing_strategy: None,
                items: if old_identity == session {
                    Vec::new()
                } else {
                    vec![token_row("2026-07-01", "old-model", 10)]
                },
                subscription_items: vec![old_usage.clone()],
            };
            let analytics = (new_identity != session).then(|| vec![fresh_analytics.clone()]);
            let (items, stamp, subscription_items) =
                merge_usage_sections(Some(&cache), new_identity, analytics.clone(), None, start);
            assert_eq!(items, analytics.clone().unwrap_or_default());
            assert_eq!(stamp.as_deref(), Some(session));
            assert_eq!(subscription_items, vec![old_usage.clone()]);

            let (items, stamp, subscription_items) = merge_usage_sections(
                Some(&cache),
                new_identity,
                analytics.clone(),
                Some((session.to_string(), vec![fresh_usage.clone()])),
                start,
            );
            assert_eq!(items, analytics.unwrap_or_default());
            assert_eq!(stamp.as_deref(), Some(session));
            assert_eq!(
                subscription_items,
                vec![old_usage.clone(), fresh_usage.clone()]
            );
        }
    }

    #[test]
    fn subscription_merge_lets_zero_rows_overwrite_stale_positives() {
        // A day whose consumption drops to zero must clear its previously
        // synced positive row instead of reporting it forever: the fetch
        // emits explicit zero rows for every successful day and the per-date
        // upsert lets them overwrite. The core parser skips nonpositive rows.
        let previous = vec![serde_json::json!({"date": "2026-12-01", "billable_tokens": 100})];
        let fresh = vec![serde_json::json!({"date": "2026-12-01", "billable_tokens": 0})];
        let merged = merge_subscription_rows(&previous, fresh);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0]["billable_tokens"], 0);
    }

    #[test]
    fn billable_tokens_come_from_total_usage_not_per_user_rows() {
        // Verified against production responses: codingUsage rows report zero
        // billableTokens even on days with heavy billed usage, so the total
        // is the only honest source.
        let body = serde_json::json!({
            "codingUsage": [{"userId": "user_a", "billableTokens": 0, "droidCommits": 1}],
            "totalUsage": {"billableTokens": 633297}
        });
        assert_eq!(billable_tokens(&body), Some(633297));
    }

    #[test]
    fn billable_tokens_missing_when_no_total() {
        let body = serde_json::json!({"codingUsage": []});
        assert_eq!(billable_tokens(&body), None);
    }

    #[test]
    fn subscription_row_is_absent_when_billable_total_is_missing() {
        let date = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        assert!(subscription_row(date, &serde_json::json!({"codingUsage": []})).is_none());

        let zero = subscription_row(
            date,
            &serde_json::json!({"totalUsage": {"billableTokens": 0}}),
        )
        .expect("an explicit zero is a real row");
        assert_eq!(zero["billable_tokens"], 0);
    }

    #[test]
    fn full_refresh_merge_preserves_and_deduplicates_overlapping_rows() {
        let refresh_start = NaiveDate::from_ymd_opt(2026, 11, 1).unwrap();
        let previous = vec![
            token_row("2025-12-31", "claude-opus-4-6", 10),
            token_row("2026-11-02", "claude-opus-4-6", 20),
        ];
        let fresh = vec![token_row("2026-11-02", "claude-opus-4-6", 30)];

        let merged = merge_rows(&previous, fresh, refresh_start);

        assert_eq!(merged.len(), 2);
        assert!(merged
            .iter()
            .any(|row| { row.get("date").and_then(Value::as_str) == Some("2025-12-31") }));
        let overlap = merged
            .iter()
            .find(|row| row.get("date").and_then(Value::as_str) == Some("2026-11-02"))
            .unwrap();
        assert_eq!(
            overlap.get("input_tokens").and_then(Value::as_i64),
            Some(30)
        );
    }

    #[test]
    fn incomplete_or_null_raw_token_rows_are_not_counted() {
        let complete = token_row("2026-11-14", "claude-opus-4-6", 1);
        assert_eq!(cache_token_rows(&[complete]), 1);

        for row in [
            serde_json::json!({
                "date":"2026-11-14","group_key":"claude-opus-4-6",
                "input_tokens":1,"cache_read_tokens":0,"cache_write_tokens":0
            }),
            serde_json::json!({
                "date":"2026-11-14","group_key":"claude-opus-4-6","billable_tokens":900000
            }),
        ] {
            assert_eq!(cache_token_rows(&[row]), 0);
        }
    }

    #[test]
    fn token_rows_summary_matches_the_parser_contract() {
        // row_to_message imports only rows with a valid date AND a non-empty
        // group_key; the sync summary must not count rows the parser rejects.
        let dimensionless = serde_json::json!({
            "date":"2026-11-02","input_tokens":2400000,"output_tokens":36000
        });
        let bad_date = serde_json::json!({
            "date":"not-a-date","group_key":"claude-opus-5-5",
            "input_tokens":5,"output_tokens":3
        });
        let documented = serde_json::json!({
            "date":"2026-11-02","group_key":"acme-gateway-model","billable_tokens":250000,
            "input_tokens":2400000,"output_tokens":36000
        });
        assert_eq!(cache_token_rows(&[dimensionless, bad_date, documented]), 1);
    }

    #[test]
    fn documented_grouped_rows_count_unreported_cache_as_zero() {
        // docs.factory.com/api-reference/analytics grouped example: cache
        // fields absent/null on BYOK rows.
        let documented = serde_json::json!({
            "date":"2026-11-02","group_key":"acme-gateway-model","billable_tokens":250000,
            "input_tokens":2400000,"output_tokens":36000
        });
        assert_eq!(cache_token_rows(&[documented]), 1);
    }
}

//! Devin Cloud usage integration.
//!
//! `tokscale devin-cloud sync` reads Devin's Analytics API and stores the raw
//! rows under `devin-cloud-cache/`. Only rows carrying the API's exact `tokens`
//! object become token history; ACU/credit rows stay diagnostic metadata.

use anyhow::{Context, Result};
use chrono::{Duration, NaiveDate};
use colored::Colorize;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use tokscale_core::sessions::devin_cloud::{credentials_identity, DevinCloudCredentials};

const API_BASE: &str = "https://server.codeium.com/api/v2beta/analytics/consumption";
const HTTP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const DEVIN_API_KEY_ENV: &str = "DEVIN_API_KEY";
const REFRESH_WINDOW_DAYS: i64 = 89;
const FULL_WINDOW_DAYS: i64 = 364;
const MAX_RANGE_DAYS: i64 = 90;
const PAGE_SIZE: &str = "10000";
const MAX_PAGES: usize = 200;
pub const AUTO_SYNC_FRESHNESS: std::time::Duration = std::time::Duration::from_secs(6 * 60 * 60);

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DevinCloudUsageCache {
    version: i32,
    synced_at: String,
    /// Fingerprint of the API key whose team produced `items`.
    identity: Option<String>,
    #[serde(default)]
    user_ids: Vec<String>,
    #[serde(default)]
    billing_strategy: Option<String>,
    items: Vec<Value>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncDevinCloudResult {
    pub synced: bool,
    pub rows: usize,
    pub token_rows: usize,
    pub billing_strategy: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DevinCloudStatus {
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

pub fn get_devin_cloud_cache_dir() -> PathBuf {
    crate::paths::get_config_dir().join("devin-cloud-cache")
}

fn credentials_path() -> PathBuf {
    get_devin_cloud_cache_dir().join("credentials.json")
}

fn usage_path() -> PathBuf {
    get_devin_cloud_cache_dir().join("usage.json")
}

fn ensure_cache_dir() -> Result<()> {
    let dir = get_devin_cloud_cache_dir();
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
        .open(get_devin_cloud_cache_dir().join("usage.lock"))
        .context("Failed to open Devin Cloud cache lock")?;
    lock.lock_exclusive()
        .context("Failed to lock Devin Cloud cache")?;
    Ok(lock)
}

fn env_api_key() -> Option<String> {
    std::env::var(DEVIN_API_KEY_ENV)
        .ok()
        .map(|key| key.trim().to_string())
        .filter(|key| !key.is_empty())
}

fn load_credentials() -> Option<(DevinCloudCredentials, &'static str)> {
    tokscale_core::sessions::devin_cloud::load_credentials(&get_devin_cloud_cache_dir())
}

pub fn has_credentials() -> bool {
    load_credentials().is_some()
}

pub fn has_usage_cache() -> bool {
    usage_path().is_file()
}

pub fn has_reportable_usage_cache() -> bool {
    has_usage_cache()
        && tokscale_core::sessions::devin_cloud::usage_cache_is_eligible(&usage_path())
}

fn load_usage_cache() -> Option<DevinCloudUsageCache> {
    let content = fs::read_to_string(usage_path()).ok()?;
    serde_json::from_str(&content).ok()
}

fn usage_cache_age() -> Option<std::time::Duration> {
    fs::metadata(usage_path())
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
}

fn cache_is_current(
    cache_identity: Option<&str>,
    age: Option<std::time::Duration>,
    credentials: &DevinCloudCredentials,
) -> bool {
    cache_identity == Some(credentials_identity(credentials).as_str())
        && age.is_some_and(|age| age < AUTO_SYNC_FRESHNESS)
}

fn http_client() -> Result<reqwest::Client> {
    tokscale_core::http::client_builder()
        .timeout(HTTP_TIMEOUT)
        .build()
        .context("Failed to build Devin Cloud HTTP client")
}

fn row_token_count(value: &Value) -> i64 {
    value
        .as_i64()
        .or_else(|| {
            value
                .as_f64()
                .filter(|count| count.is_finite())
                .map(|count| count.round() as i64)
        })
        .unwrap_or(0)
        .max(0)
}

fn row_token_total(row: &Value) -> i64 {
    let has_required_dimensions = ["session_id", "model_uid"].iter().all(|field| {
        row.get(field)
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty())
    });
    if !has_required_dimensions || row.get("tokens").is_none() || row_date(row).is_none() {
        return 0;
    }
    [
        "input_tokens",
        "cache_read_tokens",
        "cache_write_tokens",
        "output_tokens",
    ]
    .iter()
    .map(|field| {
        row.pointer(&format!("/tokens/{field}"))
            .map(row_token_count)
            .unwrap_or(0)
    })
    .fold(0_i64, i64::saturating_add)
}

fn cache_token_rows(items: &[Value]) -> usize {
    items.iter().filter(|row| row_token_total(row) > 0).count()
}

async fn fetch_page(
    client: &reqwest::Client,
    api_key: &str,
    start: NaiveDate,
    end: NaiveDate,
    cursor: Option<&str>,
    server_user_id: Option<&str>,
) -> Result<Value> {
    let mut query = vec![
        ("product", "agent".to_string()),
        ("start_date", start.to_string()),
        ("end_date", end.to_string()),
        ("granularity", "daily".to_string()),
        ("group_by", "user,session,model_uid".to_string()),
        ("page_size", PAGE_SIZE.to_string()),
    ];
    if let Some(cursor) = cursor {
        query.push(("page_cursor", cursor.to_string()));
    }
    if let Some(user_id) = server_user_id {
        query.push(("user_id", user_id.to_string()));
    }
    let response = client
        .get(API_BASE)
        .bearer_auth(api_key)
        .header("Accept", "application/json")
        .query(&query)
        .send()
        .await
        .context("Devin Cloud consumption request failed")?;
    let status = response.status();
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        anyhow::bail!(
            "Devin Cloud rejected the API key or it lacks the Use Local Analytics API permission ({status})"
        );
    }
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        anyhow::bail!("Devin Cloud consumption API rate limit exceeded; retry later");
    }
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        let snippet: String = body.chars().take(300).collect();
        anyhow::bail!("Devin Cloud consumption API returned {status}: {snippet}");
    }
    response
        .json::<Value>()
        .await
        .context("Devin Cloud consumption API returned invalid JSON")
}

fn date_chunks(start: NaiveDate, end: NaiveDate) -> Vec<(NaiveDate, NaiveDate)> {
    let mut chunks = Vec::new();
    let mut chunk_start = start;
    while chunk_start <= end {
        let chunk_end = (chunk_start + Duration::days(MAX_RANGE_DAYS - 1)).min(end);
        chunks.push((chunk_start, chunk_end));
        chunk_start = chunk_end + Duration::days(1);
    }
    chunks
}

async fn fetch_rows(
    client: &reqwest::Client,
    api_key: &str,
    user_ids: &[String],
    start: NaiveDate,
    end: NaiveDate,
) -> Result<(Vec<Value>, Option<String>)> {
    let mut rows = Vec::new();
    let mut billing_strategy = None;
    for (chunk_start, chunk_end) in date_chunks(start, end) {
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let server_user_id = (user_ids.len() == 1)
                .then(|| user_ids[0].as_str())
                .filter(|user| !user.contains('@'));
            let page = fetch_page(
                client,
                api_key,
                chunk_start,
                chunk_end,
                cursor.as_deref(),
                server_user_id,
            )
            .await?;
            if billing_strategy.is_none() {
                billing_strategy = page
                    .pointer("/metadata/billing_strategy")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            let page_rows = page
                .get("data")
                .and_then(Value::as_array)
                .context("Devin Cloud consumption response has no `data` array")?;
            rows.extend(page_rows.iter().cloned());
            cursor = page
                .pointer("/pagination/next_page_cursor")
                .and_then(Value::as_str)
                .map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        if cursor.is_some() {
            anyhow::bail!("Devin Cloud consumption did not finish after {MAX_PAGES} pages");
        }
    }
    if !user_ids.is_empty() {
        rows.retain(|row| row_matches_users(row, user_ids));
    }
    Ok((rows, billing_strategy))
}

fn row_matches_users(row: &Value, user_ids: &[String]) -> bool {
    let row_user_id = row.get("user_id").and_then(Value::as_str).unwrap_or("");
    let row_email = row.get("user_email").and_then(Value::as_str).unwrap_or("");
    user_ids.iter().any(|user| {
        user == row_user_id || (!row_email.is_empty() && user.eq_ignore_ascii_case(row_email))
    })
}

fn row_date(row: &Value) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(row.get("timestamp")?.as_str()?, "%Y-%m-%d").ok()
}

fn row_key(row: &Value) -> Option<String> {
    let date = row.get("timestamp")?.as_str()?;
    let session = row.get("session_id").and_then(Value::as_str).unwrap_or("");
    let user = row
        .get("user_id")
        .and_then(Value::as_str)
        .or_else(|| row.get("user_email").and_then(Value::as_str))
        .unwrap_or("");
    let model = row.get("model_uid").and_then(Value::as_str).unwrap_or("");
    serde_json::to_string(&(date, session, user, model)).ok()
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

fn merge_same_identity_rows(
    previous: Option<DevinCloudUsageCache>,
    identity: &str,
    fresh: Vec<Value>,
    refresh_start: NaiveDate,
) -> Vec<Value> {
    let previous = previous
        .filter(|cache| cache.identity.as_deref() == Some(identity))
        .map(|cache| cache.items)
        .unwrap_or_default();
    merge_rows(&previous, fresh, refresh_start)
}

async fn fetch_usage(
    credentials: &DevinCloudCredentials,
    full: bool,
) -> Result<(DevinCloudUsageCache, NaiveDate)> {
    let client = http_client()?;
    let end = chrono::Utc::now().date_naive();
    let identity = credentials_identity(credentials);
    let start = end
        - Duration::days(if full {
            FULL_WINDOW_DAYS
        } else {
            REFRESH_WINDOW_DAYS
        });
    let (fresh, billing_strategy) = fetch_rows(
        &client,
        &credentials.api_key,
        &credentials.user_ids,
        start,
        end,
    )
    .await?;
    Ok((
        DevinCloudUsageCache {
            version: 1,
            synced_at: chrono::Utc::now().to_rfc3339(),
            identity: Some(identity),
            user_ids: credentials.user_ids.clone(),
            billing_strategy,
            items: fresh,
        },
        start,
    ))
}

pub async fn sync_devin_cloud_cache(full: bool) -> SyncDevinCloudResult {
    let Some((credentials, _)) = load_credentials() else {
        return SyncDevinCloudResult {
            synced: false,
            rows: 0,
            token_rows: 0,
            billing_strategy: None,
            error: Some(
                "Not authenticated. Run `tokscale devin-cloud login` (or set DEVIN_API_KEY), then `tokscale devin-cloud sync`."
                    .to_string(),
            ),
        };
    };
    match fetch_usage(&credentials, full).await {
        Ok((mut cache, refresh_start)) => {
            let write_result = lock_usage_cache().and_then(|_lock| {
                let identity = cache.identity.clone();
                cache.items = merge_same_identity_rows(
                    load_usage_cache(),
                    identity.as_deref().unwrap_or_default(),
                    std::mem::take(&mut cache.items),
                    refresh_start,
                );
                write_secret_json(&usage_path(), &cache)
            });
            let rows = cache.items.len();
            let token_rows = cache_token_rows(&cache.items);
            let billing_strategy = cache.billing_strategy.clone();
            if let Err(error) = write_result {
                return SyncDevinCloudResult {
                    synced: false,
                    rows,
                    token_rows,
                    billing_strategy,
                    error: Some(format!("Failed to write Devin Cloud cache: {error}")),
                };
            }
            SyncDevinCloudResult {
                synced: true,
                rows,
                token_rows,
                billing_strategy,
                error: None,
            }
        }
        Err(error) => SyncDevinCloudResult {
            synced: false,
            rows: 0,
            token_rows: 0,
            billing_strategy: None,
            error: Some(error.to_string()),
        },
    }
}

pub fn sync_failure_warning(error: &str, had_cache: bool) -> String {
    if had_cache {
        format!("  Devin Cloud sync failed; using cached data: {error}")
    } else {
        format!("  Devin Cloud sync failed; Devin Cloud usage is not included: {error}")
    }
}

pub fn auto_sync_for_local_report() -> Option<String> {
    if tokscale_core::network::is_offline() || !has_credentials() {
        return None;
    }
    let (credentials, _) = load_credentials()?;
    let cache_identity = tokscale_core::sessions::devin_cloud::usage_cache_identity(&usage_path());
    if cache_is_current(cache_identity.as_deref(), usage_cache_age(), &credentials) {
        return None;
    }
    let had_cache = has_reportable_usage_cache();
    let result = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime.block_on(sync_devin_cloud_cache(false)),
        Err(error) => SyncDevinCloudResult {
            synced: false,
            rows: 0,
            token_rows: 0,
            billing_strategy: None,
            error: Some(format!(
                "Failed to initialize Devin Cloud sync runtime: {error}"
            )),
        },
    };
    if result.synced {
        return None;
    }
    let error = result.error.as_deref().unwrap_or("unknown error");
    Some(sync_failure_warning(error, had_cache))
}

pub fn run_devin_cloud_login(users: Vec<String>) -> Result<()> {
    println!("\n  {}\n", "Devin Cloud - Login".cyan());
    let api_key = match env_api_key() {
        Some(key) => key,
        None => {
            println!(
                "{}",
                "  Create a Devin service user API key with the Use Local Analytics API permission (Settings → Devin API → Service users)."
                    .bright_black()
            );
            print!("  Enter Devin API key: ");
            std::io::stdout().flush()?;
            rpassword::read_password().context("Failed to read Devin API key")?
        }
    };
    let api_key = api_key.trim().to_string();
    if api_key.is_empty() {
        anyhow::bail!("Devin API key must not be empty");
    }

    let runtime = tokio::runtime::Runtime::new()?;
    let client = http_client()?;
    let today = chrono::Utc::now().date_naive();
    runtime.block_on(fetch_page(&client, &api_key, today, today, None, None))?;

    if users.is_empty() {
        println!(
            "{}",
            "  Without `--user`, sync includes every team member's usage this key can read. Re-run with `--user <your email>` in a shared team to count only your own."
                .yellow()
        );
    }
    let credentials = DevinCloudCredentials {
        api_key,
        user_ids: users,
        created_at: chrono::Utc::now().to_rfc3339(),
    };
    write_secret_json(&credentials_path(), &credentials)?;
    println!("{}", "  Devin API key saved.".green());
    println!(
        "{}",
        "  Run `tokscale devin-cloud sync` to cache usage (reports also refresh it automatically)."
            .bright_black()
    );
    Ok(())
}

pub fn run_devin_cloud_logout(purge_cache: bool) -> Result<()> {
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
    println!("{}", "  Devin Cloud credentials removed.".green());
    Ok(())
}

fn build_status() -> DevinCloudStatus {
    let credentials = load_credentials();
    let cache = load_usage_cache();
    let cache_eligible = cache.as_ref().map(|cache| {
        tokscale_core::sessions::devin_cloud::cache_identity_is_eligible(
            cache.identity.as_deref(),
            credentials.as_ref().map(|(credentials, _)| credentials),
        )
    });
    let mut diagnostics = Vec::new();
    if credentials.is_none() {
        diagnostics.push("missing API key; run `tokscale devin-cloud login`".to_string());
    }
    match cache_eligible {
        None => diagnostics.push("missing usage cache; run `tokscale devin-cloud sync`".to_string()),
        Some(false) => diagnostics.push(
            "stored usage cache belongs to different credentials; run `tokscale devin-cloud sync` to replace it"
                .to_string(),
        ),
        Some(true) => {}
    }
    if cache.is_some()
        && cache
            .as_ref()
            .and_then(|cache| cache.billing_strategy.as_deref())
            != Some("DOLLARS")
    {
        diagnostics.push(
            "the team is not billed per token, so the API does not expose token rows".to_string(),
        );
    }
    DevinCloudStatus {
        cache_dir: get_devin_cloud_cache_dir().to_string_lossy().to_string(),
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

pub fn run_devin_cloud_status(json: bool) -> Result<()> {
    let status = build_status();
    if json {
        println!("{}", serde_json::to_string_pretty(&status)?);
        return Ok(());
    }
    println!("\n  {}", "Devin Cloud usage".cyan());
    println!(
        "  {} {}",
        "API key:".bright_black(),
        match status.credentials_source {
            Some("env") => DEVIN_API_KEY_ENV.green(),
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
        println!("  {} {}", "Billing strategy:".bright_black(), strategy);
    }
    println!("  {} {}", "Consumption rows:".bright_black(), status.rows);
    println!("  {} {}", "Token rows:".bright_black(), status.token_rows);
    for diagnostic in &status.diagnostics {
        println!("{}", format!("  Warning: {diagnostic}").yellow());
    }
    println!();
    Ok(())
}

pub fn run_devin_cloud_sync(json: bool, full: bool) -> Result<()> {
    let runtime = tokio::runtime::Runtime::new()?;
    let result = runtime.block_on(sync_devin_cloud_cache(full));
    if json {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else if result.synced {
        println!(
            "{}",
            format!(
                "  Devin Cloud: synced {} consumption rows ({} with exact tokens)",
                result.rows, result.token_rows
            )
            .green()
        );
    }
    if result.synced {
        return Ok(());
    }
    anyhow::bail!(
        "Devin Cloud sync failed: {}",
        result.error.as_deref().unwrap_or("unknown error")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn consumption_row(date: &str, session: &str, model: &str, input: i64) -> Value {
        serde_json::json!({
            "timestamp": date,
            "session_id": session,
            "model_uid": model,
            "tokens": {
                "input_tokens": input,
                "cache_read_tokens": 0,
                "cache_write_tokens": 0,
                "output_tokens": 1
            }
        })
    }

    #[test]
    fn full_refresh_merge_preserves_rows_before_refresh_window() {
        let refresh_start = NaiveDate::from_ymd_opt(2026, 11, 1).unwrap();
        let previous = vec![
            consumption_row("2025-12-31", "old-session", "claude-opus-4-6", 10),
            consumption_row("2026-11-02", "overlap-session", "claude-opus-4-6", 20),
        ];
        let fresh = vec![consumption_row(
            "2026-11-02",
            "overlap-session",
            "claude-opus-4-6",
            30,
        )];

        let previous_cache = DevinCloudUsageCache {
            version: 1,
            synced_at: "2026-11-02T00:00:00Z".to_string(),
            identity: Some("scope-a".to_string()),
            user_ids: Vec::new(),
            billing_strategy: None,
            items: previous,
        };
        let merged = merge_same_identity_rows(
            Some(previous_cache),
            "scope-a",
            fresh.clone(),
            refresh_start,
        );

        assert_eq!(merged.len(), 2);
        assert!(merged
            .iter()
            .any(|row| { row.get("session_id").and_then(Value::as_str) == Some("old-session") }));
        let overlap = merged
            .iter()
            .find(|row| row.get("session_id").and_then(Value::as_str) == Some("overlap-session"))
            .unwrap();
        assert_eq!(
            overlap
                .pointer("/tokens/input_tokens")
                .and_then(Value::as_i64),
            Some(30)
        );

        let wrong_scope = DevinCloudUsageCache {
            version: 1,
            synced_at: String::new(),
            identity: Some("scope-b".to_string()),
            user_ids: Vec::new(),
            billing_strategy: None,
            items: vec![consumption_row(
                "2025-12-31",
                "other-scope-session",
                "claude-opus-4-6",
                10,
            )],
        };
        let merged = merge_same_identity_rows(Some(wrong_scope), "scope-a", fresh, refresh_start);
        assert_eq!(merged.len(), 1);
        assert!(merged.iter().all(|row| {
            row.get("session_id").and_then(Value::as_str) != Some("other-scope-session")
        }));
    }

    #[test]
    fn token_row_count_matches_import_eligibility() {
        let fractional = serde_json::json!({
            "timestamp": "2026-11-14",
            "session_id": "session-cloud-1",
            "model_uid": "claude-opus-4-6",
            "tokens": {"input_tokens": 1.5, "output_tokens": 2.0}
        });
        assert_eq!(cache_token_rows(&[fractional]), 1);

        for row in [
            serde_json::json!({
                "timestamp": "2026-11-14",
                "session_id": "",
                "model_uid": "claude-opus-4-6",
                "tokens": {"input_tokens": 1, "output_tokens": 1}
            }),
            serde_json::json!({
                "timestamp": "2026-11-14",
                "session_id": "session-cloud-1",
                "model_uid": null,
                "tokens": {"input_tokens": 1, "output_tokens": 1}
            }),
            serde_json::json!({
                "timestamp": "not-a-date",
                "session_id": "session-cloud-1",
                "model_uid": "claude-opus-4-6",
                "tokens": {"input_tokens": 1, "output_tokens": 1}
            }),
            serde_json::json!({
                "timestamp": "2026-11-14",
                "session_id": "session-cloud-1",
                "model_uid": "claude-opus-4-6",
                "consumption": {"billed_acus": 2.5}
            }),
        ] {
            assert_eq!(cache_token_rows(&[row]), 0);
        }
    }
}

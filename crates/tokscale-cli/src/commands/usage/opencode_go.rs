use anyhow::{Context, Result};
use rusqlite::{limits::Limit, Connection, OpenFlags, OptionalExtension};
use serde::Deserialize;
use std::path::{Path, PathBuf};

use super::{UsageMetric, UsageOutput};

const USAGE_URL: &str = "https://opencode.ai/zen/go/v1/usage";

/// Byte ceiling for the usage response body.
///
/// The 30s request timeout bounds how long the endpoint may take, not how much
/// it may send inside that window, and both `Response::text` and
/// `Response::json` buffer the whole body before anything looks at it. A faulty
/// endpoint or an intermediary that keeps streaming could therefore allocate
/// without limit — and usage providers run in a joined scoped-thread fan-out,
/// so that does not fail one provider, it takes the whole `tokscale usage`
/// report down with it.
///
/// A full snapshot is three window objects and stays well under a kilobyte; the
/// error shape the server returns on 401/403 is smaller still, and the generic
/// failure path only ever shows the first 200 characters of a body anyway. 1
/// MiB leaves three orders of magnitude of headroom for new fields or for an
/// HTML error page from a CDN, while keeping the worst case this provider can
/// contribute to the fan-out at a single megabyte.
const MAX_USAGE_BODY_BYTES: usize = 1024 * 1024;

#[derive(Debug, Deserialize)]
struct ApiResponse {
    usage: Option<UsageData>,
}

#[derive(Debug, Deserialize)]
struct UsageData {
    rolling: Option<WindowMetric>,
    weekly: Option<WindowMetric>,
    monthly: Option<WindowMetric>,
}

#[derive(Debug, Deserialize)]
struct WindowMetric {
    status: Option<String>,
    percent: Option<f64>,
    #[serde(rename = "resetsAt")]
    resets_at: Option<String>,
}

/// The server returns `{ type: "error", error: { type, message } }` on 401/403.
#[derive(Debug, Deserialize)]
struct ErrorResponse {
    error: Option<ErrorDetail>,
}

#[derive(Debug, Deserialize)]
struct ErrorDetail {
    #[serde(rename = "type")]
    error_type: Option<String>,
    message: Option<String>,
}

#[derive(Deserialize)]
struct AuthDocument {
    #[serde(rename = "opencode-go")]
    opencode_go: Option<AuthEntry>,
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum AuthEntry {
    #[serde(rename = "api")]
    Api { key: String },
    #[serde(other)]
    Other,
}

pub(super) fn auth_path() -> PathBuf {
    let data_dir = std::env::var_os("XDG_DATA_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            crate::paths::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".local")
                .join("share")
        });
    data_dir.join("opencode").join("auth.json")
}

fn read_key_from_auth_at(path: &Path) -> Option<String> {
    let content = std::fs::read_to_string(path).ok()?;
    parse_key_from_auth(&content)
}

fn parse_key_from_auth(content: &str) -> Option<String> {
    let doc: AuthDocument = serde_json::from_str(content).ok()?;
    match doc.opencode_go? {
        AuthEntry::Api { key } if !key.trim().is_empty() => Some(key),
        _ => None,
    }
}

// Deliberately omit Debug and the refresh token. OpenCode owns renewal.
struct GoCredential {
    bearer: String,
    organization: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum StoredCredential {
    #[serde(rename = "oauth")]
    OAuth {
        access: String,
        expires: u64,
        metadata: Option<ConsoleMetadata>,
    },
    #[serde(rename = "key", alias = "api")]
    Key {
        key: String,
        metadata: Option<ConsoleMetadata>,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct ConsoleMetadata {
    server: Option<String>,
    #[serde(rename = "orgID")]
    organization: Option<String>,
}

const MAX_CREDENTIAL_BYTES: usize = 64 * 1024;
const OVERSIZED_CREDENTIAL: &str = "Oversized OpenCode credential. Run '/connect' in OpenCode.";

/// Usage diagnostics show only the outer message. Keep SQLite's error code
/// and its static description, never text supplied by the credential database.
pub(super) fn credential_db_error(error: rusqlite::Error) -> anyhow::Error {
    let rusqlite::Error::SqliteFailure(cause, _) = error else {
        return anyhow::anyhow!("Cannot read OpenCode credentials from opencode.db. Check the database schema and credential format.");
    };
    let message = if cause.code == rusqlite::ErrorCode::TooBig {
        OVERSIZED_CREDENTIAL.to_owned()
    } else {
        format!("Cannot read OpenCode credentials from opencode.db. SQLite {cause}")
    };
    anyhow::Error::new(rusqlite::Error::SqliteFailure(cause, None)).context(message)
}

/// Opens OpenCode's credential store read-only. Returns `None` when the database
/// or its `credential` table does not exist.
pub(super) fn open_credential_db(path: &Path) -> Result<Option<Connection>> {
    if !path.try_exists()? {
        return Ok(None);
    }
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(credential_db_error)?;
    // Bound SQLite's own allocations before reading a value. The row
    // record includes its ID, integration and timestamps in addition to JSON.
    db.set_limit(
        Limit::SQLITE_LIMIT_LENGTH,
        (2 * MAX_CREDENTIAL_BYTES) as i32,
    );
    db.busy_timeout(std::time::Duration::from_millis(500))
        .map_err(credential_db_error)?;
    db.pragma_update(None, "trusted_schema", false)
        .map_err(credential_db_error)?;
    let has_table: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='credential')",
            [],
            |row| row.get(0),
        )
        .map_err(credential_db_error)?;
    Ok(has_table.then_some(db))
}

fn database_credential(path: &Path, now_ms: u64) -> Result<Option<GoCredential>> {
    let Some(db) = open_credential_db(path)? else {
        return Ok(None);
    };

    // OpenCode v2 signs in through the shared Console integration. A
    // migrated opencode-go key can coexist with that live session. Resolve
    // one row per integration before inspecting its type or expiry, so an
    // expired selection cannot silently switch to a different account.
    let mut query = db
        .prepare(
            "SELECT value FROM credential WHERE id = (
                SELECT id FROM credential
                WHERE integration_id = ?1 AND (active = 1 OR active IS NULL)
                ORDER BY active DESC, time_created DESC, id DESC LIMIT 1
            )",
        )
        .map_err(credential_db_error)?;
    for integration in ["opencode", "opencode-go"] {
        let raw: Option<String> = query
            .query_row([integration], |row| row.get(0))
            .optional()
            .map_err(credential_db_error)?;
        let Some(raw) = raw else { continue };
        anyhow::ensure!(raw.len() <= MAX_CREDENTIAL_BYTES, OVERSIZED_CREDENTIAL);
        let stored: StoredCredential = serde_json::from_str(&raw).map_err(|_| {
            anyhow::anyhow!("Invalid OpenCode credential. Run '/connect' in OpenCode.")
        })?;
        let (bearer, metadata) = match stored {
            StoredCredential::OAuth {
                access,
                expires,
                metadata,
            } => {
                if expires != 0 && expires <= now_ms {
                    anyhow::bail!(
                        "OpenCode OAuth session expired. Run '/connect' in OpenCode to refresh."
                    );
                }
                (access, metadata)
            }
            StoredCredential::Key { key, metadata } if integration == "opencode-go" => {
                (key, metadata)
            }
            _ => continue,
        };
        if let Some(server) = metadata.as_ref().and_then(|m| m.server.as_deref()) {
            // A private Console token must never go to the public quota API.
            if !matches!(
                server.trim_end_matches('/'),
                "https://opencode.ai/console"
                    | "https://console.opencode.ai"
                    | "https://opencode.ai"
            ) {
                anyhow::bail!(
                    "The selected OpenCode Console cannot be used for public Go quotas. Run '/connect' in OpenCode to select a public account."
                );
            }
        }
        anyhow::ensure!(
            !bearer.trim().is_empty(),
            "Empty OpenCode credential. Run '/connect' in OpenCode."
        );
        return Ok(Some(GoCredential {
            bearer,
            organization: metadata
                .and_then(|m| m.organization)
                .filter(|org| !org.trim().is_empty()),
        }));
    }
    Ok(None)
}

fn credential_at(path: &Path) -> Result<Option<GoCredential>> {
    let now = chrono::Utc::now().timestamp_millis().max(0) as u64;
    if let Some(credential) = database_credential(&path.with_file_name("opencode.db"), now)? {
        return Ok(Some(credential));
    }
    let key = read_key_from_auth_at(path).or_else(|| {
        std::env::var("OPENCODE_API_KEY")
            .ok()
            .filter(|key| !key.trim().is_empty())
    });
    Ok(key.map(|bearer| GoCredential {
        bearer,
        organization: None,
    }))
}

fn read_credential_at(path: &Path) -> Result<GoCredential> {
    if let Some(credential) = credential_at(path)? {
        return Ok(credential);
    }
    anyhow::bail!(
        "No OpenCode Go credentials found. \
         Run '/connect' in OpenCode to set up OpenCode Go, \
         or set OPENCODE_API_KEY."
    )
}

fn parse_error(body: &str) -> Option<ErrorDetail> {
    serde_json::from_str::<ErrorResponse>(body).ok()?.error
}

fn extract_error_message(body: &str) -> Option<String> {
    parse_error(body)?.message.filter(|m| !m.trim().is_empty())
}

fn is_entitlement_error(body: &str) -> bool {
    parse_error(body)
        .and_then(|d| d.error_type)
        .map(|t| t == "EntitlementError")
        .unwrap_or(false)
}

fn window_to_metric(label: &str, w: &WindowMetric) -> Option<UsageMetric> {
    let used = w.percent.filter(|pct| pct.is_finite())?.clamp(0.0, 100.0);
    Some(UsageMetric {
        label: label.into(),
        used_percent: used,
        remaining_percent: 100.0 - used,
        remaining_label: w
            .status
            .as_deref()
            .filter(|s| *s == "rate-limited")
            .map(|_| "rate-limited".into()),
        resets_at: w.resets_at.clone(),
    })
}

fn usage_metrics(resp: &ApiResponse) -> Vec<UsageMetric> {
    let Some(ref usage) = resp.usage else {
        return Vec::new();
    };
    let mut metrics = Vec::new();
    if let Some(ref w) = usage.rolling {
        metrics.extend(window_to_metric("Rolling", w));
    }
    if let Some(ref w) = usage.weekly {
        metrics.extend(window_to_metric("Weekly", w));
    }
    if let Some(ref w) = usage.monthly {
        metrics.extend(window_to_metric("Monthly", w));
    }
    metrics
}

pub fn has_credentials() -> bool {
    // Surface expired sessions and unreadable selections in the report.
    !matches!(credential_at(&auth_path()), Ok(None))
}

/// Reads at most `max_body_bytes` of the usage response.
///
/// `Content-Length` is consulted first so an oversized body is refused before a
/// single byte of it is read, but it is never the only check: the header is
/// optional, and a server is free to understate it. The loop below therefore
/// enforces the same ceiling on what actually arrives, aborting at the chunk
/// that would cross it instead of reading to the end and measuring afterwards.
///
/// `reqwest` is built here with `default-features = false`, so `bytes_stream()`
/// (feature `stream`) does not exist. `Response::chunk` is ungated and is the
/// same primitive `cursor::read_cursor_body_with_cap` and
/// `antigravity::read_reqwest_response_with_cap` already use for this job.
///
/// Bytes rather than a `String`: the success path deserializes JSON straight
/// out of this buffer, and the error path decodes with `from_utf8_lossy`, which
/// is what `Response::text` does without the `charset` feature.
async fn read_usage_body_with_cap(
    mut response: reqwest::Response,
    max_body_bytes: usize,
) -> Result<Vec<u8>> {
    if let Some(advertised) = response.content_length() {
        if advertised > max_body_bytes as u64 {
            anyhow::bail!(
                "OpenCode Go usage response is {advertised} bytes, over the {max_body_bytes} byte limit"
            );
        }
    }

    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("Failed to read the OpenCode Go usage response")?
    {
        let read_so_far = body.len().saturating_add(chunk.len());
        if read_so_far > max_body_bytes {
            anyhow::bail!(
                "OpenCode Go usage response exceeds the {max_body_bytes} byte limit (aborted at {read_so_far} bytes)"
            );
        }
        body.extend_from_slice(&chunk);
    }

    Ok(body)
}

/// Injected URL and auth path so tests can point at a local server and a
/// temp credential file without touching the real filesystem or network.
fn fetch_blocking(usage_url: &str, auth_path: &Path) -> Result<Vec<UsageOutput>> {
    fetch_blocking_with_cap(usage_url, auth_path, MAX_USAGE_BODY_BYTES)
}

/// Split from [`fetch_blocking`] so the body-ceiling tests can drive a cap small
/// enough to reach over a socket, instead of having to move
/// [`MAX_USAGE_BODY_BYTES`] to prove the ceiling holds.
fn fetch_blocking_with_cap(
    usage_url: &str,
    auth_path: &Path,
    max_body_bytes: usize,
) -> Result<Vec<UsageOutput>> {
    let credential = read_credential_at(auth_path)?;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let client = tokscale_core::http::client_builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(30))
            .build()?;
        let mut request = client
            .get(usage_url)
            .bearer_auth(&credential.bearer)
            .header("Accept", "application/json");
        if let Some(org) = &credential.organization {
            request = request.header("x-org-id", org);
        }
        let resp = request.send().await?;

        let status = resp.status();
        let body = read_usage_body_with_cap(resp, max_body_bytes).await;

        if !status.is_success() {
            // A body that could not be read — or that ran past the ceiling —
            // must not replace the status with a read error: the HTTP code is
            // the actionable part, which is why the previous
            // `resp.text().await.unwrap_or_default()` tolerated a failed read
            // here too. The ceiling still held while those bytes arrived.
            let body = body
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .unwrap_or_default();
            let redact = |value: &str| value.replace(&credential.bearer, "[redacted]");
            let server_msg = extract_error_message(&body).map(|value| redact(&value));

            if status == reqwest::StatusCode::UNAUTHORIZED {
                let detail = server_msg.unwrap_or_else(|| "API key rejected".into());
                anyhow::bail!(
                    "{detail} (HTTP 401). \
                     Run '/connect' in OpenCode to refresh, or check OPENCODE_API_KEY."
                );
            }
            if status == reqwest::StatusCode::FORBIDDEN && is_entitlement_error(&body) {
                return Ok(Vec::new());
            }
            if status == reqwest::StatusCode::FORBIDDEN {
                let detail = server_msg.unwrap_or_else(|| "Forbidden".into());
                anyhow::bail!("{detail} (HTTP 403)");
            }
            anyhow::bail!(
                "usage request failed (HTTP {status}): {}",
                server_msg.unwrap_or_else(|| redact(&body).chars().take(200).collect::<String>())
            );
        }

        let body = body?;
        let body: ApiResponse = serde_json::from_slice(&body)
            .context("Failed to parse the OpenCode Go usage response")?;
        let metrics = usage_metrics(&body);
        if metrics.is_empty() {
            anyhow::bail!(
                "OpenCode Go returned no parseable usage (quota response format may have changed)"
            );
        }

        Ok(vec![UsageOutput {
            freshness: None,
            provider: "OpenCode Go".into(),
            account: None,
            credential_source: None,
            plan: Some("Go".into()),
            email: None,
            metrics,
            reset_credits: None,
            credit_status: None,
            spend_control: None,
        }])
    })
}

pub fn fetch_all() -> Result<Vec<UsageOutput>> {
    fetch_blocking(USAGE_URL, &auth_path())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use crate::commands::usage::test_server::{spawn_raw_server, spawn_server, Seen};

    #[test]
    fn parses_api_key_from_auth_document() {
        let key = parse_key_from_auth(r#"{"opencode-go":{"type":"api","key":"sk-test-key-123"}}"#);
        assert_eq!(key.as_deref(), Some("sk-test-key-123"));
    }

    #[test]
    fn ignores_oauth_entry_in_auth_document() {
        let key = parse_key_from_auth(
            r#"{"opencode-go":{"type":"oauth","access":"tok","refresh":"ref","expires":9999}}"#,
        );
        assert!(key.is_none(), "oauth entries must not produce an API key");
    }

    #[test]
    fn ignores_empty_api_key() {
        assert!(parse_key_from_auth(r#"{"opencode-go":{"type":"api","key":""}}"#).is_none());
        assert!(parse_key_from_auth(r#"{"opencode-go":{"type":"api","key":"   "}}"#).is_none());
    }

    #[test]
    fn returns_none_when_opencode_go_entry_missing() {
        assert!(parse_key_from_auth(
            r#"{"openai":{"type":"oauth","access":"tok","accountId":"acct"}}"#
        )
        .is_none());
    }

    #[test]
    fn returns_none_for_malformed_json() {
        assert!(parse_key_from_auth("not json").is_none());
        assert!(parse_key_from_auth("").is_none());
    }

    #[test]
    fn reads_key_from_auth_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("auth.json");
        std::fs::write(
            &path,
            r#"{"opencode-go":{"type":"api","key":"sk-file-key"}}"#,
        )
        .unwrap();

        assert_eq!(read_key_from_auth_at(&path).as_deref(), Some("sk-file-key"));
    }

    #[test]
    fn returns_none_for_missing_auth_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("does-not-exist.json");
        assert!(read_key_from_auth_at(&path).is_none());
    }

    #[test]
    #[serial_test::serial]
    fn auth_path_honors_xdg_data_home() {
        let tmp = tempfile::TempDir::new().unwrap();
        let _guard = EnvVarGuard::set("XDG_DATA_HOME", tmp.path().to_str().unwrap());

        assert_eq!(auth_path(), tmp.path().join("opencode").join("auth.json"));
    }

    #[test]
    #[serial_test::serial]
    fn auth_path_ignores_blank_xdg_data_home() {
        let _guard = EnvVarGuard::set("XDG_DATA_HOME", "");
        let unset = {
            let _g = EnvVarGuard::remove("XDG_DATA_HOME");
            auth_path()
        };

        let blank = auth_path();
        assert_eq!(blank, unset);
    }

    #[test]
    #[serial_test::serial]
    fn prefers_auth_file_over_env_var() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("auth.json");
        std::fs::write(
            &path,
            r#"{"opencode-go":{"type":"api","key":"sk-from-file"}}"#,
        )
        .unwrap();
        let _guard = EnvVarGuard::set("OPENCODE_API_KEY", "sk-from-env");

        let key = read_credential_at(&path).unwrap().bearer;
        assert_eq!(key, "sk-from-file");
    }

    #[test]
    #[serial_test::serial]
    fn falls_back_to_env_var_when_auth_file_missing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("no-file.json");
        let _guard = EnvVarGuard::set("OPENCODE_API_KEY", "sk-env-fallback");

        let key = read_credential_at(&path).unwrap().bearer;
        assert_eq!(key, "sk-env-fallback");
    }

    #[test]
    #[serial_test::serial]
    fn errors_when_no_credentials_available() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("no-file.json");
        let _guard = EnvVarGuard::remove("OPENCODE_API_KEY");

        let err = read_credential_at(&path).err().expect("no credential");
        assert!(
            err.to_string().contains("/connect"),
            "error should guide the user: {err}"
        );
    }

    #[test]
    #[serial_test::serial]
    fn blank_env_var_is_not_a_credential() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("no-file.json");
        let _guard = EnvVarGuard::set("OPENCODE_API_KEY", "   ");

        assert!(read_credential_at(&path).is_err());
    }

    #[test]
    fn window_to_metric_normal_usage() {
        let w = WindowMetric {
            status: Some("ok".into()),
            percent: Some(42.5),
            resets_at: Some("2026-09-01T00:00:00Z".into()),
        };
        let m = window_to_metric("Rolling", &w).unwrap();
        assert_eq!(m.label, "Rolling");
        assert!((m.used_percent - 42.5).abs() < f64::EPSILON);
        assert!((m.remaining_percent - 57.5).abs() < f64::EPSILON);
        assert!(m.remaining_label.is_none());
        assert_eq!(m.resets_at.as_deref(), Some("2026-09-01T00:00:00Z"));
    }

    #[test]
    fn window_to_metric_rate_limited() {
        let w = WindowMetric {
            status: Some("rate-limited".into()),
            percent: Some(100.0),
            resets_at: None,
        };
        let m = window_to_metric("Weekly", &w).unwrap();
        assert_eq!(m.remaining_label.as_deref(), Some("rate-limited"));
    }

    #[test]
    fn window_to_metric_clamps_out_of_range_percent() {
        let over = WindowMetric {
            status: None,
            percent: Some(150.0),
            resets_at: None,
        };
        let m = window_to_metric("X", &over).unwrap();
        assert_eq!(m.used_percent, 100.0);
        assert_eq!(m.remaining_percent, 0.0);

        let under = WindowMetric {
            status: None,
            percent: Some(-10.0),
            resets_at: None,
        };
        let m = window_to_metric("X", &under).unwrap();
        assert_eq!(m.used_percent, 0.0);
        assert_eq!(m.remaining_percent, 100.0);
    }

    #[test]
    fn window_to_metric_missing_percent_is_unknown() {
        let w = WindowMetric {
            status: None,
            percent: None,
            resets_at: None,
        };
        assert!(window_to_metric("Rolling", &w).is_none());
    }

    #[test]
    fn usage_metrics_parses_all_three_windows() {
        let resp: ApiResponse = serde_json::from_str(FULL_USAGE_BODY).unwrap();
        let metrics = usage_metrics(&resp);

        assert_eq!(metrics.len(), 3);
        assert_eq!(metrics[0].label, "Rolling");
        assert!((metrics[0].used_percent - 25.0).abs() < f64::EPSILON);
        assert_eq!(metrics[1].label, "Weekly");
        assert!((metrics[1].used_percent - 50.0).abs() < f64::EPSILON);
        assert_eq!(metrics[2].label, "Monthly");
        assert!((metrics[2].used_percent - 10.0).abs() < f64::EPSILON);
    }

    #[test]
    fn usage_metrics_handles_partial_response() {
        let resp: ApiResponse = serde_json::from_str(
            r#"{"usage":{"weekly":{"status":"ok","percent":33,"resetsAt":"2026-09-01T00:00:00Z"}}}"#,
        )
        .unwrap();
        let metrics = usage_metrics(&resp);
        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].label, "Weekly");
    }

    #[test]
    fn usage_metrics_empty_when_no_usage() {
        let resp: ApiResponse = serde_json::from_str(r#"{}"#).unwrap();
        assert!(usage_metrics(&resp).is_empty());
    }

    #[test]
    fn known_quota_opencode_prunes_absent_null_and_preserves_zero() {
        for unknown in [serde_json::json!({}), serde_json::json!({"percent":null})] {
            let resp: ApiResponse = serde_json::from_value(serde_json::json!({"usage":{
                "rolling":unknown,"weekly":{"percent":0,"resetsAt":"2026-11-01"}}}))
            .unwrap();
            let metrics = usage_metrics(&resp);
            assert_eq!(metrics.len(), 1);
            assert_eq!(metrics[0].label, "Weekly");
            assert_eq!(metrics[0].remaining_percent, 100.0);
            assert_eq!(metrics[0].resets_at.as_deref(), Some("2026-11-01"));
        }
        for percent in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let resp = ApiResponse {
                usage: Some(UsageData {
                    rolling: Some(WindowMetric {
                        status: None,
                        percent: Some(percent),
                        resets_at: None,
                    }),
                    weekly: None,
                    monthly: None,
                }),
            };
            assert!(usage_metrics(&resp).is_empty());
        }
    }

    #[test]
    #[serial_test::serial]
    fn known_quota_opencode_no_usable_response_errors() {
        for body in [r#"{}"#, r#"{"usage":{"rolling":{"percent":null}}}"#] {
            let tmp = tempfile::TempDir::new().unwrap();
            let auth = write_auth(tmp.path(), "sk-test");
            let _guard = EnvVarGuard::remove("OPENCODE_API_KEY");
            let (url, _) = spawn_usage_server(200, body);
            assert!(fetch_blocking(&url, &auth)
                .unwrap_err()
                .to_string()
                .contains("no parseable usage"));
        }

        // Positive control: a reported 0% is usage, not an unknown quota.
        let tmp = tempfile::TempDir::new().unwrap();
        let auth = write_auth(tmp.path(), "sk-test");
        let _guard = EnvVarGuard::remove("OPENCODE_API_KEY");
        let (url, _) = spawn_usage_server(200, r#"{"usage":{"rolling":{"percent":0}}}"#);
        let outputs = fetch_blocking(&url, &auth).unwrap();
        assert_eq!(outputs[0].metrics.len(), 1);
        assert_eq!(outputs[0].metrics[0].remaining_percent, 100.0);
    }

    #[test]
    fn extract_error_message_parses_server_error() {
        let msg = extract_error_message(
            r#"{"type":"error","error":{"type":"AuthError","message":"Missing API key."}}"#,
        );
        assert_eq!(msg.as_deref(), Some("Missing API key."));
    }

    #[test]
    fn extract_error_message_returns_none_for_non_error_body() {
        assert!(extract_error_message(r#"{"usage":{}}"#).is_none());
        assert!(extract_error_message("not json").is_none());
        assert!(extract_error_message("").is_none());
    }

    const USAGE_PATH: &str = "/zen/go/v1/usage";

    const FULL_USAGE_BODY: &str = r#"{
  "usage": {
    "rolling": {
      "status": "ok",
      "percent": 25.0,
      "resetsAt": "2026-09-01T02:15:00Z"
    },
    "weekly": {
      "status": "ok",
      "percent": 50.0,
      "resetsAt": "2026-09-05T00:00:00Z"
    },
    "monthly": {
      "status": "ok",
      "percent": 10.0,
      "resetsAt": "2026-10-01T00:00:00Z"
    }
  }
}"#;

    const AUTH_ERROR_BODY: &str =
        r#"{"type":"error","error":{"type":"AuthError","message":"Missing API key."}}"#;
    const ENTITLEMENT_ERROR_BODY: &str = r#"{"type":"error","error":{"type":"EntitlementError","message":"OpenCode Go subscription required."}}"#;

    /// Non-JSON HTML error page longer than 200 chars; the marker sits past
    /// the truncation point.
    const CDN_ERROR_BODY: &str = concat!(
        "<html><head><title>502 Bad Gateway</title></head><body>",
        "........................................................",
        "........................................................",
        "........................................................",
        "<p>TAIL-MARKER</p></body></html>"
    );

    fn write_auth(dir: &Path, key: &str) -> PathBuf {
        let path = dir.join("auth.json");
        std::fs::write(
            &path,
            format!(r#"{{"opencode-go":{{"type":"api","key":"{key}"}}}}"#),
        )
        .unwrap();
        path
    }

    fn spawn_usage_server(status: u16, body: &'static str) -> (String, Arc<Mutex<Vec<Seen>>>) {
        let (base, log) = spawn_server(move |path, _| {
            if path == USAGE_PATH {
                (status, body.to_string())
            } else {
                (404, "{}".to_string())
            }
        });
        (format!("{base}{USAGE_PATH}"), log)
    }

    fn credential_db(dir: &Path) -> Connection {
        let db = Connection::open(dir.join("opencode.db")).unwrap();
        db.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE credential (id TEXT PRIMARY KEY, integration_id TEXT, active INTEGER,
                                      time_created INTEGER NOT NULL, value TEXT NOT NULL);",
        )
        .unwrap();
        db
    }

    #[test]
    #[serial_test::serial]
    fn v2_active_console_session_beats_stale_files_and_newer_accounts() {
        let tmp = tempfile::TempDir::new().unwrap();
        let data = tmp.path().join("opencode");
        std::fs::create_dir(&data).unwrap();
        let _xdg = EnvVarGuard::set("XDG_DATA_HOME", tmp.path().to_str().unwrap());
        let _key = EnvVarGuard::set("OPENCODE_API_KEY", "env");
        let db = credential_db(&data);
        db.execute_batch(r#"
            INSERT INTO credential VALUES
                ('a','opencode',1,1,'{"type":"oauth","access":"selected","refresh":"ignore","expires":0,"metadata":{"orgID":"team","server":"https://opencode.ai/console"}}'),
                ('b','opencode',0,9,'{"type":"oauth","access":"inactive","expires":0}'),
                ('c','opencode-go',1,8,'{"type":"key","key":"old-migrated"}'),
                ('d','other',1,10,'{"type":"oauth","access":"unrelated","expires":0}');"#).unwrap();
        let before = db
            .query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
            .unwrap();
        let auth = write_auth(&data, "old-file");
        let (url, log) = spawn_usage_server(200, FULL_USAGE_BODY);
        assert_eq!(
            read_credential_at(&auth).unwrap().organization.as_deref(),
            Some("team")
        );
        assert_eq!(fetch_blocking(&url, &auth).unwrap()[0].metrics.len(), 3);
        assert_eq!(log.lock().unwrap()[0].bearer.as_deref(), Some("selected"));
        let after = db
            .query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
            .unwrap();
        assert_eq!(before, after);
    }

    #[test]
    #[serial_test::serial]
    fn v2_expiry_is_actionable_and_never_retries_an_old_key() {
        let tmp = tempfile::TempDir::new().unwrap();
        let auth = write_auth(tmp.path(), "stale");
        let db = credential_db(tmp.path());
        db.execute_batch(
            r#"INSERT INTO credential VALUES
            ('a','opencode',NULL,1,'{"type":"oauth","access":"old","expires":0}'),
            ('b','opencode',NULL,2,'{"type":"oauth","access":"secret","expires":500}');"#,
        )
        .unwrap();
        let path = tmp.path().join("opencode.db");
        assert_eq!(
            database_credential(&path, 499).unwrap().unwrap().bearer,
            "secret"
        );
        let (url, log) = spawn_usage_server(200, FULL_USAGE_BODY);
        let err = fetch_blocking(&url, &auth).unwrap_err().to_string();
        assert!(err.contains("expired") && err.contains("/connect"));
        assert!(!err.contains("secret"));
        assert!(log.lock().unwrap().is_empty());
    }

    #[test]
    #[serial_test::serial]
    fn v2_database_only_discovery_and_legacy_fallback() {
        let tmp = tempfile::TempDir::new().unwrap();
        let _xdg = EnvVarGuard::set("XDG_DATA_HOME", tmp.path().to_str().unwrap());
        let _key = EnvVarGuard::remove("OPENCODE_API_KEY");
        let data = tmp.path().join("opencode");
        std::fs::create_dir(&data).unwrap();
        assert!(!has_credentials());
        assert!(!data.join("opencode.db").exists());
        let db = credential_db(&data);
        db.execute_batch(
            r#"INSERT INTO credential VALUES
            ('a','opencode-go',1,1,'{"type":"key","key":"go-key"}');"#,
        )
        .unwrap();
        assert!(has_credentials());
        assert_eq!(read_credential_at(&auth_path()).unwrap().bearer, "go-key");
        db.execute_batch("DROP TABLE credential").unwrap();
        assert!(!has_credentials());
        write_auth(&data, "legacy");
        assert_eq!(read_credential_at(&auth_path()).unwrap().bearer, "legacy");
    }

    #[test]
    #[serial_test::serial]
    fn v2_private_console_cannot_fall_back_to_another_account() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = credential_db(tmp.path());
        let path = tmp.path().join("opencode.db");
        db.execute_batch(
            r#"INSERT INTO credential VALUES
            ('a','another',1,1,'{"type":"oauth","access":"unrelated","expires":0}'),
            ('b','opencode',1,2,'{"type":"key","key":"zen-only"}');"#,
        )
        .unwrap();
        assert!(database_credential(&path, 0).unwrap().is_none());
        db.execute_batch(r#"UPDATE credential SET value =
            '{"type":"oauth","access":"private","expires":0,"metadata":{"server":"https://opencode.ai.example.org/console"}}'
            WHERE id = 'b'"#).unwrap();
        let _key = EnvVarGuard::set("OPENCODE_API_KEY", "env-fallback");
        let auth = write_auth(tmp.path(), "file-fallback");
        let err = read_credential_at(&auth).err().unwrap().to_string();
        assert!(err.contains("/connect"));
        assert!(!err.contains("private") && !err.contains("example.org"));
    }

    #[test]
    fn v2_sqlite_diagnostics_explain_failures_without_database_text() {
        for (code, hint) in [
            (rusqlite::ffi::SQLITE_BUSY, "locked"),
            (rusqlite::ffi::SQLITE_CANTOPEN, "open the database"),
        ] {
            let err = credential_db_error(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(code),
                Some("private-value".into()),
            ));
            let diagnostic = err.to_string();
            assert!(diagnostic.contains("opencode.db") && diagnostic.contains(hint));
            assert!(!format!("{err:#}").contains("private-value"));
        }
    }

    #[test]
    fn v2_sqlite_limits_selected_values_before_deserialization() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = credential_db(tmp.path());
        let path = tmp.path().join("opencode.db");
        db.execute_batch(
            r#"INSERT INTO credential VALUES
          ('a','opencode',NULL,1,zeroblob(1048576)),
          ('b','opencode',1,2,'{"type":"oauth","access":"current","expires":0}');"#,
        )
        .unwrap();
        assert_eq!(
            database_credential(&path, 0).unwrap().unwrap().bearer,
            "current"
        );
        db.execute(
            "UPDATE credential SET value=zeroblob(1048576) WHERE id='b'",
            [],
        )
        .unwrap();
        let error = database_credential(&path, 0).err().unwrap();
        assert_eq!(
            error
                .downcast_ref::<rusqlite::Error>()
                .and_then(|e| e.sqlite_error_code()),
            Some(rusqlite::ErrorCode::TooBig)
        );
        assert!(error.to_string().contains("/connect"));
        for invalid in ["not json".to_string(), "x".repeat(65537)] {
            db.execute("UPDATE credential SET value=?1 WHERE id='b'", [&invalid])
                .unwrap();
            let error = database_credential(&path, 0).err().unwrap();
            assert!(error.to_string().contains("/connect"));
        }
    }

    #[test]
    #[serial_test::serial]
    fn successful_fetch_returns_all_metrics() {
        let tmp = tempfile::TempDir::new().unwrap();
        let auth = write_auth(tmp.path(), "sk-test");
        let _guard = EnvVarGuard::remove("OPENCODE_API_KEY");
        let (url, log) = spawn_usage_server(200, FULL_USAGE_BODY);

        let outputs = fetch_blocking(&url, &auth).expect("200 should parse");
        assert_eq!(outputs.len(), 1);
        let output = &outputs[0];

        assert_eq!(output.provider, "OpenCode Go");
        assert_eq!(output.plan.as_deref(), Some("Go"));
        assert_eq!(output.metrics.len(), 3);
        assert_eq!(output.metrics[0].label, "Rolling");
        assert_eq!(output.metrics[1].label, "Weekly");
        assert_eq!(output.metrics[2].label, "Monthly");

        let seen = log.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].request, format!("GET {USAGE_PATH}"));
        assert_eq!(seen[0].bearer.as_deref(), Some("sk-test"));
    }

    /// The server returns `AuthError` with "Missing API key." on 401. The
    /// error must surface that server message alongside actionable guidance.
    #[test]
    #[serial_test::serial]
    fn unauthorized_response_surfaces_server_message() {
        let tmp = tempfile::TempDir::new().unwrap();
        let auth = write_auth(tmp.path(), "sk-expired");
        let _guard = EnvVarGuard::remove("OPENCODE_API_KEY");
        let (url, _log) = spawn_usage_server(401, AUTH_ERROR_BODY);

        let err = fetch_blocking(&url, &auth).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("Missing API key."),
            "should include server message: {msg}"
        );
        assert!(msg.contains("401"), "should mention HTTP status: {msg}");
        assert!(
            msg.contains("/connect"),
            "should guide user to /connect: {msg}"
        );
        assert!(
            !msg.starts_with("OpenCode Go:"),
            "error must not duplicate the provider prefix: {msg}"
        );
    }

    /// 403 means the user has an API key but no active Go subscription.
    /// This is not an error — the provider is silently omitted.
    #[test]
    #[serial_test::serial]
    fn forbidden_response_returns_empty_output() {
        let tmp = tempfile::TempDir::new().unwrap();
        let auth = write_auth(tmp.path(), "sk-no-sub");
        let _guard = EnvVarGuard::remove("OPENCODE_API_KEY");
        let (url, _log) = spawn_usage_server(403, ENTITLEMENT_ERROR_BODY);

        let outputs = fetch_blocking(&url, &auth).expect("403 entitlement must not be an error");
        assert!(outputs.is_empty(), "no-subscription must return empty vec");
    }

    #[test]
    #[serial_test::serial]
    fn non_entitlement_forbidden_is_an_error() {
        let tmp = tempfile::TempDir::new().unwrap();
        let auth = write_auth(tmp.path(), "sk-other");
        let _guard = EnvVarGuard::remove("OPENCODE_API_KEY");
        let (url, _log) = spawn_usage_server(
            403,
            r#"{"type":"error","error":{"type":"OtherError","message":"Something else."}}"#,
        );

        let err = fetch_blocking(&url, &auth).unwrap_err();
        assert!(
            err.to_string().contains("403"),
            "non-entitlement 403 must surface as error: {err}"
        );
    }

    /// A CDN 502 returns a full HTML page, not the API's JSON error shape.
    /// The one-line diagnostic must not dump the whole body.
    #[test]
    #[serial_test::serial]
    fn generic_failure_truncates_non_json_body() {
        let tmp = tempfile::TempDir::new().unwrap();
        let auth = write_auth(tmp.path(), "sk-cdn");
        let _guard = EnvVarGuard::remove("OPENCODE_API_KEY");
        let (url, _log) = spawn_usage_server(502, CDN_ERROR_BODY);

        let err = fetch_blocking(&url, &auth).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("502"), "should mention HTTP status: {msg}");
        assert!(
            !msg.contains("TAIL-MARKER"),
            "body beyond 200 chars must not appear: {msg}"
        );
    }

    #[test]
    fn is_entitlement_error_detects_entitlement_type() {
        assert!(is_entitlement_error(ENTITLEMENT_ERROR_BODY));
        assert!(!is_entitlement_error(AUTH_ERROR_BODY));
        assert!(!is_entitlement_error(
            r#"{"type":"error","error":{"type":"OtherError"}}"#
        ));
        assert!(!is_entitlement_error("not json"));
        assert!(!is_entitlement_error(""));
    }

    #[test]
    #[serial_test::serial]
    fn fetch_uses_env_var_when_auth_file_absent() {
        let tmp = tempfile::TempDir::new().unwrap();
        let auth = tmp.path().join("no-file.json");
        let _guard = EnvVarGuard::set("OPENCODE_API_KEY", "sk-env-key");
        let (url, log) = spawn_usage_server(200, FULL_USAGE_BODY);

        let outputs = fetch_blocking(&url, &auth).expect("env var fallback should work");
        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0].metrics.len(), 3);

        let seen = log.lock().unwrap();
        assert_eq!(seen[0].bearer.as_deref(), Some("sk-env-key"));
    }

    #[test]
    #[serial_test::serial]
    fn fetch_errors_with_no_credentials() {
        let tmp = tempfile::TempDir::new().unwrap();
        let auth = tmp.path().join("no-file.json");
        let _guard = EnvVarGuard::remove("OPENCODE_API_KEY");

        let err = fetch_blocking("http://127.0.0.1:1/unused", &auth).unwrap_err();
        assert!(
            err.to_string().contains("No OpenCode Go credentials"),
            "should report missing credentials: {err}"
        );
    }

    #[test]
    #[serial_test::serial]
    fn auth_file_not_touched_on_rejected_token() {
        let tmp = tempfile::TempDir::new().unwrap();
        let auth = write_auth(tmp.path(), "sk-readonly");
        let _guard = EnvVarGuard::remove("OPENCODE_API_KEY");
        let before = std::fs::read(&auth).unwrap();
        let (url, _log) = spawn_usage_server(401, AUTH_ERROR_BODY);

        let _ = fetch_blocking(&url, &auth);

        let after = std::fs::read(&auth).unwrap();
        assert_eq!(
            before, after,
            "tokscale must never rewrite OpenCode's auth.json"
        );
    }

    /// Byte ceiling the body-cap tests run against. Small on purpose: the
    /// production [`MAX_USAGE_BODY_BYTES`] would have to be moved over a socket
    /// to reach it, which is exactly the allocation these tests exist to prove
    /// never happens.
    const TEST_BODY_CAP: usize = 64 * 1024;

    #[test]
    #[serial_test::serial]
    fn oversized_advertised_content_length_is_rejected_before_reading() {
        // Headers only: the server promises half a gigabyte and then sends
        // nothing at all. Touching the body would fail as a truncated response,
        // so surfacing the ceiling error proves the read never started.
        const ADVERTISED: usize = 512 * 1024 * 1024;
        let tmp = tempfile::TempDir::new().unwrap();
        let auth = write_auth(tmp.path(), "sk-test");
        let _guard = EnvVarGuard::remove("OPENCODE_API_KEY");
        let base = spawn_raw_server(|_path| {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                 Content-Length: {ADVERTISED}\r\nConnection: close\r\n\r\n"
            )
            .into_bytes()
        });

        let err = fetch_blocking_with_cap(&format!("{base}{USAGE_PATH}"), &auth, TEST_BODY_CAP)
            .expect_err("an oversized advertised length must be refused up front");
        let message = format!("{err:#}");

        assert!(
            message.contains(&ADVERTISED.to_string())
                && message.contains(&TEST_BODY_CAP.to_string()),
            "the error must name both the advertised size and the limit: {message}"
        );
    }

    #[test]
    #[serial_test::serial]
    fn oversized_streamed_body_is_aborted_at_the_ceiling() {
        // The regression this guards: the body used to be read to the end with
        // `Response::json` / `Response::text`, so an endpoint streaming inside
        // the 30s request timeout grew process memory unbounded — and because
        // usage providers are joined in a scoped-thread fan-out, that took the
        // whole report down rather than producing one provider error.
        const SENT: usize = 2 * 1024 * 1024;
        let tmp = tempfile::TempDir::new().unwrap();
        let auth = write_auth(tmp.path(), "sk-test");
        let _guard = EnvVarGuard::remove("OPENCODE_API_KEY");
        // No Content-Length: HTTP/1.1 reads a `Connection: close` response to
        // EOF, so the ceiling has to hold on what actually arrives.
        let base = spawn_raw_server(|_path| {
            let mut response =
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n"
                    .to_vec();
            response.extend(std::iter::repeat_n(b'a', SENT));
            response
        });

        let err = fetch_blocking_with_cap(&format!("{base}{USAGE_PATH}"), &auth, TEST_BODY_CAP)
            .expect_err("a body past the ceiling must not be buffered");
        let message = format!("{err:#}");

        assert!(
            message.contains(&TEST_BODY_CAP.to_string()),
            "the error must name the limit: {message}"
        );
        let aborted_at: usize = message
            .split("aborted at ")
            .nth(1)
            .and_then(|rest| rest.split(' ').next())
            .and_then(|count| count.parse().ok())
            .unwrap_or_else(|| panic!("the error must report where it stopped: {message}"));
        assert!(
            aborted_at < SENT / 2,
            "the read must stop near the {TEST_BODY_CAP} byte ceiling rather than buffer all \
             {SENT} bytes, but it held {aborted_at}"
        );
    }

    #[test]
    #[serial_test::serial]
    fn normal_response_under_the_cap_parses_identically() {
        let tmp = tempfile::TempDir::new().unwrap();
        let auth = write_auth(tmp.path(), "sk-test");
        let _guard = EnvVarGuard::remove("OPENCODE_API_KEY");
        let (url, _log) = spawn_usage_server(200, FULL_USAGE_BODY);

        // Production ceiling, so a normal payload is proven to survive the
        // bounded read exactly as the unbounded one delivered it.
        let outputs = fetch_blocking_with_cap(&url, &auth, MAX_USAGE_BODY_BYTES)
            .expect("a normal usage response must still parse");
        let direct = usage_metrics(&serde_json::from_str::<ApiResponse>(FULL_USAGE_BODY).unwrap());

        assert_eq!(outputs.len(), 1);
        let metrics = &outputs[0].metrics;
        assert_eq!(metrics.len(), direct.len());
        for (from_socket, from_string) in metrics.iter().zip(direct.iter()) {
            assert_eq!(from_socket.label, from_string.label);
            assert_eq!(from_socket.used_percent, from_string.used_percent);
            assert_eq!(from_socket.remaining_percent, from_string.remaining_percent);
            assert_eq!(from_socket.resets_at, from_string.resets_at);
            assert_eq!(from_socket.remaining_label, from_string.remaining_label);
        }
    }

    struct EnvVarGuard {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let previous = std::env::var_os(key);
            unsafe {
                std::env::set_var(key, value);
            }
            Self { key, previous }
        }

        fn remove(key: &'static str) -> Self {
            let previous = std::env::var_os(key);
            unsafe {
                std::env::remove_var(key);
            }
            Self { key, previous }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            unsafe {
                match &self.previous {
                    Some(value) => std::env::set_var(self.key, value),
                    None => std::env::remove_var(self.key),
                }
            }
        }
    }
}

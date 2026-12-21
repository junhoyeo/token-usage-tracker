//! OpenRouter spending limit and credit balance card.
//!
//! OpenRouter is prepaid: an API key can carry a spending limit, and the
//! account holds a credit balance. Both are dollar amounts reported by
//! OpenRouter, so they never enter token-history aggregation.

use anyhow::{Context, Result};
use chrono::{DateTime, Datelike, Days, Months, NaiveTime, Utc};
use reqwest::StatusCode;
use serde::{de::DeserializeOwned, Deserialize};
use std::collections::BTreeMap;
use std::path::Path;

use super::{
    opencode_go, UsageFetchDiagnostic, UsageFetchDiagnosticKind, UsageFetchDiagnosticSeverity,
    UsageFetchReport, UsageMetric, UsageOutput,
};

const API_URL: &str = "https://openrouter.ai/api/v1";

// OpenCode users can name their providers freely. Match the credential prefix,
// and also reject a wrong-provider value in OPENROUTER_API_KEY locally.
const KEY_PREFIX: &str = "sk-or-";

// Deliberately omit Debug so the key cannot reach a log.
struct OpenRouterCredential {
    key: String,
    source: &'static str,
}

/// An entry in OpenCode's `credential` table or `auth.json`.
#[derive(Deserialize)]
#[serde(tag = "type")]
enum StoredCredential {
    #[serde(rename = "key", alias = "api")]
    ApiKey { key: String },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct ApiResponse<T> {
    data: T,
}

#[derive(Deserialize)]
struct KeyInfo {
    limit: Option<f64>,
    limit_remaining: Option<f64>,
    limit_reset: Option<String>,
    is_free_tier: Option<bool>,
}

#[derive(Deserialize)]
struct Credits {
    total_credits: f64,
    total_usage: f64,
}

fn env_key() -> Option<String> {
    std::env::var("OPENROUTER_API_KEY")
        .ok()
        .map(|key| key.trim().to_string())
        .filter(|key| !key.is_empty())
}

fn openrouter_key(stored: StoredCredential) -> Option<String> {
    let StoredCredential::ApiKey { key } = stored else {
        return None;
    };
    let key = key.trim();
    key.starts_with(KEY_PREFIX).then(|| key.to_string())
}

fn opencode_db_key(path: &Path) -> Result<Option<String>> {
    let Some(db) = opencode_go::open_credential_db(path)? else {
        return Ok(None);
    };
    let mut query = db
        .prepare(
            "SELECT value FROM credential
             WHERE active = 1 OR active IS NULL
             ORDER BY integration_id = 'openrouter' DESC, active DESC, time_created DESC, id DESC",
        )
        .map_err(opencode_go::credential_db_error)?;
    let values = query
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(opencode_go::credential_db_error)?;
    for value in values {
        let value = value.map_err(opencode_go::credential_db_error)?;
        if let Some(key) = serde_json::from_str(&value).ok().and_then(openrouter_key) {
            return Ok(Some(key));
        }
    }
    Ok(None)
}

fn opencode_auth_key(path: &Path) -> Option<String> {
    let content = std::fs::read_to_string(path).ok()?;
    let mut entries: BTreeMap<String, serde_json::Value> = serde_json::from_str(&content).ok()?;
    entries
        .remove("openrouter")
        .into_iter()
        .chain(entries.into_values())
        .find_map(|entry| serde_json::from_value(entry).ok().and_then(openrouter_key))
}

fn credential_at(auth_path: &Path) -> Result<Option<OpenRouterCredential>> {
    if let Some(key) = env_key() {
        anyhow::ensure!(
            key.starts_with(KEY_PREFIX),
            "OPENROUTER_API_KEY is not an OpenRouter API key; update or unset it"
        );
        return Ok(Some(OpenRouterCredential {
            key,
            source: "OPENROUTER_API_KEY",
        }));
    }
    let key = match opencode_db_key(&auth_path.with_file_name("opencode.db")) {
        Ok(Some(key)) => Some(key),
        other => opencode_auth_key(auth_path).map_or(other, |key| Ok(Some(key)))?,
    };
    Ok(key.map(|key| OpenRouterCredential {
        key,
        source: "opencode",
    }))
}

pub fn has_credentials() -> bool {
    // An explicit but invalid value must reach fetch_report's diagnostic.
    // An unreadable shared store alone says nothing about OpenRouter.
    env_key().is_some() || matches!(credential_at(&opencode_go::auth_path()), Ok(Some(_)))
}

/// Key limits reset at midnight UTC, and weeks run Monday through Sunday.
fn next_reset(interval: &str, now: DateTime<Utc>) -> Option<String> {
    let today = now.date_naive();
    let date = match interval {
        "daily" => today.succ_opt()?,
        "weekly" => {
            let days_left = 7 - today.weekday().num_days_from_monday();
            today.checked_add_days(Days::new(days_left.into()))?
        }
        "monthly" => today.with_day(1)?.checked_add_months(Months::new(1))?,
        _ => return None,
    };
    Some(date.and_time(NaiveTime::MIN).and_utc().to_rfc3339())
}

/// Remaining labels share an 11-cell column, so drop cents where they do not
/// carry information.
fn format_dollars(amount: f64) -> String {
    if amount.fract() == 0.0 || amount.abs() >= 100.0 {
        format!("${amount:.0}")
    } else {
        format!("${amount:.2}")
    }
}

fn limit_metric(info: &KeyInfo, now: DateTime<Utc>) -> Option<UsageMetric> {
    let (remaining_percent, remaining_label) = match (info.limit, info.limit_remaining) {
        (None, _) => (100.0, "Unlimited".to_string()),
        (Some(limit), Some(remaining)) => {
            // A zero limit blocks paid requests, so it reads as exhausted.
            let percent = if limit > 0.0 {
                (remaining / limit * 100.0).clamp(0.0, 100.0)
            } else {
                0.0
            };
            let label = format!("{}/{}", format_dollars(remaining), format_dollars(limit));
            (percent, label)
        }
        (Some(_), None) => return None,
    };
    Some(UsageMetric {
        label: "Key limit".to_string(),
        used_percent: 100.0 - remaining_percent,
        remaining_percent,
        remaining_label: Some(remaining_label),
        resets_at: info
            .limit_reset
            .as_deref()
            .and_then(|interval| next_reset(interval, now)),
    })
}

/// Credits are a balance, not a quota: as on the Amp card, any positive balance
/// is unspent. A share of all credits ever purchased would shrink with every
/// top-up.
fn credits_metric(credits: &Credits) -> UsageMetric {
    let balance = credits.total_credits - credits.total_usage;
    // Compare the cents the label prints, so "$0.00" never has a full bar.
    let remaining_percent = if (balance * 100.0).round() > 0.0 {
        100.0
    } else {
        0.0
    };
    UsageMetric {
        label: "Credits".to_string(),
        used_percent: 100.0 - remaining_percent,
        remaining_percent,
        remaining_label: Some(format_dollars(balance)),
        resets_at: None,
    }
}

fn is_rejected(status: StatusCode) -> bool {
    status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN
}

async fn get(client: &reqwest::Client, url: String, key: &str) -> Result<reqwest::Response> {
    client
        .get(url)
        .bearer_auth(key)
        .header("Accept", "application/json")
        .send()
        .await
        .context("OpenRouter request failed")
}

async fn read_data<T: DeserializeOwned>(response: reqwest::Response) -> Result<T> {
    let status = response.status();
    if !status.is_success() {
        anyhow::bail!("OpenRouter request failed (HTTP {status})");
    }
    // Deserialization errors can quote values supplied by the server.
    let body: ApiResponse<T> = response
        .json()
        .await
        .map_err(|_| anyhow::anyhow!("OpenRouter returned invalid JSON"))?;
    Ok(body.data)
}

async fn fetch_key(
    client: &reqwest::Client,
    api_url: &str,
    credential: &OpenRouterCredential,
) -> Result<KeyInfo> {
    let response = get(client, format!("{api_url}/key"), &credential.key).await?;
    let status = response.status();
    if is_rejected(status) {
        anyhow::bail!(
            "OpenRouter rejected the API key from {} (HTTP {status}); update OPENROUTER_API_KEY or run '/connect' in OpenCode",
            credential.source
        );
    }
    read_data(response).await
}

/// Account credits need more permission than the key's own limit, so a key
/// without access has no balance to show rather than an error.
async fn fetch_credits(
    client: &reqwest::Client,
    api_url: &str,
    credential: &OpenRouterCredential,
) -> Result<Option<Credits>> {
    let response = get(client, format!("{api_url}/credits"), &credential.key).await?;
    if is_rejected(response.status()) {
        return Ok(None);
    }
    read_data(response).await.map(Some)
}

fn fetch_at(api_url: &str, credential: &OpenRouterCredential) -> Result<UsageFetchReport> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let client = super::helpers::http_client()?;
    let (info, credits) = runtime.block_on(async {
        tokio::join!(
            fetch_key(&client, api_url, credential),
            fetch_credits(&client, api_url, credential)
        )
    });
    let info = info?;
    let mut metrics: Vec<_> = limit_metric(&info, Utc::now()).into_iter().collect();
    let mut diagnostics = Vec::new();
    match credits {
        Ok(credits) => metrics.extend(credits.as_ref().map(credits_metric)),
        Err(error) => diagnostics.push(UsageFetchDiagnostic::with_kind(
            "OpenRouter",
            None,
            UsageFetchDiagnosticKind::PartialUsage,
            UsageFetchDiagnosticSeverity::Info,
            format!("Credit balance is unavailable: {error:#}"),
        )),
    }
    if metrics.is_empty() {
        anyhow::bail!("OpenRouter returned no spending limit or credit balance");
    }

    Ok(UsageFetchReport {
        outputs: vec![UsageOutput {
            provider: "OpenRouter".to_string(),
            account: None,
            credential_source: Some(credential.source.to_string()),
            // Free tier means the account has never bought credits.
            plan: info
                .is_free_tier
                .map(|free| if free { "Free" } else { "Paid" }.to_string()),
            email: None,
            metrics,
            reset_credits: None,
            credit_status: None,
            spend_control: None,
            freshness: None,
        }],
        diagnostics,
    })
}

pub fn fetch_report() -> UsageFetchReport {
    credential_at(&opencode_go::auth_path())
        .and_then(|credential| {
            credential.context(
                "No OpenRouter API key found. Set OPENROUTER_API_KEY or run '/connect' in OpenCode.",
            )
        })
        .and_then(|credential| fetch_at(API_URL, &credential))
        .unwrap_or_else(|error| UsageFetchReport::from_error("OpenRouter", None, error))
}

#[cfg(test)]
mod tests {
    use super::super::test_server::spawn_server;
    use super::*;

    const KEY_BODY: &str = r#"{"data":{"label":"sk-or-v1-abc...xyz","limit":50,"limit_remaining":31.6,"limit_reset":"monthly","usage":18.4,"is_free_tier":false}}"#;
    const CREDITS_BODY: &str = r#"{"data":{"total_credits":120,"total_usage":77.75}}"#;

    fn credential() -> OpenRouterCredential {
        OpenRouterCredential {
            key: "sk-or-v1-secret".to_string(),
            source: "opencode",
        }
    }

    fn at(time: &str) -> DateTime<Utc> {
        time.parse().unwrap()
    }

    fn key_info(limit: Option<f64>, limit_remaining: Option<f64>) -> KeyInfo {
        KeyInfo {
            limit,
            limit_remaining,
            limit_reset: None,
            is_free_tier: None,
        }
    }

    /// Writes `(integration_id, active, value)` rows, oldest first.
    fn write_credential_db(path: &Path, rows: &[(&str, Option<i64>, &str)]) {
        let db = rusqlite::Connection::open(path).unwrap();
        db.execute_batch(
            "CREATE TABLE credential (id TEXT PRIMARY KEY, integration_id TEXT, active INTEGER,
                                      time_created INTEGER NOT NULL, value TEXT NOT NULL);",
        )
        .unwrap();
        for (index, (integration, active, value)) in rows.iter().enumerate() {
            db.execute(
                "INSERT INTO credential VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![index.to_string(), integration, active, index as i64, value],
            )
            .unwrap();
        }
    }

    #[test]
    fn reports_key_limit_and_credits() {
        let (url, seen) = spawn_server(|path, _| match path {
            "/key" => (200, KEY_BODY.to_string()),
            "/credits" => (200, CREDITS_BODY.to_string()),
            _ => (404, String::new()),
        });
        let report = fetch_at(&url, &credential()).unwrap();

        assert!(report.diagnostics.is_empty());
        let output = &report.outputs[0];
        assert_eq!(output.provider, "OpenRouter");
        assert_eq!(output.credential_source.as_deref(), Some("opencode"));
        assert_eq!(output.plan.as_deref(), Some("Paid"));
        assert_eq!(output.metrics.len(), 2);
        assert_eq!(output.metrics[0].label, "Key limit");
        assert_eq!(
            output.metrics[0].remaining_label.as_deref(),
            Some("$31.60/$50")
        );
        assert!((output.metrics[0].remaining_percent - 63.2).abs() < 1e-9);
        assert!(output.metrics[0].resets_at.is_some());
        assert_eq!(output.metrics[1].label, "Credits");
        assert_eq!(output.metrics[1].remaining_label.as_deref(), Some("$42.25"));
        assert_eq!(output.metrics[1].remaining_percent, 100.0);

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen
            .iter()
            .all(|request| request.bearer.as_deref() == Some("sk-or-v1-secret")));
    }

    #[test]
    fn key_without_account_access_still_shows_its_limit() {
        let (url, _) = spawn_server(|path, _| match path {
            "/key" => (200, KEY_BODY.to_string()),
            _ => (403, String::new()),
        });
        let report = fetch_at(&url, &credential()).unwrap();
        assert_eq!(report.outputs[0].metrics.len(), 1);
        assert_eq!(report.outputs[0].metrics[0].label, "Key limit");
        assert!(report.diagnostics.is_empty());
    }

    #[test]
    fn failed_credits_request_keeps_the_limit_and_is_reported() {
        let (url, _) = spawn_server(|path, _| match path {
            "/key" => (200, KEY_BODY.to_string()),
            _ => (500, String::new()),
        });
        let report = fetch_at(&url, &credential()).unwrap();
        assert_eq!(report.outputs[0].metrics.len(), 1);
        assert_eq!(
            report.diagnostics[0].kind,
            UsageFetchDiagnosticKind::PartialUsage
        );
        assert!(report.diagnostics[0].message.contains("HTTP 500"));
    }

    #[test]
    fn malformed_credits_response_does_not_quote_response_values() {
        let (url, _) = spawn_server(|path, _| match path {
            "/key" => (200, KEY_BODY.to_string()),
            _ => (
                200,
                r#"{"data":{"total_credits":"sk-or-v1-secret","total_usage":0}}"#.to_string(),
            ),
        });
        let report = fetch_at(&url, &credential()).unwrap();
        assert_eq!(report.outputs[0].metrics.len(), 1);
        let diagnostic = &report.diagnostics[0];
        assert_eq!(diagnostic.kind, UsageFetchDiagnosticKind::PartialUsage);
        assert!(diagnostic.message.contains("invalid JSON"));
        assert!(!diagnostic.message.contains("sk-or-v1-secret"));
    }

    #[test]
    fn rejected_key_names_its_source_without_the_key() {
        let (url, _) = spawn_server(|_, _| (401, String::new()));
        let message = fetch_at(&url, &credential()).unwrap_err().to_string();
        assert!(message.contains("from opencode"), "{message}");
        assert!(message.contains("HTTP 401"), "{message}");
        assert!(!message.contains("secret"), "{message}");
    }

    #[test]
    fn limit_metric_handles_missing_zero_and_overspent_limits() {
        let now = at("2026-12-21T12:00:00Z");
        let unlimited = limit_metric(&key_info(None, None), now).unwrap();
        assert_eq!(unlimited.remaining_label.as_deref(), Some("Unlimited"));
        assert_eq!(unlimited.remaining_percent, 100.0);

        let zero = limit_metric(&key_info(Some(0.0), Some(0.0)), now).unwrap();
        assert_eq!(zero.remaining_label.as_deref(), Some("$0/$0"));
        assert_eq!(zero.remaining_percent, 0.0);

        let overspent = limit_metric(&key_info(Some(10.0), Some(-0.25)), now).unwrap();
        assert_eq!(overspent.remaining_label.as_deref(), Some("$-0.25/$10"));
        assert_eq!(overspent.used_percent, 100.0);

        assert!(limit_metric(&key_info(Some(10.0), None), now).is_none());
    }

    #[test]
    fn credits_metric_is_full_until_the_balance_is_spent() {
        let metric = |total_credits, total_usage| {
            credits_metric(&Credits {
                total_credits,
                total_usage,
            })
        };
        assert_eq!(metric(500.0, 495.0).remaining_percent, 100.0);
        assert_eq!(metric(10.0, 9.999).remaining_percent, 0.0);
        assert_eq!(metric(10.0, 10.5).remaining_percent, 0.0);
        assert_eq!(
            metric(1500.0, 249.5).remaining_label.as_deref(),
            Some("$1250")
        );
    }

    #[test]
    fn next_reset_uses_utc_calendar_boundaries() {
        let cases = [
            ("daily", "2026-12-31T23:59:59Z", "2027-01-01T00:00:00+00:00"),
            // 2026-12-21 is a Monday, and 2026-12-27 the Sunday that ends its week.
            (
                "weekly",
                "2026-12-21T00:00:00Z",
                "2026-12-28T00:00:00+00:00",
            ),
            (
                "weekly",
                "2026-12-27T12:00:00Z",
                "2026-12-28T00:00:00+00:00",
            ),
            (
                "monthly",
                "2026-01-31T12:00:00Z",
                "2026-02-01T00:00:00+00:00",
            ),
        ];
        for (interval, now, expected) in cases {
            assert_eq!(next_reset(interval, at(now)).as_deref(), Some(expected));
        }
        assert_eq!(next_reset("yearly", at("2026-12-21T00:00:00Z")), None);
    }

    #[test]
    fn opencode_db_prefers_openrouter_and_accepts_custom_provider_names() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("opencode.db");
        write_credential_db(
            &path,
            &[
                (
                    "openrouter",
                    Some(1),
                    r#"{"type":"key","key":"sk-or-main"}"#,
                ),
                (
                    "my-router",
                    Some(1),
                    r#"{"type":"key","key":"sk-or-custom"}"#,
                ),
            ],
        );
        assert_eq!(
            opencode_db_key(&path).unwrap().as_deref(),
            Some("sk-or-main")
        );

        std::fs::remove_file(&path).unwrap();
        write_credential_db(
            &path,
            &[
                (
                    "my-router",
                    Some(1),
                    r#"{"type":"key","key":"sk-or-custom"}"#,
                ),
                (
                    "openrouter",
                    Some(0),
                    r#"{"type":"key","key":"sk-or-inactive"}"#,
                ),
                (
                    "opencode",
                    Some(1),
                    r#"{"type":"oauth","key":"sk-or-not-a-key"}"#,
                ),
            ],
        );
        assert_eq!(
            opencode_db_key(&path).unwrap().as_deref(),
            Some("sk-or-custom")
        );
    }

    #[test]
    fn keys_from_other_providers_are_never_used() {
        let tmp = tempfile::TempDir::new().unwrap();
        let auth_path = tmp.path().join("auth.json");
        write_credential_db(
            &tmp.path().join("opencode.db"),
            &[(
                "anthropic",
                Some(1),
                r#"{"type":"key","key":"sk-ant-other"}"#,
            )],
        );
        std::fs::write(
            &auth_path,
            r#"{"openai":{"type":"oauth","access":"token"},"openrouter":{"type":"api","key":"sk-other"}}"#,
        )
        .unwrap();
        assert_eq!(
            opencode_db_key(&auth_path.with_file_name("opencode.db")).unwrap(),
            None
        );
        assert_eq!(opencode_auth_key(&auth_path), None);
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

    #[test]
    #[serial_test::serial]
    fn explicit_environment_key_is_checked_before_falling_back_to_opencode() {
        let tmp = tempfile::TempDir::new().unwrap();
        let auth_path = tmp.path().join("auth.json");
        std::fs::write(
            &auth_path,
            r#"{"openrouter":{"type":"api","key":"sk-or-auth"},"unrelated":{"type":"api","key":42}}"#,
        )
        .unwrap();
        std::fs::write(auth_path.with_file_name("opencode.db"), "invalid database").unwrap();

        let env = EnvVarGuard::set("OPENROUTER_API_KEY", " sk-or-env ");
        let credential = credential_at(&auth_path).unwrap().unwrap();
        assert_eq!(credential.key, "sk-or-env");
        assert_eq!(credential.source, "OPENROUTER_API_KEY");
        drop(env);

        let wrong_provider = EnvVarGuard::set("OPENROUTER_API_KEY", "sk-ant-foreign-key");
        let Err(error) = credential_at(&auth_path) else {
            panic!("a nonblank key for another provider must not be sent");
        };
        let message = error.to_string();
        assert!(message.contains("OPENROUTER_API_KEY"));
        assert!(!message.contains("sk-ant-foreign-key"));
        drop(wrong_provider);

        let _blank = EnvVarGuard::set("OPENROUTER_API_KEY", " ");
        let credential = credential_at(&auth_path).unwrap().unwrap();
        assert_eq!(credential.key, "sk-or-auth");
        assert_eq!(credential.source, "opencode");
    }
}

//! Flatkey credit balance card.
//!
//! Flatkey is prepaid: every API key of an account draws on the same balance.
//! The amount is in dollars and reported by Flatkey, so it never enters
//! token-history aggregation.

use anyhow::{Context, Result};
use reqwest::StatusCode;
use serde::Deserialize;
use std::path::Path;

use super::helpers::{first_non_empty_env, http_client};
use super::{opencode_go, UsageMetric, UsageOutput};

const API_URL: &str = "https://router.flatkey.ai/v1";
const KEY_ENV: &str = "FLATKEY_API_KEY";

// Deliberately omit Debug so the key cannot reach a log.
struct FlatkeyCredential {
    key: String,
    source: &'static str,
}

#[derive(Deserialize)]
struct Credits {
    /// Everything the account can still spend, including a monthly plan.
    remaining: f64,
}

/// Flatkey keys are `sk-` plus letters and digits. Other services put a second
/// dash after their prefix (`sk-ant-`, `sk-or-`, `sk-proj-`), so a key pasted
/// into the wrong place is caught before it is sent.
fn is_flatkey_key(key: &str) -> bool {
    key.strip_prefix("sk-")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// Reads a pasted key from an entry of OpenCode's `auth.json` (type `api`) or
/// of its credential database (type `key`).
fn stored_key(entry: &serde_json::Value) -> Option<String> {
    if !matches!(entry["type"].as_str(), Some("api" | "key")) {
        return None;
    }
    let key = entry["key"].as_str()?.trim();
    is_flatkey_key(key).then(|| key.to_string())
}

/// Only the entry named `flatkey` counts: `sk-` alone does not tell whose key
/// it is.
fn opencode_db_key(path: &Path) -> Result<Option<String>> {
    let Some(db) = opencode_go::open_credential_db(path)? else {
        return Ok(None);
    };
    let mut query = db
        .prepare(
            "SELECT value FROM credential
             WHERE integration_id = 'flatkey' AND (active = 1 OR active IS NULL)
             ORDER BY active DESC, time_created DESC, id DESC",
        )
        .map_err(opencode_go::credential_db_error)?;
    let values = query
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(opencode_go::credential_db_error)?;
    for value in values {
        let value = value.map_err(opencode_go::credential_db_error)?;
        let entry = serde_json::from_str(&value).unwrap_or_default();
        if let Some(key) = stored_key(&entry) {
            return Ok(Some(key));
        }
    }
    Ok(None)
}

fn opencode_auth_key(path: &Path) -> Option<String> {
    let content = std::fs::read_to_string(path).ok()?;
    let entries: serde_json::Value = serde_json::from_str(&content).ok()?;
    stored_key(&entries["flatkey"])
}

fn credential_from(env_key: Option<String>, auth_path: &Path) -> Result<Option<FlatkeyCredential>> {
    if let Some(key) = env_key {
        anyhow::ensure!(
            is_flatkey_key(&key),
            "{KEY_ENV} is not a Flatkey API key; update or unset it"
        );
        return Ok(Some(FlatkeyCredential {
            key,
            source: KEY_ENV,
        }));
    }
    let key = match opencode_db_key(&auth_path.with_file_name("opencode.db")) {
        Ok(Some(key)) => Some(key),
        other => opencode_auth_key(auth_path).map_or(other, |key| Ok(Some(key)))?,
    };
    Ok(key.map(|key| FlatkeyCredential {
        key,
        source: "opencode",
    }))
}

fn credential() -> Result<Option<FlatkeyCredential>> {
    credential_from(first_non_empty_env(&[KEY_ENV]), &opencode_go::auth_path())
}

pub fn has_credentials() -> bool {
    // An explicit but invalid value must reach the error in `fetch`. An
    // unreadable OpenCode store alone says nothing about Flatkey.
    first_non_empty_env(&[KEY_ENV]).is_some() || matches!(credential(), Ok(Some(_)))
}

/// Credits are a balance, not a quota: as on the OpenRouter card, any positive
/// balance is unspent.
fn credits_metric(balance: f64) -> UsageMetric {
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
        remaining_label: Some(format!("${balance:.2}")),
        resets_at: None,
    }
}

async fn fetch_credits(api_url: &str, credential: &FlatkeyCredential) -> Result<Credits> {
    let response = http_client()?
        .get(format!("{api_url}/credits"))
        .bearer_auth(&credential.key)
        .header("Accept", "application/json")
        .send()
        .await
        .context("Flatkey request failed")?;
    let status = response.status();
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        anyhow::bail!(
            "Flatkey rejected the API key from {} (HTTP {status}); update {KEY_ENV} or run '/connect' in OpenCode",
            credential.source
        );
    }
    if !status.is_success() {
        anyhow::bail!("Flatkey request failed (HTTP {status})");
    }
    // Deserialization errors can quote values supplied by the server.
    response
        .json()
        .await
        .map_err(|_| anyhow::anyhow!("Flatkey returned invalid JSON"))
}

fn fetch_at(api_url: &str, credential: &FlatkeyCredential) -> Result<UsageOutput> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let credits = runtime.block_on(fetch_credits(api_url, credential))?;
    Ok(UsageOutput {
        provider: "Flatkey".to_string(),
        account: None,
        credential_source: Some(credential.source.to_string()),
        plan: None,
        email: None,
        metrics: vec![credits_metric(credits.remaining)],
        reset_credits: None,
        credit_status: None,
        spend_control: None,
        freshness: None,
    })
}

pub fn fetch() -> Result<UsageOutput> {
    let credential = credential()?.context(
        "No Flatkey API key found. Set FLATKEY_API_KEY, or run '/connect' in OpenCode with the provider id 'flatkey'.",
    )?;
    fetch_at(API_URL, &credential)
}

#[cfg(test)]
mod tests {
    use super::super::test_server::spawn_server;
    use super::*;

    fn credential() -> FlatkeyCredential {
        FlatkeyCredential {
            key: "sk-secret".to_string(),
            source: "opencode",
        }
    }

    fn balance_label(body: &'static str) -> String {
        let (url, _) = spawn_server(move |_, _| (200, body.to_string()));
        let mut output = fetch_at(&url, &credential()).unwrap();
        output.metrics.remove(0).remaining_label.unwrap()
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
    fn reports_the_balance() {
        let (url, seen) = spawn_server(|path, _| match path {
            "/credits" => (200, r#"{"remaining":34.18,"used":185.13}"#.to_string()),
            _ => (404, String::new()),
        });
        let output = fetch_at(&url, &credential()).unwrap();

        assert_eq!(output.provider, "Flatkey");
        assert_eq!(output.credential_source.as_deref(), Some("opencode"));
        assert_eq!(output.metrics.len(), 1);
        assert_eq!(output.metrics[0].label, "Credits");
        assert_eq!(output.metrics[0].remaining_label.as_deref(), Some("$34.18"));
        assert_eq!(output.metrics[0].remaining_percent, 100.0);

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].bearer.as_deref(), Some("sk-secret"));
    }

    #[test]
    fn a_monthly_plan_counts_towards_the_balance() {
        let body = r#"{"plan":{"remaining":30.5,"total":45},"remaining":42.75,"used":14.5,"wallet":12.25}"#;
        assert_eq!(balance_label(body), "$42.75");
    }

    #[test]
    fn credits_metric_is_full_until_the_balance_is_spent() {
        assert_eq!(credits_metric(0.01).remaining_percent, 100.0);
        assert_eq!(credits_metric(0.004).remaining_percent, 0.0);
        assert_eq!(credits_metric(-0.5).used_percent, 100.0);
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
    fn malformed_response_does_not_quote_response_values() {
        let (url, _) = spawn_server(|_, _| (200, r#"{"remaining":"sk-secret"}"#.to_string()));
        let message = format!("{:#}", fetch_at(&url, &credential()).unwrap_err());
        assert!(message.contains("invalid JSON"), "{message}");
        assert!(!message.contains("secret"), "{message}");
    }

    #[test]
    fn opencode_db_uses_only_the_active_flatkey_entry() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("opencode.db");
        write_credential_db(
            &path,
            &[
                ("flatkey", Some(1), r#"{"type":"key","key":"sk-active"}"#),
                ("flatkey", Some(0), r#"{"type":"key","key":"sk-inactive"}"#),
                ("openai", Some(1), r#"{"type":"key","key":"sk-openai"}"#),
            ],
        );
        assert_eq!(
            opencode_db_key(&path).unwrap().as_deref(),
            Some("sk-active")
        );

        std::fs::remove_file(&path).unwrap();
        write_credential_db(
            &path,
            &[
                ("openai", Some(1), r#"{"type":"key","key":"sk-openai"}"#),
                ("flatkey", Some(1), r#"{"type":"oauth","key":"sk-token"}"#),
                ("flatkey", Some(1), r#"{"type":"key","key":"sk-ant-x"}"#),
            ],
        );
        assert_eq!(opencode_db_key(&path).unwrap(), None);
    }

    #[test]
    fn environment_key_is_checked_before_falling_back_to_opencode() {
        let tmp = tempfile::TempDir::new().unwrap();
        let auth_path = tmp.path().join("auth.json");
        std::fs::write(
            &auth_path,
            r#"{"openai":{"type":"api","key":"sk-openai"},"flatkey":{"type":"api","key":" sk-auth "}}"#,
        )
        .unwrap();
        std::fs::write(auth_path.with_file_name("opencode.db"), "invalid database").unwrap();

        let from_env = credential_from(Some("sk-env".to_string()), &auth_path)
            .unwrap()
            .unwrap();
        assert_eq!(from_env.key, "sk-env");
        assert_eq!(from_env.source, KEY_ENV);

        let Err(error) = credential_from(Some("sk-ant-foreign".to_string()), &auth_path) else {
            panic!("a key for another provider must not be sent");
        };
        assert!(error.to_string().contains(KEY_ENV));
        assert!(!error.to_string().contains("foreign"));

        let from_opencode = credential_from(None, &auth_path).unwrap().unwrap();
        assert_eq!(from_opencode.key, "sk-auth");
        assert_eq!(from_opencode.source, "opencode");
    }

    #[test]
    fn keys_of_other_providers_are_never_used() {
        let tmp = tempfile::TempDir::new().unwrap();
        let auth_path = tmp.path().join("auth.json");
        std::fs::write(
            &auth_path,
            r#"{"openai":{"type":"api","key":"sk-openai"},"flatkey":{"type":"api","key":"sk-or-other"}}"#,
        )
        .unwrap();
        assert!(credential_from(None, &auth_path).unwrap().is_none());
    }
}

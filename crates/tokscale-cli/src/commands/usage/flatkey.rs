//! Flatkey credit balance card.
//!
//! Flatkey is prepaid: every API key of an account draws on the same balance.
//! The amount is in dollars and reported by Flatkey, so it never enters
//! token-history aggregation.

use anyhow::{Context, Result};
use reqwest::StatusCode;
use rusqlite::OptionalExtension;
use serde::Deserialize;
use serde_json::Value;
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
fn stored_key(entry: &Value) -> Option<String> {
    if !matches!(entry["type"].as_str(), Some("api" | "key")) {
        return None;
    }
    let key = entry["key"].as_str()?.trim();
    is_flatkey_key(key).then(|| key.to_string())
}

/// The entry that OpenCode's database has selected for the provider id
/// `flatkey`. No other entry counts: `sk-` alone does not tell whose key it is.
///
/// The row is resolved before its value is looked at, so a selection that
/// cannot be used never turns into an older account's key.
fn database_entry(path: &Path) -> Result<Option<Value>> {
    let Some(db) = opencode_go::open_credential_db(path)? else {
        return Ok(None);
    };
    let value: Option<String> = db
        .query_row(
            "SELECT value FROM credential WHERE id = (
                SELECT id FROM credential
                WHERE integration_id = 'flatkey' AND (active = 1 OR active IS NULL)
                ORDER BY active DESC, time_created DESC, id DESC LIMIT 1
            )",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(opencode_go::credential_db_error)?;
    Ok(value.map(|value| serde_json::from_str(&value).unwrap_or_default()))
}

/// The `flatkey` entry of `auth.json`, which older OpenCode versions write.
fn legacy_entry(path: &Path) -> Option<Value> {
    let content = std::fs::read_to_string(path).ok()?;
    let entries: Value = serde_json::from_str(&content).ok()?;
    entries.get("flatkey").cloned()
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
    // Only a database without a selection leaves the choice to `auth.json`.
    let selected = database_entry(&auth_path.with_file_name("opencode.db"))?;
    let Some(entry) = selected.or_else(|| legacy_entry(auth_path)) else {
        return Ok(None);
    };
    let key = stored_key(&entry).context(
        "The Flatkey entry selected in OpenCode is not a Flatkey API key; run '/connect' in OpenCode",
    )?;
    Ok(Some(FlatkeyCredential {
        key,
        source: "opencode",
    }))
}

fn opencode_has_entry(auth_path: &Path) -> bool {
    legacy_entry(auth_path).is_some()
        || matches!(
            database_entry(&auth_path.with_file_name("opencode.db")),
            Ok(Some(_))
        )
}

pub fn has_credentials() -> bool {
    // A value or an entry that cannot be used must reach the error in `fetch`.
    // An unreadable OpenCode database alone says nothing about Flatkey.
    first_non_empty_env(&[KEY_ENV]).is_some() || opencode_has_entry(&opencode_go::auth_path())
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

fn fetch_from(api_url: &str, env_key: Option<String>, auth_path: &Path) -> Result<UsageOutput> {
    let credential = credential_from(env_key, auth_path)?.context(
        "No Flatkey API key found. Set FLATKEY_API_KEY, or run '/connect' in OpenCode with the provider id 'flatkey'.",
    )?;
    fetch_at(api_url, &credential)
}

pub fn fetch() -> Result<UsageOutput> {
    fetch_from(
        API_URL,
        first_non_empty_env(&[KEY_ENV]),
        &opencode_go::auth_path(),
    )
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
        let auth_path = tmp.path().join("auth.json");
        write_credential_db(
            &auth_path.with_file_name("opencode.db"),
            &[
                ("flatkey", Some(1), r#"{"type":"key","key":"sk-active"}"#),
                ("flatkey", Some(0), r#"{"type":"key","key":"sk-inactive"}"#),
                ("flatkey", None, r#"{"type":"key","key":"sk-unmarked"}"#),
                ("openai", Some(1), r#"{"type":"key","key":"sk-openai"}"#),
            ],
        );
        let credential = credential_from(None, &auth_path).unwrap().unwrap();
        assert_eq!(credential.key, "sk-active");
        assert_eq!(credential.source, "opencode");
    }

    #[test]
    fn unusable_selection_never_switches_to_another_account() {
        for selected in [
            r#"{"type":"key","key":"sk-ant-secret"}"#,
            r#"{"type":"key","key":" "}"#,
            r#"{"type":"oauth","access":"secret","expires":0}"#,
            "not JSON, secret",
        ] {
            let tmp = tempfile::TempDir::new().unwrap();
            let auth_path = tmp.path().join("auth.json");
            std::fs::write(
                &auth_path,
                r#"{"flatkey":{"type":"api","key":"sk-legacy"}}"#,
            )
            .unwrap();
            write_credential_db(
                &auth_path.with_file_name("opencode.db"),
                &[
                    ("flatkey", Some(1), r#"{"type":"key","key":"sk-older"}"#),
                    ("flatkey", None, r#"{"type":"key","key":"sk-unmarked"}"#),
                    ("flatkey", Some(1), selected),
                ],
            );
            let (url, seen) = spawn_server(|_, _| (200, r#"{"remaining":34.18}"#.to_string()));

            let message = format!("{:#}", fetch_from(&url, None, &auth_path).unwrap_err());
            assert!(message.contains("run '/connect'"), "{message}");
            assert!(!message.contains("secret"), "{message}");
            assert!(seen.lock().unwrap().is_empty(), "{selected}");
            assert!(opencode_has_entry(&auth_path), "{selected}");
        }
    }

    #[test]
    fn auth_json_counts_only_without_a_selection_in_the_database() {
        let tmp = tempfile::TempDir::new().unwrap();
        let auth_path = tmp.path().join("auth.json");
        let db_path = auth_path.with_file_name("opencode.db");
        std::fs::write(
            &auth_path,
            r#"{"openai":{"type":"api","key":"sk-openai"},"flatkey":{"type":"api","key":" sk-legacy "}}"#,
        )
        .unwrap();
        let key = || Ok::<_, anyhow::Error>(credential_from(None, &auth_path)?.unwrap().key);
        assert_eq!(key().unwrap(), "sk-legacy");

        write_credential_db(
            &db_path,
            &[
                ("flatkey", Some(0), r#"{"type":"key","key":"sk-inactive"}"#),
                ("openai", Some(1), r#"{"type":"key","key":"sk-openai"}"#),
            ],
        );
        assert_eq!(key().unwrap(), "sk-legacy");

        // Nobody can tell what an unreadable database has selected.
        std::fs::write(&db_path, "invalid database").unwrap();
        assert!(key().is_err());
        assert!(opencode_has_entry(&auth_path));

        std::fs::remove_file(&auth_path).unwrap();
        assert!(!opencode_has_entry(&auth_path));
    }

    #[test]
    fn environment_key_comes_before_opencode() {
        let tmp = tempfile::TempDir::new().unwrap();
        let auth_path = tmp.path().join("auth.json");
        std::fs::write(
            &auth_path,
            r#"{"flatkey":{"type":"api","key":"sk-legacy"}}"#,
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
    }

    #[test]
    fn keys_of_other_providers_are_never_used() {
        let tmp = tempfile::TempDir::new().unwrap();
        let auth_path = tmp.path().join("auth.json");
        std::fs::write(&auth_path, r#"{"openai":{"type":"api","key":"sk-openai"}}"#).unwrap();
        assert!(credential_from(None, &auth_path).unwrap().is_none());
        assert!(!opencode_has_entry(&auth_path));

        std::fs::write(
            &auth_path,
            r#"{"openai":{"type":"api","key":"sk-openai"},"flatkey":{"type":"api","key":"sk-or-other"}}"#,
        )
        .unwrap();
        let Err(error) = credential_from(None, &auth_path) else {
            panic!("a key for another provider must not be sent");
        };
        assert!(error.to_string().contains("run '/connect'"));
        assert!(!error.to_string().contains("other"));
    }
}

//! Devin subscription quota card.
//!
//! Devin's public v3 consumption APIs are Enterprise-only, but the same
//! Connect RPC status endpoint used by the Devin CLI/Desktop app exposes the
//! signed-in user's self-serve quota. This reads only local CLI credentials or
//! a user-supplied API key; it does not scrape the web app or convert ACU /
//! credit balances into tokens.

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::Value;
use std::path::PathBuf;
use std::time::Duration;

use super::{UsageMetric, UsageOutput};

const STATUS_URL: &str =
    "https://server.codeium.com/exa.seat_management_pb.SeatManagementService/GetUserStatus";
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug)]
struct DevinCredentials {
    key: String,
    source: &'static str,
}

#[derive(Debug, Deserialize)]
struct CliCredentials {
    windsurf_api_key: Option<String>,
}

fn env_credentials() -> Option<DevinCredentials> {
    for (name, source) in [
        ("DEVIN_API_KEY", "DEVIN_API_KEY"),
        ("DEVIN_WINDSURF_API_KEY", "DEVIN_WINDSURF_API_KEY"),
    ] {
        if let Some(key) = std::env::var(name)
            .ok()
            .map(|key| key.trim().to_string())
            .filter(|key| !key.is_empty())
        {
            return Some(DevinCredentials { key, source });
        }
    }
    None
}

fn cli_credentials_path() -> Option<PathBuf> {
    if let Some(data_home) = std::env::var_os("XDG_DATA_HOME") {
        return Some(
            PathBuf::from(data_home)
                .join("devin")
                .join("credentials.toml"),
        );
    }
    #[cfg(target_os = "windows")]
    if let Some(app_data) = std::env::var_os("APPDATA") {
        return Some(
            PathBuf::from(app_data)
                .join("devin")
                .join("credentials.toml"),
        );
    }
    crate::paths::home_dir().map(|home| {
        home.join(".local")
            .join("share")
            .join("devin")
            .join("credentials.toml")
    })
}

fn cli_credentials() -> Result<Option<DevinCredentials>> {
    let Some(path) = cli_credentials_path() else {
        return Ok(None);
    };
    let content = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| {
                format!("Failed to read Devin CLI credentials at {}", path.display())
            })
        }
    };
    let parsed: CliCredentials = toml::from_str(&content).with_context(|| {
        format!(
            "Failed to parse Devin CLI credentials at {}",
            path.display()
        )
    })?;
    Ok(parsed
        .windsurf_api_key
        .map(|key| key.trim().to_string())
        .filter(|key| !key.is_empty())
        .map(|key| DevinCredentials {
            key,
            source: "devin-cli",
        }))
}

fn credentials() -> Result<Option<DevinCredentials>> {
    if let Some(credentials) = env_credentials() {
        return Ok(Some(credentials));
    }
    cli_credentials()
}

pub fn has_credentials() -> bool {
    env_credentials().is_some() || !matches!(cli_credentials(), Ok(None))
}

fn number(value: Option<&Value>) -> Option<f64> {
    value.and_then(|value| {
        value
            .as_f64()
            .or_else(|| value.as_str()?.parse::<f64>().ok())
            .filter(|number| number.is_finite())
    })
}

fn reset_at(value: Option<&Value>) -> Option<String> {
    let seconds = number(value)? as i64;
    chrono::DateTime::from_timestamp(seconds, 0).map(|time| time.to_rfc3339())
}

fn quota_metric(
    label: &str,
    remaining: Option<f64>,
    resets_at: Option<String>,
) -> Option<UsageMetric> {
    let remaining_percent = remaining?.clamp(0.0, 100.0);
    Some(UsageMetric {
        label: label.into(),
        used_percent: 100.0 - remaining_percent,
        remaining_percent,
        remaining_label: None,
        resets_at,
    })
}

fn parse_status(body: &Value, credential_source: &str) -> Result<UsageOutput> {
    let user = body
        .get("userStatus")
        .context("Devin status response is missing userStatus")?;
    let plan = user.get("planStatus").unwrap_or(&Value::Null);
    let plan_info = plan.get("planInfo").unwrap_or(&Value::Null);
    let hide_daily = plan_info
        .get("hideDailyQuota")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut metrics = Vec::new();
    if !hide_daily {
        let daily_reset = reset_at(plan.get("dailyQuotaResetAtUnix"));
        let daily_remaining = number(plan.get("dailyQuotaRemainingPercent"))
            .or_else(|| daily_reset.as_ref().map(|_| 0.0));
        if let Some(metric) = quota_metric("Daily", daily_remaining, daily_reset) {
            metrics.push(metric);
        }
    }
    // Some responses omit the weekly field on plans with only a weekly cap;
    // their daily field still carries the visible weekly percentage. Proto3
    // also omits zero-valued fields, so a reset timestamp without a percentage
    // means the quota is exhausted.
    let weekly_reset = reset_at(plan.get("weeklyQuotaResetAtUnix"));
    let weekly_remaining = number(plan.get("weeklyQuotaRemainingPercent")).or_else(|| {
        if weekly_reset.is_some() {
            Some(0.0)
        } else if hide_daily {
            number(plan.get("dailyQuotaRemainingPercent"))
        } else {
            None
        }
    });
    if let Some(metric) = quota_metric("Weekly", weekly_remaining, weekly_reset) {
        metrics.push(metric);
    }
    if metrics.is_empty() {
        anyhow::bail!("Devin status response did not include quota usage");
    }

    Ok(UsageOutput {
        provider: "Devin".to_string(),
        account: None,
        credential_source: Some(credential_source.to_string()),
        plan: plan_info
            .get("planName")
            .and_then(Value::as_str)
            .map(str::to_string),
        email: user
            .get("email")
            .and_then(Value::as_str)
            .map(str::to_string),
        metrics,
        reset_credits: None,
        credit_status: None,
        spend_control: None,
        freshness: None,
    })
}

async fn fetch_status(credentials: &DevinCredentials) -> Result<Value> {
    let client = tokscale_core::http::client_builder()
        .timeout(HTTP_TIMEOUT)
        .build()
        .context("failed to build Devin HTTP client")?;
    let response = client
        .post(STATUS_URL)
        .header("Connect-Protocol-Version", "1")
        .json(&serde_json::json!({
            "metadata": {
                "apiKey": credentials.key,
                "ideName": "devin",
                "ideVersion": "1.108.2",
                "extensionName": "devin",
                "extensionVersion": "1.108.2",
                "locale": "en"
            }
        }))
        .send()
        .await
        .context("Devin quota status request failed")?;
    let status = response.status();
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        anyhow::bail!("Devin rejected the credential from {} (HTTP {status}); run `devin auth login` or update DEVIN_API_KEY/DEVIN_WINDSURF_API_KEY", credentials.source);
    }
    if !status.is_success() {
        anyhow::bail!("Devin quota status request failed (HTTP {status})");
    }
    response
        .json::<Value>()
        .await
        .context("Devin quota status returned invalid JSON")
}

pub fn fetch() -> Result<UsageOutput> {
    let credentials = credentials()?
        .context("No Devin credential found. Run `devin auth login` or set DEVIN_API_KEY or DEVIN_WINDSURF_API_KEY.")?;
    let runtime = tokio::runtime::Runtime::new()?;
    let body = runtime.block_on(fetch_status(&credentials))?;
    parse_status(&body, credentials.source)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_max_weekly_quota() {
        let body = serde_json::json!({
            "userStatus": {
                "email": "user@example.com",
                "planStatus": {
                    "planInfo": {"planName": "Max", "hideDailyQuota": true},
                    "dailyQuotaRemainingPercent": 100,
                    "weeklyQuotaRemainingPercent": 85,
                    "weeklyQuotaResetAtUnix": "1797148800"
                }
            }
        });
        let output = parse_status(&body, "test").unwrap();
        assert_eq!(output.plan.as_deref(), Some("Max"));
        assert_eq!(output.email.as_deref(), Some("user@example.com"));
        assert_eq!(output.metrics.len(), 1);
        assert_eq!(output.metrics[0].label, "Weekly");
        assert_eq!(output.metrics[0].remaining_percent, 85.0);
        assert_eq!(output.metrics[0].used_percent, 15.0);
        assert!(output.metrics[0].resets_at.is_some());
    }

    #[test]
    fn falls_back_to_daily_field_for_weekly_only_plans() {
        let body = serde_json::json!({
            "userStatus": {"planStatus": {"planInfo": {"hideDailyQuota": true}, "dailyQuotaRemainingPercent": 70}}
        });
        let output = parse_status(&body, "test").unwrap();
        assert_eq!(output.metrics.len(), 1);
        assert_eq!(output.metrics[0].label, "Weekly");
        assert_eq!(output.metrics[0].remaining_percent, 70.0);
    }

    #[test]
    fn includes_daily_quota_when_visible() {
        let body = serde_json::json!({
            "userStatus": {"planStatus": {"planInfo": {"hideDailyQuota": false}, "dailyQuotaRemainingPercent": 40, "weeklyQuotaRemainingPercent": 80}}
        });
        let output = parse_status(&body, "test").unwrap();
        assert_eq!(output.metrics.len(), 2);
        assert_eq!(output.metrics[0].label, "Daily");
    }
    #[test]
    fn omitted_weekly_zero_percent_means_exhausted_when_reset_exists() {
        let body = serde_json::json!({
            "userStatus": {"planStatus": {
                "planInfo": {"hideDailyQuota": true},
                "dailyQuotaRemainingPercent": 70,
                "weeklyQuotaResetAtUnix": "1797148800"
            }}
        });
        let output = parse_status(&body, "test").unwrap();
        assert_eq!(output.metrics.len(), 1);
        assert_eq!(output.metrics[0].label, "Weekly");
        assert_eq!(output.metrics[0].remaining_percent, 0.0);
        assert_eq!(output.metrics[0].used_percent, 100.0);
    }

    #[test]
    fn omitted_daily_zero_percent_means_exhausted_when_reset_exists() {
        let body = serde_json::json!({
            "userStatus": {"planStatus": {
                "planInfo": {"hideDailyQuota": false},
                "dailyQuotaResetAtUnix": "1797148800",
                "weeklyQuotaRemainingPercent": 80
            }}
        });
        let output = parse_status(&body, "test").unwrap();
        assert_eq!(output.metrics[0].label, "Daily");
        assert_eq!(output.metrics[0].remaining_percent, 0.0);
    }

    #[test]
    fn rejects_non_finite_numeric_strings() {
        for value in ["NaN", "Infinity", "-Infinity"] {
            assert_eq!(number(Some(&serde_json::json!(value))), None);
            assert_eq!(reset_at(Some(&serde_json::json!(value))), None);
        }
        let body = serde_json::json!({
            "userStatus": {"planStatus": {"planInfo": {"hideDailyQuota": true}, "weeklyQuotaRemainingPercent": "NaN"}}
        });
        assert!(parse_status(&body, "test").is_err());
    }

    struct EnvVarGuard {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl EnvVarGuard {
        fn set_path(key: &'static str, value: &std::path::Path) -> Self {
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

    #[test]
    #[serial_test::serial]
    fn valid_cli_credentials_without_windsurf_key_are_ignored() {
        let temp = tempfile::TempDir::new().unwrap();
        let devin_dir = temp.path().join("devin");
        std::fs::create_dir_all(&devin_dir).unwrap();
        std::fs::write(
            devin_dir.join("credentials.toml"),
            "created_at = \"2026-01-01T00:00:00Z\"",
        )
        .unwrap();
        let _xdg = EnvVarGuard::set_path("XDG_DATA_HOME", temp.path());
        let _api_key = EnvVarGuard::remove("DEVIN_API_KEY");
        let _windsurf_key = EnvVarGuard::remove("DEVIN_WINDSURF_API_KEY");

        assert!(matches!(cli_credentials(), Ok(None)));
        assert!(!has_credentials());
    }

    #[test]
    #[serial_test::serial]
    fn malformed_cli_credentials_report_their_path() {
        let temp = tempfile::TempDir::new().unwrap();
        let devin_dir = temp.path().join("devin");
        std::fs::create_dir_all(&devin_dir).unwrap();
        let credentials_path = devin_dir.join("credentials.toml");
        std::fs::write(&credentials_path, "not valid toml = [").unwrap();
        let _xdg = EnvVarGuard::set_path("XDG_DATA_HOME", temp.path());
        let _api_key = EnvVarGuard::remove("DEVIN_API_KEY");
        let _windsurf_key = EnvVarGuard::remove("DEVIN_WINDSURF_API_KEY");

        let error = cli_credentials().unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("Failed to parse Devin CLI credentials"));
        assert!(message.contains(&credentials_path.display().to_string()));
        assert!(has_credentials());
    }
}

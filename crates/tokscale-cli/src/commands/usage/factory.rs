//! Factory subscription quota card.
//!
//! Factory's organization API exposes the same rate-limit windows as its web
//! dashboard. The response is a percentage of each token allowance rather than
//! raw token totals, so it belongs in subscription usage and never enters
//! token-history aggregation.

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::Value;
use std::path::PathBuf;
use std::time::Duration;

use super::{UsageMetric, UsageOutput};

const LIMITS_URL: &str = "https://api.factory.ai/api/billing/limits";
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone)]
struct FactoryCredentials {
    token: String,
    source: &'static str,
    /// Why auth.v2 resolution failed when this credential is a legacy
    /// fallback, so rejecting the fallback does not hide the expired Droid
    /// session behind it. Rendered at capture time; the factory_auth error
    /// chain is fixed strings, WorkOS error codes and reqwest transport
    /// errors — never token material.
    auth_v2_error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct LegacyAuth {
    access_token: Option<String>,
}

fn factory_home() -> Option<PathBuf> {
    crate::paths::home_dir().map(|home| home.join(".factory"))
}

fn env_credential() -> Option<FactoryCredentials> {
    for (name, source) in [
        ("FACTORY_API_KEY", "FACTORY_API_KEY"),
        ("FACTORY_BEARER_TOKEN", "FACTORY_BEARER_TOKEN"),
    ] {
        if let Some(token) = std::env::var(name)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
        {
            return Some(FactoryCredentials {
                token,
                source,
                auth_v2_error: None,
            });
        }
    }
    None
}

fn legacy_auth_credential() -> Option<FactoryCredentials> {
    let path = factory_home()?.join("auth.json");
    let content = std::fs::read_to_string(path).ok()?;
    let auth: LegacyAuth = serde_json::from_str(&content).ok()?;
    auth.access_token
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty())
        .map(|token| FactoryCredentials {
            token,
            source: "~/.factory/auth.json",
            auth_v2_error: None,
        })
}

fn credentials() -> Option<FactoryCredentials> {
    env_credential().or_else(legacy_auth_credential)
}

/// How long usage-card discovery waits for the auth.v2 probe. Loading the
/// login-keychain backend shells out to the macOS `security` CLI, which has
/// no timeout of its own; a stalled keychain lookup must not hold up
/// discovery (and with it every report), so the probe answers false instead.
const AUTH_V2_PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// Synchronous probe for the usage-card filter: env vars, a decryptable
/// auth.v2 blob, or the legacy auth.json all count, since auth.v2 refresh
/// failures only surface when the card is actually fetched.
pub fn has_credentials() -> bool {
    if credentials().is_some() {
        return true;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    // The probe thread is deliberately detached: a timed-out `security`
    // invocation cannot be killed, but discovery must not wait on it. Once
    // the subprocess does answer, the send simply fails against the dropped
    // receiver. The unbounded spawn itself lives in factory_auth.rs; this
    // bounds the discovery path regardless.
    std::thread::spawn(move || {
        let found = crate::factory_auth::factory_home_dir()
            .and_then(|home| crate::factory_auth::load_auth_v2(&home))
            .is_some();
        let _ = tx.send(found);
    });
    rx.recv_timeout(AUTH_V2_PROBE_TIMEOUT).unwrap_or(false)
}

/// Resolve a bearer token for the user-facing Factory APIs. Env vars win as
/// before; then auth.v2 (decrypted locally, refreshed through WorkOS and
/// persisted back when expired); finally the legacy auth.json copy. auth.v2
/// takes precedence over auth.json because Droid maintains it — the legacy
/// file is only read from installs old enough to still write it.
async fn async_credentials() -> Result<Option<FactoryCredentials>> {
    if let Some(credentials) = env_credential() {
        return Ok(Some(credentials));
    }
    let mut auth_v2_error = None;
    if let Some(home) = crate::factory_auth::factory_home_dir() {
        match crate::factory_auth::resolve_user_token(&home).await {
            Ok(Some(auth)) => {
                return Ok(Some(FactoryCredentials {
                    token: auth.access_token,
                    source: "~/.factory/auth.v2",
                    auth_v2_error: None,
                }));
            }
            Ok(None) => {}
            Err(error) => auth_v2_error = Some(error),
        }
    }
    // A broken auth.v2 (expired session, failed refresh) must not hide a
    // usable legacy credential; only surface the refresh error when there
    // is nothing else to fall back on. The failure still rides along on the
    // fallback credential, so if Factory then rejects the stale auth.json
    // the error names the expired Droid session instead of pointing only at
    // the file that was tried last.
    if let Some(mut legacy) = legacy_auth_credential() {
        legacy.auth_v2_error = auth_v2_error.map(|error| format!("{error:#}"));
        return Ok(Some(legacy));
    }
    if let Some(error) = auth_v2_error {
        return Err(error);
    }
    Ok(None)
}

fn clamp_finite_percent(percent: f64) -> Option<f64> {
    percent.is_finite().then_some(percent.clamp(0.0, 100.0))
}

fn window_metric(prefix: &str, label: &str, window: Option<&Value>) -> Option<UsageMetric> {
    let window = window?;
    let used_percent = window
        .get("usedPercent")?
        .as_f64()
        .and_then(clamp_finite_percent)?;
    let unlimited = window.get("unlimited").and_then(Value::as_bool) == Some(true);
    let remaining_percent = if unlimited {
        100.0
    } else {
        100.0 - used_percent
    };
    Some(UsageMetric {
        label: format!("{prefix} {label}"),
        used_percent: if unlimited { 0.0 } else { used_percent },
        remaining_percent,
        remaining_label: unlimited.then(|| "Unlimited".to_string()),
        resets_at: window
            .get("windowEnd")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

fn metrics_from_limits(limits: &Value) -> Vec<UsageMetric> {
    let mut metrics = Vec::new();
    for (key, prefix) in [("standard", "Standard"), ("core", "Core")] {
        let group = limits.get(key);
        for (window, label) in [
            ("fiveHour", "5h"),
            ("weekly", "Weekly"),
            ("monthly", "Monthly"),
        ] {
            if let Some(metric) =
                window_metric(prefix, label, group.and_then(|group| group.get(window)))
            {
                metrics.push(metric);
            }
        }
    }
    metrics
}

async fn fetch_limits(credentials: &FactoryCredentials) -> Result<Value> {
    let client = tokscale_core::http::client_builder()
        .timeout(HTTP_TIMEOUT)
        .build()
        .context("failed to build Factory HTTP client")?;
    let response = client
        .get(LIMITS_URL)
        .bearer_auth(&credentials.token)
        .header("Accept", "application/json")
        .send()
        .await
        .context("Factory billing limits request failed")?;
    let status = response.status();
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        anyhow::bail!(rejected_credential_error(credentials, status));
    }
    if !status.is_success() {
        anyhow::bail!("Factory billing limits request failed (HTTP {status})");
    }
    response
        .json::<Value>()
        .await
        .context("Factory billing limits returned invalid JSON")
}

/// Names which credential Factory rejected (env var name or the legacy
/// `~/.factory/auth.json` path) with a remediation hint, following the Devin
/// provider. `FactoryCredentials.source` is a label, never the secret itself.
fn rejected_credential_error(
    credentials: &FactoryCredentials,
    status: reqwest::StatusCode,
) -> String {
    let remediation = if credentials.source.contains("auth.v2") {
        "run `droid` once to renew the session"
    } else {
        "refresh FACTORY_API_KEY or FACTORY_BEARER_TOKEN, or remove a stale ~/.factory/auth.json fallback"
    };
    let mut message = format!(
        "Factory rejected the credential from {} (HTTP {status}); {remediation}",
        credentials.source
    );
    if let Some(error) = &credentials.auth_v2_error {
        message.push_str(&format!("; Droid session renewal also failed: {error}"));
    }
    message
}

const SUBSCRIPTION_USAGE_URL: &str =
    "https://api.factory.ai/api/organization/subscription/usage?useCache=true";

/// Compact token magnitudes for the 11-column remaining-label slot:
/// `950` -> "950", `45_200` -> "45.2K", `200_000_000` -> "200M".
fn compact_tokens(tokens: f64) -> String {
    const UNITS: [(f64, &str); 3] = [(1e9, "B"), (1e6, "M"), (1e3, "K")];
    let abs = tokens.abs();
    // Below the K boundary the exact integer reads best — except when the
    // rounding itself reaches 1000 (999.5 and up), which belongs in the
    // unit loop so it can come out as "1K" rather than a four-digit plain
    // number.
    if abs < 999.5 {
        return format!("{}", tokens.round() as i64);
    }
    let mut unit = if abs >= 1e9 {
        0
    } else if abs >= 1e6 {
        1
    } else {
        2
    };
    loop {
        let (divisor, suffix) = UNITS[unit];
        let scaled = tokens / divisor;
        let rounded = if scaled.abs() >= 100.0 {
            scaled.round()
        } else {
            (scaled * 10.0).round() / 10.0
        };
        // Rounding can push a value onto the next unit boundary (999.5K
        // rounds to 1000K); re-express it in the larger unit instead of
        // displaying a four-digit prefix. B is the largest unit, so values
        // past 1000B keep their prefix as before.
        if rounded.abs() >= 1000.0 && unit > 0 {
            unit -= 1;
            continue;
        }
        return if rounded == rounded.trunc() {
            format!("{}{suffix}", rounded as i64)
        } else {
            format!("{rounded:.1}{suffix}")
        };
    }
}

/// Billing-period consumption rows from `subscription/usage`, one per tier
/// with real usage. Unlike the rate-limit windows these are absolute billable
/// token totals measured against the plan allowance; heavy users legitimately
/// exceed 100%, so the bar saturates while the label keeps the honest
/// `used/allowance` figures.
fn subscription_metrics(usage: &Value) -> Vec<UsageMetric> {
    let mut metrics = Vec::new();
    let end_reset = usage
        .get("endDate")
        .and_then(Value::as_i64)
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|time| time.to_rfc3339());
    for (key, label) in [("standard", "Std allowance"), ("premium", "Prem allowance")] {
        let Some(tier) = usage.get(key) else { continue };
        let user_tokens = tier
            .get("userTokens")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let allowance = tier
            .get("totalAllowance")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        if user_tokens <= 0.0 && allowance <= 0.0 {
            continue;
        }
        let ratio = if allowance > 0.0 {
            user_tokens / allowance
        } else {
            1.0
        };
        let used_percent = (ratio * 100.0).clamp(0.0, 100.0);
        metrics.push(UsageMetric {
            label: label.to_string(),
            used_percent,
            remaining_percent: 100.0 - used_percent,
            remaining_label: Some(format!(
                "{}/{}",
                compact_tokens(user_tokens),
                compact_tokens(allowance)
            )),
            resets_at: end_reset.clone(),
        });
    }
    metrics
}

async fn fetch_subscription_usage(credentials: &FactoryCredentials) -> Result<Value> {
    let client = tokscale_core::http::client_builder()
        .timeout(HTTP_TIMEOUT)
        .build()
        .context("failed to build Factory HTTP client")?;
    let response = client
        .get(SUBSCRIPTION_USAGE_URL)
        .bearer_auth(&credentials.token)
        .header("Accept", "application/json")
        .send()
        .await
        .context("Factory subscription usage request failed")?;
    if !response.status().is_success() {
        anyhow::bail!("HTTP {}", response.status());
    }
    response
        .json::<Value>()
        .await
        .context("Factory subscription usage returned invalid JSON")
}

fn compose_output(
    limits: Option<&Value>,
    subscription_usage: Option<&Value>,
    credential_source: &str,
    limits_error: Option<&anyhow::Error>,
    usage_error: Option<&anyhow::Error>,
) -> Result<UsageOutput> {
    let mut metrics = limits
        .and_then(|body| body.get("limits"))
        .map(metrics_from_limits)
        .unwrap_or_default();
    if let Some(body) = subscription_usage {
        if let Some(usage) = body.get("usage") {
            metrics.extend(subscription_metrics(usage));
        }
    }
    if metrics.is_empty() {
        // When one request failed and the other yielded nothing, the failure
        // (a rejected credential, an HTTP error) is the actionable part of
        // this error — the empty half alone explains nothing.
        let mut message =
            "Factory returned no subscription usage or rate-limit windows".to_string();
        if let Some(error) = limits_error {
            message.push_str(&format!("; rate limits: {error:#}"));
        }
        if let Some(error) = usage_error {
            message.push_str(&format!("; subscription usage: {error:#}"));
        }
        anyhow::bail!(message);
    }
    Ok(UsageOutput {
        provider: "Factory".to_string(),
        account: None,
        credential_source: Some(credential_source.to_string()),
        plan: limits
            .and_then(|body| body.get("hasActiveSubscription"))
            .and_then(Value::as_bool)
            .and_then(|active| active.then(|| "Paid subscription".to_string())),
        email: None,
        metrics,
        reset_credits: None,
        credit_status: None,
        spend_control: None,
        freshness: None,
    })
}

#[cfg(test)]
fn parse_limits(limits: &Value, credential_source: &str) -> Result<UsageOutput> {
    compose_output(Some(limits), None, credential_source, None, None)
}

pub fn fetch() -> Result<UsageOutput> {
    let runtime = tokio::runtime::Runtime::new()?;
    let credentials = runtime
        .block_on(async_credentials())?
        .context("No Factory credential found. Set FACTORY_API_KEY or FACTORY_BEARER_TOKEN, or sign in with the Droid CLI.")?;
    let (limits_result, usage_result) = runtime.block_on(async {
        // The subscription usage endpoint only accepts user session tokens —
        // enterprise `fk-` keys are rejected there while still working for
        // rate limits, so the two requests degrade independently.
        tokio::join!(
            fetch_limits(&credentials),
            fetch_subscription_usage(&credentials)
        )
    });
    match (&limits_result, &usage_result) {
        (Err(limits_err), Err(usage_err)) => anyhow::bail!(
            "Factory usage requests failed; rate limits: {limits_err:#}; subscription usage: {usage_err:#}"
        ),
        _ => compose_output(
            limits_result.as_ref().ok(),
            usage_result.as_ref().ok(),
            credentials.source,
            limits_result.as_ref().err(),
            usage_result.as_ref().err(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_factory_rate_limit_windows() {
        let limits = serde_json::json!({
            "standard": {
                "fiveHour": {"usedPercent": 3, "windowEnd": "2026-12-06T08:00:00Z", "secondsRemaining": 60},
                "weekly": {"usedPercent": 22, "windowEnd": "2026-12-10T08:00:00Z", "secondsRemaining": 60},
                "monthly": {"usedPercent": 11, "windowEnd": "2027-01-01T08:00:00Z", "secondsRemaining": 60}
            },
            "core": {
                "weekly": {"usedPercent": 0, "windowEnd": null, "secondsRemaining": null, "unlimited": true}
            }
        });
        let metrics = metrics_from_limits(&limits);
        assert_eq!(metrics.len(), 4);
        assert_eq!(metrics[0].label, "Standard 5h");
        assert_eq!(metrics[0].used_percent, 3.0);
        assert_eq!(metrics[1].remaining_percent, 78.0);
        assert_eq!(metrics[3].label, "Core Weekly");
        assert_eq!(metrics[3].remaining_label.as_deref(), Some("Unlimited"));
    }
    #[test]
    fn rejects_non_finite_used_percent() {
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(clamp_finite_percent(value), None);
        }
    }

    #[test]
    fn rejected_credential_error_names_source_and_remediation_without_secrets() {
        let credentials = FactoryCredentials {
            token: "factory_synthetic_secret_token".to_string(),
            source: "~/.factory/auth.json",
            auth_v2_error: None,
        };
        let message = rejected_credential_error(&credentials, reqwest::StatusCode::UNAUTHORIZED);
        assert!(
            message.contains("~/.factory/auth.json"),
            "names the source: {message}"
        );
        assert!(
            message.contains("refresh"),
            "includes remediation: {message}"
        );
        assert!(
            !message.contains("factory_synthetic_secret_token"),
            "must not echo the token: {message}"
        );
    }

    #[test]
    fn rejected_fallback_error_mentions_failed_droid_session_renewal() {
        let credentials = FactoryCredentials {
            token: "factory_synthetic_secret_token".to_string(),
            source: "~/.factory/auth.json",
            auth_v2_error: Some(
                "Factory session expired and refresh failed; run `droid` once to renew it"
                    .to_string(),
            ),
        };
        let message = rejected_credential_error(&credentials, reqwest::StatusCode::UNAUTHORIZED);
        assert!(
            message.contains("~/.factory/auth.json"),
            "still names the rejected fallback: {message}"
        );
        assert!(
            message.contains("Droid session renewal also failed"),
            "surfaces the auth.v2 failure hiding behind the fallback: {message}"
        );
        assert!(
            message.contains("refresh failed"),
            "carries the auth.v2 error detail: {message}"
        );
        assert!(
            !message.contains("factory_synthetic_secret_token"),
            "must not echo the token: {message}"
        );
    }

    #[test]
    fn empty_limits_are_reported_as_no_active_windows() {
        let body = serde_json::json!({"limits": {}, "hasActiveSubscription": true});
        let error = parse_limits(&body, "FACTORY_API_KEY").unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("no subscription usage or rate-limit windows"));
    }

    #[test]
    fn missing_limits_object_is_treated_as_empty() {
        let body = serde_json::json!({"hasActiveSubscription": false});
        assert!(parse_limits(&body, "FACTORY_API_KEY").is_err());
    }

    #[test]
    fn parse_limits_names_the_credential_source() {
        let body = serde_json::json!({
            "hasActiveSubscription": true,
            "limits": {"standard": {"weekly": {"usedPercent": 22, "windowEnd": "2026-12-10T08:00:00Z"}}}
        });
        let output = parse_limits(&body, "FACTORY_BEARER_TOKEN").unwrap();
        assert_eq!(
            output.credential_source.as_deref(),
            Some("FACTORY_BEARER_TOKEN")
        );
        assert_eq!(output.plan.as_deref(), Some("Paid subscription"));
        assert_eq!(output.metrics.len(), 1);
        assert_eq!(output.metrics[0].label, "Standard Weekly");
    }

    #[test]
    fn compact_tokens_scales() {
        assert_eq!(compact_tokens(0.0), "0");
        assert_eq!(compact_tokens(950.0), "950");
        assert_eq!(compact_tokens(45_200.0), "45.2K");
        assert_eq!(compact_tokens(200_000_000.0), "200M");
        assert_eq!(compact_tokens(1_717_434_491.0), "1.7B");
        assert_eq!(compact_tokens(633_297.0), "633K");
    }

    #[test]
    fn compact_tokens_rolls_over_unit_boundaries_instead_of_printing_1000() {
        // Just below a boundary the rounded value stays in the smaller unit…
        assert_eq!(compact_tokens(999_499.0), "999K");
        assert_eq!(compact_tokens(999_499_999.0), "999M");
        // …but once rounding reaches 1000 of a unit, the display rolls over.
        assert_eq!(compact_tokens(999_500.0), "1M");
        assert_eq!(compact_tokens(999_999.0), "1M");
        assert_eq!(compact_tokens(999_500_000.0), "1B");
        // The same rollover applies at the plain-integer/K boundary.
        assert_eq!(compact_tokens(999.4), "999");
        assert_eq!(compact_tokens(999.5), "1K");
        // Rollover respects the sign and stops at the largest unit.
        assert_eq!(compact_tokens(-999_500.0), "-1M");
        assert_eq!(compact_tokens(999_500_000_000.0), "1000B");
    }

    fn sample_subscription_usage() -> Value {
        serde_json::json!({
            "usage": {
                "startDate": 1789360565166i64,
                "endDate": 1791952565166i64,
                "standard": {
                    "userTokens": 100_000_000,
                    "orgTotalTokensUsed": 100_000_000,
                    "orgOverageUsed": 0,
                    "basicAllowance": 200_000_000,
                    "totalAllowance": 200_000_000,
                    "orgOverageLimit": 0,
                    "usedRatio": 0.5
                },
                "premium": {
                    "userTokens": 0, "orgTotalTokensUsed": 0, "orgOverageUsed": 0,
                    "basicAllowance": 0, "totalAllowance": 0, "orgOverageLimit": 0, "usedRatio": 0
                }
            }
        })
    }

    #[test]
    fn subscription_metrics_under_allowance() {
        let usage = sample_subscription_usage();
        let metrics = subscription_metrics(usage.get("usage").unwrap());
        assert_eq!(metrics.len(), 1, "premium all-zero tier is skipped");
        let metric = &metrics[0];
        assert_eq!(metric.label, "Std allowance");
        assert_eq!(metric.used_percent, 50.0);
        assert_eq!(metric.remaining_percent, 50.0);
        assert_eq!(metric.remaining_label.as_deref(), Some("100M/200M"));
        assert!(
            metric.resets_at.is_some(),
            "billing period end carries over"
        );
    }

    #[test]
    fn subscription_metrics_overage_saturates_bar_but_keeps_honest_label() {
        let mut usage = sample_subscription_usage();
        usage["usage"]["standard"]["userTokens"] = serde_json::json!(1_717_434_491i64);
        let metrics = subscription_metrics(usage.get("usage").unwrap());
        let metric = &metrics[0];
        assert_eq!(metric.used_percent, 100.0, "bar saturates beyond allowance");
        assert_eq!(metric.remaining_percent, 0.0);
        assert_eq!(metric.remaining_label.as_deref(), Some("1.7B/200M"));
    }

    #[test]
    fn subscription_metrics_zero_allowance_with_usage_saturates() {
        let mut usage = sample_subscription_usage();
        usage["usage"]["standard"]["totalAllowance"] = serde_json::json!(0);
        let metrics = subscription_metrics(usage.get("usage").unwrap());
        assert_eq!(metrics[0].used_percent, 100.0);
    }

    #[test]
    fn subscription_metrics_premium_only_user() {
        let mut usage = sample_subscription_usage();
        usage["usage"]["standard"]["userTokens"] = serde_json::json!(0);
        usage["usage"]["standard"]["totalAllowance"] = serde_json::json!(0);
        usage["usage"]["premium"]["userTokens"] = serde_json::json!(5_000_000i64);
        usage["usage"]["premium"]["totalAllowance"] = serde_json::json!(10_000_000i64);
        let metrics = subscription_metrics(usage.get("usage").unwrap());
        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].label, "Prem allowance");
    }

    #[test]
    fn compose_output_appends_consumption_after_rate_windows() {
        let limits = serde_json::json!({
            "hasActiveSubscription": true,
            "limits": {"standard": {"weekly": {"usedPercent": 22, "windowEnd": "2026-12-10T08:00:00Z"}}}
        });
        let usage = sample_subscription_usage();
        let output = compose_output(Some(&limits), Some(&usage), "test", None, None).unwrap();
        assert_eq!(output.metrics.len(), 2);
        assert_eq!(output.metrics[0].label, "Standard Weekly");
        assert_eq!(output.metrics[1].label, "Std allowance");
    }

    #[test]
    fn compose_output_survives_without_rate_limits() {
        let usage = sample_subscription_usage();
        let output = compose_output(None, Some(&usage), "test", None, None).unwrap();
        assert_eq!(output.metrics.len(), 1);
        assert_eq!(output.metrics[0].label, "Std allowance");
    }

    #[test]
    fn compose_output_errors_when_both_sources_empty() {
        let limits = serde_json::json!({"limits": {}, "hasActiveSubscription": true});
        let empty_usage =
            serde_json::json!({"usage": {"standard": {"userTokens": 0, "totalAllowance": 0}}});
        assert!(compose_output(Some(&limits), Some(&empty_usage), "test", None, None).is_err());
        assert!(compose_output(None, None, "test", None, None).is_err());
    }

    #[test]
    fn compose_output_includes_failed_request_error_when_no_metrics() {
        let limits = serde_json::json!({"limits": {}, "hasActiveSubscription": true});
        let usage_error = anyhow::anyhow!("Factory rejected the credential (synthetic)");
        let error =
            compose_output(Some(&limits), None, "test", None, Some(&usage_error)).unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("no subscription usage or rate-limit windows"),
            "keeps the empty-response explanation: {message}"
        );
        assert!(
            message.contains("synthetic"),
            "carries the failed request's error: {message}"
        );

        let empty_usage =
            serde_json::json!({"usage": {"standard": {"userTokens": 0, "totalAllowance": 0}}});
        let limits_error = anyhow::anyhow!("Factory billing limits request failed (synthetic)");
        let error = compose_output(None, Some(&empty_usage), "test", Some(&limits_error), None)
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("synthetic"),
            "the reverse direction carries the limits error too: {message}"
        );
    }

    /// Process-global env restore for the credential-resolution tests, mirroring
    /// the Devin usage tests.
    struct EnvVarGuard {
        vars: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let previous = std::env::var_os(key);
            unsafe {
                std::env::set_var(key, value);
            }
            Self {
                vars: vec![(key, previous)],
            }
        }

        fn set_path(key: &'static str, value: &std::path::Path) -> Self {
            Self::set(key, &value.to_string_lossy())
        }

        fn remove(key: &'static str) -> Self {
            let previous = std::env::var_os(key);
            unsafe {
                std::env::remove_var(key);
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

    fn write_legacy_auth_json(home: &std::path::Path, token: &str) {
        let factory_dir = home.join(".factory");
        std::fs::create_dir_all(&factory_dir).unwrap();
        // Legacy Droid writes a snake_case `access_token` (verified against a
        // real ~/.factory/auth.json), not camelCase.
        std::fs::write(
            factory_dir.join("auth.json"),
            format!(r#"{{"access_token":"{token}"}}"#),
        )
        .unwrap();
    }

    #[test]
    #[serial_test::serial]
    fn api_key_env_takes_precedence_over_bearer_and_legacy_auth() {
        let temp = tempfile::TempDir::new().unwrap();
        write_legacy_auth_json(temp.path(), "legacy_synthetic");
        let _home = EnvVarGuard::set_path("HOME", temp.path());
        let _api = EnvVarGuard::set("FACTORY_API_KEY", "api_key_synthetic");
        let _bearer = EnvVarGuard::set("FACTORY_BEARER_TOKEN", "bearer_synthetic");

        let credentials = credentials().unwrap();
        assert_eq!(credentials.token, "api_key_synthetic");
        assert_eq!(credentials.source, "FACTORY_API_KEY");
    }

    #[test]
    #[serial_test::serial]
    fn bearer_token_env_takes_precedence_over_legacy_auth() {
        let temp = tempfile::TempDir::new().unwrap();
        write_legacy_auth_json(temp.path(), "legacy_synthetic");
        let _home = EnvVarGuard::set_path("HOME", temp.path());
        let _api = EnvVarGuard::remove("FACTORY_API_KEY");
        let _bearer = EnvVarGuard::set("FACTORY_BEARER_TOKEN", "bearer_synthetic");

        let credentials = credentials().unwrap();
        assert_eq!(credentials.token, "bearer_synthetic");
        assert_eq!(credentials.source, "FACTORY_BEARER_TOKEN");
    }

    #[test]
    #[serial_test::serial]
    fn legacy_auth_json_is_used_without_env_vars() {
        let temp = tempfile::TempDir::new().unwrap();
        write_legacy_auth_json(temp.path(), "legacy_synthetic");
        let _home = EnvVarGuard::set_path("HOME", temp.path());
        let _api = EnvVarGuard::remove("FACTORY_API_KEY");
        let _bearer = EnvVarGuard::remove("FACTORY_BEARER_TOKEN");

        let credentials = credentials().unwrap();
        assert_eq!(credentials.token, "legacy_synthetic");
        assert_eq!(credentials.source, "~/.factory/auth.json");
    }

    #[test]
    #[serial_test::serial]
    fn blank_env_values_fall_through_to_legacy_auth() {
        let temp = tempfile::TempDir::new().unwrap();
        write_legacy_auth_json(temp.path(), "legacy_synthetic");
        let _home = EnvVarGuard::set_path("HOME", temp.path());
        let _api = EnvVarGuard::set("FACTORY_API_KEY", "   ");
        let _bearer = EnvVarGuard::set("FACTORY_BEARER_TOKEN", "");

        let credentials = credentials().unwrap();
        assert_eq!(credentials.token, "legacy_synthetic");
        assert_eq!(credentials.source, "~/.factory/auth.json");
    }

    /// Unsigned JWT stand-in with the claims `resolve_user_token` reads; the
    /// server stays the authority on the signature, exactly as in the
    /// factory_auth tests.
    fn fake_jwt(exp: i64) -> String {
        use base64::Engine;
        let b64url = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let header = b64url.encode(r#"{"alg":"RS256"}"#);
        let payload = b64url.encode(
            serde_json::to_vec(&serde_json::json!({
                "exp": exp,
                "sub": "user-synthetic",
                "org_id": "org-synthetic",
                "client_id": "client-synthetic",
            }))
            .unwrap(),
        );
        format!("{header}.{payload}.sig")
    }

    /// Droid blob format mirror (`factory_auth`'s own `encrypt` is deliberately
    /// not depended on here — it is crate-internal and the format is fixed):
    /// base64 `iv:tag:ciphertext` segments, AES-256-GCM with a 16-byte IV.
    fn write_auth_v2_file_backend(home: &std::path::Path, access_token: &str, with_refresh: bool) {
        use aes_gcm::aead::consts::U16;
        use aes_gcm::aead::{Aead, KeyInit};
        use aes_gcm::{AesGcm, Nonce};
        use base64::Engine;
        type Aes256Gcm16 = AesGcm<aes::Aes256, U16>;
        let b64 = base64::engine::general_purpose::STANDARD;

        let factory_dir = home.join(".factory");
        std::fs::create_dir_all(&factory_dir).unwrap();
        let mut plaintext = serde_json::json!({
            "access_token": access_token,
            "active_organization_id": "org-synthetic",
        });
        if with_refresh {
            plaintext["refresh_token"] = serde_json::json!("refresh-synthetic");
        }
        let key = [7u8; 32];
        let iv = [9u8; 16];
        let cipher = Aes256Gcm16::new((&key).into());
        let combined = cipher
            .encrypt(
                Nonce::from_slice(&iv),
                serde_json::to_vec(&plaintext).unwrap().as_ref(),
            )
            .unwrap();
        let split = combined.len() - 16;
        let (ct, tag) = combined.split_at(split);
        std::fs::write(
            factory_dir.join("auth.v2.file"),
            format!("{}:{}:{}", b64.encode(iv), b64.encode(tag), b64.encode(ct)),
        )
        .unwrap();
        std::fs::write(factory_dir.join("auth.v2.key"), b64.encode(key)).unwrap();
    }

    /// Write an `auth.v2` file backend whose access token is already expired
    /// and which carries no refresh token, so resolution fails fast inside
    /// `refresh_and_persist` — before any WorkOS network traffic.
    fn write_unrefreshable_auth_v2(home: &std::path::Path) {
        let expired = chrono::Utc::now().timestamp() - 3600;
        write_auth_v2_file_backend(home, &fake_jwt(expired), false);
    }

    fn write_valid_auth_v2(home: &std::path::Path) -> String {
        let exp = chrono::Utc::now().timestamp() + 86400;
        let token = fake_jwt(exp);
        write_auth_v2_file_backend(home, &token, true);
        token
    }

    fn block_on_async_credentials() -> Result<Option<FactoryCredentials>> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async_credentials())
    }

    #[test]
    #[serial_test::serial]
    fn async_credentials_prefers_auth_v2_over_legacy_auth_json() {
        let temp = tempfile::TempDir::new().unwrap();
        write_legacy_auth_json(temp.path(), "legacy_synthetic");
        let session_token = write_valid_auth_v2(temp.path());
        let _home = EnvVarGuard::set_path("HOME", temp.path());
        let _api = EnvVarGuard::remove("FACTORY_API_KEY");
        let _bearer = EnvVarGuard::remove("FACTORY_BEARER_TOKEN");

        let credentials = block_on_async_credentials().unwrap().unwrap();
        assert_eq!(credentials.token, session_token);
        assert!(
            credentials.source.contains("auth.v2"),
            "source names the auth.v2 session: {}",
            credentials.source
        );
        assert!(credentials.auth_v2_error.is_none());
    }

    #[test]
    #[serial_test::serial]
    fn async_credentials_falls_back_to_legacy_when_auth_v2_resolution_fails() {
        let temp = tempfile::TempDir::new().unwrap();
        write_legacy_auth_json(temp.path(), "legacy_synthetic");
        write_unrefreshable_auth_v2(temp.path());
        let _home = EnvVarGuard::set_path("HOME", temp.path());
        let _api = EnvVarGuard::remove("FACTORY_API_KEY");
        let _bearer = EnvVarGuard::remove("FACTORY_BEARER_TOKEN");

        let credentials = block_on_async_credentials().unwrap().unwrap();
        assert_eq!(credentials.token, "legacy_synthetic");
        assert_eq!(credentials.source, "~/.factory/auth.json");
        let carried = credentials
            .auth_v2_error
            .as_deref()
            .expect("the auth.v2 failure rides along on the fallback");
        assert!(
            carried.contains("refresh"),
            "carries the renewal failure, not token material: {carried}"
        );
        assert!(
            !carried.contains("legacy_synthetic"),
            "never leaks credential material: {carried}"
        );
    }

    #[test]
    #[serial_test::serial]
    fn async_credentials_surfaces_auth_v2_error_without_any_fallback() {
        let temp = tempfile::TempDir::new().unwrap();
        write_unrefreshable_auth_v2(temp.path());
        let _home = EnvVarGuard::set_path("HOME", temp.path());
        let _api = EnvVarGuard::remove("FACTORY_API_KEY");
        let _bearer = EnvVarGuard::remove("FACTORY_BEARER_TOKEN");

        let error = block_on_async_credentials().unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("refresh"),
            "the auth.v2 resolution error surfaces: {message}"
        );
    }

    #[test]
    #[serial_test::serial]
    fn async_credentials_env_vars_beat_auth_v2() {
        let temp = tempfile::TempDir::new().unwrap();
        write_legacy_auth_json(temp.path(), "legacy_synthetic");
        write_valid_auth_v2(temp.path());
        let _home = EnvVarGuard::set_path("HOME", temp.path());
        let _api = EnvVarGuard::set("FACTORY_API_KEY", "api_key_synthetic");
        let _bearer = EnvVarGuard::remove("FACTORY_BEARER_TOKEN");

        let credentials = block_on_async_credentials().unwrap().unwrap();
        assert_eq!(credentials.token, "api_key_synthetic");
        assert_eq!(credentials.source, "FACTORY_API_KEY");
    }

    #[test]
    #[serial_test::serial]
    fn has_credentials_detects_decryptable_auth_v2() {
        let temp = tempfile::TempDir::new().unwrap();
        write_valid_auth_v2(temp.path());
        let _home = EnvVarGuard::set_path("HOME", temp.path());
        let _api = EnvVarGuard::remove("FACTORY_API_KEY");
        let _bearer = EnvVarGuard::remove("FACTORY_BEARER_TOKEN");

        assert!(has_credentials());
    }

    #[test]
    #[serial_test::serial]
    fn has_credentials_is_false_in_an_empty_home() {
        let temp = tempfile::TempDir::new().unwrap();
        let _home = EnvVarGuard::set_path("HOME", temp.path());
        let _api = EnvVarGuard::remove("FACTORY_API_KEY");
        let _bearer = EnvVarGuard::remove("FACTORY_BEARER_TOKEN");

        assert!(!has_credentials());
    }
}

//! Cursor subscription plan remaining for `tokscale usage`.
//!
//! Auth comes from the desktop `state.vscdb` JWT, then the macOS Keychain items
//! `cursor-access-token` / `cursor-refresh-token`, then a JWT embedded in a
//! saved Tokscale Cursor session cookie. The IDE plan window is
//! `GetCurrentPeriodUsage` on `api2.cursor.sh`, with `v2/usage-status?scope=user`
//! on `cursor.com` as a fallback when a current weekly quota is needed. Grok Bot
//! weekly usage comes from Cursor's `GetSandUsageStatus`, not the SuperGrok
//! `cli-chat-proxy` credits used by the Grok card. Refreshed access tokens stay
//! in memory and are never written back.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Mutex, MutexGuard, OnceLock};

use anyhow::{Context, Result};
use chrono::{DateTime, SecondsFormat, TimeZone, Utc};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{UsageMetric, UsageOutput};

const USAGE_URL: &str = "https://api2.cursor.sh/aiserver.v1.DashboardService/GetCurrentPeriodUsage";
const PLAN_URL: &str = "https://api2.cursor.sh/aiserver.v1.DashboardService/GetPlanInfo";
/// Grok Bot weekly included usage. Metered on the Cursor account, not on xAI.
const SAND_USAGE_URL: &str =
    "https://api2.cursor.sh/aiserver.v1.DashboardService/GetSandUsageStatus";
const USAGE_STATUS_V2_URL: &str = "https://cursor.com/api/dashboard/v2/usage-status?scope=user";
const REFRESH_URL: &str = "https://api2.cursor.sh/oauth/token";
/// Public Cursor Auth0 client id. Not a user secret.
const CLIENT_ID: &str = "KbZUR41cY7W6zRSdpSUJ7I7mLYBKOCmB";
#[cfg(target_os = "macos")]
const ACCESS_SERVICE: &str = "cursor-access-token";
#[cfg(target_os = "macos")]
const REFRESH_SERVICE: &str = "cursor-refresh-token";
const PROVIDER: &str = "Cursor";
const GROK_BOT_PROVIDER: &str = "Grok Bot";

#[derive(Debug, Clone, PartialEq)]
struct ParsedPlanWindow {
    used_percent: f64,
    remaining_percent: f64,
}

/// Legacy plans meter Auto and named/API models on separate included-usage tracks.
#[derive(Debug, Clone, PartialEq)]
struct ParsedPlanTracks {
    auto: Option<ParsedPlanWindow>,
    api: Option<ParsedPlanWindow>,
    /// Fallback when neither track percent is present.
    total: Option<ParsedPlanWindow>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum IncludedUsagePeriod {
    #[default]
    Unknown,
    Monthly,
    Weekly,
}

#[derive(Debug, Clone, Default, PartialEq)]
struct ParsedPlanInfo {
    plan_name: Option<String>,
    period: IncludedUsagePeriod,
    is_merged: bool,
    included_reset_at: Option<DateTime<Utc>>,
}

impl ParsedPlanInfo {
    fn weekly_reset(&self) -> Option<DateTime<Utc>> {
        self.included_reset_at
            .filter(|_| self.period == IncludedUsagePeriod::Weekly)
    }
}

#[derive(Clone, Default)]
struct LocalCursorAuth {
    access_token: String,
    refresh_token: Option<String>,
    email: Option<String>,
}

// Hand-written so `{:?}` never prints the Cursor OAuth tokens.
impl fmt::Debug for LocalCursorAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalCursorAuth")
            .field("access_token", &REDACTED)
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| REDACTED),
            )
            .field("email", &self.email)
            .finish()
    }
}

#[derive(Clone)]
struct RefreshedCursorAuth {
    access_token: String,
    refresh_token: String,
}

impl fmt::Debug for RefreshedCursorAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RefreshedCursorAuth")
            .field("access_token", &REDACTED)
            .field("refresh_token", &REDACTED)
            .finish()
    }
}

const REDACTED: &str = "<redacted>";

type RefreshKey = [u8; 32];
static REFRESHED_AUTH: OnceLock<Mutex<HashMap<RefreshKey, RefreshedCursorAuth>>> = OnceLock::new();
static REFRESH_GATE: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

pub fn has_credentials() -> bool {
    resolve_local_auth().is_ok()
}

/// Grok Bot is metered on the Cursor account, so the same desktop auth works.
pub fn has_grok_bot_credentials() -> bool {
    has_credentials()
}

pub fn fetch() -> Result<UsageOutput> {
    let auth = resolve_local_auth()?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let mut access = bearer_for_request(&auth, Utc::now().timestamp()).await?;
        let client = plan_http_client()?;
        let usage_res = match connect_post_with_retry(
            &client,
            USAGE_URL,
            &auth,
            &mut access,
            "GetCurrentPeriodUsage",
        )
        .await
        {
            Ok(value) => Ok(value),
            Err(err) if err.downcast_ref::<CursorAuthRejected>().is_some() => return Err(err),
            Err(err) => Err(err),
        };
        // Plan cadence is independent of the invoice-cycle reset carried by
        // GetCurrentPeriodUsage, so fetch it on every usage read.
        let plan = connect_post_with_retry(&client, PLAN_URL, &auth, &mut access, "GetPlanInfo")
            .await
            .ok();
        let sand = connect_post_with_retry(
            &client,
            SAND_USAGE_URL,
            &auth,
            &mut access,
            "GetSandUsageStatus",
        )
        .await
        .ok();

        let plan_info = parse_plan_info(plan.as_ref());
        let usage = match usage_res {
            Ok(value) => Some(value),
            Err(err) => {
                if plan_info.period != IncludedUsagePeriod::Weekly && !plan_info.is_merged {
                    return Err(err);
                }
                None
            }
        };

        let mut status_err = None;
        let status = if should_fetch_usage_status_v2(
            usage.as_ref(),
            &plan_info,
            sand.as_ref(),
            Utc::now(),
        ) {
            match dashboard_get_with_retry(
                &client,
                USAGE_STATUS_V2_URL,
                &auth,
                &mut access,
                "v2/usage-status",
            )
            .await
            {
                Ok(value) => Some(value),
                Err(err) => {
                    status_err = Some(err);
                    None
                }
            }
        } else {
            None
        };

        let metrics = match map_cursor_metrics_with_status(
            usage.as_ref(),
            plan.as_ref(),
            sand.as_ref(),
            status.as_ref(),
            Utc::now(),
        ) {
            Ok(metrics) => metrics,
            Err(err) => {
                if let Some(status_err) = status_err {
                    return Err(err.context(format!("{status_err:#}")));
                }
                return Err(err);
            }
        };
        if metrics.is_empty() {
            anyhow::bail!("Cursor plan usage had no usable included quota");
        }

        let plan_name = plan_info.plan_name.or_else(|| {
            usage
                .as_ref()
                .and_then(|u| u.get("membershipType"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string)
        });
        Ok(UsageOutput {
            freshness: None,
            provider: PROVIDER.to_string(),
            account: None,
            credential_source: Some("desktop".into()),
            plan: plan_name,
            email: auth.email,
            metrics,
            reset_credits: None,
            credit_status: None,
            spend_control: None,
        })
    })
}

/// Grok Bot weekly included usage for legacy accounts whose Sand pool remains
/// distinct. A unified Sand pool is not reported as a separate provider.
pub fn fetch_grok_bot() -> Result<Vec<UsageOutput>> {
    let auth = resolve_local_auth()?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let now = Utc::now().timestamp();
        let mut access = bearer_for_request(&auth, now).await?;
        let client = plan_http_client()?;
        let plan = connect_post_with_retry(&client, PLAN_URL, &auth, &mut access, "GetPlanInfo")
            .await
            .ok();
        let sand = connect_post_with_retry(
            &client,
            SAND_USAGE_URL,
            &auth,
            &mut access,
            "GetSandUsageStatus",
        )
        .await?;
        let Some(parsed) = parse_sand_usage(&sand)? else {
            return Ok(Vec::new());
        };
        if sand_belongs_to_cursor(&parse_plan_info(plan.as_ref()), &parsed) {
            return Ok(Vec::new());
        }
        Ok(vec![UsageOutput {
            freshness: None,
            provider: GROK_BOT_PROVIDER.to_string(),
            account: None,
            credential_source: Some("desktop".into()),
            plan: parsed.plan,
            email: auth.email,
            metrics: vec![parsed.metric],
            reset_credits: None,
            credit_status: None,
            spend_control: None,
        }])
    })
}

#[derive(Debug, Clone)]
struct ParsedSandUsage {
    metric: UsageMetric,
    plan: Option<String>,
    is_unified: Option<bool>,
}

fn parse_plan_info(value: Option<&Value>) -> ParsedPlanInfo {
    let Some(value) = value else {
        return ParsedPlanInfo::default();
    };
    let is_merged = value
        .get("isMerged")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let Some(info) = value.get("planInfo") else {
        return ParsedPlanInfo {
            is_merged,
            ..ParsedPlanInfo::default()
        };
    };
    let plan_name = info
        .get("planName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string);
    ParsedPlanInfo {
        plan_name,
        period: parse_included_usage_period(info.get("includedUsagePeriod")),
        is_merged,
        included_reset_at: billing_date(info.get("includedUsageResetsAt")),
    }
}

fn parse_included_usage_period(value: Option<&Value>) -> IncludedUsagePeriod {
    match value {
        Some(Value::String(s)) => match s.trim().to_ascii_uppercase().as_str() {
            "INCLUDED_USAGE_PERIOD_WEEKLY" | "WEEKLY" | "2" => IncludedUsagePeriod::Weekly,
            "INCLUDED_USAGE_PERIOD_MONTHLY" | "MONTHLY" | "1" => IncludedUsagePeriod::Monthly,
            _ => IncludedUsagePeriod::Unknown,
        },
        Some(Value::Number(n)) => match n.as_u64() {
            Some(2) => IncludedUsagePeriod::Weekly,
            Some(1) => IncludedUsagePeriod::Monthly,
            _ => IncludedUsagePeriod::Unknown,
        },
        _ => IncludedUsagePeriod::Unknown,
    }
}

/// Parse `GetSandUsageStatus`. Hide only when the account explicitly has no
/// personal allowance. A response that promises an allowance but omits its
/// percentage is schema/auth failure, not a successful empty provider.
fn parse_sand_usage(value: &Value) -> Result<Option<ParsedSandUsage>> {
    if value
        .get("usesPooledEnterpriseAllowance")
        .and_then(Value::as_bool)
        == Some(true)
    {
        return Ok(None);
    }
    if value
        .get("hasNonZeroIncludedLimit")
        .and_then(Value::as_bool)
        == Some(false)
        || value.get("includedLimitZero").and_then(Value::as_bool) == Some(true)
    {
        return Ok(None);
    }
    let Some(percent) = value.get("usagePercent") else {
        if let Some(code) = value
            .get("code")
            .and_then(Value::as_str)
            .filter(|code| is_short_code(code))
        {
            anyhow::bail!("Cursor GetSandUsageStatus returned code {code}.");
        }
        if value
            .get("hasNonZeroIncludedLimit")
            .and_then(Value::as_bool)
            == Some(true)
            || value.get("hasAvailableUsage").and_then(Value::as_bool) == Some(true)
            || value.get("isUnified").and_then(Value::as_bool) == Some(true)
        {
            anyhow::bail!(
                "Grok Bot GetSandUsageStatus omitted usagePercent for an eligible account"
            );
        }
        return Ok(None);
    };
    if percent.is_null() {
        anyhow::bail!("Grok Bot GetSandUsageStatus returned a null usagePercent");
    }
    let used = percent
        .as_f64()
        .filter(|percent| percent.is_finite() && *percent >= 0.0)
        .map(|percent| percent.min(100.0))
        .ok_or_else(|| {
            anyhow::anyhow!("Grok Bot GetSandUsageStatus had an invalid usagePercent")
        })?;
    let (used_percent, remaining_percent) = round_pair(used);
    let resets_at = sand_reset_iso(value.get("nextResetTimestampUtc"));
    let plan = value
        .get("grokPlanLabel")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .map(str::to_string)
        .or_else(|| {
            value
                .get("cursorPlanName")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string)
        });
    Ok(Some(ParsedSandUsage {
        metric: UsageMetric {
            label: "Weekly".into(),
            used_percent,
            remaining_percent,
            remaining_label: None,
            resets_at,
        },
        plan,
        is_unified: value.get("isUnified").and_then(Value::as_bool),
    }))
}

fn sand_belongs_to_cursor(plan: &ParsedPlanInfo, sand: &ParsedSandUsage) -> bool {
    // Older weekly responses omitted isUnified. Preserve that heuristic only
    // when Sand has not explicitly declared its ownership.
    sand.is_unified
        .unwrap_or(plan.period == IncludedUsagePeriod::Weekly)
}

fn sand_replaces_cursor_tracks(plan: &ParsedPlanInfo, sand: &ParsedSandUsage) -> bool {
    // A merged monthly quota still uses the monthly aggregate, even when
    // the weekly Sand pool is unified and does not get its own card.
    !(plan.is_merged && plan.period == IncludedUsagePeriod::Monthly)
        && sand_belongs_to_cursor(plan, sand)
}

fn tracks_are_zeroed(tracks: &ParsedPlanTracks) -> bool {
    let mut windows = [
        tracks.auto.as_ref(),
        tracks.api.as_ref(),
        tracks.total.as_ref(),
    ]
    .into_iter()
    .flatten();
    windows.next().is_some_and(|first| {
        first.used_percent <= 0.0 && windows.all(|window| window.used_percent <= 0.0)
    })
}

fn should_fetch_usage_status_v2(
    usage: Option<&Value>,
    plan: &ParsedPlanInfo,
    sand: Option<&Value>,
    now: DateTime<Utc>,
) -> bool {
    use IncludedUsagePeriod::{Monthly, Unknown, Weekly};

    if plan.period == Monthly || (!plan.is_merged && plan.period != Weekly) {
        return false;
    }
    let weekly_reset = plan.weekly_reset();
    if weekly_reset.is_some_and(|reset| reset <= now) {
        // No current dashboard window can match a known expired plan reset.
        return false;
    }
    if let Some(sand_value) = sand {
        match parse_sand_usage(sand_value) {
            Ok(Some(parsed)) if sand_replaces_cursor_tracks(plan, &parsed) => return false,
            Err(_) => return false,
            _ => {}
        }
    }
    let Some(usage) = usage else {
        return true;
    };
    if usage.get("enabled").and_then(Value::as_bool) == Some(false) {
        return false;
    }
    if plan.period == Unknown {
        return merged_percent(Some(usage)).is_none();
    }
    if weekly_reset.is_none() {
        return true;
    }
    if plan.is_merged {
        return merged_percent(Some(usage)).is_none_or(|(used, _)| used == 0.0);
    }
    parse_plan_tracks(usage).map_or(true, |tracks| tracks_are_zeroed(&tracks))
}

fn map_cursor_metrics_with_status(
    usage: Option<&Value>,
    plan: Option<&Value>,
    sand: Option<&Value>,
    status: Option<&Value>,
    now: DateTime<Utc>,
) -> Result<Vec<UsageMetric>> {
    use IncludedUsagePeriod::{Monthly, Unknown, Weekly};

    let plan_info = parse_plan_info(plan);
    // A malformed response for an eligible account is an error, not an
    // absence: the legacy tracks might not be the account's actual quota.
    if let Some(parsed) = sand.map(parse_sand_usage).transpose()?.flatten() {
        if sand_replaces_cursor_tracks(&plan_info, &parsed) {
            return Ok(vec![parsed.metric]);
        }
    }
    if usage.is_some_and(|u| u.get("enabled").and_then(Value::as_bool) == Some(false)) {
        anyhow::bail!("Cursor GetCurrentPeriodUsage reported no active subscription.");
    }

    let merged_quota = plan_info.is_merged.then(|| merged_percent(usage)).flatten();
    let weekly_reset = plan_info.weekly_reset();
    let weekly_status = if plan_info.period == Weekly
        || (plan_info.is_merged && plan_info.period == Unknown && merged_quota.is_none())
    {
        status.and_then(|s| parse_weekly_status_metric(s, weekly_reset, now))
    } else {
        None
    };
    let reset_at = if plan_info.period == Weekly {
        weekly_reset
            .filter(|reset| *reset > now)
            .map(billing_iso)
            .or_else(|| {
                weekly_status
                    .as_ref()
                    .and_then(|metric| metric.resets_at.clone())
            })
    } else {
        invoice_reset(usage, plan)
    };

    if plan_info.is_merged {
        if let Some(percents) = merged_quota {
            // A validated weekly bucket can fill in a known zeroed Connect response.
            if percents.0 == 0.0 {
                if let Some(metric) = weekly_status.filter(|metric| metric.used_percent > 0.0) {
                    return Ok(vec![metric]);
                }
            }
            let label = match plan_info.period {
                Weekly => "Weekly",
                Monthly => "Monthly",
                Unknown => "Plan",
            };
            return Ok(vec![metric_from_percents(label, percents, reset_at)]);
        }
        if let Some(metric) = weekly_status {
            return Ok(vec![metric]);
        }
        if let Some(usage) = usage.filter(|u| !u.get("planUsage").is_some_and(Value::is_object)) {
            return Err(plan_usage_missing(usage));
        }
        anyhow::bail!("Cursor merged plan usage had no usable included quota");
    }

    let tracks = usage
        .ok_or_else(|| anyhow::anyhow!("Cursor GetCurrentPeriodUsage unavailable"))
        .and_then(parse_plan_tracks);
    match tracks {
        Ok(tracks) => {
            if plan_info.period == Weekly {
                if tracks_are_zeroed(&tracks) {
                    if let Some(metric) = weekly_status.filter(|metric| metric.used_percent > 0.0) {
                        return Ok(vec![metric]);
                    }
                }
                if let (None, None, Some(total)) = (&tracks.auto, &tracks.api, &tracks.total) {
                    return Ok(vec![metric_from_window("Weekly", total, reset_at)]);
                }
            }
            Ok(metrics_from_tracks(&tracks, reset_at))
        }
        Err(err) => weekly_status.map(|metric| vec![metric]).ok_or(err),
    }
}

fn merged_percent(usage: Option<&Value>) -> Option<(f64, f64)> {
    plan_percents(usage?.get("planUsage")?).ok()
}

fn invoice_reset(usage: Option<&Value>, plan: Option<&Value>) -> Option<String> {
    billing_date(usage.and_then(|u| u.get("billingCycleEnd")))
        .or_else(|| billing_date(plan.and_then(|p| p.pointer("/planInfo/billingCycleEnd"))))
        .map(billing_iso)
}

fn json_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn parse_weekly_status_metric(
    status: &Value,
    plan_reset: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Option<UsageMetric> {
    if status
        .get("availability")
        .is_some_and(|value| value.as_str() != Some("available"))
    {
        return None;
    }
    let weekly = status.get("weeklyIncludedUsage")?;
    let reset = billing_date(weekly.get("resetsAt"))?;
    if reset <= now || plan_reset.is_some_and(|expected| expected != reset) {
        return None;
    }
    if let Some(start) = weekly.get("periodStart") {
        if billing_date(Some(start))? > now {
            return None;
        }
    }
    let used_cents = weekly
        .get("usedCents")
        .and_then(json_f64)
        .filter(|v| v.is_finite() && *v >= 0.0)?;
    let budget_cents = weekly
        .get("budgetCents")
        .and_then(json_f64)
        .filter(|v| v.is_finite() && *v > 0.0)?;
    Some(metric_from_percents(
        "Weekly",
        round_pair((used_cents / budget_cents * 100.0).min(100.0)),
        Some(billing_iso(reset)),
    ))
}

fn sand_reset_iso(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?.trim();
    DateTime::parse_from_rfc3339(text).ok().map(|parsed| {
        parsed
            .with_timezone(&Utc)
            .to_rfc3339_opts(SecondsFormat::Millis, true)
    })
}

fn metrics_from_tracks(tracks: &ParsedPlanTracks, reset_at: Option<String>) -> Vec<UsageMetric> {
    let mut metrics = Vec::new();
    if let Some(auto) = tracks.auto.as_ref() {
        metrics.push(metric_from_window("Cursor Models", auto, reset_at.clone()));
    }
    if let Some(api) = tracks.api.as_ref() {
        metrics.push(metric_from_window("Other Models", api, reset_at.clone()));
    }
    if metrics.is_empty() {
        if let Some(total) = tracks.total.as_ref() {
            metrics.push(metric_from_window("Plan", total, reset_at));
        }
    }
    metrics
}

fn metric_from_window(
    label: &str,
    window: &ParsedPlanWindow,
    reset_at: Option<String>,
) -> UsageMetric {
    metric_from_percents(
        label,
        (window.used_percent, window.remaining_percent),
        reset_at,
    )
}

fn metric_from_percents(
    label: &str,
    (used_percent, remaining_percent): (f64, f64),
    resets_at: Option<String>,
) -> UsageMetric {
    UsageMetric {
        label: label.into(),
        used_percent,
        remaining_percent,
        remaining_label: None,
        resets_at,
    }
}

fn plan_http_client() -> Result<reqwest::Client> {
    // Match the Cursor CLI client: cursor.com / api2 sit behind fingerprints
    // that reject rustls on some networks (#1250). The one sanctioned
    // native-TLS builder lives in `crate::cursor`; everything else in the
    // workspace stays on rustls through `tokscale_core::http`.
    // Never follow redirects so Cursor session cookies cannot be sent cross-domain.
    crate::cursor::cursor_http_client_builder()
        .timeout(std::time::Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("Failed to build Cursor plan HTTP client")
}

fn access_token_usable(token: &str) -> bool {
    let parts: Vec<&str> = token.split('.').collect();
    parts.len() == 3 && parts.iter().all(|part| !part.is_empty())
}

fn needs_refresh(token: &str, now_unix: i64) -> bool {
    jwt_exp(token).is_none_or(|exp| exp <= now_unix.saturating_add(60))
}

fn jwt_payload(token: &str) -> Option<Value> {
    use base64::Engine;
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn jwt_exp(token: &str) -> Option<i64> {
    jwt_payload(token)?.get("exp").and_then(Value::as_i64)
}

fn jwt_subject(token: &str) -> Option<String> {
    jwt_payload(token)?
        .get("sub")?
        .as_str()
        .map(str::trim)
        .filter(|subject| !subject.is_empty())
        .map(str::to_string)
}

fn same_cursor_principal(left: &str, right: &str) -> bool {
    if left == right {
        return true;
    }
    matches!(
        (jwt_subject(left), jwt_subject(right)),
        (Some(left), Some(right)) if left == right
    )
}

fn account_label(raw: Option<&str>) -> Option<String> {
    let email = raw?.trim();
    if (3..=254).contains(&email.len())
        && email.matches('@').count() == 1
        && !email.contains(char::is_whitespace)
        && !email.contains("Bearer")
    {
        Some(email.to_string())
    } else {
        None
    }
}

fn jwt_from_session_token(session: &str) -> Option<String> {
    let decoded = session.replace("%3A%3A", "::");
    let jwt = decoded.split("::").nth(1)?.trim();
    access_token_usable(jwt).then(|| jwt.to_string())
}

fn resolve_local_auth() -> Result<LocalCursorAuth> {
    let home = crate::paths::home_dir().context("Could not determine home directory")?;
    let db_path = crate::cursor::find_cursor_state_vscdb_for_usage(&home);
    let (db_access, db_refresh, db_email) = if let Some(path) = db_path.as_ref() {
        (
            read_vscdb_value(path, "cursorAuth/accessToken")
                .ok()
                .flatten(),
            read_vscdb_value(path, "cursorAuth/refreshToken")
                .ok()
                .flatten(),
            read_vscdb_value(path, "cursorAuth/cachedEmail")
                .ok()
                .flatten(),
        )
    } else {
        (None, None, None)
    };

    let db_access = db_access.unwrap_or_default();
    let db_email = account_label(db_email.as_deref());
    #[cfg(target_os = "macos")]
    let keychain = {
        let access_token = super::helpers::read_keychain(ACCESS_SERVICE).unwrap_or_default();
        let email = (!db_access.is_empty()
            && !access_token.is_empty()
            && same_cursor_principal(&db_access, &access_token))
        .then(|| db_email.clone())
        .flatten();
        LocalCursorAuth {
            access_token,
            refresh_token: super::helpers::read_keychain(REFRESH_SERVICE)
                .ok()
                .and_then(|token| nonempty(Some(&token))),
            email,
        }
    };
    #[cfg(not(target_os = "macos"))]
    let keychain = LocalCursorAuth::default();

    let db = LocalCursorAuth {
        access_token: db_access.clone(),
        refresh_token: nonempty(db_refresh.as_deref()),
        email: db_email.clone(),
    };
    let now_unix = Utc::now().timestamp();
    if let Some(auth) = select_local_auth(db.clone(), keychain.clone(), None, now_unix) {
        return Ok(auth);
    }
    let session = crate::cursor::load_active_credentials().and_then(|creds| {
        jwt_from_session_token(&creds.session_token).map(|access| {
            let email = (!db_access.is_empty() && same_cursor_principal(&db_access, &access))
                .then(|| db_email.clone())
                .flatten();
            LocalCursorAuth {
                access_token: access,
                refresh_token: None,
                email,
            }
        })
    });
    if let Some(auth) = select_local_auth(db, keychain, session, now_unix) {
        return Ok(auth);
    }

    anyhow::bail!(
        "Cursor plan credentials not found. Sign in to the Cursor desktop app, or run 'tokscale cursor login'."
    )
}

fn auth_record_matches_access(access_token: &str, other: &LocalCursorAuth) -> bool {
    let access_token = access_token.trim();
    if access_token.is_empty() {
        return false;
    }
    nonempty(Some(&other.access_token))
        .into_iter()
        .chain(other.refresh_token.clone())
        .any(|candidate| same_cursor_principal(access_token, &candidate))
}

/// A refresh grant is known-foreign only when both JWT subjects are readable
/// and their trimmed values differ. Opaque refresh tokens remain compatible.
fn refresh_token_is_foreign(access_token: &str, refresh_token: &str) -> bool {
    matches!(
        (jwt_subject(access_token), jwt_subject(refresh_token)),
        (Some(access), Some(refresh)) if access != refresh
    )
}

/// The refresh token `other` can lend to the record holding `access_token`:
/// the records must share a principal, and the token itself must not carry
/// another subject.
fn transferable_refresh_token(access_token: &str, other: &LocalCursorAuth) -> Option<String> {
    let refresh_token = other.refresh_token.as_deref()?;
    (auth_record_matches_access(access_token, other)
        && !refresh_token_is_foreign(access_token, refresh_token))
    .then(|| refresh_token.to_string())
}

fn select_local_auth(
    mut db: LocalCursorAuth,
    mut keychain: LocalCursorAuth,
    session: Option<LocalCursorAuth>,
    now_unix: i64,
) -> Option<LocalCursorAuth> {
    // Cursor can split one account's access and refresh tokens between
    // state.vscdb and Keychain. First let a grant move to a record with its
    // matching principal, which recovers either kind of half-updated pair.
    // Matching access records may transfer opaque grants for compatibility;
    // an unreadable refresh subject is not proof of a different principal.
    if db.refresh_token.is_none() {
        db.refresh_token = transferable_refresh_token(&db.access_token, &keychain);
    }
    if keychain.refresh_token.is_none() {
        keychain.refresh_token = transferable_refresh_token(&keychain.access_token, &db);
    }
    // Only after those transfers, remove a refresh JWT whose normalized
    // subject proves it belongs to a different principal than the access JWT.
    // Apply the same rule to both read-only credential sources.
    for auth in [&mut db, &mut keychain] {
        if auth
            .refresh_token
            .as_deref()
            .is_some_and(|refresh| refresh_token_is_foreign(&auth.access_token, refresh))
        {
            auth.refresh_token = None;
        }
    }
    if !db.access_token.trim().is_empty()
        && !keychain.access_token.trim().is_empty()
        && !same_cursor_principal(db.access_token.trim(), keychain.access_token.trim())
    {
        keychain.email = None;
    }
    [Some(db), Some(keychain), session]
        .into_iter()
        .flatten()
        .find_map(|mut auth| {
            auth.access_token = auth.access_token.trim().to_string();
            (access_token_usable(&auth.access_token)
                && (!needs_refresh(&auth.access_token, now_unix) || auth.refresh_token.is_some()))
            .then_some(auth)
        })
}

fn nonempty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn read_vscdb_value(db_path: &std::path::Path, key: &str) -> Result<Option<String>> {
    use rusqlite::{Connection, OpenFlags};

    if !matches!(
        key,
        "cursorAuth/accessToken" | "cursorAuth/refreshToken" | "cursorAuth/cachedEmail"
    ) {
        anyhow::bail!("refused unexpected Cursor state key");
    }

    let uri = format!("file:{}?mode=ro", db_path.display());
    let conn = Connection::open_with_flags(
        &uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .with_context(|| format!("Failed to open Cursor state DB at {}", db_path.display()))?;

    let value: Option<String> =
        match conn.query_row("SELECT value FROM ItemTable WHERE key = ?1", [key], |row| {
            row.get(0)
        }) {
            Ok(value) => Some(value),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(err) => return Err(err.into()),
        };
    Ok(value
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty()))
}

fn refreshed_auth() -> &'static Mutex<HashMap<RefreshKey, RefreshedCursorAuth>> {
    REFRESHED_AUTH.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lock_refreshed_auth() -> MutexGuard<'static, HashMap<RefreshKey, RefreshedCursorAuth>> {
    refreshed_auth()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn refresh_key(refresh_token: &str) -> RefreshKey {
    Sha256::digest(refresh_token.as_bytes()).into()
}

async fn bearer_for_request(auth: &LocalCursorAuth, now_unix: i64) -> Result<String> {
    refreshed_bearer(auth, now_unix, None).await
}

async fn refreshed_bearer(
    auth: &LocalCursorAuth,
    now_unix: i64,
    rejected_access: Option<&str>,
) -> Result<String> {
    let Some(original_refresh) = auth.refresh_token.as_deref() else {
        if rejected_access.is_some() || needs_refresh(&auth.access_token, now_unix) {
            anyhow::bail!(
                "Cursor access token is expired or rejected and no refresh token was stored."
            );
        }
        return Ok(auth.access_token.clone());
    };
    let key = refresh_key(original_refresh);
    let cached = lock_refreshed_auth().get(&key).cloned();
    if let Some(cached) = cached.as_ref() {
        let supersedes_rejected =
            rejected_access.is_none_or(|rejected| cached.access_token != rejected);
        if supersedes_rejected && !needs_refresh(&cached.access_token, now_unix) {
            return Ok(cached.access_token.clone());
        }
    }
    if rejected_access.is_none() && !needs_refresh(&auth.access_token, now_unix) {
        return Ok(auth.access_token.clone());
    }

    // Cursor and Grok Bot run on separate usage workers. Serialize their OAuth
    // exchange and re-check the cache after waiting so one rotating grant is
    // consumed once and both requests share its successor.
    let _gate = REFRESH_GATE
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await;
    let cached = lock_refreshed_auth().get(&key).cloned();
    if let Some(cached) = cached.as_ref() {
        let supersedes_rejected =
            rejected_access.is_none_or(|rejected| cached.access_token != rejected);
        if supersedes_rejected && !needs_refresh(&cached.access_token, now_unix) {
            return Ok(cached.access_token.clone());
        }
    }
    let refresh = cached
        .as_ref()
        .map(|cached| cached.refresh_token.as_str())
        .unwrap_or(original_refresh);
    let refreshed = refresh_access_token(refresh).await?;
    let access = refreshed.access_token.clone();
    lock_refreshed_auth().insert(key, refreshed);
    Ok(access)
}

async fn refresh_access_token(refresh_token: &str) -> Result<RefreshedCursorAuth> {
    refresh_access_token_at(REFRESH_URL, refresh_token).await
}

async fn refresh_access_token_at(url: &str, refresh_token: &str) -> Result<RefreshedCursorAuth> {
    let client = plan_http_client()?;
    let response = client
        .post(url)
        .header("Content-Type", "application/json")
        .json(&serde_json::json!({
            "grant_type": "refresh_token",
            "client_id": CLIENT_ID,
            "refresh_token": refresh_token,
        }))
        .send()
        .await
        .context("Cursor token refresh request failed")?;
    let status = response.status();
    let body = response
        .text()
        .await
        .context("Cursor token refresh body could not be read")?;
    if !status.is_success() {
        anyhow::bail!("Cursor token refresh returned HTTP {status}");
    }
    let value: Value = serde_json::from_str(&body).context("Cursor token refresh was not JSON")?;
    if value
        .get("shouldLogout")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        anyhow::bail!("Cursor refresh token was rejected. Sign in again in Cursor.");
    }
    let access = value
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| access_token_usable(token))
        .ok_or_else(|| anyhow::anyhow!("Cursor token refresh returned no access token."))?
        .to_string();
    let refresh = value
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| access_token_usable(token))
        .map(str::to_string)
        // A response that omits refresh_token leaves the original grant
        // valid: at this PR's head both usage workers reused the stored
        // grant on every run, so it is not single-use. Substituting the
        // access JWT would break every refresh after the first rotation.
        .unwrap_or_else(|| refresh_token.to_string());
    Ok(RefreshedCursorAuth {
        access_token: access,
        refresh_token: refresh,
    })
}

#[derive(Debug)]
struct CursorAuthRejected {
    label: String,
    status: reqwest::StatusCode,
}

impl std::fmt::Display for CursorAuthRejected {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Cursor {} returned HTTP {}",
            self.label, self.status
        )
    }
}

impl std::error::Error for CursorAuthRejected {}

async fn connect_post_with_retry(
    client: &reqwest::Client,
    url: &str,
    auth: &LocalCursorAuth,
    access_token: &mut String,
    label: &str,
) -> Result<Value> {
    match connect_post(client, url, access_token, label).await {
        Err(error)
            if error.downcast_ref::<CursorAuthRejected>().is_some()
                && auth.refresh_token.is_some() =>
        {
            let rejected = access_token.clone();
            *access_token = refreshed_bearer(auth, Utc::now().timestamp(), Some(&rejected)).await?;
            connect_post(client, url, access_token, label).await
        }
        result => result,
    }
}

async fn connect_post(
    client: &reqwest::Client,
    url: &str,
    access_token: &str,
    label: &str,
) -> Result<Value> {
    let response = client
        .post(url)
        .bearer_auth(access_token)
        .header("Content-Type", "application/json")
        .header("Connect-Protocol-Version", "1")
        .body("{}")
        .send()
        .await
        .with_context(|| format!("Cursor {label} request failed"))?;
    parse_cursor_response(response, label).await
}

async fn dashboard_get_with_retry(
    client: &reqwest::Client,
    url: &str,
    auth: &LocalCursorAuth,
    access_token: &mut String,
    label: &str,
) -> Result<Value> {
    match dashboard_get(client, url, access_token, label).await {
        Err(error)
            if error.downcast_ref::<CursorAuthRejected>().is_some()
                && auth.refresh_token.is_some() =>
        {
            let rejected = access_token.clone();
            *access_token = refreshed_bearer(auth, Utc::now().timestamp(), Some(&rejected)).await?;
            dashboard_get(client, url, access_token, label).await
        }
        result => result,
    }
}

async fn dashboard_get(
    client: &reqwest::Client,
    url: &str,
    access_token: &str,
    label: &str,
) -> Result<Value> {
    let session_cookie = session_cookie_from_access_token(access_token)?;
    let mut cookie_header = reqwest::header::HeaderValue::from_str(&format!(
        "WorkosCursorSessionToken={session_cookie}"
    ))
    .context("Invalid Cursor session cookie header")?;
    cookie_header.set_sensitive(true);
    let response = client
        .get(url)
        .header(reqwest::header::ORIGIN, "https://cursor.com")
        .header(reqwest::header::REFERER, "https://cursor.com/dashboard")
        .header(reqwest::header::COOKIE, cookie_header)
        .header(reqwest::header::ACCEPT, "application/json")
        .header(
            reqwest::header::USER_AGENT,
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36",
        )
        .send()
        .await
        .with_context(|| format!("Cursor {label} request failed"))?;
    parse_cursor_response(response, label).await
}

fn session_cookie_from_access_token(access_token: &str) -> Result<String> {
    if let Ok(token) = crate::cursor::session_token_from_access_token(access_token) {
        return Ok(token);
    }
    if let Some(sub) = jwt_subject(access_token) {
        if let Some(user_id) = sub.rsplit('|').next().map(str::trim).filter(|id| {
            !id.is_empty()
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        }) {
            return Ok(format!("{user_id}%3A%3A{access_token}"));
        }
    }
    anyhow::bail!("Cannot derive Cursor session cookie from access token")
}

async fn parse_cursor_response(response: reqwest::Response, label: &str) -> Result<Value> {
    let status = response.status();
    let body = response
        .text()
        .await
        .with_context(|| format!("Cursor {label} body could not be read"))?;
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err(CursorAuthRejected {
            label: label.to_string(),
            status,
        }
        .into());
    }
    if !status.is_success() {
        anyhow::bail!("Cursor {label} returned HTTP {status}");
    }
    serde_json::from_str(&body).with_context(|| format!("Cursor {label} was not JSON"))
}

fn parse_plan_tracks(usage: &Value) -> Result<ParsedPlanTracks> {
    if usage.get("enabled").and_then(Value::as_bool) == Some(false) {
        anyhow::bail!("Cursor GetCurrentPeriodUsage reported no active subscription.");
    }
    let plan_usage = usage
        .get("planUsage")
        .filter(|value| value.is_object())
        .ok_or_else(|| plan_usage_missing(usage))?;
    let auto =
        percent_field(plan_usage, "autoPercentUsed").map(|(used, remaining)| ParsedPlanWindow {
            used_percent: used,
            remaining_percent: remaining,
        });
    let api =
        percent_field(plan_usage, "apiPercentUsed").map(|(used, remaining)| ParsedPlanWindow {
            used_percent: used,
            remaining_percent: remaining,
        });
    let total = plan_percents(plan_usage)
        .ok()
        .map(|(used_percent, remaining_percent)| ParsedPlanWindow {
            used_percent,
            remaining_percent,
        });
    if auto.is_none() && api.is_none() && total.is_none() {
        anyhow::bail!(
            "Cursor planUsage had no finite remaining percent (autoPercentUsed, apiPercentUsed, totalPercentUsed, or remaining and limit)."
        );
    }
    Ok(ParsedPlanTracks { auto, api, total })
}

fn percent_field(plan_usage: &Value, key: &str) -> Option<(f64, f64)> {
    let used = plan_usage.get(key).and_then(Value::as_f64)?;
    (used.is_finite() && used >= 0.0).then(|| round_pair(used.min(100.0)))
}

#[cfg(test)]
fn parse_plan_window(usage: &Value, plan: Option<&Value>) -> Result<UsageMetric> {
    let tracks = parse_plan_tracks(usage)?;
    tracks
        .total
        .or(tracks.auto)
        .or(tracks.api)
        .map(|window| metric_from_window("Plan", &window, invoice_reset(Some(usage), plan)))
        .ok_or_else(|| anyhow::anyhow!("Cursor planUsage had no usable percent"))
}

fn plan_usage_missing(usage: &Value) -> anyhow::Error {
    match usage.get("code").and_then(Value::as_str) {
        Some(code) if is_short_code(code) => {
            anyhow::anyhow!("Cursor GetCurrentPeriodUsage returned code {code}.")
        }
        _ => anyhow::anyhow!("Cursor GetCurrentPeriodUsage had no planUsage object."),
    }
}

fn is_short_code(code: &str) -> bool {
    (1..40).contains(&code.len())
        && code
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn plan_percents(plan_usage: &Value) -> Result<(f64, f64)> {
    if let Some(used) = plan_usage.get("totalPercentUsed").and_then(Value::as_f64) {
        if used.is_finite() && used >= 0.0 {
            return Ok(round_pair(used.min(100.0)));
        }
    }
    let remaining = plan_usage.get("remaining").and_then(Value::as_f64);
    let limit = plan_usage.get("limit").and_then(Value::as_f64);
    match (remaining, limit) {
        (Some(remaining), Some(limit))
            if remaining.is_finite() && limit.is_finite() && limit > 0.0 =>
        {
            let used = ((limit - remaining) / limit * 100.0).clamp(0.0, 100.0);
            Ok(round_pair(used))
        }
        _ => anyhow::bail!(
            "Cursor planUsage had no finite remaining percent (totalPercentUsed, or remaining and limit)."
        ),
    }
}

fn round_pair(used: f64) -> (f64, f64) {
    let used = (used * 100.0).round() / 100.0;
    let remaining = ((100.0 - used) * 100.0).round() / 100.0;
    (used, remaining)
}

fn billing_date(value: Option<&Value>) -> Option<DateTime<Utc>> {
    let value = value?;
    if let Some(text) = value.as_str() {
        let text = text.trim();
        if let Ok(raw) = text.parse::<i64>() {
            return millis_or_secs_date(raw);
        }
        return DateTime::parse_from_rfc3339(text)
            .ok()
            .map(|parsed| parsed.with_timezone(&Utc));
    }
    value.as_i64().and_then(millis_or_secs_date)
}

fn millis_or_secs_date(raw: i64) -> Option<DateTime<Utc>> {
    let ms = if raw.unsigned_abs() >= 1_000_000_000_000 {
        raw
    } else {
        raw.checked_mul(1000)?
    };
    Utc.timestamp_millis_opt(ms).single()
}

fn billing_iso(instant: DateTime<Utc>) -> String {
    instant.to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::usage::test_server::spawn_server;
    use serde_json::json;

    fn fixture_now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap()
    }

    fn map_cursor_metrics(
        usage: &Value,
        plan: Option<&Value>,
        sand: Option<&Value>,
    ) -> Result<Vec<UsageMetric>> {
        map_cursor_metrics_with_status(Some(usage), plan, sand, None, fixture_now())
    }

    #[test]
    fn debug_output_redacts_cursor_tokens() {
        let local = LocalCursorAuth {
            access_token: "ACCESS_SECRET".into(),
            refresh_token: Some("REFRESH_SECRET".into()),
            email: Some("user@example.com".into()),
        };
        let refreshed = RefreshedCursorAuth {
            access_token: "ACCESS_SECRET".into(),
            refresh_token: "REFRESH_SECRET".into(),
        };
        for out in [
            format!("{local:?}"),
            format!("{refreshed:?}"),
            format!("{local:#?}"),
            format!("{refreshed:#?}"),
        ] {
            assert!(!out.contains("ACCESS_SECRET"), "{out}");
            assert!(!out.contains("REFRESH_SECRET"), "{out}");
            assert!(out.contains("<redacted>"), "{out}");
        }
        assert!(format!("{local:?}").contains("user@example.com"));
        let no_refresh = LocalCursorAuth {
            refresh_token: None,
            ..local
        };
        assert!(format!("{no_refresh:?}").contains("refresh_token: None"));
    }

    #[test]
    fn parse_plan_window_from_total_percent_used() {
        let usage = json!({
            "planUsage": { "totalPercentUsed": 37.5 },
            "billingCycleEnd": "1767225600000"
        });
        let window = parse_plan_window(&usage, None).unwrap();
        assert!((window.used_percent - 37.5).abs() < f64::EPSILON);
        assert!((window.remaining_percent - 62.5).abs() < f64::EPSILON);
        assert_eq!(
            window.resets_at.as_deref(),
            Some("2026-01-01T00:00:00.000Z")
        );
    }

    #[test]
    fn parse_plan_tracks_prefers_auto_and_api_over_total() {
        let usage = json!({
            "planUsage": {
                "autoPercentUsed": 16.0,
                "apiPercentUsed": 36.0,
                "totalPercentUsed": 19.0
            },
            "billingCycleEnd": "1767225600000"
        });
        let tracks = parse_plan_tracks(&usage).unwrap();
        let metrics = metrics_from_tracks(&tracks, None);
        assert_eq!(metrics.len(), 2);
        assert_eq!(metrics[0].label, "Cursor Models");
        assert!((metrics[0].remaining_percent - 84.0).abs() < f64::EPSILON);
        assert_eq!(metrics[1].label, "Other Models");
        assert!((metrics[1].remaining_percent - 64.0).abs() < f64::EPSILON);
    }

    #[test]
    fn plan_tracks_clamp_usage_above_the_included_limit() {
        let usage = json!({
            "planUsage": {
                "autoPercentUsed": 140.0,
                "apiPercentUsed": 25.0,
                "totalPercentUsed": 120.0
            }
        });
        let metrics = metrics_from_tracks(&parse_plan_tracks(&usage).unwrap(), None);
        assert_eq!(metrics.len(), 2);
        assert_eq!(metrics[0].label, "Cursor Models");
        assert_eq!(metrics[0].used_percent, 100.0);
        assert_eq!(metrics[0].remaining_percent, 0.0);
    }

    #[test]
    fn disabled_cursor_plan_is_not_reported_from_stale_usage_fields() {
        let usage = json!({
            "enabled": false,
            "planUsage": { "autoPercentUsed": 10.0, "apiPercentUsed": 20.0 }
        });
        assert!(parse_plan_tracks(&usage).is_err());
    }

    #[test]
    fn unified_sand_pool_replaces_invoice_cycle_tracks() {
        let usage = json!({
            "billingCycleEnd": "2026-11-01T00:00:00Z",
            "planUsage": { "autoPercentUsed": 0.0, "apiPercentUsed": 0.0 }
        });
        let plan = json!({
            "planInfo": {
                "planName": "Ultra",
                "includedUsagePeriod": "INCLUDED_USAGE_PERIOD_WEEKLY",
                "includedUsageResetsAt": "1792752426910"
            }
        });
        let sand = json!({
            "usagePercent": 15.5,
            "hasNonZeroIncludedLimit": true,
            "isUnified": true,
            "nextResetTimestampUtc": "2026-10-23T10:47:06.910Z"
        });

        let metrics = map_cursor_metrics(&usage, Some(&plan), Some(&sand)).unwrap();
        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].label, "Weekly");
        assert_eq!(metrics[0].used_percent, 15.5);
        assert_eq!(
            metrics[0].resets_at.as_deref(),
            Some("2026-10-23T10:47:06.910Z")
        );
        let parsed_sand = parse_sand_usage(&sand).unwrap().unwrap();
        assert!(sand_replaces_cursor_tracks(
            &parse_plan_info(Some(&plan)),
            &parsed_sand
        ));
    }

    #[test]
    fn weekly_plan_without_sand_retargets_both_cursor_tracks() {
        let usage = json!({
            "billingCycleEnd": "2026-11-01T00:00:00Z",
            "planUsage": { "autoPercentUsed": 4.0, "apiPercentUsed": 64.0 }
        });
        let plan = json!({
            "planInfo": {
                "includedUsagePeriod": "included_usage_period_weekly",
                "includedUsageResetsAt": "1792752426910"
            }
        });
        let now = Utc.with_ymd_and_hms(2026, 10, 21, 0, 0, 0).unwrap();
        let metrics =
            map_cursor_metrics_with_status(Some(&usage), Some(&plan), None, None, now).unwrap();
        assert_eq!(
            metrics
                .iter()
                .map(|metric| metric.label.as_str())
                .collect::<Vec<_>>(),
            vec!["Cursor Models", "Other Models"]
        );
        assert!(metrics
            .iter()
            .all(|metric| { metric.resets_at.as_deref() == Some("2026-10-23T10:47:06.910Z") }));
    }

    #[test]
    fn malformed_eligible_sand_response_errors_instead_of_stale_tracks() {
        let usage = json!({
            "billingCycleEnd": "2026-11-01T00:00:00Z",
            "planUsage": { "autoPercentUsed": 4.0, "apiPercentUsed": 64.0 }
        });
        // Eligible account, but the promised percentage is missing: this is
        // a schema/auth failure, and the stale invoice-cycle tracks must not
        // be presented as the unified account's current usage.
        let sand = json!({ "hasNonZeroIncludedLimit": true });
        assert!(map_cursor_metrics(&usage, None, Some(&sand)).is_err());
    }

    #[test]
    fn monthly_plan_keeps_distinct_grok_bot_pool() {
        let plan = json!({
            "planInfo": { "includedUsagePeriod": "INCLUDED_USAGE_PERIOD_MONTHLY" }
        });
        let sand = json!({
            "usagePercent": 18.5,
            "hasNonZeroIncludedLimit": true,
            "isUnified": false
        });
        let parsed = parse_sand_usage(&sand).unwrap().unwrap();
        assert!(!sand_replaces_cursor_tracks(
            &parse_plan_info(Some(&plan)),
            &parsed
        ));
    }

    #[test]
    fn parse_sand_usage_weekly_percent() {
        let sand = json!({
            "hasNonZeroIncludedLimit": true,
            "usagePercent": 15.954741,
            "nextResetTimestampUtc": "2026-10-06T09:12:29.574Z",
            "grokPlanLabel": "Grok Bot Plan",
            "cursorPlanName": "Ultra"
        });
        let parsed = parse_sand_usage(&sand).unwrap().unwrap();
        assert_eq!(parsed.metric.label, "Weekly");
        assert!((parsed.metric.used_percent - 15.95).abs() < 0.01);
        assert!((parsed.metric.remaining_percent - 84.05).abs() < 0.01);
        assert_eq!(
            parsed.metric.resets_at.as_deref(),
            Some("2026-10-06T09:12:29.574Z")
        );
        assert_eq!(parsed.plan.as_deref(), Some("Grok Bot Plan"));
    }

    #[test]
    fn no_personal_grok_bot_quota_is_a_successful_empty_result() {
        for response in [
            json!({"usesPooledEnterpriseAllowance": true, "usagePercent": 10.0}),
            json!({"hasNonZeroIncludedLimit": false, "usagePercent": 10.0}),
            json!({"includedLimitZero": true, "usagePercent": 0.0}),
            json!({}),
        ] {
            assert!(
                parse_sand_usage(&response).unwrap().is_none(),
                "no personal quota must not create a fetch diagnostic"
            );
        }
    }

    #[test]
    fn invalid_grok_bot_percent_is_still_reported() {
        for percent in [json!(-1), json!("unrecognized")] {
            assert!(parse_sand_usage(
                &json!({"hasNonZeroIncludedLimit": true, "usagePercent": percent})
            )
            .is_err());
        }
        for response in [
            json!({"usagePercent": null}),
            json!({"hasNonZeroIncludedLimit": true}),
            json!({"hasAvailableUsage": true}),
            json!({"isUnified": true}),
            json!({"code": "unauthenticated"}),
        ] {
            assert!(parse_sand_usage(&response).is_err());
        }
    }

    #[test]
    fn grok_bot_overage_is_clamped_to_zero_remaining() {
        let parsed = parse_sand_usage(&json!({
            "hasNonZeroIncludedLimit": true,
            "usagePercent": 140.0
        }))
        .unwrap()
        .unwrap();
        assert_eq!(parsed.metric.used_percent, 100.0);
        assert_eq!(parsed.metric.remaining_percent, 0.0);
    }

    #[test]
    fn parse_plan_window_from_remaining_and_limit() {
        let usage = json!({
            "planUsage": { "remaining": 25.0, "limit": 100.0 },
            "billingCycleEnd": null
        });
        let plan = json!({ "planInfo": { "billingCycleEnd": "2026-02-01T00:00:00Z" } });
        let window = parse_plan_window(&usage, Some(&plan)).unwrap();
        assert!((window.used_percent - 75.0).abs() < f64::EPSILON);
        assert!((window.remaining_percent - 25.0).abs() < f64::EPSILON);
        assert!(window
            .resets_at
            .as_deref()
            .unwrap()
            .starts_with("2026-02-01"));
    }

    #[test]
    fn extreme_cursor_timestamps_are_rejected_without_panicking() {
        assert!(millis_or_secs_date(i64::MIN).is_none());
        assert!(millis_or_secs_date(i64::MAX).is_none());
    }

    #[test]
    fn jwt_from_session_token_accepts_encoded_separator() {
        let jwt = "hdr.eyJzdWIiOiJ1c2VyX2FiYyIsImV4cCI6OTk5OTk5OTk5OX0.sig";
        let session = format!("user_abc%3A%3A{jwt}");
        assert_eq!(jwt_from_session_token(&session).as_deref(), Some(jwt));
    }

    #[test]
    fn access_token_usable_requires_three_jwt_segments() {
        assert!(access_token_usable("a.b.c"));
        assert!(!access_token_usable("ciphertext-or-empty"));
        assert!(!access_token_usable("a.b"));
    }

    fn auth_with_expiry(exp: i64, refresh: Option<&str>) -> LocalCursorAuth {
        use base64::Engine;
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(json!({"exp": exp}).to_string());
        LocalCursorAuth {
            access_token: format!("header.{payload}.signature"),
            refresh_token: refresh.map(str::to_string),
            email: None,
        }
    }

    fn auth_with_subject(
        exp: Option<i64>,
        subject: &str,
        refresh: Option<&str>,
        email: Option<&str>,
    ) -> LocalCursorAuth {
        use base64::Engine;
        let mut claims = serde_json::Map::from_iter([("sub".to_string(), json!(subject))]);
        if let Some(exp) = exp {
            claims.insert("exp".to_string(), json!(exp));
        }
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(Value::Object(claims).to_string());
        LocalCursorAuth {
            access_token: format!("header.{payload}.signature"),
            refresh_token: refresh.map(str::to_string),
            email: email.map(str::to_string),
        }
    }

    #[test]
    fn db_jwt_keeps_matching_keychain_refresh_even_before_expiry() {
        for expiry in [900, 2000] {
            let db = auth_with_subject(Some(expiry), "auth0|account-a", None, None);
            let keychain_refresh =
                auth_with_subject(Some(2000), "auth0|account-a", None, None).access_token;
            let selected = select_local_auth(
                db.clone(),
                LocalCursorAuth {
                    refresh_token: Some(keychain_refresh.clone()),
                    ..Default::default()
                },
                None,
                1000,
            )
            .unwrap();
            assert_eq!(selected.access_token, db.access_token);
            assert_eq!(
                selected.refresh_token.as_deref(),
                Some(keychain_refresh.as_str())
            );
        }
    }

    #[test]
    fn expired_db_without_refresh_falls_through_to_keychain() {
        let keychain = auth_with_expiry(2000, None);
        let selected =
            select_local_auth(auth_with_expiry(900, None), keychain.clone(), None, 1000).unwrap();
        assert_eq!(selected.access_token, keychain.access_token);
    }

    #[test]
    fn refresh_tokens_are_not_crossed_between_cursor_accounts() {
        let db = auth_with_subject(Some(2000), "auth0|account-a", None, Some("a@example.com"));
        let keychain = auth_with_subject(
            Some(2000),
            "auth0|account-b",
            Some("account-b-refresh"),
            Some("a@example.com"),
        );
        let selected = select_local_auth(db.clone(), keychain, None, 1000).unwrap();
        assert_eq!(selected.access_token, db.access_token);
        assert!(selected.refresh_token.is_none());
    }

    #[test]
    fn keychain_refresh_token_must_match_its_own_principal() {
        let db = auth_with_subject(Some(2000), "auth0|account-a", None, None);
        let keychain = LocalCursorAuth {
            access_token: db.access_token.clone(),
            refresh_token: Some(
                auth_with_subject(Some(2000), "auth0|account-b", None, None).access_token,
            ),
            email: None,
        };
        let selected = select_local_auth(db.clone(), keychain, None, 1000).unwrap();
        assert_eq!(selected.access_token, db.access_token);
        assert!(selected.refresh_token.is_none());
    }

    #[test]
    fn expired_access_is_not_refreshed_with_a_foreign_keychain_token() {
        let db = auth_with_subject(Some(900), "auth0|account-a", None, None);
        let keychain = LocalCursorAuth {
            access_token: db.access_token.clone(),
            refresh_token: Some(
                auth_with_subject(Some(2000), "auth0|account-b", None, None).access_token,
            ),
            email: None,
        };
        assert!(select_local_auth(db, keychain, None, 1000).is_none());
    }

    #[test]
    fn keychain_refresh_token_still_moves_to_its_own_account() {
        let db = auth_with_subject(Some(900), "auth0|account-a", None, None);
        let refresh_a = auth_with_subject(Some(2000), "auth0|account-a", None, None).access_token;
        let keychain = auth_with_subject(Some(2000), "auth0|account-b", Some(&refresh_a), None);
        let selected = select_local_auth(db.clone(), keychain, None, 1000).unwrap();
        assert_eq!(selected.access_token, db.access_token);
        assert_eq!(selected.refresh_token.as_deref(), Some(refresh_a.as_str()));
    }

    #[test]
    fn expired_db_access_is_not_refreshed_with_a_foreign_db_token() {
        let db = auth_with_subject(Some(900), "auth0|account-a", None, None);
        let refresh_b = auth_with_subject(Some(2000), "auth0|account-b", None, None).access_token;
        let selected = select_local_auth(
            LocalCursorAuth {
                refresh_token: Some(refresh_b),
                ..db
            },
            LocalCursorAuth::default(),
            None,
            1000,
        );
        assert!(selected.is_none());
    }

    #[test]
    fn usable_db_access_drops_a_foreign_db_refresh() {
        let db = auth_with_subject(Some(2000), "auth0|account-a", None, None);
        let refresh_b = auth_with_subject(Some(2000), "auth0|account-b", None, None).access_token;
        let selected = select_local_auth(
            LocalCursorAuth {
                refresh_token: Some(refresh_b),
                ..db.clone()
            },
            LocalCursorAuth::default(),
            None,
            1000,
        )
        .unwrap();
        assert_eq!(selected.access_token, db.access_token);
        assert!(selected.refresh_token.is_none());
    }

    #[test]
    fn foreign_db_refresh_moves_to_its_keychain_account_before_scrubbing() {
        let db = auth_with_subject(Some(900), "auth0|account-b", None, None);
        let keychain = auth_with_subject(Some(2000), "auth0|account-a", None, None);
        let refresh_a = keychain.access_token.clone();
        let selected = select_local_auth(
            LocalCursorAuth {
                refresh_token: Some(refresh_a.clone()),
                ..db
            },
            keychain.clone(),
            None,
            1000,
        )
        .unwrap();
        assert_eq!(selected.access_token, keychain.access_token);
        assert_eq!(selected.refresh_token.as_deref(), Some(refresh_a.as_str()));
    }

    #[test]
    fn opaque_keychain_refresh_still_moves_between_matching_records() {
        let db = auth_with_subject(Some(900), "auth0|account-a", None, None);
        let keychain = LocalCursorAuth {
            access_token: db.access_token.clone(),
            refresh_token: Some("synthetic-opaque-refresh".into()),
            email: None,
        };
        let selected = select_local_auth(db.clone(), keychain, None, 1000).unwrap();
        assert_eq!(selected.access_token, db.access_token);
        assert_eq!(
            selected.refresh_token.as_deref(),
            Some("synthetic-opaque-refresh")
        );
    }

    #[test]
    fn refresh_only_keychain_entry_must_match_the_db_subject() {
        let db = auth_with_subject(Some(900), "auth0|account-a", None, None);
        let different_refresh =
            auth_with_subject(Some(2000), "auth0|account-b", None, None).access_token;
        let selected = select_local_auth(
            db,
            LocalCursorAuth {
                refresh_token: Some(different_refresh),
                ..Default::default()
            },
            None,
            1000,
        );
        assert!(selected.is_none());
    }

    #[test]
    fn fallback_account_does_not_inherit_another_accounts_email() {
        let keychain = auth_with_subject(
            Some(2000),
            "auth0|account-b",
            Some("account-b-refresh"),
            Some("a@example.com"),
        );
        let selected = select_local_auth(
            auth_with_subject(Some(900), "auth0|account-a", None, Some("a@example.com")),
            keychain.clone(),
            None,
            1000,
        )
        .unwrap();
        assert_eq!(selected.access_token, keychain.access_token);
        assert!(selected.email.is_none());
    }

    #[test]
    fn jwt_without_expiry_needs_refresh_or_falls_through() {
        let keychain = auth_with_subject(Some(2000), "auth0|account-b", None, None);
        let selected = select_local_auth(
            auth_with_subject(None, "auth0|account-a", None, None),
            keychain.clone(),
            None,
            1000,
        )
        .unwrap();
        assert_eq!(selected.access_token, keychain.access_token);
    }

    #[test]
    fn shared_refreshed_bearer_is_reused_by_both_usage_workers() {
        let refresh = "synthetic-shared-refresh-a";
        let successor = auth_with_subject(Some(3000), "auth0|account-a", None, None).access_token;
        lock_refreshed_auth().insert(
            refresh_key(refresh),
            RefreshedCursorAuth {
                access_token: successor.clone(),
                refresh_token: "synthetic-next-refresh-a".into(),
            },
        );
        let auth = auth_with_subject(Some(900), "auth0|account-a", Some(refresh), None);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        for _ in 0..2 {
            let bearer = runtime
                .block_on(bearer_for_request(&auth, 1000))
                .expect("cached successor");
            assert_eq!(bearer, successor);
        }
    }

    #[test]
    fn omitted_refresh_token_preserves_the_original_grant() {
        let next_access =
            auth_with_subject(Some(5_000_000_000), "auth0|account-a", None, None).access_token;
        let body = serde_json::json!({ "access_token": next_access }).to_string();
        let (base, _log) = spawn_server(move |_, _| (200, body.clone()));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let refreshed = runtime
            .block_on(refresh_access_token_at(
                &format!("{base}/oauth/token"),
                "original-grant",
            ))
            .expect("refresh succeeds");
        assert_eq!(refreshed.access_token, next_access);
        assert_eq!(refreshed.refresh_token, "original-grant");
    }

    #[test]
    fn returned_refresh_token_supersedes_the_original_grant() {
        let next_access =
            auth_with_subject(Some(5_000_000_000), "auth0|account-a", None, None).access_token;
        let next_refresh =
            auth_with_subject(Some(6_000_000_000), "auth0|account-a", None, None).access_token;
        let body = serde_json::json!({
            "access_token": next_access,
            "refresh_token": next_refresh
        })
        .to_string();
        let (base, _log) = spawn_server(move |_, _| (200, body.clone()));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let refreshed = runtime
            .block_on(refresh_access_token_at(
                &format!("{base}/oauth/token"),
                "original-grant",
            ))
            .expect("refresh succeeds");
        assert_eq!(refreshed.access_token, next_access);
        assert_eq!(refreshed.refresh_token, next_refresh);
    }

    #[test]
    fn rejected_cursor_bearer_retries_once_with_shared_successor() {
        // `connect_post_with_retry` consults the real clock, so the synthetic
        // JWTs must be far-future. An expired successor would fall through the
        // cache into a live refresh request against Cursor's production
        // endpoint from inside this test.
        let refresh = "synthetic-shared-refresh-b";
        let old = auth_with_subject(Some(4_000_000_000), "auth0|account-a", Some(refresh), None);
        let successor =
            auth_with_subject(Some(5_000_000_000), "auth0|account-a", None, None).access_token;
        lock_refreshed_auth().insert(
            refresh_key(refresh),
            RefreshedCursorAuth {
                access_token: successor.clone(),
                refresh_token: "synthetic-next-refresh-b".into(),
            },
        );
        let (base, log) = spawn_server(|_, calls| {
            if calls == 0 {
                (401, "{}".into())
            } else {
                (200, r#"{"planUsage":{"totalPercentUsed":1}}"#.into())
            }
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut access = old.access_token.clone();
        let value = runtime
            .block_on(connect_post_with_retry(
                &tokscale_core::http::client(),
                &format!("{base}/usage"),
                &old,
                &mut access,
                "test",
            ))
            .unwrap();
        assert!(value.get("planUsage").is_some());
        assert_eq!(access, successor);
        let seen = log.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].bearer.as_deref(), Some(old.access_token.as_str()));
        assert_eq!(seen[1].bearer.as_deref(), Some(successor.as_str()));
    }

    #[test]
    fn expired_desktop_tokens_without_refresh_fall_through_to_saved_session() {
        let session = auth_with_expiry(2000, None);
        let selected = select_local_auth(
            auth_with_expiry(900, None),
            auth_with_expiry(800, None),
            Some(session.clone()),
            1000,
        )
        .unwrap();
        assert_eq!(selected.access_token, session.access_token);
        assert!(select_local_auth(
            auth_with_expiry(900, None),
            LocalCursorAuth::default(),
            None,
            1000
        )
        .is_none());
    }

    #[test]
    fn parse_plan_info_recognizes_numeric_weekly_and_is_merged() {
        let numeric = json!({
            "isMerged": true,
            "planInfo": {
                "planName": "Plus",
                "includedUsagePeriod": 2,
                "includedUsageResetsAt": "2026-12-02T09:45:29.810Z"
            }
        });
        let info = parse_plan_info(Some(&numeric));
        assert_eq!(info.plan_name.as_deref(), Some("Plus"));
        assert_eq!(info.period, IncludedUsagePeriod::Weekly);
        assert!(info.is_merged);
        assert_eq!(
            info.included_reset_at.map(billing_iso).as_deref(),
            Some("2026-12-02T09:45:29.810Z")
        );

        let string_enum = json!({
            "isMerged": false,
            "planInfo": { "includedUsagePeriod": "2" }
        });
        let info = parse_plan_info(Some(&string_enum));
        assert_eq!(info.period, IncludedUsagePeriod::Weekly);
        assert!(!info.is_merged);

        let monthly = json!({
            "planInfo": { "includedUsagePeriod": "INCLUDED_USAGE_PERIOD_MONTHLY" }
        });
        let info = parse_plan_info(Some(&monthly));
        assert_eq!(info.period, IncludedUsagePeriod::Monthly);
        assert!(!info.is_merged);
    }

    #[test]
    fn merged_weekly_plan_prefers_total_percent_used_as_weekly_metric() {
        let usage = json!({
            "billingCycleEnd": "2026-12-31T00:00:00Z",
            "planUsage": {
                "totalPercentUsed": 50.985915492957744,
                "autoPercentUsed": 50.985915492957744
            }
        });
        let plan = json!({
            "isMerged": true,
            "planInfo": {
                "planName": "Premium",
                "includedUsagePeriod": "INCLUDED_USAGE_PERIOD_WEEKLY",
                "includedUsageResetsAt": "2026-12-02T09:47:13.442Z"
            }
        });
        let status = json!({
            "weeklyIncludedUsage": {
                "usedCents": 100,
                "budgetCents": 1000
            }
        });

        assert!(!should_fetch_usage_status_v2(
            Some(&usage),
            &parse_plan_info(Some(&plan)),
            None,
            fixture_now()
        ));

        let metrics = map_cursor_metrics_with_status(
            Some(&usage),
            Some(&plan),
            None,
            Some(&status),
            fixture_now(),
        )
        .unwrap();
        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].label, "Weekly");
        assert!((metrics[0].used_percent - 50.99).abs() < 1e-9);
        assert!((metrics[0].remaining_percent - 49.01).abs() < 1e-9);
        assert_eq!(
            metrics[0].resets_at.as_deref(),
            Some("2026-12-02T09:47:13.442Z")
        );
    }

    #[test]
    fn merged_weekly_plan_falls_back_to_usage_status_cents_and_clamps_overage() {
        let usage = json!({
            "planUsage": { "autoPercentUsed": 0.0, "apiPercentUsed": 0.0 }
        });
        let plan = json!({
            "isMerged": true,
            "planInfo": {
                "planName": "Plus",
                "includedUsagePeriod": 2
            }
        });
        let status = json!({
            "weeklyIncludedUsage": {
                "usedCents": "1042",
                "budgetCents": 1040,
                "resetsAt": "2026-12-02T09:45:29.810Z"
            }
        });

        assert!(should_fetch_usage_status_v2(
            Some(&usage),
            &parse_plan_info(Some(&plan)),
            None,
            fixture_now()
        ));

        let metrics = map_cursor_metrics_with_status(
            Some(&usage),
            Some(&plan),
            None,
            Some(&status),
            fixture_now(),
        )
        .unwrap();
        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].label, "Weekly");
        assert_eq!(metrics[0].used_percent, 100.0);
        assert_eq!(metrics[0].remaining_percent, 0.0);
        assert_eq!(
            metrics[0].resets_at.as_deref(),
            Some("2026-12-02T09:45:29.810Z")
        );
    }

    #[test]
    fn weekly_plan_with_empty_plan_usage_falls_back_to_usage_status() {
        let usage = json!({ "planUsage": {} });
        let plan = json!({
            "planInfo": {
                "planName": "Plus",
                "includedUsagePeriod": "INCLUDED_USAGE_PERIOD_WEEKLY"
            }
        });
        let status = json!({
            "weeklyIncludedUsage": {
                "usedCents": 2353,
                "budgetCents": 4615,
                "resetsAt": "2026-12-02T09:47:13.442Z"
            }
        });

        assert!(should_fetch_usage_status_v2(
            Some(&usage),
            &parse_plan_info(Some(&plan)),
            None,
            fixture_now()
        ));

        let metrics = map_cursor_metrics_with_status(
            Some(&usage),
            Some(&plan),
            None,
            Some(&status),
            fixture_now(),
        )
        .unwrap();
        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].label, "Weekly");
        assert!((metrics[0].used_percent - 50.99).abs() < 1e-9);
        assert!((metrics[0].remaining_percent - 49.01).abs() < 1e-9);
        assert_eq!(
            metrics[0].resets_at.as_deref(),
            Some("2026-12-02T09:47:13.442Z")
        );
    }

    #[test]
    fn disabled_merged_plan_does_not_fetch_or_emit_usage_status() {
        let usage = json!({ "enabled": false, "planUsage": {} });
        let plan = json!({
            "isMerged": true,
            "planInfo": { "includedUsagePeriod": 2 }
        });
        let status = json!({
            "weeklyIncludedUsage": {
                "usedCents": 100,
                "budgetCents": 1000
            }
        });

        assert!(!should_fetch_usage_status_v2(
            Some(&usage),
            &parse_plan_info(Some(&plan)),
            None,
            fixture_now()
        ));
        assert!(map_cursor_metrics_with_status(
            Some(&usage),
            Some(&plan),
            None,
            Some(&status),
            fixture_now()
        )
        .is_err());
    }

    #[test]
    fn invalid_weekly_status_values_are_rejected() {
        assert!(parse_weekly_status_metric(&json!({}), None, fixture_now()).is_none());
        for (used, budget) in [
            (json!(-1), json!(100)),
            (json!(10), json!(0)),
            (json!("bad"), json!(100)),
        ] {
            let mut status = current_weekly_status();
            status["weeklyIncludedUsage"]["usedCents"] = used;
            status["weeklyIncludedUsage"]["budgetCents"] = budget;
            assert!(parse_weekly_status_metric(&status, None, fixture_now()).is_none());
        }
    }

    #[test]
    fn dashboard_get_retries_with_refreshed_cookie_and_does_not_follow_redirects() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};

        let refresh = "synthetic-dashboard-refresh";
        let old = auth_with_subject(Some(4_000_000_000), "auth0|user_old", Some(refresh), None);
        let successor =
            auth_with_subject(Some(5_000_000_000), "auth0|user_new", None, None).access_token;
        lock_refreshed_auth().insert(
            refresh_key(refresh),
            RefreshedCursorAuth {
                access_token: successor.clone(),
                refresh_token: "synthetic-next-dashboard-refresh".into(),
            },
        );
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let addr = listener.local_addr().expect("test server addr");
        let captured = Arc::new(Mutex::new(Vec::<String>::new()));
        let captured_thread = Arc::clone(&captured);
        std::thread::spawn(move || {
            let mut calls = 0usize;
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                while let Ok(n) = stream.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let raw = String::from_utf8_lossy(&buf).to_string();
                let path = raw.split_whitespace().nth(1).unwrap_or("/");
                captured_thread.lock().unwrap().push(raw.clone());
                calls += 1;
                let response = if path == "/redirect" {
                    b"HTTP/1.1 302 Found\r\nLocation: https://grok.com/dashboard\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
                } else if calls == 1 {
                    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"
                        .to_vec()
                } else {
                    let body = serde_json::json!({
                        "weeklyIncludedUsage": {
                            "usedCents": 500,
                            "budgetCents": 1000
                        }
                    })
                    .to_string();
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .into_bytes()
                };
                let _ = stream.write_all(&response);
                let _ = stream.flush();
            }
        });
        let base = format!("http://{addr}");

        let client = plan_http_client().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut access = old.access_token.clone();
        let value = runtime
            .block_on(dashboard_get_with_retry(
                &client,
                &format!("{base}/api/dashboard/v2/usage-status?scope=user"),
                &old,
                &mut access,
                "v2/usage-status",
            ))
            .unwrap();
        assert_eq!(access, successor);
        assert_eq!(value["weeklyIncludedUsage"]["usedCents"], 500);

        let redirect_err = runtime
            .block_on(dashboard_get(
                &client,
                &format!("{base}/redirect"),
                &access,
                "v2/usage-status",
            ))
            .unwrap_err();
        assert!(redirect_err.to_string().contains("302"));

        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests[0].contains(&format!(
            "WorkosCursorSessionToken=user_old%3A%3A{}",
            old.access_token
        )));
        assert!(requests[1].contains(&format!(
            "WorkosCursorSessionToken=user_new%3A%3A{successor}"
        )));
        assert!(requests[1]
            .to_ascii_lowercase()
            .contains("origin: https://cursor.com"));
        assert!(requests[1]
            .to_ascii_lowercase()
            .contains("referer: https://cursor.com/dashboard"));
    }

    #[test]
    fn numeric_weekly_plan_keeps_explicitly_separate_sand_pool() {
        let plan = json!({"isMerged": true, "planInfo": {"includedUsagePeriod": 2}});
        let usage = json!({"planUsage": {"totalPercentUsed": 42.0}});
        let sand = json!({
            "isUnified": false,
            "usagePercent": 18.5,
            "hasNonZeroIncludedLimit": true
        });
        let metrics = map_cursor_metrics_with_status(
            Some(&usage),
            Some(&plan),
            Some(&sand),
            None,
            fixture_now(),
        )
        .unwrap();
        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].label, "Weekly");
        assert_eq!(metrics[0].used_percent, 42.0);
        let parsed = parse_sand_usage(&sand).unwrap().unwrap();
        assert!(!sand_replaces_cursor_tracks(
            &parse_plan_info(Some(&plan)),
            &parsed
        ));
        assert_eq!(parsed.metric.used_percent, 18.5);
    }

    #[test]
    fn numeric_monthly_merged_plan_has_monthly_cadence() {
        let plan = json!({"isMerged": true, "planInfo": {"includedUsagePeriod": 1}});
        let usage = json!({"planUsage": {"totalPercentUsed": 42.0}});
        let metrics =
            map_cursor_metrics_with_status(Some(&usage), Some(&plan), None, None, fixture_now())
                .unwrap();
        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].label, "Monthly");
        assert_eq!(metrics[0].used_percent, 42.0);
        assert_eq!(metrics[0].remaining_percent, 58.0);
        assert!(metrics[0].resets_at.is_none());
    }

    #[test]
    fn weekly_reset_is_unknown_without_included_reset_or_current_status() {
        let plan = json!({"isMerged": true, "planInfo": {"includedUsagePeriod": 2}});
        let usage = json!({
            "billingCycleEnd": "2026-12-31T00:00:00Z",
            "planUsage": {"totalPercentUsed": 42.0}
        });
        let metrics =
            map_cursor_metrics_with_status(Some(&usage), Some(&plan), None, None, fixture_now())
                .unwrap();
        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].label, "Weekly");
        assert_eq!(metrics[0].used_percent, 42.0);
        assert!(metrics[0].resets_at.is_none());
        assert!(should_fetch_usage_status_v2(
            Some(&usage),
            &parse_plan_info(Some(&plan)),
            None,
            fixture_now()
        ));
    }

    #[test]
    fn unavailable_expired_status_cannot_replace_current_zero() {
        let plan = json!({
            "isMerged": true,
            "planInfo": {
                "includedUsagePeriod": 2,
                "includedUsageResetsAt": "2026-12-08T00:00:00Z"
            }
        });
        let usage = json!({"planUsage": {"totalPercentUsed": 0.0}});
        let status = json!({
            "availability": "unavailable",
            "weeklyIncludedUsage": {
                "periodStart": "2026-11-01T00:00:00Z",
                "resetsAt": "2026-11-08T00:00:00Z",
                "usedCents": 50,
                "budgetCents": 100
            }
        });
        let metrics = map_cursor_metrics_with_status(
            Some(&usage),
            Some(&plan),
            None,
            Some(&status),
            fixture_now(),
        )
        .unwrap();
        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].label, "Weekly");
        assert_eq!(metrics[0].used_percent, 0.0);
        assert_eq!(
            metrics[0].resets_at.as_deref(),
            Some("2026-12-08T00:00:00.000Z")
        );
    }

    #[test]
    fn weekly_sand_ownership_distinguishes_explicit_flags_from_legacy_omission() {
        let usage = json!({"planUsage": {"totalPercentUsed": 42.0}});
        for period in [json!(2), json!("INCLUDED_USAGE_PERIOD_WEEKLY")] {
            let plan = json!({"planInfo": {"includedUsagePeriod": period}});
            let plan_info = parse_plan_info(Some(&plan));
            for flag in [Some(true), Some(false), None] {
                let mut sand = json!({"usagePercent": 18.5, "hasNonZeroIncludedLimit": true});
                if let Some(flag) = flag {
                    sand["isUnified"] = json!(flag);
                }
                let parsed = parse_sand_usage(&sand).unwrap().unwrap();
                let unified = flag.unwrap_or(true);
                assert_eq!(sand_belongs_to_cursor(&plan_info, &parsed), unified);
                let metrics = map_cursor_metrics(&usage, Some(&plan), Some(&sand)).unwrap();
                assert_eq!(metrics.len(), 1);
                assert_eq!(metrics[0].used_percent, if unified { 18.5 } else { 42.0 });
            }
        }
    }

    #[test]
    fn monthly_merged_quota_does_not_use_weekly_buckets() {
        let usage = json!({
            "billingCycleEnd": "2026-12-31T00:00:00Z",
            "planUsage": {"totalPercentUsed": 0.0}
        });
        let plan = json!({"isMerged": true, "planInfo": {"includedUsagePeriod": 1}});
        let sand = json!({"isUnified": true, "usagePercent": 18.5});
        let status = current_weekly_status();
        let plan_info = parse_plan_info(Some(&plan));
        assert!(sand_belongs_to_cursor(
            &plan_info,
            &parse_sand_usage(&sand).unwrap().unwrap()
        ));
        for sand in [None, Some(&sand)] {
            assert!(!should_fetch_usage_status_v2(
                Some(&usage),
                &plan_info,
                sand,
                fixture_now()
            ));
            let metrics = map_cursor_metrics_with_status(
                Some(&usage),
                Some(&plan),
                sand,
                Some(&status),
                fixture_now(),
            )
            .unwrap();
            assert_eq!(metrics.len(), 1);
            assert_eq!(metrics[0].label, "Monthly");
            assert_eq!(metrics[0].used_percent, 0.0);
            assert_eq!(
                metrics[0].resets_at.as_deref(),
                Some("2026-12-31T00:00:00.000Z")
            );
        }
    }

    #[test]
    fn unknown_merged_cadence_is_neutral_unless_the_weekly_bucket_supplies_the_quota() {
        let plan = json!({"isMerged": true, "planInfo": {"includedUsagePeriod": 0}});
        let usage = json!({"planUsage": {"totalPercentUsed": 42.0}});
        let status = current_weekly_status();
        let plan_info = parse_plan_info(Some(&plan));
        assert!(!should_fetch_usage_status_v2(
            Some(&usage),
            &plan_info,
            None,
            fixture_now()
        ));
        let metrics = map_cursor_metrics_with_status(
            Some(&usage),
            Some(&plan),
            None,
            Some(&status),
            fixture_now(),
        )
        .unwrap();
        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].label, "Plan");
        assert_eq!(metrics[0].used_percent, 42.0);

        let usage = json!({"planUsage": {"apiPercentUsed": 10.0, "autoPercentUsed": 25.0}});
        assert!(should_fetch_usage_status_v2(
            Some(&usage),
            &plan_info,
            None,
            fixture_now()
        ));
        let metrics = map_cursor_metrics_with_status(
            Some(&usage),
            Some(&plan),
            None,
            Some(&status),
            fixture_now(),
        )
        .unwrap();
        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].label, "Weekly");
        assert_eq!(metrics[0].used_percent, 50.0);
        assert_eq!(
            metrics[0].resets_at.as_deref(),
            Some("2026-12-08T00:00:00.000Z")
        );
    }

    #[test]
    fn missing_merged_aggregate_is_not_replaced_by_legacy_tracks() {
        let usage = json!({"planUsage": {"autoPercentUsed": 20.0, "apiPercentUsed": 40.0}});
        for period in [0, 1, 2] {
            let plan = json!({"isMerged": true, "planInfo": {"includedUsagePeriod": period}});
            assert!(map_cursor_metrics(&usage, Some(&plan), None).is_err());
        }
    }

    #[test]
    fn weekly_tracks_without_current_reset_never_use_a_billing_date() {
        let usage = json!({
            "billingCycleEnd": "2026-12-31T00:00:00Z",
            "planUsage": {"autoPercentUsed": 20.0, "apiPercentUsed": 40.0}
        });
        let plan = json!({
            "planInfo": {
                "includedUsagePeriod": 2,
                "billingCycleEnd": "2026-12-29T00:00:00Z"
            }
        });
        let mut status = current_weekly_status();
        status["weeklyIncludedUsage"]["resetsAt"] = json!("2026-12-01T00:00:00Z");
        let metrics = map_cursor_metrics_with_status(
            Some(&usage),
            Some(&plan),
            None,
            Some(&status),
            fixture_now(),
        )
        .unwrap();
        assert_eq!(metrics.len(), 2);
        assert_eq!(metrics[1].used_percent, 40.0);
        assert!(metrics.iter().all(|metric| metric.resets_at.is_none()));

        let status = current_weekly_status();
        let metrics = map_cursor_metrics_with_status(
            Some(&usage),
            Some(&plan),
            None,
            Some(&status),
            fixture_now(),
        )
        .unwrap();
        assert_eq!(metrics.len(), 2);
        assert_eq!(metrics[1].used_percent, 40.0);
        assert!(metrics
            .iter()
            .all(|metric| { metric.resets_at.as_deref() == Some("2026-12-08T00:00:00.000Z") }));
    }

    #[test]
    fn invalid_weekly_status_windows_leave_current_usage_unchanged() {
        let plan = json!({"isMerged": true, "planInfo": {
            "includedUsagePeriod": 2,
            "includedUsageResetsAt": "2026-12-08T00:00:00Z"
        }});
        for (pointer, bad_value) in [
            ("/availability", json!("unavailable")),
            (
                "/weeklyIncludedUsage/periodStart",
                json!("2026-12-02T00:00:00Z"),
            ),
            (
                "/weeklyIncludedUsage/resetsAt",
                json!("2026-12-07T00:00:00Z"),
            ),
            ("/weeklyIncludedUsage/resetsAt", Value::Null),
        ] {
            let mut status = current_weekly_status();
            *status.pointer_mut(pointer).unwrap() = bad_value;
            for used in [0.0, 42.0] {
                let usage = json!({"planUsage": {"totalPercentUsed": used}});
                let metrics = map_cursor_metrics_with_status(
                    Some(&usage),
                    Some(&plan),
                    None,
                    Some(&status),
                    fixture_now(),
                )
                .unwrap();
                assert_eq!(metrics.len(), 1);
                assert_eq!(metrics[0].used_percent, used, "{status}");
                assert_eq!(
                    metrics[0].resets_at.as_deref(),
                    Some("2026-12-08T00:00:00.000Z")
                );
            }
        }
    }

    #[test]
    fn expired_connect_reset_does_not_accept_a_different_dashboard_window() {
        let plan = json!({
            "isMerged": true,
            "planInfo": {
                "includedUsagePeriod": 2,
                "includedUsageResetsAt": "2026-12-01T00:00:00Z"
            }
        });
        for used in [0.0, 42.0] {
            let usage = json!({"planUsage": {"totalPercentUsed": used}});
            let status = current_weekly_status();
            assert!(!should_fetch_usage_status_v2(
                Some(&usage),
                &parse_plan_info(Some(&plan)),
                None,
                fixture_now(),
            ));
            let metrics = map_cursor_metrics_with_status(
                Some(&usage),
                Some(&plan),
                None,
                Some(&status),
                fixture_now(),
            )
            .unwrap();
            assert_eq!(metrics.len(), 1);
            assert_eq!(metrics[0].used_percent, used);
            assert!(metrics[0].resets_at.is_none());
        }
    }

    #[test]
    fn merged_monthly_uses_plan_wide_amounts_if_total_percent_is_absent() {
        let plan = json!({"isMerged": true, "planInfo": {"includedUsagePeriod": 1}});
        let mut usage = json!({
            "billingCycleEnd": "2026-12-31T00:00:00Z",
            "planUsage": {
                "remaining": 58,
                "limit": 100,
                "autoPercentUsed": 20.0,
                "apiPercentUsed": 65.0
            }
        });
        let metrics = map_cursor_metrics(&usage, Some(&plan), None).unwrap();
        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].label, "Monthly");
        assert_eq!(metrics[0].used_percent, 42.0);
        assert_eq!(metrics[0].remaining_percent, 58.0);
        assert_eq!(
            metrics[0].resets_at.as_deref(),
            Some("2026-12-31T00:00:00.000Z")
        );

        usage["planUsage"]["totalPercentUsed"] = json!(37.0);
        let metrics = map_cursor_metrics(&usage, Some(&plan), None).unwrap();
        assert_eq!(metrics[0].used_percent, 37.0);
    }

    fn current_weekly_status() -> Value {
        json!({
            "availability": "available",
            "weeklyIncludedUsage": {
                "periodStart": "2026-12-01T00:00:00Z",
                "resetsAt": "2026-12-08T00:00:00Z",
                "usedCents": 50,
                "budgetCents": 100
            }
        })
    }

    #[test]
    fn merged_plan_with_non_unified_sand_keeps_grok_bot_separate() {
        let usage = json!({
            "planUsage": { "totalPercentUsed": 42.0 }
        });
        let plan = json!({
            "isMerged": true,
            "planInfo": {
                "planName": "Premium",
                "includedUsagePeriod": "INCLUDED_USAGE_PERIOD_MONTHLY"
            }
        });
        let sand = json!({
            "usagePercent": 18.5,
            "hasNonZeroIncludedLimit": true,
            "isUnified": false
        });
        let plan_info = parse_plan_info(Some(&plan));
        let parsed_sand = parse_sand_usage(&sand).unwrap().unwrap();
        assert!(!sand_replaces_cursor_tracks(&plan_info, &parsed_sand));

        let metrics = map_cursor_metrics_with_status(
            Some(&usage),
            Some(&plan),
            Some(&sand),
            None,
            fixture_now(),
        )
        .unwrap();
        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].label, "Monthly");
        assert_eq!(metrics[0].used_percent, 42.0);
    }

    #[test]
    fn zeroed_merged_period_falls_back_to_nonzero_usage_status() {
        let usage = json!({
            "billingCycleEnd": "2026-12-02T09:45:29.810Z",
            "planUsage": { "totalPercentUsed": 0.0, "autoPercentUsed": 0.0 }
        });
        let plan = json!({
            "isMerged": true,
            "planInfo": {
                "planName": "Plus",
                "includedUsagePeriod": 2,
                "includedUsageResetsAt": "2026-12-02T09:45:29.810Z"
            }
        });
        let status = json!({
            "weeklyIncludedUsage": {
                "usedCents": 500,
                "budgetCents": 1000,
                "resetsAt": "2026-12-02T09:45:29.810Z"
            }
        });

        assert!(should_fetch_usage_status_v2(
            Some(&usage),
            &parse_plan_info(Some(&plan)),
            None,
            fixture_now()
        ));

        let metrics = map_cursor_metrics_with_status(
            Some(&usage),
            Some(&plan),
            None,
            Some(&status),
            fixture_now(),
        )
        .unwrap();
        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].label, "Weekly");
        assert_eq!(metrics[0].used_percent, 50.0);

        let genuinely_zero =
            map_cursor_metrics_with_status(Some(&usage), Some(&plan), None, None, fixture_now())
                .unwrap();
        assert_eq!(genuinely_zero.len(), 1);
        assert_eq!(genuinely_zero[0].label, "Weekly");
        assert_eq!(genuinely_zero[0].used_percent, 0.0);
    }

    #[test]
    fn zeroed_weekly_tracks_fall_back_to_nonzero_usage_status() {
        let usage = json!({
            "planUsage": { "autoPercentUsed": 0.0, "apiPercentUsed": 0.0 }
        });
        let plan = json!({
            "planInfo": {
                "planName": "Plus",
                "includedUsagePeriod": "INCLUDED_USAGE_PERIOD_WEEKLY",
                "includedUsageResetsAt": "2026-12-02T09:45:29.810Z"
            }
        });
        let status = json!({
            "weeklyIncludedUsage": {
                "usedCents": 250,
                "budgetCents": 1000,
                "resetsAt": "2026-12-02T09:45:29.810Z"
            }
        });

        assert!(should_fetch_usage_status_v2(
            Some(&usage),
            &parse_plan_info(Some(&plan)),
            None,
            fixture_now()
        ));

        let metrics = map_cursor_metrics_with_status(
            Some(&usage),
            Some(&plan),
            None,
            Some(&status),
            fixture_now(),
        )
        .unwrap();
        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].label, "Weekly");
        assert_eq!(metrics[0].used_percent, 25.0);
    }
}

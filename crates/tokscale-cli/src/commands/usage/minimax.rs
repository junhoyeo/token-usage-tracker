use anyhow::Result;
use chrono::{TimeZone, Utc};
use serde::Deserialize;

use super::helpers::capitalize;
use super::{UsageMetric, UsageOutput};

const MODEL_CALLS_PER_PROMPT: i64 = 15;
const MINIMAX_GLOBAL_ORIGIN: &str = "https://api.minimax.io";
const MINIMAX_CN_ORIGIN: &str = "https://api.minimaxi.com";
const CODING_PLAN_REMAINS_PATH: &str = "/v1/api/openplatform/coding_plan/remains";
const API_KEY_ENVS: &[&str] = &["MINIMAX_API_KEY", "MINIMAX_API_TOKEN"];
const REGION_ENVS: &[&str] = &["MINIMAX_API_REGION"];

#[derive(Debug, Deserialize)]
struct ApiResponse {
    base_resp: Option<BaseResp>,
    model_remains: Option<Vec<ModelRemains>>,
    data: Option<ApiData>,
    current_subscribe_title: Option<String>,
    plan_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct BaseResp {
    status_code: Option<i64>,
    status_msg: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ApiData {
    model_remains: Option<Vec<ModelRemains>>,
    current_subscribe_title: Option<String>,
    plan_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ModelRemains {
    current_interval_total_count: Option<i64>,
    current_interval_usage_count: Option<i64>,
    current_interval_remaining_count: Option<i64>,
    current_interval_used_count: Option<i64>,
    current_subscribe_title: Option<String>,
    #[allow(dead_code)]
    start_time: Option<i64>,
    end_time: Option<i64>,
    remains_time: Option<i64>,
}

fn read_api_key() -> Result<String> {
    super::helpers::first_non_empty_env(API_KEY_ENVS)
        .ok_or_else(|| anyhow::anyhow!("No MINIMAX_API_KEY or MINIMAX_API_TOKEN set."))
}

fn minimax_origin(region: Option<&str>, env_name: &str) -> Result<&'static str> {
    match super::helpers::parse_api_region(region, env_name)? {
        super::helpers::ApiRegion::Cn => Ok(MINIMAX_CN_ORIGIN),
        super::helpers::ApiRegion::Global => Ok(MINIMAX_GLOBAL_ORIGIN),
    }
}

fn is_auth_error(resp: &ApiResponse) -> bool {
    if let Some(ref base) = resp.base_resp {
        if base.status_code == Some(1004) {
            return true;
        }
        if let Some(ref msg) = base.status_msg {
            let lower = msg.to_lowercase();
            if lower.contains("cookie") || lower.contains("log in") || lower.contains("login") {
                return true;
            }
        }
    }
    false
}

fn is_api_error(resp: &ApiResponse) -> bool {
    if let Some(ref base) = resp.base_resp {
        if base.status_code.unwrap_or(0) != 0 {
            return true;
        }
    }
    false
}

fn normalize_plan_name(raw: &str) -> String {
    let without_prefix = raw
        .trim_start_matches("MiniMax Coding Plan")
        .trim()
        .trim_start_matches(':')
        .trim_start_matches('-')
        .trim();
    if without_prefix.is_empty() {
        capitalize(raw.trim())
    } else {
        capitalize(without_prefix)
    }
}

fn infer_plan(total: i64) -> Option<String> {
    let prompt_limit = if total % MODEL_CALLS_PER_PROMPT == 0 {
        total / MODEL_CALLS_PER_PROMPT
    } else {
        total
    };
    Some(match prompt_limit {
        100 => "Starter".into(),
        300 => "Plus".into(),
        1000 => "Max".into(),
        2000 => "Ultra".into(),
        _ => return None,
    })
}

fn epoch_to_ms(ts: i64) -> i64 {
    if ts.abs() > 10_000_000_000 {
        ts
    } else {
        ts * 1000
    }
}

fn parse_end_time(ts: i64) -> String {
    let ms = epoch_to_ms(ts);
    Utc.timestamp_millis_opt(ms)
        .single()
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_else(|| ts.to_string())
}

async fn fetch_api(client: &reqwest::Client, origin: &str, key: &str) -> Result<ApiResponse> {
    let url = format!("{}{CODING_PLAN_REMAINS_PATH}", origin.trim_end_matches('/'));
    let resp = client
        .get(&url)
        .header("Authorization", format!("Bearer {key}"))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .send()
        .await?;

    let status = resp.status();
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        anyhow::bail!("Session expired. Check your MiniMax API key.");
    }
    if !status.is_success() {
        anyhow::bail!("MiniMax usage request failed (HTTP {status})");
    }
    Ok(resp.json().await?)
}

pub fn has_credentials() -> bool {
    read_api_key().is_ok()
}

async fn fetch_from_origin(
    client: &reqwest::Client,
    origin: &str,
    api_key: &str,
) -> Result<UsageOutput> {
    let resp = fetch_api(client, origin, api_key).await?;

    if is_auth_error(&resp) {
        anyhow::bail!("Session expired. Check your MiniMax API key.");
    }
    if is_api_error(&resp) {
        let msg = resp
            .base_resp
            .as_ref()
            .and_then(|b| b.status_msg.clone())
            .unwrap_or_else(|| "Unknown error".into());
        anyhow::bail!("MiniMax API error: {msg}");
    }

    // model_remains can be top-level or nested under "data"
    let remains = resp
        .model_remains
        .as_ref()
        .or_else(|| resp.data.as_ref().and_then(|d| d.model_remains.as_ref()))
        .map(|v| v.as_slice())
        .unwrap_or(&[]);

    // Pick the first entry with a valid total
    let chosen = remains
        .iter()
        .find(|m| m.current_interval_total_count.unwrap_or(0) > 0);

    let mut metrics = Vec::new();
    let mut plan: Option<String> = resp
        .data
        .as_ref()
        .and_then(|d| d.current_subscribe_title.as_ref().or(d.plan_name.as_ref()))
        .or_else(|| {
            resp.current_subscribe_title
                .as_ref()
                .or(resp.plan_name.as_ref())
        })
        .map(|s| normalize_plan_name(s));

    if let Some(model) = chosen {
        if plan.is_none() {
            plan = model
                .current_subscribe_title
                .as_ref()
                .map(|s| normalize_plan_name(s));
        }

        let total = model.current_interval_total_count.unwrap_or(0);

        // Prefer explicit used_count, then compute from remaining
        let used = model
            .current_interval_used_count
            .map(|u| u.clamp(0, total))
            .unwrap_or_else(|| {
                // Both remaining_count and usage_count represent remaining prompts
                let remaining = model
                    .current_interval_remaining_count
                    .or(model.current_interval_usage_count)
                    .unwrap_or(0);
                (total - remaining).max(0)
            });

        let used_pct = if total > 0 {
            (used as f64 / total as f64 * 100.0).clamp(0.0, 100.0)
        } else {
            0.0
        };

        // Reset time: prefer end_time, fallback to remains_time
        let resets_at = model.end_time.map(parse_end_time).or_else(|| {
            model.remains_time.map(|rt| {
                let ms = if rt > 1_000_000_000 {
                    rt
                } else {
                    rt.saturating_mul(1000)
                };
                let dt = Utc::now() + chrono::Duration::milliseconds(ms);
                dt.to_rfc3339()
            })
        });

        metrics.push(UsageMetric {
            label: "Session".into(),
            used_percent: used_pct,
            remaining_percent: 100.0 - used_pct,
            remaining_label: Some(format!("{}/{} prompts left", total - used, total)),
            resets_at,
        });

        if plan.is_none() {
            plan = infer_plan(total);
        }
    }

    Ok(UsageOutput {
        freshness: None,
        provider: "MiniMax".into(),
        account: None,
        credential_source: None,
        plan,
        email: None,
        metrics,
        reset_credits: None,
        credit_status: None,
        spend_control: None,
    })
}

pub fn fetch() -> Result<UsageOutput> {
    let api_key = read_api_key()?;
    let (region_env, region) = super::helpers::first_non_empty_env_with_name(REGION_ENVS)
        .map(|(name, val)| (name, Some(val)))
        .unwrap_or(("MINIMAX_API_REGION", None));
    let origin = minimax_origin(region.as_deref(), region_env)?;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let client = super::helpers::http_client()?;
        fetch_from_origin(&client, origin, &api_key).await
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::usage::test_server::spawn_server;

    #[test]
    fn minimax_origin_defaults_to_global_maps_cn_aliases_and_rejects_typos() {
        assert_eq!(
            minimax_origin(None, "MINIMAX_API_REGION").unwrap(),
            MINIMAX_GLOBAL_ORIGIN
        );
        assert_eq!(
            minimax_origin(Some("global"), "MINIMAX_API_REGION").unwrap(),
            MINIMAX_GLOBAL_ORIGIN
        );
        assert_eq!(
            minimax_origin(Some("cn"), "MINIMAX_API_REGION").unwrap(),
            MINIMAX_CN_ORIGIN
        );
        assert_eq!(
            minimax_origin(Some(" CN_ZH "), "MINIMAX_API_REGION").unwrap(),
            MINIMAX_CN_ORIGIN
        );
        assert_eq!(
            minimax_origin(Some("cn-zh"), "MINIMAX_API_REGION").unwrap(),
            MINIMAX_CN_ORIGIN
        );
        assert_eq!(
            minimax_origin(Some("china"), "MINIMAX_API_REGION").unwrap(),
            MINIMAX_CN_ORIGIN
        );
        assert_eq!(
            minimax_origin(Some("zh"), "MINIMAX_API_REGION").unwrap(),
            MINIMAX_CN_ORIGIN
        );
        let err = minimax_origin(Some("china-mainland"), "MINIMAX_API_REGION").unwrap_err();
        assert!(err.to_string().contains("MINIMAX_API_REGION"));
    }

    #[test]
    fn fetch_from_origin_sends_bearer_token_and_parses_coding_plan_response() {
        let body = r#"{
            "base_resp": { "status_code": 0, "status_msg": "success" },
            "model_remains": [{
                "current_interval_total_count": 4500,
                "current_interval_usage_count": 3150,
                "end_time": 1781852400000
            }]
        }"#;
        let (origin, seen) = spawn_server(move |_path, _calls| (200, body.to_string()));

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let output = rt
            .block_on(async {
                let client = crate::commands::usage::helpers::http_client().unwrap();
                fetch_from_origin(&client, &origin, "mm-test-key").await
            })
            .expect("minimax usage output");

        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].request,
            "GET /v1/api/openplatform/coding_plan/remains"
        );
        assert_eq!(requests[0].bearer.as_deref(), Some("mm-test-key"));

        assert_eq!(output.provider, "MiniMax");
        assert_eq!(output.plan.as_deref(), Some("Plus"));
        assert_eq!(output.metrics.len(), 1);
        assert_eq!(output.metrics[0].label, "Session");
        assert!((output.metrics[0].used_percent - 30.0).abs() < 1e-6);
        assert_eq!(
            output.metrics[0].remaining_label.as_deref(),
            Some("3150/4500 prompts left")
        );
    }

    #[test]
    fn fetch_from_origin_surfaces_auth_and_api_errors() {
        let (unauth_origin, _) = spawn_server(|_path, _calls| (401, "{}".to_string()));
        let (api_err_origin, _) = spawn_server(|_path, _calls| {
            (
                200,
                r#"{"base_resp":{"status_code":1004,"status_msg":"invalid api key"}}"#.to_string(),
            )
        });
        let (other_api_err_origin, _) = spawn_server(|_path, _calls| {
            (
                200,
                r#"{"base_resp":{"status_code":1001,"status_msg":"rate limit"}}"#.to_string(),
            )
        });
        let (server_err_origin, _) = spawn_server(|_path, _calls| (500, "{}".to_string()));

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let client = crate::commands::usage::helpers::http_client().unwrap();

        let err = rt
            .block_on(fetch_from_origin(&client, &unauth_origin, "bad-key"))
            .unwrap_err();
        assert!(err.to_string().contains("Session expired"));

        let err = rt
            .block_on(fetch_from_origin(&client, &api_err_origin, "bad-key"))
            .unwrap_err();
        assert!(err.to_string().contains("Session expired"));

        let err = rt
            .block_on(fetch_from_origin(&client, &other_api_err_origin, "key"))
            .unwrap_err();
        assert!(err.to_string().contains("rate limit"));

        let err = rt
            .block_on(fetch_from_origin(&client, &server_err_origin, "key"))
            .unwrap_err();
        assert!(err.to_string().contains("500"));
    }
}

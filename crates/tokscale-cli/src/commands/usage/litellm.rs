//! LiteLLM proxy virtual key and team budget card.
//!
//! A LiteLLM proxy meters every request against the virtual key that sent it,
//! and optionally against the key's team. Each can carry a dollar budget that
//! resets on its own schedule. The proxy reports spend in dollars, so these
//! figures never enter token-history aggregation.

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use reqwest::{StatusCode, Url};
use serde::Deserialize;

use super::{
    UsageAccount, UsageFetchDiagnostic, UsageFetchDiagnosticKind, UsageFetchDiagnosticSeverity,
    UsageFetchReport, UsageMetric, UsageOutput,
};

// Keep the SDK variables and their shorter aliases paired. Never infer where
// to send a key from a different variable family or a default address.
const ENV_PAIRS: [(&str, &str); 2] = [
    ("LITELLM_PROXY_API_KEY", "LITELLM_PROXY_API_BASE"),
    ("LITELLM_API_KEY", "LITELLM_API_BASE"),
];

// Deliberately omit Debug so the key cannot reach a log.
struct LiteLLMCredential {
    key: String,
    source: &'static str,
    base_url: Url,
}

#[derive(Deserialize)]
struct KeyInfoResponse {
    info: KeyInfo,
}

#[derive(Deserialize)]
struct KeyInfo {
    key_name: Option<String>,
    key_alias: Option<String>,
    #[serde(flatten)]
    budget: Budget,
    team_id: Option<String>,
    blocked: Option<bool>,
}

#[derive(Deserialize)]
struct TeamInfoResponse {
    team_info: Budget,
}

#[derive(Deserialize)]
struct Budget {
    spend: Option<f64>,
    // Require the field to be present. Only an explicit null means uncapped.
    #[serde(deserialize_with = "Option::deserialize")]
    max_budget: Option<f64>,
    budget_reset_at: Option<String>,
}

fn is_loopback(url: &Url) -> bool {
    match url.host_str() {
        Some("localhost" | "[::1]") => true,
        Some(host) => host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.is_loopback()),
        None => false,
    }
}

/// Accepts the address users already give the SDK or an OpenAI client:
/// a bare origin, a path prefix, or either with `/v1` on the end.
fn parse_base_url(raw: &str) -> Result<Url> {
    let trimmed = raw.trim().trim_end_matches('/');
    let trimmed = trimmed.strip_suffix("/v1").unwrap_or(trimmed);
    let url = Url::parse(trimmed).ok().filter(|url| {
        (url.scheme() == "https" || (url.scheme() == "http" && is_loopback(url)))
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
    });
    url.context("use HTTPS (HTTP only on loopback), without credentials, a query, or a fragment")
}

fn credential() -> Result<Option<LiteLLMCredential>> {
    use super::helpers::first_non_empty_env;

    for (source, base_name) in ENV_PAIRS {
        let Some(key) = first_non_empty_env(&[source]) else {
            continue;
        };
        let raw = first_non_empty_env(&[base_name])
            .with_context(|| format!("Set {base_name} to the LiteLLM proxy for {source}"))?;
        let base_url = parse_base_url(&raw)
            .with_context(|| format!("{base_name} is not a valid proxy address"))?;
        return Ok(Some(LiteLLMCredential {
            key,
            source,
            base_url,
        }));
    }
    Ok(None)
}

pub fn has_credentials() -> bool {
    // An unmatched key or invalid address must reach fetch_report's diagnostic.
    !matches!(credential(), Ok(None))
}

fn endpoint(base_url: &Url, path: &str) -> Url {
    let mut url = base_url.clone();
    let prefix = url.path().trim_end_matches('/').to_string();
    url.set_path(&format!("{prefix}{path}"));
    url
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

/// LiteLLM writes reset times as RFC 3339 with either `Z` or `+00:00`.
fn reset_time(raw: Option<&str>) -> Option<String> {
    let parsed = DateTime::parse_from_rfc3339(raw?.trim()).ok()?;
    Some(parsed.with_timezone(&Utc).to_rfc3339())
}

fn budget_metric(label: &str, budget: &Budget) -> Result<UsageMetric> {
    let (remaining_percent, remaining_label) = match budget.max_budget {
        None => (100.0, "Unlimited".to_string()),
        Some(limit) => {
            let spend = budget
                .spend
                .context("LiteLLM omitted spend for a capped budget")?;
            let remaining = limit - spend;
            // A zero budget blocks every paid request, so it reads as exhausted.
            let percent = if limit > 0.0 {
                (remaining / limit * 100.0).clamp(0.0, 100.0)
            } else {
                0.0
            };
            let label = format!("{}/{}", format_dollars(remaining), format_dollars(limit));
            (percent, label)
        }
    };
    Ok(UsageMetric {
        label: label.to_string(),
        used_percent: 100.0 - remaining_percent,
        remaining_percent,
        remaining_label: Some(remaining_label),
        resets_at: budget
            .max_budget
            .and_then(|_| reset_time(budget.budget_reset_at.as_deref())),
    })
}

fn account(info: &KeyInfo, key: &str) -> Option<UsageAccount> {
    let name = |value: &Option<String>| {
        value
            .as_deref()
            .filter(|value| !value.contains(key) && !value.chars().any(char::is_control))
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let label = name(&info.key_alias);
    let id = name(&info.key_name).or_else(|| label.clone())?;
    Some(UsageAccount {
        id,
        label,
        is_active: true,
    })
}

fn is_rejected(status: StatusCode) -> bool {
    status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN
}

async fn get(
    client: &reqwest::Client,
    url: Url,
    credential: &LiteLLMCredential,
) -> Result<reqwest::Response> {
    client
        .get(url)
        .bearer_auth(&credential.key)
        .header("Accept", "application/json")
        .send()
        .await
        // Do not retain the reqwest error chain: URLs can contain a private
        // base path or a server-supplied team ID.
        .map_err(|_| anyhow::anyhow!("LiteLLM proxy is unreachable"))
}

async fn read_json<T: serde::de::DeserializeOwned>(response: reqwest::Response) -> Result<T> {
    let status = response.status();
    if !status.is_success() {
        anyhow::bail!("LiteLLM request failed (HTTP {status})");
    }
    // Deserialization errors can quote values supplied by the server.
    response
        .json()
        .await
        .map_err(|_| anyhow::anyhow!("LiteLLM returned invalid JSON"))
}

async fn fetch_key(client: &reqwest::Client, credential: &LiteLLMCredential) -> Result<KeyInfo> {
    let response = get(
        client,
        endpoint(&credential.base_url, "/key/info"),
        credential,
    )
    .await?;
    let status = response.status();
    if is_rejected(status) {
        anyhow::bail!(
            "LiteLLM rejected the key from {} (HTTP {status}); update {}",
            credential.source,
            credential.source
        );
    }
    // The proxy keeps budgets on virtual keys only; the master key has no row.
    if status == StatusCode::NOT_FOUND {
        anyhow::bail!(
            "LiteLLM has no budget for the key from {} (HTTP 404); set it to a virtual key, not the proxy's master key",
            credential.source
        );
    }
    read_json::<KeyInfoResponse>(response)
        .await
        .map(|body| body.info)
}

/// Reading a team needs the key to belong to it, and a team can be deleted
/// while its keys live on, so a refused lookup has no budget to show rather
/// than an error.
async fn fetch_team(
    client: &reqwest::Client,
    credential: &LiteLLMCredential,
    team_id: &str,
) -> Result<Option<UsageMetric>> {
    let mut url = endpoint(&credential.base_url, "/team/info");
    url.query_pairs_mut().append_pair("team_id", team_id);
    let response = get(client, url, credential).await?;
    let status = response.status();
    if is_rejected(status) || status == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let team = read_json::<TeamInfoResponse>(response).await?.team_info;
    // An uncapped team only limits rate, which this card does not show.
    if team.max_budget.is_none() {
        return Ok(None);
    }
    budget_metric("Team budget", &team).map(Some)
}

fn proxy_client(builder: reqwest::ClientBuilder, base: &Url) -> Result<reqwest::Client> {
    let builder = if is_loopback(base) {
        builder.no_proxy()
    } else {
        builder
    };
    Ok(builder
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(30))
        .build()?)
}

fn fetch_with(credential: &LiteLLMCredential) -> Result<UsageFetchReport> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let client = proxy_client(tokscale_core::http::client_builder(), &credential.base_url)?;
    let (info, key, team) = runtime.block_on(async {
        let info = fetch_key(&client, credential).await?;
        let key = budget_metric("Key budget", &info.budget)?;
        let team = match info.team_id.as_deref().map(str::trim) {
            Some(team_id) if !team_id.is_empty() => {
                Some(fetch_team(&client, credential, team_id).await)
            }
            _ => None,
        };
        anyhow::Ok((info, key, team))
    })?;

    let account = account(&info, &credential.key);
    let mut metrics = vec![key];
    let mut diagnostics = Vec::new();
    match team {
        Some(Ok(Some(metric))) => metrics.push(metric),
        Some(Err(error)) => diagnostics.push(UsageFetchDiagnostic::with_kind(
            "LiteLLM",
            account.clone(),
            UsageFetchDiagnosticKind::PartialUsage,
            UsageFetchDiagnosticSeverity::Info,
            format!("Team budget is unavailable: {error}"),
        )),
        _ => {}
    }

    Ok(UsageFetchReport {
        outputs: vec![UsageOutput {
            provider: "LiteLLM".to_string(),
            account,
            credential_source: Some(credential.source.to_string()),
            plan: info.blocked.unwrap_or(false).then(|| "Blocked".to_string()),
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
    credential()
        .and_then(|credential| {
            credential
                .context("Set LITELLM_PROXY_API_KEY and LITELLM_PROXY_API_BASE to use LiteLLM.")
        })
        .and_then(|credential| fetch_with(&credential))
        .unwrap_or_else(|error| UsageFetchReport::from_error("LiteLLM", None, error))
}

#[cfg(test)]
mod tests {
    use super::super::test_server::{spawn_raw_server, spawn_server};
    use super::*;

    const TEAM_ID: &str = "2a109fda-264b-4384-b87d";
    const KEY_BODY: &str = r#"{"key":"538f087c","info":{"key_name":"sk-...yYIA","key_alias":"ci-agent","spend":1.25,"max_budget":5.0,"budget_duration":"30d","budget_reset_at":"2027-01-01T00:00:00+00:00","team_id":"2a109fda-264b-4384-b87d","blocked":null,"models":["gpt-4.1-mini"]}}"#;
    const TEAM_BODY: &str = r#"{"team_id":"2a109fda-264b-4384-b87d","team_info":{"team_alias":"platform","spend":12.5,"max_budget":20.0,"budget_duration":"7d","budget_reset_at":"2026-12-28T00:00:00Z"},"keys":[]}"#;

    fn credential_at(url: &str) -> LiteLLMCredential {
        LiteLLMCredential {
            key: "sk-virtual-secret".to_string(),
            source: "LITELLM_PROXY_API_KEY",
            base_url: parse_base_url(url).unwrap(),
        }
    }

    #[test]
    fn reports_key_and_team_budgets() {
        let (url, seen) = spawn_server(|path, _| match path {
            "/key/info" => (200, KEY_BODY.to_string()),
            p if p == format!("/team/info?team_id={TEAM_ID}") => (200, TEAM_BODY.to_string()),
            _ => (404, String::new()),
        });
        let report = fetch_with(&credential_at(&url)).unwrap();

        assert!(report.diagnostics.is_empty());
        let output = &report.outputs[0];
        assert_eq!(output.provider, "LiteLLM");
        assert_eq!(
            output.credential_source.as_deref(),
            Some("LITELLM_PROXY_API_KEY")
        );
        let account = output.account.as_ref().unwrap();
        assert_eq!(account.id, "sk-...yYIA");
        assert_eq!(account.label.as_deref(), Some("ci-agent"));
        assert_eq!(output.plan, None);

        assert_eq!(output.metrics.len(), 2);
        let key = &output.metrics[0];
        assert_eq!(key.label, "Key budget");
        assert_eq!(key.remaining_label.as_deref(), Some("$3.75/$5"));
        assert!((key.remaining_percent - 75.0).abs() < 1e-9);
        assert_eq!(key.resets_at.as_deref(), Some("2027-01-01T00:00:00+00:00"));
        let team = &output.metrics[1];
        assert_eq!(team.label, "Team budget");
        assert_eq!(team.remaining_label.as_deref(), Some("$7.50/$20"));
        assert_eq!(team.resets_at.as_deref(), Some("2026-12-28T00:00:00+00:00"));

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].request, "GET /key/info");
        assert!(seen
            .iter()
            .all(|request| request.bearer.as_deref() == Some("sk-virtual-secret")));
    }

    #[test]
    fn key_without_team_makes_one_request() {
        let (url, seen) = spawn_server(|_, _| {
            (
                200,
                r#"{"info":{"key_alias":"solo","max_budget":null,"team_id":null}}"#.to_string(),
            )
        });
        let report = fetch_with(&credential_at(&url)).unwrap();
        let output = &report.outputs[0];
        assert_eq!(output.metrics.len(), 1);
        assert_eq!(
            output.metrics[0].remaining_label.as_deref(),
            Some("Unlimited")
        );
        assert_eq!(output.metrics[0].resets_at, None);
        // With no key_name the alias doubles as the account id.
        assert_eq!(output.account.as_ref().unwrap().id, "solo");
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn team_without_budget_or_access_adds_no_metric() {
        for (status, body) in [
            (
                200,
                r#"{"team_info":{"spend":3.0,"max_budget":null}}"#.to_string(),
            ),
            (401, String::new()),
            (404, String::new()),
        ] {
            let (url, _) = spawn_server(move |path, _| match path {
                "/key/info" => (200, KEY_BODY.to_string()),
                _ => (status, body.clone()),
            });
            let report = fetch_with(&credential_at(&url)).unwrap();
            assert_eq!(report.outputs[0].metrics.len(), 1, "team status {status}");
            assert!(report.diagnostics.is_empty(), "team status {status}");
        }
    }

    #[test]
    fn failed_team_request_keeps_the_key_budget_and_is_reported() {
        let (url, _) = spawn_server(|path, _| match path {
            "/key/info" => (200, KEY_BODY.to_string()),
            _ => (500, String::new()),
        });
        let report = fetch_with(&credential_at(&url)).unwrap();
        assert_eq!(report.outputs[0].metrics.len(), 1);
        let diagnostic = &report.diagnostics[0];
        assert_eq!(diagnostic.kind, UsageFetchDiagnosticKind::PartialUsage);
        assert!(
            diagnostic.message.contains("HTTP 500"),
            "{}",
            diagnostic.message
        );
    }

    #[test]
    fn master_key_gets_an_actionable_message() {
        let (url, _) = spawn_server(|_, _| {
            (
                404,
                r#"{"error":{"message":"Key not found in database"}}"#.to_string(),
            )
        });
        let message = fetch_with(&credential_at(&url)).unwrap_err().to_string();
        assert!(message.contains("HTTP 404"), "{message}");
        assert!(message.contains("virtual key"), "{message}");
        assert!(!message.contains("secret"), "{message}");
    }

    #[test]
    fn rejected_key_names_its_source_without_the_key() {
        let (url, _) = spawn_server(|_, _| (401, String::new()));
        let message = fetch_with(&credential_at(&url)).unwrap_err().to_string();
        assert!(message.contains("LITELLM_PROXY_API_KEY"), "{message}");
        assert!(message.contains("HTTP 401"), "{message}");
        assert!(!message.contains("secret"), "{message}");
    }

    #[test]
    fn malformed_key_response_does_not_quote_response_values() {
        let (url, _) =
            spawn_server(|_, _| (200, r#"{"info":{"spend":"sk-virtual-secret"}}"#.to_string()));
        let message = fetch_with(&credential_at(&url)).unwrap_err().to_string();
        assert!(message.contains("invalid JSON"), "{message}");
        assert!(!message.contains("sk-virtual-secret"), "{message}");
    }

    #[test]
    fn transport_errors_omit_the_url_and_team_query() {
        let url = spawn_raw_server(|path| {
            if path == "/private-path/key/info" {
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{KEY_BODY}",
                    KEY_BODY.len()
                )
                .into_bytes()
            } else {
                Vec::new()
            }
        });
        let report = fetch_with(&credential_at(&format!("{url}/private-path"))).unwrap();
        let message = &report.diagnostics[0].message;
        assert!(message.contains("unreachable"), "{message}");
        assert!(!message.contains("private-path"), "{message}");
        assert!(!message.contains(TEAM_ID), "{message}");
        assert!(!message.contains(&url), "{message}");
    }

    #[tokio::test]
    async fn loopback_bypasses_a_configured_proxy() {
        let (proxy, intercepted) = spawn_server(|_, _| (403, String::new()));
        let (url, seen) = spawn_server(|_, _| (200, KEY_BODY.to_string()));
        let credential = credential_at(&url);
        let builder =
            tokscale_core::http::client_builder().proxy(reqwest::Proxy::all(proxy).unwrap());
        let client = proxy_client(builder, &credential.base_url).unwrap();
        fetch_key(&client, &credential).await.unwrap();
        assert!(intercepted.lock().unwrap().is_empty());
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn refuses_redirects() {
        let (target, seen) = spawn_server(|_, _| (200, KEY_BODY.to_string()));
        let url = spawn_raw_server(move |_| {
            format!(
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: {target}\r\nContent-Length: 0\r\n\r\n"
            )
            .into_bytes()
        });
        let message = fetch_with(&credential_at(&url)).unwrap_err().to_string();
        assert!(message.contains("HTTP 307"), "{message}");
        assert!(seen.lock().unwrap().is_empty());
    }

    #[test]
    fn drops_echoed_keys_and_terminal_controls_before_building_the_account() {
        for (name, alias) in [
            ("name: sk-virtual-secret", "\x1b[31mred"),
            ("bad\nname", "Bearer sk-virtual-secret"),
        ] {
            let info: KeyInfo = serde_json::from_value(serde_json::json!({
                "key_name": name, "key_alias": alias, "max_budget": null
            }))
            .unwrap();
            assert!(account(&info, "sk-virtual-secret").is_none());
        }
    }

    #[test]
    fn incomplete_key_budget_is_not_unlimited_or_full() {
        for body in [r#"{"info":{}}"#, r#"{"info":{"max_budget":20}}"#] {
            let (url, _) = spawn_server(move |_, _| (200, body.to_string()));
            assert!(fetch_with(&credential_at(&url)).is_err());
        }
    }

    #[test]
    fn missing_team_spend_preserves_only_the_key_budget() {
        let (url, _) = spawn_server(|path, _| match path {
            "/key/info" => (200, KEY_BODY.to_string()),
            _ => (200, r#"{"team_info":{"max_budget":20}}"#.to_string()),
        });
        let report = fetch_with(&credential_at(&url)).unwrap();
        assert_eq!(report.outputs[0].metrics.len(), 1);
        assert_eq!(report.outputs[0].metrics[0].label, "Key budget");
        assert_eq!(
            report.diagnostics[0].kind,
            UsageFetchDiagnosticKind::PartialUsage
        );
    }

    #[test]
    fn proxy_under_a_path_prefix_keeps_it() {
        let (url, seen) = spawn_server(|path, _| match path {
            "/litellm/key/info" => (
                200,
                r#"{"info":{"spend":0,"max_budget":1,"team_id":null}}"#.to_string(),
            ),
            _ => (404, String::new()),
        });
        let report = fetch_with(&credential_at(&format!("{url}/litellm/v1/"))).unwrap();
        assert_eq!(
            report.outputs[0].metrics[0].remaining_label.as_deref(),
            Some("$1/$1")
        );
        assert_eq!(seen.lock().unwrap()[0].request, "GET /litellm/key/info");
    }

    #[test]
    fn base_url_accepts_common_forms_and_rejects_unsafe_ones() {
        for (raw, expected) in [
            ("http://127.0.0.1:4000", "http://127.0.0.1:4000/"),
            ("http://[::1]:4000", "http://[::1]:4000/"),
            ("http://localhost:4000", "http://localhost:4000/"),
            ("http://localhost:4000/", "http://localhost:4000/"),
            ("https://llm.example.com/v1", "https://llm.example.com/"),
            ("https://llm.example.com/v1/", "https://llm.example.com/"),
            ("https://example.com/proxy", "https://example.com/proxy"),
        ] {
            assert_eq!(parse_base_url(raw).unwrap().as_str(), expected, "{raw}");
        }
        for raw in [
            "localhost:4000",
            "http://llm.example.com",
            "http://localhost.example.com",
            "http://192.168.1.2",
            "ftp://llm.example.com",
            "https://user:pass@llm.example.com",
            "https://llm.example.com/?key=1",
            "",
        ] {
            assert!(parse_base_url(raw).is_err(), "{raw}");
        }
    }

    #[test]
    fn budget_metric_handles_zero_overspent_and_reset_formats() {
        let metric = |spend, max_budget, reset: Option<&str>| {
            let budget = Budget {
                spend: Some(spend),
                max_budget,
                budget_reset_at: reset.map(str::to_string),
            };
            budget_metric("Key budget", &budget).unwrap()
        };
        let zero = metric(0.0, Some(0.0), None);
        assert_eq!(zero.remaining_label.as_deref(), Some("$0/$0"));
        assert_eq!(zero.remaining_percent, 0.0);

        let overspent = metric(10.25, Some(10.0), None);
        assert_eq!(overspent.remaining_label.as_deref(), Some("$-0.25/$10"));
        assert_eq!(overspent.used_percent, 100.0);

        let reset = metric(1.0, Some(2.0), Some("2026-12-28T00:00:00Z"));
        assert_eq!(
            reset.resets_at.as_deref(),
            Some("2026-12-28T00:00:00+00:00")
        );
        let garbage = metric(1.0, Some(2.0), Some("next week"));
        assert_eq!(garbage.resets_at, None);
        // Without a budget there is nothing to reset.
        let unlimited = metric(1.0, None, Some("2026-12-28T00:00:00Z"));
        assert_eq!(unlimited.resets_at, None);
    }

    #[test]
    fn blocked_key_is_shown_as_the_plan() {
        let (url, _) = spawn_server(|_, _| {
            (
                200,
                r#"{"info":{"spend":0,"max_budget":1,"blocked":true}}"#.to_string(),
            )
        });
        let report = fetch_with(&credential_at(&url)).unwrap();
        assert_eq!(report.outputs[0].plan.as_deref(), Some("Blocked"));
        assert!(report.outputs[0].account.is_none());
    }

    struct EnvVarGuard {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, value: Option<&str>) -> Self {
            let previous = std::env::var_os(key);
            unsafe {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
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
    fn credential_requires_the_selected_keys_own_base() {
        let _vars: Vec<_> = ENV_PAIRS
            .into_iter()
            .flat_map(|(key, base)| [key, base])
            .map(|name| EnvVarGuard::set(name, None))
            .collect();
        assert!(!has_credentials());
        assert!(credential().unwrap().is_none());

        let _short = EnvVarGuard::set("LITELLM_API_KEY", Some(" sk-short "));
        assert!(has_credentials());
        assert!(credential().is_err());
        {
            let _mixed = EnvVarGuard::set("LITELLM_PROXY_API_BASE", Some("http://localhost:4000"));
            assert!(credential().is_err());
        }
        let _short_base = EnvVarGuard::set("LITELLM_API_BASE", Some("http://localhost:4000"));
        let short = credential().unwrap().unwrap();
        assert_eq!(short.key, "sk-short");
        assert_eq!(short.source, "LITELLM_API_KEY");
        assert_eq!(short.base_url.as_str(), "http://localhost:4000/");

        let _sdk = EnvVarGuard::set("LITELLM_PROXY_API_KEY", Some("sk-sdk"));
        assert!(credential().is_err());
        let _base = EnvVarGuard::set("LITELLM_PROXY_API_BASE", Some("https://llm.example.com/v1"));
        let sdk = credential().unwrap().unwrap();
        assert_eq!(sdk.key, "sk-sdk");
        assert_eq!(sdk.source, "LITELLM_PROXY_API_KEY");
        assert_eq!(sdk.base_url.as_str(), "https://llm.example.com/");
    }

    #[test]
    #[serial_test::serial]
    fn invalid_address_is_reported_without_the_key() {
        let _key = EnvVarGuard::set("LITELLM_PROXY_API_KEY", Some("sk-virtual-secret"));
        let _base = EnvVarGuard::set("LITELLM_PROXY_API_BASE", Some("localhost:4000"));
        assert!(has_credentials());
        let report = fetch_report();
        assert!(report.outputs.is_empty());
        let message = &report.diagnostics[0].message;
        assert!(message.contains("LITELLM_PROXY_API_BASE"), "{message}");
        assert!(!message.contains("sk-virtual-secret"), "{message}");
    }
}

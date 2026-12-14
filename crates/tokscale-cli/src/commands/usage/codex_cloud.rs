use anyhow::{bail, ensure, Context, Result};
use prost::Message;
use serde::Deserialize;
use std::collections::{BTreeMap, HashSet};
use std::time::Duration;
use tokscale_core::{bucket_tz::BucketTimezone, CodexCloudUsage, ReportOptions, TokenBreakdown};
use tonic::transport::{ClientTlsConfig, Endpoint};
use uuid::Uuid;

const CLOUD: &str = "https://codex-cloud-backend.chatgpt.com";
const LIST: &str = "/oaiproto.codex_app_server_backend.ThreadService/ListThreads";
const USAGE: &str = "https://chatgpt.com/backend-api/wham/usage/thread_usage/query";
const TIMEOUT: Duration = Duration::from_secs(20);

// Wire subset of openai/codex codex-rs/cloud-client/src/{discovery,activation_wire}.rs.
// Leave names, previews, workspace paths and read state undecoded.
#[derive(Message)]
struct Query {
    #[prost(string, optional, tag = "1")]
    cursor: Option<String>,
    #[prost(uint32, tag = "2")]
    limit: u32,
    #[prost(bool, optional, tag = "5")]
    archived: Option<bool>,
}
#[derive(Message)]
struct Page {
    #[prost(message, optional, tag = "1")]
    data: Option<Threads>,
    #[prost(string, optional, tag = "2")]
    next: Option<String>,
}
#[derive(Message)]
struct Threads {
    #[prost(message, repeated, tag = "1")]
    values: Vec<Thread>,
}
#[derive(Message)]
struct Thread {
    #[prost(int64, tag = "5")]
    created: i64,
    #[prost(string, tag = "14")]
    id: String,
    #[prost(int64, tag = "32")]
    updated: i64,
}

#[derive(Deserialize)]
struct Response {
    threads: Vec<Usage>,
}
#[derive(Deserialize)]
struct Usage {
    thread_id: Uuid,
    estimated_usage_credits_micros: Option<i64>,
    groups: Option<Vec<Group>>,
}
#[derive(Deserialize)]
struct Group {
    model: Option<String>,
    input_tokens: Option<u64>,
    net_new_input_tokens: Option<u64>,
    cached_input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    total_tokens: Option<u64>,
}

impl Group {
    fn counts(&self) -> Option<TokenBreakdown> {
        let cached = self.cached_input_tokens?;
        let output = self.output_tokens?;
        let input = self
            .input_tokens
            .or_else(|| self.net_new_input_tokens?.checked_add(cached))?;
        let new = input.checked_sub(cached)?;
        let total = input.checked_add(output)?;
        if self.net_new_input_tokens.is_some_and(|n| n != new)
            || self.total_tokens.is_some_and(|n| n != total)
            || total == 0
            || total > i64::MAX as u64
        {
            return None;
        }
        Some(TokenBreakdown {
            input: new as i64,
            cache_read: cached as i64,
            output: output as i64,
            ..Default::default()
        })
    }
}

type Inventory = BTreeMap<Uuid, (i64, i64)>;

async fn inventory(token: &str, account: &str) -> Result<Inventory> {
    let channel = Endpoint::from_static(CLOUD)
        .tls_config(ClientTlsConfig::new().with_webpki_roots())?
        .connect_timeout(TIMEOUT)
        .timeout(TIMEOUT)
        .connect()
        .await
        .context("Could not connect to Codex Cloud")?;
    let mut client = tonic::client::Grpc::new(channel);
    let mut threads = Inventory::new();
    for archived in [false, true] {
        let mut cursor = None;
        let mut seen = HashSet::new();
        loop {
            let mut req = tonic::Request::new(Query {
                cursor,
                limit: 100,
                archived: Some(archived),
            });
            for (key, value) in [
                ("authorization", format!("Bearer {token}")),
                ("chatgpt-account-id", account.to_owned()),
            ] {
                let mut header = tonic::metadata::MetadataValue::try_from(value.as_str())?;
                header.set_sensitive(true);
                req.metadata_mut().insert(key, header);
            }
            client.ready().await.context("Codex Cloud unavailable")?;
            let page: Page = client
                .unary(req, LIST.parse()?, tonic_prost::ProstCodec::default())
                .await
                .map_err(|e| anyhow::anyhow!("Codex Cloud listing failed ({})", e.code()))?
                .into_inner();
            for row in page.data.context("Missing Codex Cloud thread list")?.values {
                let id = Uuid::parse_str(&row.id).context("Invalid Codex Cloud thread ID")?;
                let times = (row.created, row.updated);
                ensure!(
                    threads.insert(id, times).is_none_or(|prev| prev == times),
                    "Codex Cloud thread changed during listing"
                );
            }
            let Some(next) = page.next else { break };
            ensure!(
                !next.is_empty() && seen.len() < 1000 && seen.insert(next.clone()),
                "Invalid Codex Cloud pagination"
            );
            cursor = Some(next);
        }
    }
    Ok(threads)
}

fn eligible(times: (i64, i64), tz: &BucketTimezone, options: &ReportOptions) -> Option<i64> {
    let (start, end) = times;
    if start <= 0 || start > end || end > chrono::Utc::now().timestamp() {
        return None;
    }
    let ms = start.checked_mul(1000)?;
    let day = tz.day_key(ms);
    if day != tz.day_key(end.checked_mul(1000)?)
        || day >= tz.today().to_string()
        || options.since.as_ref().is_some_and(|since| &day < since)
        || options.until.as_ref().is_some_and(|until| &day > until)
        || options
            .year
            .as_ref()
            .is_some_and(|year| !day.starts_with(year))
    {
        return None;
    }
    Some(ms)
}

pub(crate) async fn fetch(options: &ReportOptions) -> Result<Vec<CodexCloudUsage>> {
    let (token, account) = super::codex::cloud_credentials()?;
    let tz = BucketTimezone::from_scanner_settings(&options.scanner_settings);
    let threads = inventory(&token, &account).await?;
    let dated: BTreeMap<_, _> = threads
        .iter()
        .filter_map(|(&id, &times)| Some((id, eligible(times, &tz, options)?)))
        .collect();
    println!(
        "  Codex Cloud listed {} threads, {} eligible by date",
        threads.len(),
        dated.len()
    );
    ensure!(
        !dated.is_empty(),
        "No past single-day Codex Cloud threads in range"
    );
    let client = tokscale_core::http::client_builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(TIMEOUT)
        .build()?;
    let mut result = Vec::new();
    for ids in dated.keys().copied().collect::<Vec<_>>().chunks(100) {
        let mut response = client
            .post(USAGE)
            .bearer_auth(&token)
            .header("ChatGPT-Account-Id", &account)
            .json(&serde_json::json!({"thread_ids":ids}))
            .send()
            .await?;
        if response.status() == reqwest::StatusCode::FORBIDDEN {
            bail!("Codex denied per-thread usage for this workspace (HTTP 403). Consumer credits and quota percentages cannot be converted to tokens.");
        }
        ensure!(
            response.status().is_success(),
            "Codex Cloud thread usage unavailable (HTTP {})",
            response.status()
        );
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            ensure!(
                bytes.len() + chunk.len() <= 4 * 1024 * 1024,
                "Codex Cloud usage response too large"
            );
            bytes.extend_from_slice(&chunk);
        }
        let response: Response = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("Invalid Codex Cloud usage response"))?;
        result.extend(usage_rows(response, ids, &dated)?);
    }
    if result.is_empty() {
        bail!("Codex returned no usable per-thread token counts for the active workspace");
    }
    // A resumed thread can now span several days. Never assign its new lifetime total to the old day.
    let after = inventory(&token, &account).await?;
    result.retain(|row| {
        Uuid::parse_str(&row.thread_id).is_ok_and(|id| threads.get(&id) == after.get(&id))
    });
    ensure!(
        !result.is_empty(),
        "Codex Cloud threads changed during sync"
    );
    Ok(result)
}

fn usage_rows(
    response: Response,
    ids: &[Uuid],
    dated: &BTreeMap<Uuid, i64>,
) -> Result<Vec<CodexCloudUsage>> {
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    for row in response.threads {
        let id = row.thread_id;
        ensure!(
            ids.contains(&id) && seen.insert(id),
            "Unexpected or duplicate Codex Cloud usage ID"
        );
        // Codex marks unavailable estimates with a null amount. Zero is a valid estimate.
        if row.estimated_usage_credits_micros.is_none() {
            continue;
        }
        let timestamp = *dated.get(&id).context("Missing Codex Cloud thread date")?;
        for group in row.groups.unwrap_or_default() {
            let Some(tokens) = group.counts() else {
                continue;
            };
            let Some(model) = group.model.filter(|s| !s.trim().is_empty()) else {
                continue;
            };
            result.push(CodexCloudUsage {
                thread_id: id.to_string(),
                timestamp,
                model,
                tokens,
            });
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn codex_cloud_wire_preserves_dates_and_cursor() {
        let mut thread = vec![0x28, 1, 0x72, 36];
        thread.extend_from_slice(Uuid::nil().to_string().as_bytes());
        thread.extend_from_slice(&[0x80, 2, 2]);
        let mut bytes = vec![10, thread.len() as u8 + 2, 10, thread.len() as u8];
        bytes.extend_from_slice(&thread);
        bytes.extend_from_slice(&[18, 1, b'x']);
        let page = Page::decode(bytes.as_slice()).unwrap();
        let row = page.data.unwrap().values.pop().unwrap();
        assert_eq!(row.id, Uuid::nil().to_string());
        assert_eq!((row.created, row.updated), (1, 2));
        assert_eq!(page.next.as_deref(), Some("x"));
    }

    #[test]
    fn codex_cloud_requires_one_past_day_in_the_report_zone() {
        let tz = BucketTimezone::from_pinned_name(Some("Asia/Kuala_Lumpur"));
        let start = chrono::DateTime::parse_from_rfc3339("2025-05-01T15:59:59Z")
            .unwrap()
            .timestamp();
        let mut options = ReportOptions::default();
        assert_eq!(eligible((start, start), &tz, &options), Some(start * 1000));
        assert!(eligible((start, start + 1), &tz, &options).is_none());
        assert!(eligible((start, start - 1), &tz, &options).is_none());
        let now = chrono::Utc::now().timestamp();
        assert!(eligible((now, now), &tz, &options).is_none());
        options.until = Some("2025-05-01".into());
        assert!(eligible((start + 1, start + 2), &tz, &options).is_none());
    }

    #[test]
    fn codex_cloud_rejects_missing_or_inconsistent_counts() {
        let mut group: Group = serde_json::from_value(
            json!({"input_tokens":100,"output_tokens":40,"total_tokens":140}),
        )
        .unwrap();
        assert!(group.counts().is_none());
        group.cached_input_tokens = Some(101);
        assert!(group.counts().is_none());
        group.cached_input_tokens = Some(20);
        group.net_new_input_tokens = Some(81);
        assert!(group.counts().is_none());
        group.net_new_input_tokens = Some(80);
        group.input_tokens = None;
        assert_eq!(group.counts().unwrap().input, 80);
        group.total_tokens = Some(141);
        assert!(group.counts().is_none());
        group.total_tokens = None;
        group.output_tokens = Some(u64::MAX);
        assert!(group.counts().is_none());
    }

    #[test]
    fn codex_cloud_matches_requested_ids_and_excludes_unavailable_estimates() {
        let id = Uuid::new_v4();
        let dated = BTreeMap::from([(id, 1000)]);
        let row = json!({"thread_id":id,"estimated_usage_credits_micros":0,"groups":[
            {"model":"gpt-6.3-astra","input_tokens":100,"net_new_input_tokens":80,"cached_input_tokens":20,"output_tokens":40,"total_tokens":140},
            {"model":"other","weekly_limit_percent":2.0}
        ]});
        let decode =
            |rows: serde_json::Value| serde_json::from_value(json!({"threads":rows})).unwrap();
        let rows = usage_rows(decode(json!([row])), &[id], &dated).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].tokens.total(), 140);
        assert_eq!(rows[0].tokens.cache_read, 20);
        assert_eq!(rows[0].model, "gpt-6.3-astra");
        assert!(usage_rows(decode(json!([row, row])), &[id], &dated).is_err());
        assert!(usage_rows(decode(json!([row])), &[Uuid::new_v4()], &dated).is_err());
        let mut unavailable = row;
        unavailable["estimated_usage_credits_micros"] = serde_json::Value::Null;
        assert!(usage_rows(decode(json!([unavailable])), &[id], &dated)
            .unwrap()
            .is_empty());
    }
}

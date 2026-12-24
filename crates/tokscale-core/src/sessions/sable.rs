//! Sable usage log parser.
//!
//! [Sable](https://github.com/atrx07/Sable-AI) is an agentic coding CLI. It
//! appends one counts-only JSON record per model turn to
//! `~/.sable/usage.jsonl` (`$SABLE_HOME/usage.jsonl` when `SABLE_HOME` is
//! set): schema version, timestamp, event/session ids, a workspace hash, the
//! provider and model that served the turn, per-turn token counts, and the
//! turn latency. The log carries no prompt or response content.
//!
//! # Token Semantics
//!
//! Sable records each provider's counts as that provider reported them, and
//! providers disagree about what the buckets include. Tokscale's buckets are
//! exclusive (the total is their sum), so rows are normalized per provider:
//!
//! - **Cache:** Anthropic's `input_tokens` excludes the cache buckets, so its
//!   rows map directly. Every other provider Sable supports reports a
//!   cache-inclusive `input_tokens`, so the cache-read share is split out of
//!   input instead of counted twice.
//! - **Reasoning:** Vertex reports reasoning outside `output_tokens` (the
//!   total is input + output + reasoning), while Groq/OpenAI-style providers
//!   include reasoning inside `output_tokens`. Rather than hard-coding which
//!   shape each provider uses, the buckets are reconciled against the
//!   recorded `total_tokens`: when the exclusive buckets sum past the total,
//!   the excess comes out of output, which preserves both the total and the
//!   reasoning split in either shape.
//! - **Cost:** the log records no cost, so rows leave the parser unpriced and
//!   Tokscale's pricing pass estimates them from the token counts.
//!
//! Rows are deduplicated by `event_id`, both within the file and across
//! copies of the log, since the append-only file is easy to duplicate when
//! syncing a home directory between machines.

use super::utils::{lossy_lines, parse_timestamp_str};
use super::{BillingIdentityOrigin, SharedStr, UnifiedMessage};
use crate::TokenBreakdown;
use serde::Deserialize;
use std::collections::HashSet;
use std::io::BufReader;
use std::path::Path;

#[derive(Debug, Deserialize)]
struct SableUsageRecord {
    #[serde(default)]
    schema_version: Option<i64>,
    timestamp: String,
    #[serde(default)]
    event_id: Option<String>,
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    workspace_hash: Option<String>,
    #[serde(default)]
    provider: String,
    model: String,
    #[serde(default)]
    usage: SableTokenUsage,
    #[serde(default)]
    latency_ms: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
struct SableTokenUsage {
    #[serde(default)]
    input_tokens: i64,
    #[serde(default)]
    output_tokens: i64,
    #[serde(default)]
    total_tokens: i64,
    #[serde(default)]
    cache_read_tokens: i64,
    #[serde(default)]
    cache_write_tokens: i64,
    #[serde(default)]
    reasoning_tokens: i64,
}

/// Normalize one record's provider-reported counts into exclusive buckets.
///
/// See the module docs for the two provider accounting shapes this reconciles.
fn normalize_tokens(provider: &str, usage: &SableTokenUsage) -> TokenBreakdown {
    let cache_read = usage.cache_read_tokens.max(0);
    let cache_write = usage.cache_write_tokens.max(0);
    let reasoning = usage.reasoning_tokens.max(0);
    let reported_input = usage.input_tokens.max(0);
    let mut output = usage.output_tokens.max(0);

    // Anthropic reports input exclusive of cache; other providers include
    // the cache-read share in input, so split it out (clamped at zero for
    // rows whose cache count somehow exceeds the reported input).
    let input = if provider.eq_ignore_ascii_case("anthropic") {
        reported_input
    } else {
        reported_input.saturating_sub(cache_read.min(reported_input))
    };

    // Reconcile against the recorded total: providers that fold reasoning
    // into output make the exclusive buckets overshoot by the reasoning
    // share, and output is the bucket that share was double-counted in.
    let total = usage.total_tokens.max(0);
    if total > 0 {
        let bucket_sum = input
            .saturating_add(output)
            .saturating_add(cache_read)
            .saturating_add(cache_write)
            .saturating_add(reasoning);
        if bucket_sum > total {
            // A bad total cannot imply more overlap than either bucket contains.
            output -= (bucket_sum - total).min(output).min(reasoning);
        }
    }

    TokenBreakdown {
        input,
        output,
        cache_read,
        cache_write,
        cache_write_1h: 0,
        reasoning,
    }
}

/// Parse Sable's append-only `usage.jsonl`.
///
/// Malformed rows, rows from a newer schema version than this parser knows,
/// rows without a usable timestamp or model, rows stating no usage, and
/// repeated `event_id`s are skipped defensively rather than failing the file.
pub fn parse_sable_file(path: &Path) -> Vec<UnifiedMessage> {
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };

    let mut seen_event_ids = HashSet::new();
    lossy_lines(BufReader::new(file))
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() {
                return None;
            }
            let record: SableUsageRecord = serde_json::from_str(line).ok()?;

            // A missing version predates versioning and matches version 1's
            // shape; a newer version may have changed bucket semantics, so
            // its rows wait for a parser that knows them.
            if record.schema_version.is_some_and(|version| version > 1) {
                return None;
            }
            let timestamp = parse_timestamp_str(record.timestamp.trim())?;
            if timestamp <= 0 {
                return None;
            }
            let model = record.model.trim();
            if model.is_empty() {
                return None;
            }
            let provider = record.provider.trim();

            let tokens = normalize_tokens(provider, &record.usage);
            if tokens.total() == 0 {
                return None;
            }

            let event_id = record
                .event_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty());
            if let Some(event_id) = event_id {
                if !seen_event_ids.insert(event_id.to_string()) {
                    return None;
                }
            }
            let dedup_key = event_id.map(|event_id| format!("sable:{event_id}"));

            let session_id = record.session_id.trim();
            let session_id = if session_id.is_empty() {
                "sable-usage"
            } else {
                session_id
            };

            let mut message = UnifiedMessage::new_with_dedup(
                "sable", model, provider, session_id, timestamp, tokens, 0.0, dedup_key,
            )
            .with_billing(
                (!provider.is_empty()).then_some(provider),
                BillingIdentityOrigin::ExplicitRecord,
            );
            message.workspace_key = record
                .workspace_hash
                .as_deref()
                .map(str::trim)
                .filter(|hash| !hash.is_empty())
                .map(SharedStr::from);
            message.duration_ms = record.latency_ms.filter(|latency| *latency > 0);

            Some(message)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::TempDir;

    fn write_temp_log(contents: &str) -> (TempDir, std::path::PathBuf) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("usage.jsonl");
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(contents.as_bytes()).unwrap();
        file.flush().unwrap();
        (dir, path)
    }

    fn record(provider: &str, model: &str, usage: &str) -> String {
        format!(
            r#"{{"schema_version":1,"timestamp":"2026-12-22T14:20:00+00:00","event_id":"evt-{provider}","session_id":"sess-1","workspace_hash":"abc123","provider":"{provider}","model":"{model}","purpose":"main_reasoning","usage":{usage},"latency_ms":1234}}"#
        )
    }

    #[test]
    fn parses_vertex_row_and_splits_cache_inclusive_input() {
        // Cache-inclusive input: 12345 reported with 10000 cached leaves 2345
        // uncached; reasoning sits outside output, so the exclusive buckets
        // already sum to the recorded total.
        let row = record(
            "google-vertex",
            "gemini-3.1-pro-preview",
            r#"{"input_tokens":12345,"output_tokens":678,"total_tokens":13344,"cache_read_tokens":10000,"cache_write_tokens":0,"reasoning_tokens":321}"#,
        );
        let (_dir, path) = write_temp_log(&row);
        let messages = parse_sable_file(&path);
        assert_eq!(messages.len(), 1);

        let message = &messages[0];
        assert_eq!(message.client, "sable");
        assert_eq!(message.model_id, "gemini-3.1-pro-preview");
        assert_eq!(message.provider_id, "google-vertex");
        assert_eq!(message.session_id, "sess-1");
        assert_eq!(message.workspace_key.as_deref(), Some("abc123"));
        assert_eq!(message.workspace_label, None);
        // 2026-12-22T14:20:00Z
        assert_eq!(message.timestamp, 1797949200000);
        assert_eq!(message.tokens.input, 2345);
        assert_eq!(message.tokens.output, 678);
        assert_eq!(message.tokens.cache_read, 10000);
        assert_eq!(message.tokens.cache_write, 0);
        assert_eq!(message.tokens.reasoning, 321);
        assert_eq!(message.tokens.total(), 13344);
        assert_eq!(message.duration_ms, Some(1234));
        assert_eq!(message.message_count, 1);
        assert_eq!(message.cost, 0.0);
        assert_eq!(
            message.dedup_key.as_deref(),
            Some("sable:evt-google-vertex")
        );
    }

    #[test]
    fn anthropic_input_is_already_cache_exclusive() {
        let row = record(
            "anthropic",
            "claude-sonnet-4-5",
            r#"{"input_tokens":100,"output_tokens":50,"total_tokens":225,"cache_read_tokens":60,"cache_write_tokens":15,"reasoning_tokens":0}"#,
        );
        let (_dir, path) = write_temp_log(&row);
        let messages = parse_sable_file(&path);
        assert_eq!(messages.len(), 1);
        let message = &messages[0];
        assert_eq!(message.tokens.input, 100);
        assert_eq!(message.tokens.output, 50);
        assert_eq!(message.tokens.cache_read, 60);
        assert_eq!(message.tokens.cache_write, 15);
        assert_eq!(message.tokens.total(), 225);
    }

    #[test]
    fn reasoning_folded_into_output_is_not_double_counted() {
        // Groq/OpenAI shape: output already includes the 200 reasoning
        // tokens, so the exclusive buckets overshoot the total by 200 and
        // output absorbs the correction.
        let row = record(
            "groq",
            "openai/gpt-oss-120b",
            r#"{"input_tokens":1000,"output_tokens":500,"total_tokens":1500,"cache_read_tokens":0,"cache_write_tokens":0,"reasoning_tokens":200}"#,
        );
        let (_dir, path) = write_temp_log(&row);
        let messages = parse_sable_file(&path);
        assert_eq!(messages.len(), 1);
        let message = &messages[0];
        assert_eq!(message.tokens.input, 1000);
        assert_eq!(message.tokens.output, 300);
        assert_eq!(message.tokens.reasoning, 200);
        assert_eq!(message.tokens.total(), 1500);
    }

    #[test]
    fn inconsistent_total_only_removes_possible_reasoning_overlap() {
        for (reasoning_tokens, expected_output) in [(0, 2), (1, 1), (8, 0)] {
            let usage = SableTokenUsage {
                input_tokens: 100,
                output_tokens: 2,
                total_tokens: 90,
                reasoning_tokens,
                ..Default::default()
            };
            let tokens = normalize_tokens("groq", &usage);
            assert_eq!(tokens.output, expected_output);
            assert_eq!(tokens.reasoning, reasoning_tokens);
        }
    }

    #[test]
    fn skips_malformed_newer_schema_and_usage_free_rows() {
        let good = record(
            "google-vertex",
            "gemini-3.1-pro-preview",
            r#"{"input_tokens":1851,"output_tokens":6,"total_tokens":1939,"cache_read_tokens":0,"cache_write_tokens":0,"reasoning_tokens":82}"#,
        );
        let contents = format!(
            "not json at all\n\n{{\"schema_version\":2,\"timestamp\":\"2026-12-22T14:20:00+00:00\",\"model\":\"m\",\"usage\":{{\"input_tokens\":10,\"total_tokens\":10}}}}\n{{\"schema_version\":1,\"timestamp\":\"nope\",\"model\":\"m\",\"usage\":{{\"input_tokens\":10,\"total_tokens\":10}}}}\n{{\"schema_version\":1,\"timestamp\":\"2026-12-22T14:20:00+00:00\",\"model\":\"  \",\"usage\":{{\"input_tokens\":10,\"total_tokens\":10}}}}\n{{\"schema_version\":1,\"timestamp\":\"2026-12-22T14:20:00+00:00\",\"model\":\"m\",\"usage\":{{}}}}\n{good}\n{{\"schema_version\":1,\"timestamp\":\"2026-12-22T14:21:00+00:00\",\"model\":\"trunc"
        );
        let (_dir, path) = write_temp_log(&contents);
        let messages = parse_sable_file(&path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.total(), 1939);
    }

    #[test]
    fn deduplicates_repeated_event_ids() {
        let row = record(
            "groq",
            "openai/gpt-oss-20b",
            r#"{"input_tokens":100,"output_tokens":10,"total_tokens":110,"cache_read_tokens":0,"cache_write_tokens":0,"reasoning_tokens":0}"#,
        );
        let contents = format!("{row}\n{row}\n");
        let (_dir, path) = write_temp_log(&contents);
        let messages = parse_sable_file(&path);
        assert_eq!(messages.len(), 1);
    }

    #[test]
    fn missing_file_yields_no_messages() {
        let dir = TempDir::new().unwrap();
        let messages = parse_sable_file(&dir.path().join("usage.jsonl"));
        assert!(messages.is_empty());
    }
}

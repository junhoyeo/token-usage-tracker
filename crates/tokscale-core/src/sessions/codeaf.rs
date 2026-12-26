//! Code AF usage log parser.
//!
//! [Code AF](https://github.com/Agent-Field/codeaf) is an agentic coding
//! agent. It appends one counts-only JSON record per model turn (or per
//! aggregated day/model/seat group) to `~/.codeaf/v3/usage.jsonl`
//! (`$CODEAF_HOME/v3/usage.jsonl` when `CODEAF_HOME` is set): the turn's
//! timestamp, the model and provider that served it, the session and
//! workspace it ran in, per-turn token counts, and the number of calls the
//! row aggregates. The log carries no prompt or response content.
//!
//! # Token Semantics
//!
//! Code AF's `in`, `out`, and `cache_read` are already exclusive buckets, so
//! they map directly. The log records no cache-write or reasoning counts and
//! no cost, so rows leave the parser unpriced and Tokscale's pricing pass
//! estimates them from the token counts. Rows carrying an `id` are
//! deduplicated by it, since the append-only file is easy to duplicate when
//! syncing a home directory between machines.

use super::utils::{lossy_lines, parse_timestamp_str};
use super::{BillingIdentityOrigin, SharedStr, UnifiedMessage};
use crate::TokenBreakdown;
use serde::Deserialize;
use std::collections::HashSet;
use std::io::BufReader;
use std::path::Path;

#[derive(Debug, Deserialize)]
struct CodeafUsageRecord {
    at: String,
    #[serde(default)]
    id: Option<String>,
    model: String,
    #[serde(default, rename = "in")]
    in_tokens: Option<i64>,
    #[serde(default)]
    out: Option<i64>,
    #[serde(default)]
    cache_read: Option<i64>,
    #[serde(default)]
    calls: Option<i32>,
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    workspace: Option<String>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    unbilled: bool,
}

/// Parse Code AF's append-only `usage.jsonl`.
///
/// Malformed rows, unbilled marker rows, rows without a usable timestamp or
/// model, rows stating no usage, and repeated ids are skipped defensively
/// rather than failing the file.
pub fn parse_codeaf_file(path: &Path) -> Vec<UnifiedMessage> {
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };

    let mut seen_ids = HashSet::new();
    lossy_lines(BufReader::new(file))
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() {
                return None;
            }
            let record: CodeafUsageRecord = serde_json::from_str(line).ok()?;

            if record.unbilled || record.kind.as_deref() == Some("unbilled-marker") {
                return None;
            }

            let timestamp = parse_timestamp_str(record.at.trim())?;
            if timestamp <= 0 {
                return None;
            }
            let model = record.model.trim();
            if model.is_empty() {
                return None;
            }
            let provider = record.provider.as_deref().map(str::trim).unwrap_or("");
            let provider = provider.to_lowercase();

            let tokens = TokenBreakdown {
                input: record.in_tokens.unwrap_or(0).max(0),
                output: record.out.unwrap_or(0).max(0),
                cache_read: record.cache_read.unwrap_or(0).max(0),
                cache_write: 0,
                cache_write_1h: 0,
                reasoning: 0,
            };
            if tokens.total() == 0 {
                return None;
            }

            let id = record
                .id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty());
            if let Some(id) = id {
                if !seen_ids.insert(id.to_string()) {
                    return None;
                }
            }
            let dedup_key = id.map(|id| format!("codeaf:{id}"));

            let session_id = record
                .session
                .as_deref()
                .map(str::trim)
                .filter(|session| !session.is_empty())
                .unwrap_or("codeaf-usage");

            let mut message = UnifiedMessage::new_with_dedup(
                "codeaf", model, &provider, session_id, timestamp, tokens, 0.0, dedup_key,
            )
            .with_billing(
                (!provider.is_empty()).then_some(&provider),
                BillingIdentityOrigin::ExplicitRecord,
            );
            message.workspace_key = record
                .workspace
                .as_deref()
                .map(str::trim)
                .filter(|workspace| !workspace.is_empty())
                .map(SharedStr::from);
            if let Some(calls) = record.calls.filter(|calls| *calls > 0) {
                message.message_count = calls;
            }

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

    #[test]
    fn parses_normal_row() {
        let row = r#"{"at":"2026-12-04T12:56:45.454032253Z","day":"2026-12-04","model":"MiniMax-M3.1-Flash","seat":"talk","calls":1,"in":12319,"out":3,"session":"f3ee197a09f287d0","workspace":"/home/u/.codeaf/v3/projects/-p/s/work","ttft_ms":3258,"id":"row-1","provider":"MiniMax"}"#;
        let (_dir, path) = write_temp_log(row);
        let messages = parse_codeaf_file(&path);
        assert_eq!(messages.len(), 1);

        let message = &messages[0];
        assert_eq!(message.client, "codeaf");
        assert_eq!(message.model_id, "MiniMax-M3.1-Flash");
        assert_eq!(message.provider_id, "minimax");
        assert_eq!(message.session_id, "f3ee197a09f287d0");
        assert_eq!(
            message.workspace_key.as_deref(),
            Some("/home/u/.codeaf/v3/projects/-p/s/work")
        );
        // 2026-12-04T12:56:45Z
        assert_eq!(message.timestamp, 1794800205000);
        assert_eq!(message.tokens.input, 12319);
        assert_eq!(message.tokens.output, 3);
        assert_eq!(message.tokens.cache_read, 0);
        assert_eq!(message.tokens.cache_write, 0);
        assert_eq!(message.tokens.reasoning, 0);
        assert_eq!(message.message_count, 1);
        // `ttft_ms` is time-to-first-token, not turn duration.
        assert_eq!(message.duration_ms, None);
        assert_eq!(message.dedup_key.as_deref(), Some("codeaf:row-1"));
    }

    #[test]
    fn skips_unbilled_marker_rows() {
        let contents = concat!(
            r#"{"at":"2026-12-04T12:56:45Z","day":"2026-12-04","model":"MiniMax-M3.1-Flash","kind":"unbilled-marker","unbilled":true,"seat":"talk"}"#,
            "\n",
            r#"{"at":"2026-12-04T12:56:46Z","day":"2026-12-04","model":"MiniMax-M3.1-Flash","unbilled":true,"in":100,"out":5}"#,
            "\n",
            r#"{"at":"2026-12-04T12:56:47Z","day":"2026-12-04","model":"MiniMax-M3.1-Flash","in":10,"out":1,"cache_read":500}"#,
            "\n",
        );
        let (_dir, path) = write_temp_log(contents);
        let messages = parse_codeaf_file(&path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.input, 10);
        assert_eq!(messages[0].tokens.cache_read, 500);
        assert_eq!(messages[0].session_id, "codeaf-usage");
        assert_eq!(messages[0].message_count, 1);
    }

    #[test]
    fn offset_timestamp_yields_matching_epoch() {
        // 14:20:00-08:00 is 22:20:00Z.
        let row = r#"{"at":"2026-12-22T14:20:00-08:00","day":"2026-12-22","model":"glm-5.3","in":1,"out":1}"#;
        let (_dir, path) = write_temp_log(row);
        let messages = parse_codeaf_file(&path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].timestamp, 1797978000000);
    }

    #[test]
    fn skips_malformed_modelless_and_empty_rows() {
        let contents = concat!(
            "not json at all\n\n",
            r#"{"at":"2026-12-04T12:56:45Z","model":"m"}"#,
            "\n",
            r#"{"at":"nope","model":"m","in":10}"#,
            "\n",
            r#"{"at":"2026-12-04T12:56:45Z","model":"  ","in":10}"#,
            "\n",
            r#"{"at":"2026-12-04T12:56:45Z","model":"m","in":-5,"out":-1}"#,
            "\n",
            r#"{"at":"2026-12-04T12:56:45Z","model":"m","in":7,"out":1,"calls":3}"#,
            "\n",
            "{\"at\":\"2026-12-04T12:56:46Z\",\"model\":\"trunc",
        );
        let (_dir, path) = write_temp_log(contents);
        let messages = parse_codeaf_file(&path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.input, 7);
        assert_eq!(messages[0].tokens.output, 1);
        assert_eq!(messages[0].message_count, 3);
    }

    #[test]
    fn duplicate_id_collapses() {
        let row = r#"{"at":"2026-12-04T12:56:45Z","day":"2026-12-04","model":"m","id":"dup","in":100,"out":10}"#;
        let other = r#"{"at":"2026-12-04T12:56:46Z","day":"2026-12-04","model":"m","id":"other","in":100,"out":10}"#;
        let contents = format!("{row}\n{row}\n{other}\n");
        let (_dir, path) = write_temp_log(&contents);
        let messages = parse_codeaf_file(&path);
        assert_eq!(messages.len(), 2);
        assert_eq!(
            messages
                .iter()
                .filter(|m| m.dedup_key.as_deref() == Some("codeaf:dup"))
                .count(),
            1
        );
    }

    #[test]
    fn missing_file_yields_no_messages() {
        let dir = TempDir::new().unwrap();
        let messages = parse_codeaf_file(&dir.path().join("usage.jsonl"));
        assert!(messages.is_empty());
    }
}

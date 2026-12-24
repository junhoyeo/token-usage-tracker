//! GitHub Copilot CLI native session-state parser.
//!
//! Parses `~/.copilot/session-state/<session-id>/events.jsonl` files emitted by
//! GitHub Copilot CLI / agent. Each LLM turn emits a granular `session.usage_record`
//! event. When an older session log lacks per-request usage records, cumulative
//! `session.shutdown` deltas serve as a fallback.

use super::copilot::CopilotRequestEvidence;
use super::copilot_desktop::{collect_shutdown_usage, shutdown_deltas, ShutdownUsage};
use super::utils::{parse_timestamp_str, read_bounded_jsonl_bytes, BoundedJsonlRead};
use super::{normalize_workspace_key, workspace_label_from_key, SharedStr, UnifiedMessage};
use crate::provider_identity::inferred_provider_from_model;
use crate::TokenBreakdown;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};

const NANO_AIU_PER_USD: f64 = 1e11;
const MAX_COPILOT_SESSION_STATE_RECORD_BYTES: usize = 16 * 1024 * 1024;
const MAX_TIMESTAMP_JITTER_MS: i64 = 20;

/// OTel exports can start or stop mid-session. Only use session-wide priority
/// for legacy aggregates, which cannot be reconciled against individual calls.
#[derive(Default)]
pub(crate) struct OtelCoverage {
    sessions: HashMap<SharedStr, OtelSessionCoverage>,
}

#[derive(Default)]
struct OtelSessionCoverage {
    has_requests: bool,
    aggregate_spans: Vec<(i64, i64)>,
    // True only when a native row claimed this ID, not merely when OTel supplied it.
    ids: HashMap<SharedStr, bool>,
    completions: HashMap<SharedStr, Vec<OtelCompletion>>,
}

struct OtelCompletion {
    timestamp: i64,
    id: Option<SharedStr>,
    input: i64,
    output: i64,
    matched: bool,
}

impl OtelCoverage {
    pub(crate) fn new(otel_rows: &[UnifiedMessage]) -> Self {
        let mut coverage = Self::default();
        for message in otel_rows.iter().filter(|m| m.client == "copilot") {
            let session = coverage
                .sessions
                .entry(message.session_id.clone())
                .or_default();
            let Some(request) = &message.copilot_request else {
                // A different trace in this session may still have per-request
                // telemetry. Keep the aggregate's precedence inside its span;
                // without bounds, retain the legacy session-wide fallback.
                let span = match message.duration_ms {
                    Some(ms) if ms > 0 => (
                        message.timestamp.saturating_sub(MAX_TIMESTAMP_JITTER_MS),
                        message
                            .timestamp
                            .saturating_add(ms)
                            .saturating_add(MAX_TIMESTAMP_JITTER_MS),
                    ),
                    _ => (i64::MIN, i64::MAX),
                };
                session.aggregate_spans.push(span);
                continue;
            };
            session.has_requests = true;
            if let Some(id) = &request.id {
                session.ids.insert(id.clone(), false);
            }
            if let Some(timestamp) = request.completed_at {
                session
                    .completions
                    .entry(message.model_id.clone())
                    .or_default()
                    .push(OtelCompletion {
                        timestamp,
                        id: request.id.clone(),
                        input: message
                            .tokens
                            .input
                            .saturating_add(message.tokens.cache_read),
                        output: message.tokens.output,
                        matched: false,
                    });
            }
        }
        for session in coverage.sessions.values_mut() {
            // Prefix maxima keep containment checks logarithmic even for nested spans.
            session.aggregate_spans.sort_unstable();
            let mut latest_end = i64::MIN;
            for (_, end) in &mut session.aggregate_spans {
                latest_end = latest_end.max(*end);
                *end = latest_end;
            }
            for completions in session.completions.values_mut() {
                completions.sort_unstable_by_key(|call| call.timestamp);
            }
        }
        coverage
    }

    pub(crate) fn contains_session(&self, session_id: &str) -> bool {
        self.sessions.contains_key(session_id)
    }

    pub(crate) fn visit_session_state(
        &mut self,
        files: &[PathBuf],
        desktop_sessions: &HashSet<SharedStr>,
        mut emit: impl FnMut(&Path, CopilotUsage),
    ) -> (SessionStateTurnIndex, crate::SourceReadSummary) {
        let mut reads = crate::SourceReadSummary::default();
        let mut timestamps: HashMap<SharedStr, Vec<i64>> = HashMap::new();
        let mut pending = Vec::new();
        for path in files {
            let (rows, read_ok) = parse_copilot_session_state_with_coverage(path);
            reads.discovered += 1;
            reads.unreadable += usize::from(!read_ok);
            for usage in rows {
                let message = &usage.message;
                let session = &message.session_id;
                if desktop_sessions.contains(session) {
                    continue;
                }
                // Even a file copy covered by OTel must suppress its store copy.
                timestamps
                    .entry(session.clone())
                    .or_default()
                    .push(message.timestamp);
                // Only ID-less calls can consume a later exact match. Defer them
                // across files, not just within a single events.jsonl.
                if message
                    .copilot_request
                    .as_ref()
                    .is_some_and(|r| r.id.is_none())
                    && self
                        .sessions
                        .get(session)
                        .is_some_and(|s| !s.ids.is_empty())
                {
                    pending.push((path, usage));
                } else if !self.overlaps(&usage) {
                    emit(path, usage);
                }
            }
        }
        for (path, usage) in pending {
            if !self.overlaps(&usage) {
                emit(path, usage);
            }
        }
        (SessionStateTurnIndex::new(timestamps), reads)
    }

    pub(crate) fn overlaps(&mut self, usage: &CopilotUsage) -> bool {
        let message = &usage.message;
        let Some(session) = self.sessions.get_mut(&message.session_id) else {
            return false;
        };
        let Some(request) = &message.copilot_request else {
            return true;
        };
        if !session.has_requests {
            return true;
        }
        if let Some(reserved) = request.id.as_ref().and_then(|id| session.ids.get_mut(id)) {
            *reserved = true;
            return true;
        }
        if !session.aggregate_spans.is_empty() {
            let Some(timestamp) = request.completed_at else {
                return true;
            };
            let n = session
                .aggregate_spans
                .partition_point(|&(start, _)| start <= timestamp);
            if n > 0 && timestamp <= session.aggregate_spans[n - 1].1 {
                return true;
            }
        }
        let (Some(timestamp), Some(completions)) = (
            request.completed_at,
            session.completions.get_mut(&message.model_id),
        ) else {
            return false;
        };
        // The store has no service request ID. For ID-less copies, corroborate
        // completion time with the model and raw counters, undoing each lane's
        // input/output normalization before comparing them. Each such match
        // consumes one OTel row so identical parallel calls are not all hidden.
        let input = message
            .tokens
            .input
            .saturating_add(message.tokens.cache_read)
            .saturating_add(message.tokens.cache_write);
        let output = message
            .tokens
            .output
            .saturating_add(usage.duplicated_output);
        let start = completions.partition_point(|call| {
            call.timestamp < timestamp.saturating_sub(MAX_TIMESTAMP_JITTER_MS)
        });
        let Some(call) = completions[start..]
            .iter_mut()
            .take_while(|call| call.timestamp <= timestamp.saturating_add(MAX_TIMESTAMP_JITTER_MS))
            .filter(|call| {
                !call.matched
                    && call.id.as_ref().is_none_or(|id| {
                        request.id.is_none() && session.ids.get(id) == Some(&false)
                    })
                    && call.input == input
                    && call.output == output
            })
            .min_by_key(|call| call.timestamp.abs_diff(timestamp))
        else {
            return false;
        };
        call.matched = true;
        true
    }
}

/// File-recorded turns take precedence over copies in the session-store DB.
/// Freeze the file timestamps before filtering DB rows so distinct store rows
/// never suppress each other. Sorting once avoids a full per-session scan for
/// every store row, including when event files are not in timestamp order.
pub(crate) struct SessionStateTurnIndex {
    timestamps: HashMap<SharedStr, Vec<i64>>,
}

impl SessionStateTurnIndex {
    pub(crate) fn new(mut timestamps: HashMap<SharedStr, Vec<i64>>) -> Self {
        for values in timestamps.values_mut() {
            values.sort_unstable();
            values.dedup();
        }
        Self { timestamps }
    }

    pub(crate) fn overlaps(&self, session_id: &str, timestamp: i64) -> bool {
        let Some(timestamps) = self.timestamps.get(session_id) else {
            return false;
        };
        let lower_bound = timestamp.saturating_sub(MAX_TIMESTAMP_JITTER_MS);
        let candidate = timestamps.partition_point(|value| *value < lower_bound);
        timestamps
            .get(candidate)
            .is_some_and(|value| *value <= timestamp.saturating_add(MAX_TIMESTAMP_JITTER_MS))
    }
}

pub fn parse_copilot_session_state_file(path: &Path) -> Vec<UnifiedMessage> {
    parse_copilot_session_state_with_coverage(path)
        .0
        .into_iter()
        .map(|usage| usage.message)
        .collect()
}

/// A native CLI row, with the exact amount the former parser counted twice.
pub(crate) struct CopilotUsage {
    pub(crate) message: UnifiedMessage,
    pub(crate) duplicated_output: i64,
}

impl CopilotUsage {
    pub(super) fn new(mut message: UnifiedMessage, inclusive: bool) -> Self {
        let reasoning = message.tokens.reasoning;
        // A malformed backwards delta or legacy exclusive output does not
        // prove that any of the source's reasoning was duplicated.
        let duplicated_output = if inclusive && reasoning <= message.tokens.output {
            reasoning
        } else {
            0
        };
        message.tokens.output -= duplicated_output;
        Self {
            message,
            duplicated_output,
        }
    }
}

pub(crate) fn parse_copilot_session_state_with_coverage(path: &Path) -> (Vec<CopilotUsage>, bool) {
    let Ok(file) = File::open(path) else {
        return (Vec::new(), false);
    };

    let fallback_timestamp = super::utils::file_modified_timestamp_ms(path);
    let fallback_session_id = extract_fallback_session_id(path);
    let sidecar_cwd = read_sidecar_workspace_cwd(path);

    let mut session_id = fallback_session_id;
    let mut cwd = sidecar_cwd;
    let mut current_model: Option<String> = None;
    let mut first_event_type: Option<String> = None;
    let mut usage_records = Vec::new();
    let mut shutdowns: Vec<ShutdownUsage> = Vec::new();
    let mut first_usage_timestamp: Option<i64> = None;

    let mut read_ok = true;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    for line_idx in 0.. {
        match read_bounded_jsonl_bytes(
            &mut reader,
            &mut line,
            MAX_COPILOT_SESSION_STATE_RECORD_BYTES,
        ) {
            Ok(BoundedJsonlRead::Eof) => break,
            Ok(BoundedJsonlRead::Line(_)) => {}
            Ok(BoundedJsonlRead::Oversized(_)) => {
                read_ok = false;
                continue;
            }
            Err(_) => {
                read_ok = false;
                break;
            }
        }
        let decoded = std::str::from_utf8(&line).map_or_else(
            |_| {
                read_ok = false;
                String::from_utf8_lossy(&line)
            },
            std::borrow::Cow::Borrowed,
        );
        let trimmed = decoded.trim().trim_start_matches('\u{feff}');
        if trimmed.is_empty() {
            continue;
        }

        let Ok(event) = serde_json::from_str::<Value>(trimmed) else {
            // Preserve readable usage but do not authorize a historical recount.
            read_ok = false;
            continue;
        };

        let Some(event_type) = event.get("type").and_then(Value::as_str) else {
            continue;
        };

        if first_event_type.is_none() {
            first_event_type = Some(event_type.to_string());
        }

        match event_type {
            "session.start" => {
                if let Some(sid) = event
                    .pointer("/data/sessionId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    session_id = sid.to_string();
                }
                if cwd.is_none() {
                    cwd = event
                        .pointer("/data/context/cwd")
                        .or_else(|| event.pointer("/data/context/gitRoot"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                }
            }
            "session.model_change" => {
                if let Some(new_model) = event
                    .pointer("/data/newModel")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|m| !m.is_empty() && *m != "auto")
                {
                    current_model = Some(new_model.to_string());
                }
            }
            "session.usage_record" => {
                if let Some(msg) = parse_usage_record(
                    &event,
                    &session_id,
                    current_model.as_deref(),
                    cwd.as_deref(),
                    fallback_timestamp,
                    line_idx,
                ) {
                    let ts = msg.message.timestamp;
                    first_usage_timestamp =
                        Some(first_usage_timestamp.map_or(ts, |existing| existing.min(ts)));
                    usage_records.push(msg);
                }
            }
            "session.shutdown" => {
                collect_shutdown_usage(&event, &mut shutdowns);
            }
            _ => {}
        }
    }

    let workspace_key = cwd.as_deref().and_then(normalize_workspace_key);
    let workspace_label = workspace_key.as_deref().and_then(workspace_label_from_key);

    let mut messages = Vec::new();
    if !usage_records.is_empty() {
        // If there were shutdowns timestamped strictly before the first usage_record,
        // differencing them accounts for any prefix history recorded before per-request
        // accounting began (e.g. upgraded sessions).
        if let Some(cutoff) = first_usage_timestamp {
            let prefix_shutdowns: Vec<ShutdownUsage> = shutdowns
                .into_iter()
                .filter(|s| s.timestamp_ms < cutoff)
                .collect();
            if !prefix_shutdowns.is_empty() {
                let complete = first_event_type.as_deref() == Some("session.start");
                let attribution = shutdown_deltas(prefix_shutdowns, complete);
                for delta in attribution.deltas {
                    let msg = shutdown_to_message(
                        &session_id,
                        workspace_key.as_deref(),
                        workspace_label.as_deref(),
                        delta,
                    );
                    if let Some(msg) = msg {
                        messages.push(msg);
                    }
                }
            }
        }

        for mut usage in usage_records {
            if usage.message.workspace_key.is_none() && workspace_key.is_some() {
                usage
                    .message
                    .set_workspace(workspace_key.as_deref(), workspace_label.as_deref());
            }
            messages.push(usage);
        }
    } else if !shutdowns.is_empty() {
        // No per-request records found: fall back to shutdown snapshots so older CLI
        // or shutdown-only sessions still contribute their tokens.
        let complete = first_event_type.as_deref() == Some("session.start");
        let attribution = shutdown_deltas(shutdowns, complete);
        for delta in attribution.deltas {
            let msg = shutdown_to_message(
                &session_id,
                workspace_key.as_deref(),
                workspace_label.as_deref(),
                delta,
            );
            if let Some(msg) = msg {
                messages.push(msg);
            }
        }
    }
    (messages, read_ok)
}

fn parse_usage_record(
    event: &Value,
    session_id: &str,
    current_model: Option<&str>,
    cwd: Option<&str>,
    fallback_timestamp: i64,
    line_idx: usize,
) -> Option<CopilotUsage> {
    let usage = event
        .get("data")
        .and_then(|d| d.get("usage"))
        .unwrap_or(event);

    let model_id = usage
        .get("model")
        .or_else(|| usage.get("copilot_usage_model"))
        .or_else(|| usage.get("modelDisplayName"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .or(current_model)
        .unwrap_or("unknown");
    let provider_id = inferred_provider_from_model(model_id).unwrap_or("github-copilot");

    let input_tokens = usage
        .get("inputTokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let output_tokens = usage
        .get("outputTokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let cache_read_tokens = usage
        .get("cacheReadTokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let cache_write_tokens = usage
        .get("cacheWriteTokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let reasoning_tokens = usage
        .get("reasoningTokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    let cache_read = cache_read_tokens.max(0);
    let cache_write = cache_write_tokens.max(0);
    let tokens = TokenBreakdown {
        input: input_tokens
            .saturating_sub(cache_read)
            .saturating_sub(cache_write)
            .max(0),
        output: output_tokens.max(0),
        cache_read,
        cache_write,
        cache_write_1h: 0,
        reasoning: reasoning_tokens.max(0),
    };

    let total_nano_aiu = usage
        .pointer("/copilotUsage/totalNanoAiu")
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
        .unwrap_or(0)
        .max(0);

    if tokens.total() == 0 && total_nano_aiu == 0 {
        return None;
    }

    let completed_at = event
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(parse_timestamp_str);
    let timestamp = completed_at.unwrap_or(fallback_timestamp);

    // Copilot's `cost` field is the request multiplier (quota weight), NOT USD.
    // USD is computed exclusively from `totalNanoAiu` when present.
    let cost = if total_nano_aiu > 0 {
        total_nano_aiu as f64 / NANO_AIU_PER_USD
    } else {
        0.0
    };

    let event_id = event
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("line-{line_idx}"));

    let dedup_key = format!("copilot-session-event:{}:{}", session_id, event_id);

    let mut message = UnifiedMessage::new_with_dedup(
        "copilot",
        model_id,
        provider_id,
        session_id,
        timestamp,
        tokens,
        cost,
        Some(dedup_key),
    );

    message.duration_ms = usage.get("duration").and_then(Value::as_i64);
    message.copilot_request = Some(CopilotRequestEvidence {
        id: usage
            .get("serviceRequestId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(SharedStr::from),
        completed_at,
    });

    if total_nano_aiu > 0 {
        message.mark_provider_reported_cost();
    }

    if let Some(workspace_key) = cwd.and_then(normalize_workspace_key) {
        let workspace_label = workspace_label_from_key(&workspace_key);
        message.set_workspace(Some(workspace_key), workspace_label);
    }

    let inclusive = usage
        .pointer("/copilotUsage/tokenDetails")
        .is_some_and(|details| inclusive_output_details(details, output_tokens));
    Some(CopilotUsage::new(message, inclusive))
}

/// Both native per-request sources record a list of charged token categories.
/// An exact output count with no separate reasoning category is the producer
/// evidence for removing reasoning from that output bucket. Unknown shapes
/// and categories retain the earlier accounting.
pub(super) fn inclusive_output_details(details: &Value, raw_output: i64) -> bool {
    let Some(details) = details.as_array() else {
        return false;
    };
    let mut output_seen = false;
    for detail in details {
        match detail.get("tokenType").and_then(Value::as_str) {
            Some("input" | "cache_read" | "cache_write") => {}
            Some("output")
                if !output_seen
                    && detail.get("tokenCount").and_then(Value::as_i64) == Some(raw_output) =>
            {
                output_seen = true;
            }
            _ => return false,
        }
    }
    output_seen
}

fn shutdown_to_message(
    session_id: &str,
    workspace_key: Option<&str>,
    workspace_label: Option<&str>,
    delta: ShutdownUsage,
) -> Option<CopilotUsage> {
    let model_id = delta
        .attributed_model
        .as_deref()
        .filter(|model| !model.is_empty() && *model != "auto")
        .unwrap_or(&delta.model);
    let provider_id = inferred_provider_from_model(model_id).unwrap_or("github-copilot");

    let cache_read = delta.cache_read.max(0);
    let cache_write = delta.cache_write.max(0);
    let tokens = TokenBreakdown {
        input: delta
            .input
            .saturating_sub(cache_read)
            .saturating_sub(cache_write)
            .max(0),
        output: delta.output.max(0),
        cache_read,
        cache_write,
        cache_write_1h: 0,
        reasoning: delta.reasoning.max(0),
    };

    if tokens.total() == 0 {
        return None;
    }

    // The tracker (`modelMetrics`) counts `auto` as its own counter, so the
    // key must name the tracker model, not the resolved attribution — keying
    // by the resolved model collides a shutdown that carries both and drops
    // a row (mirrors the desktop parser's keying).
    let dedup_key = format!(
        "copilot-session-event:{}:shutdown:{}:{}",
        session_id, delta.event_id, delta.model
    );

    let mut message = UnifiedMessage::new_with_dedup(
        "copilot",
        model_id,
        provider_id,
        session_id,
        delta.timestamp_ms,
        tokens,
        0.0,
        Some(dedup_key),
    );

    if workspace_key.is_some() {
        message.set_workspace(workspace_key, workspace_label);
    }

    Some(CopilotUsage::new(message, delta.output_includes_reasoning))
}

fn extract_fallback_session_id(path: &Path) -> String {
    if path.file_name().and_then(|n| n.to_str()) == Some("events.jsonl") {
        if let Some(parent) = path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
        {
            return parent.to_string();
        }
    }
    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown-copilot-session")
        .to_string()
}

fn read_sidecar_workspace_cwd(path: &Path) -> Option<String> {
    let parent = path.parent()?;
    let workspace_file = parent.join("workspace.yaml");
    let content = std::fs::read_to_string(workspace_file).ok()?;
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(cwd) = trimmed.strip_prefix("cwd:") {
            let val = cwd.trim().trim_matches('"').trim_matches('\'');
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn turn_index_sorts_file_timestamps_and_applies_only_cross_lane_jitter() {
        let index = SessionStateTurnIndex::new(HashMap::from([
            ("session-a".into(), vec![3_000, 1_000, 1_000]),
            ("session-empty".into(), Vec::new()),
        ]));

        for timestamp in [980, 981, 1_000, 1_019, 1_020, 2_980, 3_020] {
            assert!(index.overlaps("session-a", timestamp), "{timestamp}");
        }
        for timestamp in [979, 1_021, 2_000, 2_979, 3_021] {
            assert!(!index.overlaps("session-a", timestamp), "{timestamp}");
        }
        assert!(!index.overlaps("another-session", 1_000));
        assert!(!index.overlaps("session-empty", 1_000));
        // Checking a retained DB row must not cause the next nearby DB row
        // to disappear when neither has a counterpart in the event file.
        assert!(!index.overlaps("session-a", 2_000));
        assert!(!index.overlaps("session-a", 2_010));
    }

    #[test]
    fn turn_index_handles_timestamp_extremes_without_overflow() {
        let index = SessionStateTurnIndex::new(HashMap::from([
            ("earliest".into(), vec![i64::MIN]),
            ("latest".into(), vec![i64::MAX]),
            ("pre-epoch".into(), vec![-1]),
        ]));

        assert!(index.overlaps("earliest", i64::MIN));
        assert!(index.overlaps("earliest", i64::MIN + 20));
        assert!(!index.overlaps("earliest", i64::MIN + 21));
        assert!(index.overlaps("latest", i64::MAX));
        assert!(index.overlaps("latest", i64::MAX - 20));
        assert!(!index.overlaps("latest", i64::MAX - 21));
        assert!(!index.overlaps("earliest", i64::MAX));
        assert!(!index.overlaps("latest", i64::MIN));
        assert!(!index.overlaps("pre-epoch", i64::MAX));
    }

    #[test]
    fn parses_usage_record_event_file_with_exact_fields() {
        let dir = tempdir().unwrap();
        let session_dir = dir.path().join("c79fb3cc-c0ef-4d0c-b212-07c79099fe36");
        std::fs::create_dir_all(&session_dir).unwrap();
        let events_path = session_dir.join("events.jsonl");

        let content = r#"{"type":"session.start","data":{"sessionId":"c79fb3cc-c0ef-4d0c-b212-07c79099fe36","context":{"cwd":"/Users/dev/myrepo"}},"id":"start-1","timestamp":"2026-11-02T10:00:00.000Z"}
{"type":"session.usage_record","data":{"usage":{"model":"gpt-6.1-sol","inputTokens":32832,"outputTokens":32,"cacheReadTokens":0,"cacheWriteTokens":32829,"reasoningTokens":0,"cost":1.0,"duration":1500,"copilotUsage":{"totalNanoAiu":181977250}}},"id":"ev-1","timestamp":"2026-11-02T10:01:00.000Z"}
{"type":"session.usage_record","data":{"usage":{"model":"gpt-6-luna","inputTokens":21363,"outputTokens":179,"cacheReadTokens":20623,"cacheWriteTokens":737,"reasoningTokens":119,"cost":1.0,"duration":2799,"copilotUsage":{"totalNanoAiu":27170850,"tokenDetails":[{"tokenType":"output","tokenCount":179}]}}},"id":"ev-2","timestamp":"2026-11-02T10:02:00.000Z"}
"#;
        std::fs::write(&events_path, content).unwrap();

        let msgs = parse_copilot_session_state_file(&events_path);
        assert_eq!(msgs.len(), 2);

        // Record 1: gpt-6.1-sol
        assert_eq!(msgs[0].session_id, "c79fb3cc-c0ef-4d0c-b212-07c79099fe36");
        assert_eq!(msgs[0].model_id, "gpt-6.1-sol");
        assert_eq!(msgs[0].provider_id, "openai");
        assert_eq!(msgs[0].tokens.input, 3); // 32832 - 0 - 32829
        assert_eq!(msgs[0].tokens.output, 32);
        assert_eq!(msgs[0].tokens.cache_read, 0);
        assert_eq!(msgs[0].tokens.cache_write, 32829);
        assert_eq!(msgs[0].duration_ms, Some(1500));
        assert!((msgs[0].cost - 0.0018197725).abs() < 1e-10);
        assert_eq!(msgs[0].cost_source, crate::CostSource::ProviderReported);
        assert_eq!(msgs[0].workspace_label.as_deref(), Some("myrepo"));
        assert_eq!(
            msgs[0].dedup_key.as_deref(),
            Some("copilot-session-event:c79fb3cc-c0ef-4d0c-b212-07c79099fe36:ev-1")
        );

        // Record 2: gpt-6-luna
        assert_eq!(msgs[1].model_id, "gpt-6-luna");
        assert_eq!(msgs[1].tokens.input, 3); // 21363 - 20623 - 737
        assert_eq!(msgs[1].tokens.output, 60); // 179 - 119
        assert_eq!(msgs[1].tokens.reasoning, 119);
        assert_eq!(msgs[1].tokens.cache_read, 20623);
        assert_eq!(msgs[1].tokens.cache_write, 737);
    }

    #[test]
    fn falls_back_to_shutdown_deltas_when_no_usage_records() {
        let dir = tempdir().unwrap();
        let session_dir = dir.path().join("sess-legacy");
        std::fs::create_dir_all(&session_dir).unwrap();
        let events_path = session_dir.join("events.jsonl");

        let content = r#"{"type":"session.start","data":{"sessionId":"sess-legacy","context":{"cwd":"/Users/dev/proj"}},"id":"start-1","timestamp":"2026-10-01T10:00:00.000Z"}
{"type":"session.shutdown","data":{"modelMetrics":{"gpt-6.1-sol":{"usage":{"inputTokens":1000,"outputTokens":100,"cacheReadTokens":500,"cacheWriteTokens":0,"reasoningTokens":10}}}},"id":"shut-1","timestamp":"2026-10-01T10:10:00.000Z"}
"#;
        std::fs::write(&events_path, content).unwrap();

        let msgs = parse_copilot_session_state_file(&events_path);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].session_id, "sess-legacy");
        assert_eq!(msgs[0].model_id, "gpt-6.1-sol");
        assert_eq!(msgs[0].tokens.input, 500); // 1000 - 500
        assert_eq!(msgs[0].tokens.output, 100); // A legacy shutdown has no inclusion evidence.
        assert_eq!(msgs[0].tokens.cache_read, 500);
        assert_eq!(msgs[0].tokens.reasoning, 10);
        assert_eq!(msgs[0].tokens.total(), 1_110);
    }

    /// A shutdown under an `auto` tracker key that also names the concrete
    /// attributed model must be keyed by the tracker model — the desktop
    /// parser convention. Keying by the resolved model would collide the two
    /// counter identities and drop a row.
    #[test]
    fn shutdown_dedup_key_names_the_tracker_model_not_the_resolved_one() {
        let message = shutdown_to_message(
            "sess-auto",
            None,
            None,
            ShutdownUsage {
                event_id: "shut-auto-1".to_string(),
                timestamp_ms: 1_762_000_000_000,
                model: "auto".to_string(),
                attributed_model: Some("gpt-5.2".to_string()),
                input: 100,
                output: 10,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
                output_includes_reasoning: false,
            },
        )
        .expect("the shutdown carries usage")
        .message;

        assert_eq!(message.model_id, "gpt-5.2");
        assert_eq!(
            message.dedup_key.as_deref(),
            Some("copilot-session-event:sess-auto:shutdown:shut-auto-1:auto")
        );
    }

    #[test]
    fn handles_active_session_with_trailing_incomplete_line() {
        let dir = tempdir().unwrap();
        let session_dir = dir.path().join("sess-active");
        std::fs::create_dir_all(&session_dir).unwrap();
        let events_path = session_dir.join("events.jsonl");

        let content = r#"{"type":"session.start","data":{"sessionId":"sess-active","context":{"cwd":"/Users/dev/proj"}},"id":"start-1","timestamp":"2026-11-01T10:00:00.000Z"}
{"type":"session.usage_record","data":{"usage":{"model":"gpt-6.1-sol","inputTokens":100,"outputTokens":20,"cacheReadTokens":0,"cacheWriteTokens":0,"reasoningTokens":0}},"id":"ev-1","timestamp":"2026-11-01T10:01:00.000Z"}
{"type":"session.usage_record","data":{"usage":{"model":"gpt-6.1-sol","inputTokens":20
"#;
        std::fs::write(&events_path, content).unwrap();

        let (msgs, complete) = parse_copilot_session_state_with_coverage(&events_path);
        assert!(!complete);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].message.tokens.input, 100);
    }

    #[test]
    fn producer_fixture_agrees_with_shutdown_and_preserves_request_charge() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        let fixture = include_str!("../../tests/fixtures/copilot-native-inclusive.jsonl");
        let lines: Vec<_> = fixture.lines().collect();
        std::fs::write(&path, fixture).unwrap();
        let (requests, complete) = parse_copilot_session_state_with_coverage(&path);
        assert!(complete);
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests
                .iter()
                .map(|row| row.duplicated_output)
                .sum::<i64>(),
            453
        );
        assert_eq!(
            requests
                .iter()
                .map(|row| row.message.tokens.total())
                .sum::<i64>(),
            52_647
        );
        assert!(
            (requests.iter().map(|row| row.message.cost).sum::<f64>() - 0.002_863_95).abs() < 1e-12
        );

        // Construct the first cumulative endpoint from the corresponding
        // producer request. The second shutdown is the fixture's paired sum.
        let first: Value = serde_json::from_str(lines[1]).unwrap();
        let mut shutdown: Value = serde_json::from_str(lines[3]).unwrap();
        let mut prefix = shutdown.clone();
        prefix["id"] = Value::from("earlier-shutdown");
        prefix["timestamp"] = first["timestamp"].clone();
        let metrics = &mut prefix["data"]["modelMetrics"]["gpt-6-luna"];
        metrics["usage"] = first["data"]["usage"].clone();
        for key in ["input", "cache_read", "cache_write", "output"] {
            let details = first["data"]["usage"]["copilotUsage"]["tokenDetails"]
                .as_array()
                .unwrap();
            let count = &details
                .iter()
                .find(|detail| detail["tokenType"] == key)
                .unwrap()["tokenCount"];
            metrics["tokenDetails"][key]["tokenCount"] = count.clone();
        }
        std::fs::write(&path, format!("{}\n{prefix}\n{shutdown}\n", lines[0])).unwrap();
        let (deltas, complete) = parse_copilot_session_state_with_coverage(&path);
        assert!(complete);
        assert_eq!(deltas.len(), 2);
        for (request, delta) in requests.iter().zip(&deltas) {
            assert_eq!(request.message.tokens, delta.message.tokens);
            assert_eq!(request.duplicated_output, delta.duplicated_output);
        }

        // A lower, unproven replay cannot clear evidence for the unchanged peak.
        let replay = r#"{"type":"session.shutdown","id":"reset","timestamp":"2026-12-03T05:01:03Z","data":{"modelMetrics":{"gpt-6-luna":{"usage":{"inputTokens":100,"outputTokens":40,"reasoningTokens":20}}}}}"#;
        std::fs::write(
            &path,
            format!("{}\n{prefix}\n{replay}\n{shutdown}\n", lines[0]),
        )
        .unwrap();
        let (deltas, _) = parse_copilot_session_state_with_coverage(&path);
        assert_eq!(deltas.len(), 2);
        assert_eq!(deltas[1].duplicated_output, 184);

        // A later endpoint alone cannot prove a delta against a legacy one.
        prefix["data"]["modelMetrics"]["gpt-6-luna"]["tokenDetails"] = Value::Null;
        shutdown["id"] = Value::from("final-shutdown");
        std::fs::write(&path, format!("{}\n{prefix}\n{shutdown}\n", lines[0])).unwrap();
        let (deltas, _) = parse_copilot_session_state_with_coverage(&path);
        assert_eq!(deltas.len(), 2);
        assert!(deltas.iter().all(|delta| delta.duplicated_output == 0));
    }

    #[test]
    fn keeps_usage_on_lossy_lines_without_certifying_coverage() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        let fixture = include_str!("../../tests/fixtures/copilot-native-inclusive.jsonl");
        let broken = fixture.replacen(
            "\"type\":\"session.usage_record\"",
            "\"note\":\"BAD_UTF8\",\"type\":\"session.usage_record\"",
            1,
        );
        let bad_idx = broken.find("BAD_UTF8").unwrap();
        let mut bytes = broken.into_bytes();
        bytes[bad_idx] = 0xff;
        std::fs::write(&path, bytes).unwrap();
        let (rows, complete) = parse_copilot_session_state_with_coverage(&path);
        assert!(!complete);
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows.iter()
                .map(|row| row.message.tokens.total())
                .sum::<i64>(),
            52_647
        );
    }

    #[test]
    fn skips_oversized_records_and_keeps_later_usage_in_an_incomplete_scan() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        let usage = br#"{"type":"session.usage_record","data":{"usage":{"model":"gpt-6-luna","inputTokens":100,"outputTokens":20}}}"#;
        let mut oversized = usage.to_vec();
        // An oversized but otherwise valid record used to be counted and certify coverage.
        oversized.resize(MAX_COPILOT_SESSION_STATE_RECORD_BYTES + 1, b' ');
        oversized.extend_from_slice(b"\n");
        oversized.extend_from_slice(usage);
        std::fs::write(&path, oversized).unwrap();

        let (rows, complete) = parse_copilot_session_state_with_coverage(&path);
        assert!(!complete);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].message.tokens.input, 100);
        assert!(rows[0]
            .message
            .dedup_key
            .as_deref()
            .unwrap()
            .ends_with(":line-1"));
    }

    #[test]
    fn ignores_cost_multiplier_when_nano_aiu_is_absent() {
        let dir = tempdir().unwrap();
        let session_dir = dir.path().join("sess-no-aiu");
        std::fs::create_dir_all(&session_dir).unwrap();
        let events_path = session_dir.join("events.jsonl");

        let content = r#"{"type":"session.start","data":{"sessionId":"sess-no-aiu"},"id":"start-1","timestamp":"2026-11-01T10:00:00.000Z"}
{"type":"session.usage_record","data":{"usage":{"model":"gpt-6.1-sol","inputTokens":100,"outputTokens":20,"cacheReadTokens":0,"cacheWriteTokens":0,"reasoningTokens":0,"cost":14.0}},"id":"ev-1","timestamp":"2026-11-01T10:01:00.000Z"}
"#;
        std::fs::write(&events_path, content).unwrap();

        let msgs = parse_copilot_session_state_file(&events_path);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].cost, 0.0);
        assert_eq!(msgs[0].cost_source, crate::CostSource::Unknown);
    }

    #[test]
    fn keeps_unproven_reasoning_in_state_events() {
        let dir = tempdir().unwrap();
        let session_dir = dir.path().join("sess-clamp");
        std::fs::create_dir_all(&session_dir).unwrap();
        let events_path = session_dir.join("events.jsonl");
        let content = r#"{"type":"session.start","data":{"sessionId":"sess-clamp"},"id":"start-1","timestamp":"2026-11-01T10:00:00.000Z"}
{"type":"session.usage_record","data":{"usage":{"model":"gpt-5.4","inputTokens":100,"outputTokens":5,"cacheReadTokens":0,"cacheWriteTokens":0,"reasoningTokens":10}},"id":"ev-1","timestamp":"2026-11-01T10:01:00.000Z"}
"#;
        std::fs::write(&events_path, content).unwrap();

        let msgs = parse_copilot_session_state_file(&events_path);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].tokens.output, 5);
        assert_eq!(msgs[0].tokens.reasoning, 10);
        assert_eq!(msgs[0].tokens.total(), 115);

        let shutdown_msg = shutdown_to_message(
            "sess-clamp",
            None,
            None,
            ShutdownUsage {
                event_id: "shut-clamp".to_string(),
                timestamp_ms: 1_762_000_000_000,
                model: "gpt-5.4".to_string(),
                attributed_model: None,
                input: 100,
                output: 5,
                cache_read: 0,
                cache_write: 0,
                reasoning: 10,
                output_includes_reasoning: true,
            },
        )
        .unwrap();
        assert_eq!(shutdown_msg.duplicated_output, 0);
        assert_eq!(shutdown_msg.message.tokens.output, 5);
        assert_eq!(shutdown_msg.message.tokens.reasoning, 10);
    }
}

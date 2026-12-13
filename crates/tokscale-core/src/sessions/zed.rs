//! Zed Agent session parser
//!
//! Parses native Zed Agent thread rows from Zed's SQLite database:
//! - Linux/FreeBSD: `$XDG_DATA_HOME/zed/threads/threads.db`
//! - macOS: `~/Library/Application Support/Zed/threads/threads.db`
//! - Windows: `%LOCALAPPDATA%\Zed\threads\threads.db`
//!
//! Counts Zed-hosted models and native threads backed by a ChatGPT
//! subscription. External ACP agents have their own usage sources.

use super::utils::{open_readonly_sqlite, parse_timestamp_str, sqlite_for_each_row_on};
use super::{normalize_workspace_key, workspace_label_from_key, UnifiedMessage};
use crate::message_cache::{
    CacheIdentity, CachedSourceEntry, FingerprintStatus, SourceFingerprint, SourceMessageCache,
};
use crate::pricing::PricingService;
use crate::TokenBreakdown;
use rusqlite::Connection;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::Path;
use tracing::warn;

pub(crate) const ZED_HOSTED_PROVIDER: &str = "zed.dev";
const OPENAI_SUBSCRIBED_PROVIDER: &str = "openai-subscribed";
const MAX_ZED_THREAD_JSON_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Debug)]
struct ZedThreadRow {
    id: String,
    updated_at: String,
    created_at: Option<String>,
    folder_paths: Option<String>,
    folder_paths_order: Option<String>,
    data_type: String,
    data: Vec<u8>,
}

pub fn parse_zed_sqlite(db_path: &Path) -> Vec<UnifiedMessage> {
    scan_zed_threads(db_path)
        .0
        .into_iter()
        .map(|thread| thread.usage)
        .collect()
}

/// The aggregate still belongs to the original thread. The update time is for
/// dating growth between observed snapshots in local reports only.
struct ThreadSnapshot {
    usage: UnifiedMessage,
    updated_at: Option<i64>,
}

fn scan_zed_threads(db_path: &Path) -> (Vec<ThreadSnapshot>, bool) {
    let conn = match open_readonly_sqlite(db_path) {
        Ok(conn) => conn,
        Err(err) => {
            warn!(
                db_path = %db_path.display(),
                error = %err,
                "Failed to open Zed threads database"
            );
            return (Vec::new(), false);
        }
    };

    let query = build_threads_query(db_path, &conn);
    let mut threads = Vec::new();
    let scan = sqlite_for_each_row_on(&conn, db_path, &query, Some("Zed thread"), &mut |row| {
        let thread = ZedThreadRow {
            id: row.get(0)?,
            updated_at: row.get(1)?,
            created_at: row.get(2)?,
            folder_paths: row.get(3)?,
            folder_paths_order: row.get(4)?,
            data_type: row.get(5)?,
            data: row.get(6)?,
        };
        if let Some(snapshot) = parse_thread_row(db_path, thread) {
            threads.push(snapshot);
        }
        Ok(())
    });

    (threads, scan.completed())
}

fn build_threads_query(db_path: &Path, conn: &Connection) -> String {
    let columns = thread_columns(db_path, conn);
    let created_at = optional_column(&columns, "created_at");
    let folder_paths = optional_column(&columns, "folder_paths");
    let folder_paths_order = optional_column(&columns, "folder_paths_order");

    format!(
        "SELECT id, updated_at, {created_at}, {folder_paths}, {folder_paths_order}, data_type, data FROM threads"
    )
}

fn optional_column(columns: &HashSet<String>, column: &'static str) -> &'static str {
    if columns.contains(column) {
        column
    } else {
        "NULL"
    }
}

fn thread_columns(db_path: &Path, conn: &Connection) -> HashSet<String> {
    let mut columns = HashSet::new();
    // Quiet: a database without a `threads` table is simply not a Zed thread
    // store, which the caller already handles by querying NULL columns.
    sqlite_for_each_row_on(
        conn,
        db_path,
        "PRAGMA table_info(threads)",
        None,
        &mut |row| {
            columns.insert(row.get::<_, String>(1)?);
            Ok(())
        },
    );
    columns
}

fn parse_thread_row(db_path: &Path, row: ZedThreadRow) -> Option<ThreadSnapshot> {
    let json = match decode_thread_json(&row.data_type, &row.data) {
        Ok(json) => json,
        Err(err) => {
            warn!(
                db_path = %db_path.display(),
                thread_id = %row.id,
                error = %err,
                "Failed to decode Zed thread payload"
            );
            return None;
        }
    };

    let thread: Value = match serde_json::from_slice(&json) {
        Ok(thread) => thread,
        Err(err) => {
            warn!(
                db_path = %db_path.display(),
                thread_id = %row.id,
                error = %err,
                "Failed to parse Zed thread JSON"
            );
            return None;
        }
    };

    if thread
        .get("imported")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return None;
    }

    let model = thread.get("model")?;
    let (provider, billing_origin) = match model
        .get("provider")?
        .as_str()?
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        ZED_HOSTED_PROVIDER => (
            ZED_HOSTED_PROVIDER,
            super::BillingIdentityOrigin::KnownHostedChannel,
        ),
        OPENAI_SUBSCRIBED_PROVIDER => (
            OPENAI_SUBSCRIBED_PROVIDER,
            super::BillingIdentityOrigin::ExplicitSession,
        ),
        _ => return None,
    };

    let model_id = model.get("model")?.as_str()?.trim();
    if model_id.is_empty() {
        return None;
    }

    let subscribed = provider == OPENAI_SUBSCRIBED_PROVIDER;
    let (tokens, message_count) = thread_usage(&thread, subscribed)?;
    let timestamp = timestamp_ms(&row, &thread)?;

    let mut message = UnifiedMessage::new_with_dedup(
        "zed",
        model_id,
        provider,
        row.id.clone(),
        timestamp,
        tokens,
        0.0,
        Some(format!("zed:{}", row.id)),
    )
    .with_billing(Some(provider), billing_origin);
    message.message_count = message_count;
    if subscribed {
        message.session_title = thread
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(Into::into);
    }

    if let Some(workspace_key) = workspace_key_from_folders(
        row.folder_paths.as_deref(),
        row.folder_paths_order.as_deref(),
    ) {
        let workspace_label = workspace_label_from_key(&workspace_key);
        message.set_workspace(Some(workspace_key), workspace_label);
    }

    Some(ThreadSnapshot {
        usage: message,
        updated_at: subscribed
            .then(|| parse_timestamp_str(&row.updated_at))
            .flatten(),
    })
}

// A checkpoint is stored alongside its local report rows in the Zed observed
// cache. Its counters and timestamp are the latest source snapshot, never a
// second report row. The submission parser/cache never sees these entries.
const OBSERVATION_CHECKPOINT: &str = "zed-observation-checkpoint";
pub(crate) const OBSERVED_GROWTH_PREFIX: &str = "zed-observed:";

fn is_observation_checkpoint(message: &UnifiedMessage) -> bool {
    message.dedup_key.as_deref() == Some(OBSERVATION_CHECKPOINT)
}

fn observe_usage(threads: Vec<ThreadSnapshot>, previous: &[UnifiedMessage]) -> Vec<UnifiedMessage> {
    let mut by_thread: HashMap<&str, Vec<&UnifiedMessage>> = HashMap::new();
    for row in previous {
        by_thread
            .entry(row.session_id.as_str())
            .or_default()
            .push(row);
    }

    let mut rows = Vec::new();
    for ThreadSnapshot { usage, updated_at } in threads {
        let Some(updated_at) = updated_at.filter(|&time| time >= usage.timestamp) else {
            rows.push(usage);
            continue;
        };
        let mut checkpoint = usage.clone();
        checkpoint.timestamp = updated_at;
        checkpoint.dedup_key = Some(OBSERVATION_CHECKPOINT.to_owned());
        rows.push(checkpoint);

        let prior = by_thread
            .remove(usage.session_id.as_str())
            .unwrap_or_default();
        if let Some((last, history)) = prior.split_first() {
            let same_thread = is_observation_checkpoint(last)
                && last.provider_id == usage.provider_id
                && last.model_id == usage.model_id
                && history
                    .first()
                    .is_some_and(|first| first.timestamp == usage.timestamp)
                && updated_at >= last.timestamp;
            if same_thread {
                if let Some(tokens) = observed_delta(&usage.tokens, &last.tokens) {
                    let count = usage.message_count - last.message_count;
                    let grew = tokens.total() != 0 || count > 0;
                    if count >= 0 && (!grew || updated_at > last.timestamp) {
                        rows.extend(history.iter().map(|old| {
                            let mut row = usage.clone();
                            row.timestamp = old.timestamp;
                            row.dedup_key.clone_from(&old.dedup_key);
                            row.tokens.clone_from(&old.tokens);
                            row.message_count = old.message_count;
                            row
                        }));
                        if grew {
                            let mut delta = usage;
                            delta.timestamp = updated_at;
                            delta.dedup_key = Some(format!(
                                "{OBSERVED_GROWTH_PREFIX}{}:{updated_at}",
                                delta.session_id
                            ));
                            delta.tokens = tokens;
                            delta.message_count = count;
                            rows.push(delta);
                        }
                        continue;
                    }
                }
            }
        }
        // First observation, a corrected/replaced balance, or no advancing
        // time with which to date growth. Keep the whole live balance.
        rows.push(usage);
    }
    rows
}

pub(crate) fn load_observed_usage(
    path: &Path,
    cache: &mut SourceMessageCache,
    pricing: Option<&PricingService>,
) -> Vec<UnifiedMessage> {
    let identity = CacheIdentity::zed_observed();
    let previous = cache.take(identity, path);
    let status = SourceFingerprint::check_sqlite_path(
        path,
        previous.as_ref().map(|entry| &entry.fingerprint),
    );
    if matches!(status, Some(FingerprintStatus::Unchanged)) {
        let rows = previous.expect("cache hit has an entry").messages;
        return price_observed_rows(rows, pricing);
    }

    let (threads, complete) = scan_zed_threads(path);
    if let Some(FingerprintStatus::Changed(fingerprint)) = status.filter(|_| complete) {
        if matches!(
            SourceFingerprint::check_sqlite_path(path, Some(&fingerprint)),
            Some(FingerprintStatus::Unchanged)
        ) {
            let rows = observe_usage(
                threads,
                previous
                    .as_ref()
                    .map_or(&[], |entry| entry.messages.as_slice()),
            );
            cache.insert(CachedSourceEntry::new(
                identity,
                path,
                fingerprint,
                rows.clone(),
                Vec::new(),
                None,
            ));
            return price_observed_rows(rows, pricing);
        }
    }
    price_observed_rows(
        threads.into_iter().map(|thread| thread.usage).collect(),
        pricing,
    )
}

fn price_observed_rows(
    mut rows: Vec<UnifiedMessage>,
    pricing: Option<&PricingService>,
) -> Vec<UnifiedMessage> {
    for thread in rows.chunk_by_mut(|left, right| left.session_id == right.session_id) {
        let (snapshot, slices) = if is_observation_checkpoint(&thread[0]) {
            let (first, rest) = thread.split_first_mut().expect("thread has rows");
            (Some(first), rest)
        } else {
            (None, thread)
        };
        for row in &mut *slices {
            row.refresh_derived_fields();
            crate::apply_pricing_if_available(row, pricing);
        }
        if let Some((pricing, snapshot)) = pricing.zip(snapshot).filter(|_| slices.len() > 1) {
            // A split can cross a pricing tier that the old aggregate hit.
            // Keep the original whole-thread estimate and use the slice
            // estimates as weights when allocating it across dates.
            crate::apply_pricing_if_available(snapshot, Some(pricing));
            let origin = pricing.take_cost_estimate_source(snapshot);
            let split_cost = slices.iter().map(|row| row.cost).sum::<f64>();
            if (split_cost - snapshot.cost).abs() > f64::EPSILON
                && split_cost.is_finite()
                && snapshot.cost.is_finite()
            {
                let mut remaining = snapshot.cost;
                let final_slice = slices.len() - 1;
                for (index, row) in slices.iter_mut().enumerate() {
                    let _ = pricing.take_cost_estimate_source(row);
                    let share = if split_cost > 0.0 {
                        row.cost / split_cost
                    } else {
                        row.tokens.total() as f64 / snapshot.tokens.total() as f64
                    };
                    row.cost = if index == final_slice {
                        remaining
                    } else {
                        (snapshot.cost * share).min(remaining)
                    };
                    remaining -= row.cost;
                    row.cost_source = snapshot.cost_source;
                    row.estimate_status = snapshot.estimate_status;
                    if let Some(origin) = origin {
                        pricing.record_cost_estimate_source(row, origin);
                    }
                }
            }
        }
    }
    rows.retain(|row| !is_observation_checkpoint(row));
    rows
}

fn observed_delta(current: &TokenBreakdown, previous: &TokenBreakdown) -> Option<TokenBreakdown> {
    let delta = TokenBreakdown {
        input: current.input - previous.input,
        output: current.output - previous.output,
        cache_read: current.cache_read - previous.cache_read,
        cache_write: current.cache_write - previous.cache_write,
        cache_write_1h: current.cache_write_1h - previous.cache_write_1h,
        reasoning: current.reasoning - previous.reasoning,
    };
    (delta == delta.clamped_non_negative()).then_some(delta)
}

fn decode_thread_json(data_type: &str, data: &[u8]) -> Result<Vec<u8>, String> {
    match data_type.trim().to_ascii_lowercase().as_str() {
        "json" => {
            if data.len() as u64 > MAX_ZED_THREAD_JSON_BYTES {
                return Err(format!(
                    "decoded thread payload exceeds {} bytes",
                    MAX_ZED_THREAD_JSON_BYTES
                ));
            }
            Ok(data.to_vec())
        }
        "zstd" => {
            let decoder = zstd::Decoder::new(data).map_err(|err| err.to_string())?;
            let mut decoded = Vec::new();
            decoder
                .take(MAX_ZED_THREAD_JSON_BYTES + 1)
                .read_to_end(&mut decoded)
                .map_err(|err| err.to_string())?;
            if decoded.len() as u64 > MAX_ZED_THREAD_JSON_BYTES {
                return Err(format!(
                    "decoded thread payload exceeds {} bytes",
                    MAX_ZED_THREAD_JSON_BYTES
                ));
            }
            Ok(decoded)
        }
        other => Err(format!("unsupported data_type {other:?}")),
    }
}

fn thread_usage(thread: &Value, prefer_cumulative: bool) -> Option<(TokenBreakdown, i32)> {
    let (request_usage, request_count) = sum_request_token_usage(thread.get("request_token_usage"));
    let cumulative = thread
        .get("cumulative_token_usage")
        .and_then(token_usage_from_value)
        .filter(|usage| usage.total() > 0);
    // The per-turn map can retain only the last request in a native agent loop.
    if prefer_cumulative {
        if let Some(usage) = cumulative {
            return Some((usage, request_count.max(1)));
        }
    }
    if request_usage.total() > 0 {
        return Some((request_usage, request_count.max(1)));
    }

    cumulative.map(|usage| (usage, 1))
}

fn sum_request_token_usage(value: Option<&Value>) -> (TokenBreakdown, i32) {
    let mut total = TokenBreakdown::default();
    let mut count = 0_i32;

    let Some(value) = value else {
        return (total, count);
    };

    let usages: Box<dyn Iterator<Item = &Value> + '_> = match value {
        Value::Object(map) => Box::new(map.values()),
        Value::Array(values) => Box::new(values.iter()),
        _ => return (total, count),
    };

    for usage_value in usages {
        let Some(usage) = token_usage_from_value(usage_value) else {
            continue;
        };
        if usage.total() <= 0 {
            continue;
        }
        total += &usage;
        count = count.saturating_add(1);
    }

    (total, count)
}

// Zed persists `language_model::TokenUsage`, which currently stores only
// input/output/cache fields in `threads.db`. Until upstream adds a dedicated
// reasoning token field there, `reasoning` stays zero in Tokscale.
fn token_usage_from_value(value: &Value) -> Option<TokenBreakdown> {
    Some(TokenBreakdown {
        input: usage_field(value, "input_tokens"),
        output: usage_field(value, "output_tokens"),
        cache_read: usage_field(value, "cache_read_input_tokens"),
        cache_write: usage_field(value, "cache_creation_input_tokens"),
        cache_write_1h: 0,
        reasoning: 0,
    })
}

fn usage_field(value: &Value, field: &str) -> i64 {
    let Some(value) = value.get(field) else {
        return 0;
    };

    let parsed = value
        .as_i64()
        .or_else(|| value.as_u64().map(|n| i64::try_from(n).unwrap_or(i64::MAX)))
        .or_else(|| value.as_str().and_then(|text| text.parse::<i64>().ok()))
        .unwrap_or(0);

    parsed.max(0)
}

fn timestamp_ms(row: &ZedThreadRow, thread: &Value) -> Option<i64> {
    row.created_at
        .as_deref()
        .and_then(parse_timestamp_str)
        .or_else(|| parse_timestamp_str(&row.updated_at))
        .or_else(|| {
            thread
                .get("updated_at")
                .and_then(Value::as_str)
                .and_then(parse_timestamp_str)
        })
}

fn workspace_key_from_folders(paths: Option<&str>, order: Option<&str>) -> Option<String> {
    let paths: Vec<&str> = paths?
        .lines()
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .collect();
    if paths.is_empty() {
        return None;
    }

    let selected = order
        .and_then(|order| first_ordered_path_index(order, paths.len()))
        .and_then(|index| paths.get(index).copied())
        .unwrap_or(paths[0]);

    normalize_workspace_key(selected)
}

fn first_ordered_path_index(order: &str, path_count: usize) -> Option<usize> {
    order
        .split(',')
        .map(str::trim)
        .enumerate()
        .filter_map(|(index, order)| {
            let order = order.parse::<usize>().ok()?;
            (index < path_count).then_some((index, order))
        })
        .min_by_key(|(_, order)| *order)
        .map(|(index, _)| index)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{params, Connection};
    use serde_json::json;
    use std::fs;
    use tempfile::TempDir;

    fn create_threads_db(dir: &TempDir) -> (std::path::PathBuf, Connection) {
        let db_path = dir.path().join("threads.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE threads (
                id TEXT PRIMARY KEY,
                summary TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                data_type TEXT NOT NULL,
                data BLOB NOT NULL,
                parent_id TEXT,
                folder_paths TEXT,
                folder_paths_order TEXT,
                created_at TEXT
            );
            "#,
        )
        .unwrap();
        (db_path, conn)
    }

    fn thread_json(provider: &str, model: &str, request_token_usage: Value) -> String {
        json!({
            "version": "0.3.0",
            "title": "Test thread",
            "messages": [],
            "updated_at": "2026-05-01T12:30:00Z",
            "request_token_usage": request_token_usage,
            "cumulative_token_usage": {
                "input_tokens": 999,
                "output_tokens": 999
            },
            "model": {
                "provider": provider,
                "model": model
            },
            "imported": false
        })
        .to_string()
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_thread(
        conn: &Connection,
        id: &str,
        json: &str,
        data_type: &str,
        updated_at: &str,
        created_at: Option<&str>,
        folder_paths: Option<&str>,
        folder_paths_order: Option<&str>,
    ) {
        let data = match data_type {
            "zstd" => zstd::encode_all(json.as_bytes(), 3).unwrap(),
            "json" => json.as_bytes().to_vec(),
            _ => panic!("unsupported test data_type"),
        };

        conn.execute(
            r#"
            INSERT INTO threads (
                id, summary, updated_at, data_type, data, created_at, folder_paths, folder_paths_order
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
            "#,
            params![
                id,
                "Test thread",
                updated_at,
                data_type,
                data,
                created_at,
                folder_paths,
                folder_paths_order
            ],
        )
        .unwrap();
    }

    #[test]
    fn parse_zed_sqlite_reads_zstd_hosted_thread_usage() {
        let dir = TempDir::new().unwrap();
        let (db_path, conn) = create_threads_db(&dir);
        let payload = thread_json(
            ZED_HOSTED_PROVIDER,
            "claude-sonnet-4-5",
            json!({
                "user-1": {
                    "input_tokens": 100,
                    "output_tokens": 20,
                    "cache_creation_input_tokens": 5,
                    "cache_read_input_tokens": 10
                },
                "user-2": {
                    "input_tokens": 50,
                    "output_tokens": 7
                }
            }),
        );
        insert_thread(
            &conn,
            "thread-1",
            &payload,
            "zstd",
            "2026-05-01T12:30:00Z",
            Some("2026-05-01T12:00:00Z"),
            Some("/workspace/a\n/workspace/b"),
            Some("1,0"),
        );

        let messages = parse_zed_sqlite(&db_path);

        assert_eq!(messages.len(), 1);
        let message = &messages[0];
        assert_eq!(message.client, "zed");
        assert_eq!(message.provider_id, ZED_HOSTED_PROVIDER);
        assert_eq!(message.model_id, "claude-sonnet-4-5");
        assert_eq!(message.session_id, "thread-1");
        assert_eq!(
            message.timestamp,
            parse_timestamp_str("2026-05-01T12:00:00Z").unwrap()
        );
        assert_eq!(message.tokens.input, 150);
        assert_eq!(message.tokens.output, 27);
        assert_eq!(message.tokens.cache_write, 5);
        assert_eq!(message.tokens.cache_read, 10);
        assert_eq!(message.message_count, 2);
        assert_eq!(message.workspace_key.as_deref(), Some("/workspace/b"));
        assert_eq!(message.workspace_label.as_deref(), Some("b"));
        assert_eq!(message.dedup_key.as_deref(), Some("zed:thread-1"));
    }

    #[test]
    fn parse_zed_sqlite_skips_non_hosted_threads() {
        let dir = TempDir::new().unwrap();
        let (db_path, conn) = create_threads_db(&dir);
        let payload = thread_json(
            "anthropic",
            "claude-sonnet-4-5",
            json!({
                "user-1": {
                    "input_tokens": 100,
                    "output_tokens": 20
                }
            }),
        );
        insert_thread(
            &conn,
            "thread-1",
            &payload,
            "zstd",
            "2026-05-01T12:30:00Z",
            None,
            None,
            None,
        );

        assert!(parse_zed_sqlite(&db_path).is_empty());
    }

    #[test]
    fn parse_zed_sqlite_counts_native_subscription_usage_once() {
        let dir = TempDir::new().unwrap();
        let (db_path, conn) = create_threads_db(&dir);
        let payload = thread_json(
            OPENAI_SUBSCRIBED_PROVIDER,
            "gpt-5.2",
            json!({"user-1": {"input_tokens": 100, "output_tokens": 20}}),
        );
        let mut imported: Value = serde_json::from_str(&payload).unwrap();
        imported["imported"] = json!(true);
        for (id, data) in [("native", payload), ("imported", imported.to_string())] {
            insert_thread(
                &conn,
                id,
                &data,
                "zstd",
                "2026-05-01T12:30:00Z",
                None,
                None,
                None,
            );
        }

        let messages = parse_zed_sqlite(&db_path);
        assert_eq!(messages.len(), 1);
        let message = &messages[0];
        assert_eq!(message.provider_id, OPENAI_SUBSCRIBED_PROVIDER);
        assert_eq!(
            message.billing_identity.id(),
            Some(OPENAI_SUBSCRIBED_PROVIDER)
        );
        assert_eq!(message.tokens.total(), 1998);
        assert_eq!(message.session_title.as_deref(), Some("Test thread"));
        assert_eq!(message.dedup_key.as_deref(), Some("zed:native"));
    }

    #[test]
    fn parse_zed_sqlite_uses_cumulative_usage_when_request_usage_is_absent() {
        let dir = TempDir::new().unwrap();
        let (db_path, conn) = create_threads_db(&dir);
        let payload = json!({
            "version": "0.3.0",
            "title": "Test thread",
            "messages": [],
            "updated_at": "2026-05-01T12:30:00Z",
            "request_token_usage": {},
            "cumulative_token_usage": {
                "input_tokens": 12,
                "output_tokens": 3,
                "cache_creation_input_tokens": 2,
                "cache_read_input_tokens": 4
            },
            "model": {
                "provider": ZED_HOSTED_PROVIDER,
                "model": "gpt-5.2"
            },
            "imported": false
        })
        .to_string();
        insert_thread(
            &conn,
            "thread-1",
            &payload,
            "json",
            "2026-05-01T12:30:00Z",
            None,
            None,
            None,
        );

        let messages = parse_zed_sqlite(&db_path);

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.input, 12);
        assert_eq!(messages[0].tokens.output, 3);
        assert_eq!(messages[0].tokens.cache_write, 2);
        assert_eq!(messages[0].tokens.cache_read, 4);
        assert_eq!(messages[0].message_count, 1);
    }

    #[test]
    fn parse_zed_sqlite_supports_pre_created_at_schema() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("threads.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE threads (
                id TEXT PRIMARY KEY,
                summary TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                data_type TEXT NOT NULL,
                data BLOB NOT NULL
            );
            "#,
        )
        .unwrap();
        let payload = thread_json(
            ZED_HOSTED_PROVIDER,
            "gpt-5.2",
            json!({
                "user-1": {
                    "input_tokens": 12,
                    "output_tokens": 3
                }
            }),
        );
        let data = zstd::encode_all(payload.as_bytes(), 3).unwrap();
        conn.execute(
            "INSERT INTO threads (id, summary, updated_at, data_type, data) VALUES (?1, ?2, ?3, ?4, ?5)",
            params!["thread-1", "Test thread", "2026-05-01T12:30:00Z", "zstd", data],
        )
        .unwrap();

        let messages = parse_zed_sqlite(&db_path);

        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].timestamp,
            parse_timestamp_str("2026-05-01T12:30:00Z").unwrap()
        );
    }

    #[test]
    fn workspace_key_from_folders_uses_original_order_when_available() {
        assert_eq!(
            workspace_key_from_folders(Some("/sorted/a\n/sorted/b"), Some("1,0")).as_deref(),
            Some("/sorted/b")
        );
        assert_eq!(
            workspace_key_from_folders(Some("/sorted/a\n/sorted/b"), None).as_deref(),
            Some("/sorted/a")
        );
    }

    #[test]
    fn decode_thread_json_rejects_unknown_data_type() {
        let err = decode_thread_json("brotli", b"{}").unwrap_err();
        assert!(err.contains("unsupported data_type"));
    }

    #[test]
    fn parse_zed_sqlite_returns_empty_for_missing_database() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("missing.db");
        assert!(parse_zed_sqlite(&missing).is_empty());
        fs::create_dir_all(dir.path().join("threads")).unwrap();
    }
}

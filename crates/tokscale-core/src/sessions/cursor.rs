//! Cursor IDE session parser
//!
//! Parses usage files cached locally at ~/.config/tokscale/cursor-cache/ (or `$TOKSCALE_CONFIG_DIR/cursor-cache/` when set).
//! The active account's cache is `usage.json` (or legacy `usage.csv`);
//! additional accounts use `usage.account-<sha256>.json` with exact-owner metadata.
//! Unmarked legacy JSON/CSV caches remain readable until the CLI preserves them
//! in archive/ and independently refetches the saved accounts.
//!
//! JSON (preferred) comes from the dashboard `get-filtered-usage-events`
//! endpoint. Each event carries a real `conversationId`, so sessions are keyed
//! by the Cursor session UUID instead of a synthetic timestamp bucket.
//!
//! CSV (legacy) formats, still parsed for caches written before the JSON switch:
//! - v1 (old): Date,Model,Input (w/ Cache Write),Input (w/o Cache Write),Cache Read,Output Tokens,Total Tokens,Cost,Cost to you
//! - v2 (new): Date,Kind,Model,Max Mode,Input (w/ Cache Write),Input (w/o Cache Write),Cache Read,Output Tokens,Total Tokens,Cost
//! - v3 (latest): Date,Cloud Agent ID,Automation ID,Kind,Model,Max Mode,Input (w/ Cache Write),Input (w/o Cache Write),Cache Read,Output Tokens,Total Tokens,Cost

use super::{timestamp_to_date_with_timezone, UnifiedMessage};
use crate::{provider_identity, TokenBreakdown};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::Path;

#[cfg(test)]
use std::path::PathBuf;
#[cfg(test)]
use std::sync::Mutex;

#[cfg(test)]
static PARSE_CURSOR_FILE_CALLS: Mutex<Option<HashMap<PathBuf, usize>>> = Mutex::new(None);

/// Keeps a path-scoped parser counter registered for the lifetime of a test.
///
/// The guard removes only its own root on drop, preventing stale registrations
/// from accumulating or a later test from accidentally observing old counts.
#[cfg(test)]
pub(crate) struct ParseCursorFileCounterGuard {
    root: PathBuf,
}

#[cfg(test)]
impl Drop for ParseCursorFileCounterGuard {
    fn drop(&mut self) {
        let Ok(mut counters) = PARSE_CURSOR_FILE_CALLS.lock() else {
            return;
        };
        if let Some(counters) = counters.as_mut() {
            counters.remove(&self.root);
        }
        if matches!(counters.as_ref(), Some(counters) if counters.is_empty()) {
            *counters = None;
        }
    }
}

#[cfg(test)]
pub(crate) fn register_parse_cursor_file_counter(root: &Path) -> ParseCursorFileCounterGuard {
    let root = root.to_path_buf();
    let inserted = {
        let mut counters = PARSE_CURSOR_FILE_CALLS.lock().unwrap();
        let counters = counters.get_or_insert_with(HashMap::new);
        if counters.contains_key(&root) {
            false
        } else {
            counters.insert(root.clone(), 0);
            true
        }
    };
    assert!(
        inserted,
        "a Cursor parser counter is already registered for this root"
    );
    ParseCursorFileCounterGuard { root }
}

#[cfg(test)]
pub(crate) fn parse_cursor_file_call_count(root: &Path) -> usize {
    PARSE_CURSOR_FILE_CALLS
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|counters| counters.get(root).copied())
        .unwrap_or(0)
}

#[cfg(test)]
fn record_parse_cursor_file_call(path: &Path) {
    let mut counters = PARSE_CURSOR_FILE_CALLS.lock().unwrap();
    if let Some(counters) = counters.as_mut() {
        for (root, count) in counters {
            if path.starts_with(root) {
                *count += 1;
            }
        }
    }
}

fn account_id_from_cursor_cache_path(path: &Path) -> String {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("usage.csv");

    if file_name == "usage.csv" || file_name == "usage.json" {
        return "active".to_string();
    }

    if let Some(stem) = file_name
        .strip_prefix("usage.")
        .and_then(|s| s.strip_suffix(".csv").or_else(|| s.strip_suffix(".json")))
    {
        // Keep it simple/ASCII. The CLI already sanitizes file names.
        let cleaned = stem
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                    c
                } else {
                    '-'
                }
            })
            .collect::<String>();
        if cleaned.is_empty() {
            return "unknown".to_string();
        }
        return cleaned;
    }

    "unknown".to_string()
}

/// Provider inference from model name
fn infer_provider(model: &str) -> &'static str {
    // Delimiter-aware inference so a model id that only contains a provider
    // family as a substring isn't misattributed (which would apply the wrong
    // pricing). Both the JSON and CSV lanes flow through here.
    provider_identity::inferred_provider_from_model_delimited(model).unwrap_or("cursor")
}

/// One row of `usageEventsDisplay`. Only the fields tokscale consumes are
/// modeled; unknown fields are ignored so upstream additions don't break parsing.
///
/// The field order is a contract: serde also accepts a row in positional form
/// (a JSON array whose entries fill the fields in this order), so a field
/// added here has to keep its position stable.
#[derive(Debug, Deserialize)]
struct CursorUsageEvent {
    #[serde(rename = "conversationId", default)]
    conversation_id: Option<String>,
    /// Unix milliseconds. Cursor sends this as a string, but a number is
    /// tolerated too via [`parse_ms_timestamp`].
    #[serde(default)]
    timestamp: Option<serde_json::Value>,
    #[serde(default)]
    model: Option<String>,
    /// Authoritative amount billed, in cents. Cursor may send it as an integer,
    /// a float, or a numeric string, so it is coerced leniently.
    #[serde(
        rename = "chargedCents",
        default,
        deserialize_with = "de_opt_f64_lenient"
    )]
    charged_cents: Option<f64>,
    #[serde(rename = "tokenUsage", default)]
    token_usage: Option<CursorTokenUsage>,
}

impl CursorUsageEvent {
    fn normalized_model(&self) -> Option<&str> {
        self.model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
    }

    fn normalized_conversation_id(&self) -> Option<&str> {
        self.conversation_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
    }

    fn metered_cents(&self) -> Option<f64> {
        finite_non_negative_cents(self.token_usage.as_ref()?.total_cents)
    }

    fn usable_timestamp(&self) -> Option<i64> {
        self.normalized_model()?;
        let timestamp = self.timestamp.as_ref().map(parse_ms_timestamp).unwrap_or(0);
        (timestamp != 0).then_some(timestamp)
    }
}

/// Return a row's timestamp only when the Cursor report parser accepts the row.
///
/// This shares the full row deserializer and model/timestamp checks with reports.
/// Callers using the timestamp for sync progress must also check plausibility.
pub fn parse_cursor_usage_event_timestamp(value: &serde_json::Value) -> Option<i64> {
    CursorUsageEvent::deserialize(value)
        .ok()?
        .usable_timestamp()
}

/// Return only a legacy row's metered token cost, not its wallet charge.
pub fn parse_cursor_usage_event_metered_cents(value: &serde_json::Value) -> Option<f64> {
    CursorUsageEvent::deserialize(value).ok()?.metered_cents()
}

/// The per-event token breakdown. `cacheWriteTokens` is absent on many events.
/// Counts are coerced leniently so a single float (e.g. `10.0`) or numeric
/// string doesn't fail the whole row.
#[derive(Debug, Deserialize, Default)]
struct CursorTokenUsage {
    #[serde(
        rename = "inputTokens",
        default,
        deserialize_with = "de_opt_i64_lenient"
    )]
    input_tokens: Option<i64>,
    #[serde(
        rename = "outputTokens",
        default,
        deserialize_with = "de_opt_i64_lenient"
    )]
    output_tokens: Option<i64>,
    #[serde(
        rename = "cacheReadTokens",
        default,
        deserialize_with = "de_opt_i64_lenient"
    )]
    cache_read_tokens: Option<i64>,
    #[serde(
        rename = "cacheWriteTokens",
        default,
        deserialize_with = "de_opt_i64_lenient"
    )]
    cache_write_tokens: Option<i64>,
    /// The metered cost of this event's tokens, in cents. Cursor's
    /// `aiserver.v1.TokenUsage` carries it next to the token counts and the
    /// discount fields, so it is populated even when the event was plan-included
    /// and the wallet was debited nothing.
    #[serde(
        rename = "totalCents",
        default,
        deserialize_with = "de_opt_f64_lenient"
    )]
    total_cents: Option<f64>,
}

impl CursorTokenUsage {
    fn token_breakdown(&self) -> TokenBreakdown {
        TokenBreakdown {
            input: self.input_tokens.unwrap_or(0).max(0),
            output: self.output_tokens.unwrap_or(0).max(0),
            cache_read: self.cache_read_tokens.unwrap_or(0).max(0),
            cache_write: self.cache_write_tokens.unwrap_or(0).max(0),
            cache_write_1h: 0,
            reasoning: 0,
        }
    }
}

/// Immutable recognized fields used to match accepted Cursor usage rows.
/// Billing values are deliberately excluded so an incoming correction replaces
/// the cached row. An absent conversation id denotes the synthetic-session
/// fallback within the account's cache; explicit ids remain distinct from it.
#[derive(Debug)]
pub struct CursorUsageEventIdentity {
    pub conversation_id: Option<String>,
    pub model: String,
    pub timestamp: i64,
    pub tokens: TokenBreakdown,
    /// The event's own id, when the row carries one.
    ///
    /// A stable identity for the event itself, so the successive snapshots
    /// Cursor reports for one event are recognized as that one event.
    pub usage_event_id: Option<String>,
}

/// Project a row using the report parser's full deserializer and normalization.
/// Rejected rows return `None` so callers can retain their original identity.
/// Unknown fields are not part of this projection and must be preserved by the
/// caller when matching raw events.
pub fn parse_cursor_usage_event_identity(
    value: &serde_json::Value,
) -> Option<CursorUsageEventIdentity> {
    let event = CursorUsageEvent::deserialize(value).ok()?;
    Some(CursorUsageEventIdentity {
        timestamp: event.usable_timestamp()?,
        model: event.normalized_model()?.to_string(),
        conversation_id: event.normalized_conversation_id().map(str::to_string),
        tokens: event.token_usage.unwrap_or_default().token_breakdown(),
        usage_event_id: cursor_usage_event_id(value),
    })
}

/// Coerce a JSON number/string into `i64`, tolerating floats and numeric
/// strings so one unexpected shape doesn't drop an otherwise valid row.
fn json_value_to_i64(value: &serde_json::Value) -> Option<i64> {
    match value {
        serde_json::Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            trimmed
                .parse::<i64>()
                .ok()
                .or_else(|| trimmed.parse::<f64>().ok().map(|f| f as i64))
        }
        _ => None,
    }
}

/// Coerce a JSON number/string into `f64`, tolerating `$`/`,` in strings.
fn json_value_to_f64(value: &serde_json::Value) -> Option<f64> {
    match value {
        serde_json::Value::Number(n) => n.as_f64(),
        serde_json::Value::String(s) => s.replace(['$', ','], "").trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn de_opt_i64_lenient<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.as_ref().and_then(json_value_to_i64))
}

fn de_opt_f64_lenient<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.as_ref().and_then(json_value_to_f64))
}

/// Parse a Unix-milliseconds timestamp that may arrive as a JSON string or
/// number. A string is tried as base-10 milliseconds first, then as an
/// ISO-8601 / RFC 3339 datetime so either shape the dashboard emits resolves.
fn parse_ms_timestamp(value: &serde_json::Value) -> i64 {
    match value {
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            trimmed
                .parse::<i64>()
                .ok()
                .or_else(|| parse_iso8601_to_ms(trimmed))
                .unwrap_or(0)
        }
        serde_json::Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        _ => 0,
    }
}

/// Parse an ISO-8601 / RFC 3339 datetime string into Unix milliseconds.
fn parse_iso8601_to_ms(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

/// Parse a cost string like "$0.50" or "0.50" as a finite, non-negative number.
///
/// `Some(0.0)` represents an explicit zero from Cursor. Missing, sentinel,
/// invalid, negative, and non-finite values return `None` so callers can distinguish
/// provider-reported zero cost from a row that still needs estimation.
fn parse_finite_cost(cost_str: &str) -> Option<f64> {
    let cleaned = cost_str.replace(['$', ','], "");
    let trimmed = cleaned.trim();

    trimmed
        .parse::<f64>()
        .ok()
        .filter(|cost| cost.is_finite() && *cost >= 0.0)
}

/// Keep a cents figure only when it is finite and non-negative.
///
/// Mirrors `parse_finite_cost` on the CSV lane so both Cursor sources refuse a
/// nonsense amount the same way, leaving the row unknown rather than stamping
/// it provider-reported and immune to repricing.
fn finite_non_negative_cents(cents: Option<f64>) -> Option<f64> {
    cents.filter(|value| value.is_finite() && *value >= 0.0)
}

/// Parse a cost string, defaulting missing or invalid values to zero.
#[cfg(test)]
fn parse_cost(cost_str: &str) -> f64 {
    parse_finite_cost(cost_str).unwrap_or(0.0)
}

/// Parse every accepted row in a Cursor usage cache file.
///
/// `.json` files come from the dashboard usage-events endpoint and are keyed by
/// the real `conversationId`. Repeated snapshots of one JSON event are returned
/// separately with the same Cursor-scoped `dedup_key`; the cached scan lane owns
/// the generation-2 collapse so it can prove both parser generations from the
/// same rows. `.csv` files are the legacy export format and keep the synthetic
/// per-day session id for backward compatibility.
pub fn parse_cursor_file(path: &Path) -> Vec<UnifiedMessage> {
    try_parse_cursor_file(path).unwrap_or_default()
}

/// Parse a Cursor cache with the generation-2 event-snapshot collapse applied.
///
/// Direct consumers outside the cached scan lane use this to retain the report
/// behavior that `parse_cursor_file` provided before recount proofs needed every
/// generation-1 row. The collapse remains per file, matching Cursor parser v4.
pub fn parse_cursor_file_deduped(path: &Path) -> Vec<UnifiedMessage> {
    dedupe_cursor_event_snapshots(parse_cursor_file(path))
}

/// Parse every accepted row like [`parse_cursor_file`], or return `None` when
/// the source cannot be read as a Cursor cache at all (an unreadable file,
/// invalid JSON, no `usageEventsDisplay` array, or a CSV without the Cursor
/// header). An empty `Vec` is a readable cache that holds no usage.
///
/// The scan lane uses this on a cache miss to tell a source it could not read
/// from one that is simply empty. A warm cache hit serves the rows of an
/// unchanged file and needs no read check.
pub(crate) fn parse_cursor_file_checked(path: &Path) -> Option<Vec<UnifiedMessage>> {
    try_parse_cursor_file(path)
}

/// Every full parse of a Cursor cache goes through here, so the test counter
/// sees each one, whichever entry point asked for it.
fn try_parse_cursor_file(path: &Path) -> Option<Vec<UnifiedMessage>> {
    #[cfg(test)]
    record_parse_cursor_file_call(path);

    let is_json = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"));

    if is_json {
        try_parse_cursor_events_json(path)
    } else {
        try_parse_cursor_csv_file(path)
    }
}

/// The event's own identity, when the row carries one.
///
/// Read from the raw row rather than from [`CursorUsageEvent`], whose field
/// order is a contract: a row in positional form (a JSON array) fills that
/// struct's fields in order, so adding the id there would shift every field
/// after it. The id is read from the named field of the raw object instead,
/// which leaves the struct's layout untouched.
fn cursor_usage_event_id(row: &serde_json::Value) -> Option<String> {
    row.get("usageEventId")?
        .as_str()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

/// Parse a Cursor usage events JSON file (dashboard `get-filtered-usage-events`).
///
/// Sessions are keyed by `conversationId` (the Cursor session UUID). Cost comes
/// from the metered `tokenUsage.totalCents`, falling back to `chargedCents`,
/// divided by 100 and marked provider-reported; an event carrying neither is
/// left with an unknown source so local pricing can estimate it. Rows are
/// parsed individually so one malformed entry is skipped rather than discarding
/// the whole cache. Events with no usable `conversationId` fall back to a
/// UTC-stable synthetic per-day id so their cost is never dropped from totals.
///
/// Rows sharing a `usageEventId` are snapshots of one event, not independent
/// events. They are all returned with one Cursor-scoped `dedup_key`; the cached
/// scan lane keeps the lexicographic maximum `(token total, cost)` and records
/// the rest in its recount proof. An id-less legacy row with the same parsed
/// session, model, and timestamp as an identified row receives that same key.
pub fn parse_cursor_events_json(path: &Path) -> Vec<UnifiedMessage> {
    try_parse_cursor_events_json(path).unwrap_or_default()
}

fn try_parse_cursor_events_json(path: &Path) -> Option<Vec<UnifiedMessage>> {
    let content = std::fs::read_to_string(path).ok()?;
    let root: serde_json::Value = serde_json::from_str(&content).ok()?;
    let rows = root.get("usageEventsDisplay")?.as_array()?.clone();

    let account_id = account_id_from_cursor_cache_path(path);
    let mut messages = Vec::with_capacity(rows.len());
    // The snapshot identity of each parsed row, kept alongside its message so
    // the duplicated snapshots of one event can be collapsed afterwards.
    let mut snapshot_ids: Vec<Option<String>> = Vec::with_capacity(rows.len());

    for row in rows {
        // The event id is read before the row is consumed by the deserializer.
        let usage_event_id = cursor_usage_event_id(&row);

        // Deserialize each row on its own so one malformed entry (an unexpected
        // type in a single field) skips just that row instead of discarding the
        // entire cache.
        let event: CursorUsageEvent = match serde_json::from_value(row) {
            Ok(event) => event,
            Err(_) => continue,
        };

        let Some(timestamp) = event.usable_timestamp() else {
            continue;
        };
        let model = event.normalized_model().expect("usable model");

        // Prefer the real Cursor session UUID; fall back to the legacy synthetic
        // per-day id only when the event carries no usable conversation id, so
        // its cost still lands in the account's totals.
        let session_id = match event.normalized_conversation_id() {
            Some(id) => id.to_string(),
            None => format!(
                "cursor-{}-{}",
                account_id,
                timestamp_to_date_with_timezone(timestamp, &chrono::Utc)
            ),
        };

        let default_usage = CursorTokenUsage::default();
        let token_usage = event.token_usage.as_ref().unwrap_or(&default_usage);

        // Cursor reports two different amounts. `tokenUsage.totalCents` is the
        // metered cost of the event's own tokens; `chargedCents` is what the
        // wallet was debited. They agree whenever the user pays, and diverge
        // exactly on plan-included / free-credit rows, where nothing is billed
        // but the usage still cost something. Prefer the metered figure so those
        // rows keep Cursor's own number instead of falling through to local
        // pricing, which refuses the router labels `auto`/`agent_review` (#1062)
        // and would drop them into the unpriced bucket at $0.00.
        let metered_cents = event
            .metered_cents()
            .or_else(|| finite_non_negative_cents(event.charged_cents));
        let cost = metered_cents.map(|cents| cents / 100.0);

        let mut message = UnifiedMessage::new(
            "cursor",
            model,
            infer_provider(model),
            session_id,
            timestamp,
            token_usage.token_breakdown(),
            cost.unwrap_or(0.0).max(0.0),
        )
        .with_billing(
            Some("cursor"),
            super::BillingIdentityOrigin::KnownHostedChannel,
        );
        if cost.is_some() {
            message.mark_provider_reported_cost();
        }
        snapshot_ids.push(usage_event_id);
        messages.push(message);
    }

    assign_cursor_event_dedup_keys(&mut messages, &snapshot_ids);
    Some(messages)
}

const CURSOR_EVENT_DEDUP_PREFIX: &str = "cursor-event:";

/// Whether a message key marks snapshots that generation 2 collapses.
pub(crate) fn is_cursor_event_dedup_key(key: Option<&str>) -> bool {
    key.is_some_and(|key| key.starts_with(CURSOR_EVENT_DEDUP_PREFIX))
}

/// Mark repeated snapshots of one Cursor event with one per-file key.
///
/// Cursor's usage-events payload is a log of *snapshots*, not of independent
/// events: the same event is reported again with its running token totals. An
/// id-less legacy row with the same parsed session id, model, and timestamp as
/// an identified row joins that event. If several identified ids share the
/// fallback identity, the smallest id wins for only the id-less rows; distinct
/// identified events remain distinct. Unmatched id-less rows stay unkeyed.
fn assign_cursor_event_dedup_keys(
    messages: &mut [UnifiedMessage],
    snapshot_ids: &[Option<String>],
) {
    let mut identified_by_fallback: HashMap<(super::SharedStr, super::SharedStr, i64), String> =
        HashMap::new();
    for (message, snapshot_id) in messages.iter().zip(snapshot_ids) {
        let Some(snapshot_id) = snapshot_id.as_ref() else {
            continue;
        };
        identified_by_fallback
            .entry((
                message.session_id.clone(),
                message.model_id.clone(),
                message.timestamp,
            ))
            .and_modify(|current| {
                if snapshot_id < current {
                    current.clone_from(snapshot_id);
                }
            })
            .or_insert_with(|| snapshot_id.clone());
    }

    for (message, snapshot_id) in messages.iter_mut().zip(snapshot_ids) {
        let fallback_key = (
            message.session_id.clone(),
            message.model_id.clone(),
            message.timestamp,
        );
        let event_id = snapshot_id
            .as_ref()
            .or_else(|| identified_by_fallback.get(&fallback_key));
        if let Some(event_id) = event_id {
            message.dedup_key = Some(format!("{CURSOR_EVENT_DEDUP_PREFIX}{event_id}"));
        }
    }
}

/// Identify the one generation-2 survivor in each per-file Cursor event group.
///
/// The winner is the lexicographic maximum `(token total, cost)`, with the
/// earliest row winning exact ties. Returned indices retain source order, so
/// filtering by this mask reproduces the parser-v4 report order exactly.
pub(crate) fn cursor_event_snapshot_keep_mask(messages: &[UnifiedMessage]) -> Vec<bool> {
    let mut keep = vec![true; messages.len()];
    let mut surviving: HashMap<String, usize> = HashMap::new();

    for (index, message) in messages.iter().enumerate() {
        let Some(key) = message
            .dedup_key
            .as_ref()
            .filter(|key| is_cursor_event_dedup_key(Some(key)))
        else {
            continue;
        };
        match surviving.get(key).copied() {
            Some(current) => {
                // Parser v4 ranked the raw rows before local pricing. Preserve
                // that contract on both cold and warm lanes: an estimated cost
                // must not win an equal-token tie that raw unknown cost did not.
                let rank = |message: &UnifiedMessage| {
                    (
                        message.tokens.total(),
                        if message.has_authoritative_cost() {
                            message.cost
                        } else {
                            0.0
                        },
                    )
                };
                let is_larger = rank(message) > rank(&messages[current]);
                if is_larger {
                    keep[current] = false;
                    surviving.insert(key.clone(), index);
                } else {
                    keep[index] = false;
                }
            }
            None => {
                surviving.insert(key.clone(), index);
            }
        }
    }

    keep
}

fn dedupe_cursor_event_snapshots(messages: Vec<UnifiedMessage>) -> Vec<UnifiedMessage> {
    let keep = cursor_event_snapshot_keep_mask(&messages);
    messages
        .into_iter()
        .zip(keep)
        .filter_map(|(message, keep)| keep.then_some(message))
        .collect()
}

/// Parse a Cursor usage CSV file
///
/// Handles both formats:
/// - New: Date,Kind,Model,Max Mode,Input (w/ Cache Write),Input (w/o Cache Write),Cache Read,Output Tokens,Total Tokens,Cost
/// - Old: Date,Model,Input (w/ Cache Write),Input (w/o Cache Write),Cache Read,Output Tokens,Total Tokens,Cost,Cost to you
fn try_parse_cursor_csv_file(path: &Path) -> Option<Vec<UnifiedMessage>> {
    let content = std::fs::read_to_string(path).ok()?;

    let mut messages = Vec::with_capacity(128);
    let mut lines = content.lines();

    // Parse header line to determine column indices.
    let header = lines.next()?;

    // A scanner match with no Cursor header is not readable Cursor history.
    if !header.contains("Date") || !header.contains("Model") {
        return None;
    }

    // Detect format by checking for "Kind" column and column count
    let header_fields: Vec<&str> = parse_csv_line(header);
    let has_kind_column = header_fields.iter().any(|f| f.trim() == "Kind");
    let column_count = header_fields.len();

    // Column indices based on format
    let (
        model_idx,
        input_cache_write_idx,
        input_no_cache_idx,
        cache_read_idx,
        output_idx,
        cost_idx,
    ) = if has_kind_column && column_count >= 11 {
        // v3 format: Date,Cloud Agent ID,Automation ID,Kind,Model,...
        (4, 6, 7, 8, 9, 11)
    } else if has_kind_column {
        // v2 format: Date,Kind,Model,Max Mode,Input (w/ Cache Write),...
        (2, 4, 5, 6, 7, 9)
    } else {
        // v1 format: Date,Model,Input (w/ Cache Write),...
        (1, 2, 3, 4, 5, 7)
    };
    if column_count <= cost_idx {
        return None;
    }

    let account_id = account_id_from_cursor_cache_path(path);

    for line in lines {
        if line.trim().is_empty() {
            continue;
        }

        // Parse CSV line (simple parsing, handles quoted fields)
        let fields: Vec<&str> = parse_csv_line(line);

        // Need at least enough columns for the format
        let min_fields = cost_idx + 1;
        if fields.len() < min_fields {
            continue;
        }

        let date_str = fields[0].trim().trim_matches('"');
        let model = fields[model_idx].trim().trim_matches('"');
        let input_with_cache_write: i64 = fields[input_cache_write_idx]
            .trim()
            .trim_matches('"')
            .parse()
            .unwrap_or(0);
        let input_without_cache_write: i64 = fields[input_no_cache_idx]
            .trim()
            .trim_matches('"')
            .parse()
            .unwrap_or(0);
        let cache_read: i64 = fields[cache_read_idx]
            .trim()
            .trim_matches('"')
            .parse()
            .unwrap_or(0);
        let output_tokens: i64 = fields[output_idx]
            .trim()
            .trim_matches('"')
            .parse()
            .unwrap_or(0);
        let cost_str = fields[cost_idx].trim().trim_matches('"');
        let cost = parse_finite_cost(cost_str);

        // Skip empty or errored entries
        if model.is_empty() {
            continue;
        }

        // Parse timestamp from date string
        let timestamp = parse_date_to_timestamp(date_str);
        if timestamp == 0 {
            continue;
        }

        // Cursor exports independent token buckets rather than cumulative totals.
        let mut message = UnifiedMessage::new(
            "cursor",
            model,
            infer_provider(model),
            format!("cursor-{}-{}", account_id, date_str),
            timestamp,
            TokenBreakdown {
                input: input_without_cache_write.max(0),
                output: output_tokens.max(0),
                cache_read: cache_read.max(0),
                cache_write: input_with_cache_write.max(0),
                cache_write_1h: 0,
                reasoning: 0,
            },
            cost.unwrap_or(0.0).max(0.0),
        )
        .with_billing(
            Some("cursor"),
            super::BillingIdentityOrigin::KnownHostedChannel,
        );
        if cost.is_some() {
            message.mark_provider_reported_cost();
        }
        messages.push(message);
    }

    Some(messages)
}

/// Simple CSV line parser that handles quoted fields
fn parse_csv_line(line: &str) -> Vec<&str> {
    let mut fields = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    let bytes = line.as_bytes();

    for (i, &byte) in bytes.iter().enumerate() {
        match byte {
            b'"' => in_quotes = !in_quotes,
            b',' if !in_quotes => {
                fields.push(&line[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }

    // Add the last field
    if start <= line.len() {
        fields.push(&line[start..]);
    }

    fields
}

/// Parse a date string to Unix milliseconds timestamp
fn parse_date_to_timestamp(date_str: &str) -> i64 {
    use chrono::{NaiveDate, NaiveDateTime, TimeZone, Utc};

    // Try ISO 8601 format with milliseconds: "2025-02-05T12:00:00.123Z"
    if let Ok(dt) = NaiveDateTime::parse_from_str(date_str, "%Y-%m-%dT%H:%M:%S%.3fZ") {
        return Utc.from_utc_datetime(&dt).timestamp_millis();
    }

    // Try ISO 8601 format with time: "2025-02-05T12:00:00Z"
    if let Ok(dt) = NaiveDateTime::parse_from_str(date_str, "%Y-%m-%dT%H:%M:%SZ") {
        return Utc.from_utc_datetime(&dt).timestamp_millis();
    }

    // Try ISO 8601 format with milliseconds without Z: "2025-02-05T12:00:00.123"
    if let Ok(dt) = NaiveDateTime::parse_from_str(date_str, "%Y-%m-%dT%H:%M:%S%.3f") {
        return Utc.from_utc_datetime(&dt).timestamp_millis();
    }

    // Try ISO 8601 format with time without Z: "2025-02-05T12:00:00"
    if let Ok(dt) = NaiveDateTime::parse_from_str(date_str, "%Y-%m-%dT%H:%M:%S") {
        return Utc.from_utc_datetime(&dt).timestamp_millis();
    }

    // Date-only format: "2025-02-05" - use noon UTC (12:00:00Z)
    // Noon keeps the local date stable for all timezones from UTC-12 to UTC+14,
    // so filtering by local day boundaries won't shift the record to an adjacent day.
    if let Ok(date) = NaiveDate::parse_from_str(date_str, "%Y-%m-%d") {
        let dt = date.and_hms_opt(12, 0, 0).unwrap();
        return Utc.from_utc_datetime(&dt).timestamp_millis();
    }

    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_duplicate_parse_counter_registration_does_not_poison_sibling() {
        let root = tempfile::tempdir().unwrap();
        let sibling = tempfile::tempdir().unwrap();
        let _root_counter = register_parse_cursor_file_counter(root.path());

        let duplicate = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _duplicate_counter = register_parse_cursor_file_counter(root.path());
        }));
        assert!(duplicate.is_err());
        assert_eq!(parse_cursor_file_call_count(root.path()), 0);

        let _sibling_counter = register_parse_cursor_file_counter(sibling.path());
        record_parse_cursor_file_call(&sibling.path().join("usage.csv"));
        assert_eq!(parse_cursor_file_call_count(sibling.path()), 1);
    }

    fn cursor_snapshot_row(
        timestamp: i64,
        usage_event_id: Option<&str>,
        input_tokens: i64,
        charged_cents: f64,
    ) -> serde_json::Value {
        let mut row = serde_json::json!({
            "timestamp": timestamp.to_string(),
            "model": "gpt-5",
            "chargedCents": charged_cents,
            "tokenUsage": {
                "inputTokens": input_tokens,
                "outputTokens": 0,
                "totalCents": charged_cents,
            },
            "conversationId": "same-conversation",
        });
        if let Some(usage_event_id) = usage_event_id {
            row["usageEventId"] = serde_json::json!(usage_event_id);
        }
        row
    }

    fn parse_cursor_snapshot_rows(rows: Vec<serde_json::Value>) -> Vec<UnifiedMessage> {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let file_path = temp_dir.path().join("usage.json");
        let json = serde_json::json!({"usageEventsDisplay": rows});
        std::fs::write(&file_path, serde_json::to_vec(&json).unwrap()).unwrap();
        parse_cursor_file_deduped(&file_path)
    }

    #[test]
    fn test_parse_cursor_events_json_keeps_only_the_largest_snapshot_per_event() {
        // Cursor's usage-events payload reports one event repeatedly, with its
        // running token totals. The rows share a `usageEventId` and a
        // timestamp, so summing them would count the event many times over.
        let json = r#"{
            "usageEventsDisplay": [
                {
                    "timestamp": "1792841120156",
                    "model": "gemini-3.8-flash-high",
                    "usageEventId": "452fb2c1-c17e-4a0f-9b99-95a98967cfed",
                    "chargedCents": 226.30601501464844,
                    "tokenUsage": {
                        "cacheReadTokens": 10512194,
                        "inputTokens": 1906404,
                        "outputTokens": 11958,
                        "totalCents": 226.30601501464844
                    },
                    "conversationId": "09645c1b-1e4b-4c73-8218-f7dd143eaaab"
                },
                {
                    "timestamp": "1792841120156",
                    "model": "gemini-3.8-flash-high",
                    "usageEventId": "452fb2c1-c17e-4a0f-9b99-95a98967cfed",
                    "chargedCents": 214.28521728515625,
                    "tokenUsage": {
                        "cacheReadTokens": 9000000,
                        "inputTokens": 1900000,
                        "outputTokens": 96958,
                        "totalCents": 214.28521728515625
                    },
                    "conversationId": "09645c1b-1e4b-4c73-8218-f7dd143eaaab"
                },
                {
                    "timestamp": "1792841120156",
                    "model": "gemini-3.8-flash-high",
                    "usageEventId": "452fb2c1-c17e-4a0f-9b99-95a98967cfed",
                    "chargedCents": 33.39442443847656,
                    "tokenUsage": {
                        "cacheReadTokens": 400000,
                        "inputTokens": 40000,
                        "outputTokens": 4103,
                        "totalCents": 33.39442443847656
                    },
                    "conversationId": "09645c1b-1e4b-4c73-8218-f7dd143eaaab"
                }
            ]
        }"#;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let file_path = temp_dir.path().join("usage.json");
        std::fs::write(&file_path, json).unwrap();

        let messages = parse_cursor_file_deduped(&file_path);
        assert_eq!(messages.len(), 1, "one event must yield one message");
        assert_eq!(messages[0].tokens.cache_read, 10512194);
        assert_eq!(messages[0].tokens.input, 1906404);
        assert_eq!(messages[0].tokens.output, 11958);
        assert!((messages[0].cost - 2.2630601501464844).abs() < 1e-9);
    }

    #[test]
    fn test_parse_cursor_events_json_matches_idless_snapshot_to_identified_event() {
        let idless = cursor_snapshot_row(1_792_841_120_156, None, 10, 1.0);
        let identified = cursor_snapshot_row(
            1_792_841_120_156,
            Some("452fb2c1-c17e-4a0f-9b99-95a98967cfed"),
            20,
            2.0,
        );

        let messages = parse_cursor_snapshot_rows(vec![idless, identified]);

        assert_eq!(messages.len(), 1, "one event must yield one message");
        assert_eq!(messages[0].tokens.input, 20);
        assert!((messages[0].cost - 0.02).abs() < 1e-9);
    }

    #[test]
    fn test_parse_cursor_events_json_matches_idless_snapshot_after_identified_event() {
        let identified = cursor_snapshot_row(
            1_792_841_120_156,
            Some("452fb2c1-c17e-4a0f-9b99-95a98967cfed"),
            20,
            2.0,
        );
        let idless = cursor_snapshot_row(1_792_841_120_156, None, 10, 1.0);

        let messages = parse_cursor_snapshot_rows(vec![identified, idless]);

        assert_eq!(
            messages.len(),
            1,
            "row order must not change the event count"
        );
        assert_eq!(messages[0].tokens.input, 20);
        assert!((messages[0].cost - 0.02).abs() < 1e-9);
    }

    #[test]
    fn test_parse_cursor_events_json_keeps_larger_idless_snapshot_for_synthetic_session() {
        let mut idless = cursor_snapshot_row(1_792_841_120_156, None, 30, 3.0);
        let mut identified = cursor_snapshot_row(
            1_792_841_120_156,
            Some("452fb2c1-c17e-4a0f-9b99-95a98967cfed"),
            20,
            2.0,
        );
        idless.as_object_mut().unwrap().remove("conversationId");
        identified.as_object_mut().unwrap().remove("conversationId");

        let messages = parse_cursor_snapshot_rows(vec![idless, identified]);

        assert_eq!(messages.len(), 1, "one event must yield one message");
        assert_eq!(messages[0].tokens.input, 30);
        assert!(messages[0].session_id.starts_with("cursor-active-"));
    }

    #[test]
    fn test_parse_cursor_events_json_matches_idless_snapshot_to_smallest_identified_id() {
        let larger_id = cursor_snapshot_row(1_792_841_120_156, Some("z-event"), 20, 2.0);
        let smaller_id = cursor_snapshot_row(1_792_841_120_156, Some("a-event"), 10, 1.0);
        let idless = cursor_snapshot_row(1_792_841_120_156, None, 30, 3.0);

        let messages = parse_cursor_snapshot_rows(vec![larger_id, smaller_id, idless]);
        let mut inputs: Vec<_> = messages
            .iter()
            .map(|message| message.tokens.input)
            .collect();
        inputs.sort_unstable();

        assert_eq!(inputs, vec![20, 30]);
    }

    #[test]
    fn test_parse_cursor_events_json_keeps_idless_snapshot_at_a_distinct_timestamp() {
        let identified = cursor_snapshot_row(
            1_792_841_120_156,
            Some("452fb2c1-c17e-4a0f-9b99-95a98967cfed"),
            20,
            2.0,
        );
        let matching_idless = cursor_snapshot_row(1_792_841_120_156, None, 10, 1.0);
        let distinct_idless = cursor_snapshot_row(1_792_841_120_157, None, 7, 0.7);

        let messages =
            parse_cursor_snapshot_rows(vec![identified, matching_idless, distinct_idless]);

        assert_eq!(messages.len(), 2, "the unmatched id-less event must remain");
        assert!(messages.iter().any(|message| {
            message.timestamp == 1_792_841_120_157 && message.tokens.input == 7
        }));
    }

    #[test]
    fn test_parse_cursor_events_json_later_lower_snapshot_does_not_replace_larger() {
        let larger = cursor_snapshot_row(
            1_792_841_120_156,
            Some("452fb2c1-c17e-4a0f-9b99-95a98967cfed"),
            100,
            10.0,
        );
        let later_but_lower = cursor_snapshot_row(
            1_792_841_120_156,
            Some("452fb2c1-c17e-4a0f-9b99-95a98967cfed"),
            20,
            2.0,
        );

        let messages = parse_cursor_snapshot_rows(vec![larger, later_but_lower]);

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.input, 100);
        assert!((messages[0].cost - 0.10).abs() < 1e-9);
    }

    #[test]
    fn test_parse_cursor_events_json_keeps_rows_without_an_event_id() {
        // Id-less rows without any identified session/model/timestamp match
        // carry no event identity, so they are all kept as independent events.
        let json = r#"{
            "usageEventsDisplay": [
                {
                    "timestamp": "1792405129245",
                    "model": "grok-bot-automation",
                    "chargedCents": 0,
                    "conversationId": "sand-subagent-9405fe37"
                },
                {
                    "timestamp": "1792405129246",
                    "model": "grok-bot-automation",
                    "chargedCents": 0,
                    "conversationId": "sand-subagent-9405fe38"
                }
            ]
        }"#;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let file_path = temp_dir.path().join("usage.json");
        std::fs::write(&file_path, json).unwrap();

        let messages = parse_cursor_file(&file_path);
        assert_eq!(messages.len(), 2);
    }

    #[test]
    fn test_parse_cursor_events_json_keeps_distinct_events_with_the_same_model() {
        // Two different events of the same model must not be merged just
        // because they share a conversation.
        let json = r#"{
            "usageEventsDisplay": [
                {
                    "timestamp": "1792838733769",
                    "model": "gemini-4-argon-medium",
                    "usageEventId": "d85f7dbb-31fc-4c6c-b904-652930ba1d40",
                    "chargedCents": 319.1834411621094,
                    "tokenUsage": {"inputTokens": 100, "outputTokens": 10, "totalCents": 319.1834411621094},
                    "conversationId": "09645c1b-1e4b-4c73-8218-f7dd143eaaab"
                },
                {
                    "timestamp": "1792838254696",
                    "model": "gemini-4-argon-medium",
                    "usageEventId": "b039781d-caa8-43ec-b993-ef2002481e3c",
                    "chargedCents": 70.84400939941406,
                    "tokenUsage": {"inputTokens": 50, "outputTokens": 5, "totalCents": 70.84400939941406},
                    "conversationId": "09645c1b-1e4b-4c73-8218-f7dd143eaaab"
                }
            ]
        }"#;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let file_path = temp_dir.path().join("usage.json");
        std::fs::write(&file_path, json).unwrap();

        let messages = parse_cursor_file(&file_path);
        assert_eq!(messages.len(), 2);
        let total: i64 = messages.iter().map(|m| m.tokens.total()).sum();
        assert_eq!(total, 165);
    }

    #[test]
    fn test_infer_provider() {
        assert_eq!(infer_provider("claude-3-sonnet"), "anthropic");
        assert_eq!(infer_provider("gpt-4o"), "openai");
        assert_eq!(infer_provider("gemini-pro"), "google");
        assert_eq!(infer_provider("deepseek-coder"), "deepseek");
        assert_eq!(infer_provider("llama-3"), "meta");
        assert_eq!(infer_provider("unknown-model"), "cursor");
        // A family name appearing only as a substring (not at a token boundary)
        // must not be misattributed; delimiter-aware inference falls back.
        assert_eq!(infer_provider("supergptmodel"), "cursor");
    }

    #[test]
    fn test_parse_cost() {
        assert_eq!(parse_cost("$0.50"), 0.50);
        assert_eq!(parse_cost("0.50"), 0.50);
        assert_eq!(parse_cost("$1,234.56"), 1234.56);
        assert_eq!(parse_cost(""), 0.0);
        assert_eq!(parse_cost("NaN"), 0.0);
        assert_eq!(parse_cost("nan"), 0.0);
        assert_eq!(parse_cost("  "), 0.0);
        // v3 format values
        assert_eq!(parse_cost("Included"), 0.0);
        assert_eq!(parse_cost("-"), 0.0);
        assert_eq!(parse_finite_cost("$0.00"), Some(0.0));
        assert_eq!(parse_finite_cost("Included"), None);
        assert_eq!(parse_finite_cost("-"), None);
        assert_eq!(parse_finite_cost("inf"), None);
        assert_eq!(parse_finite_cost("-0.50"), None);
    }

    #[test]
    fn test_parse_csv_line() {
        let line = "2025-02-01,gpt-4o,10,5,0,15,30,$0.10,$0.10";
        let fields = parse_csv_line(line);
        assert_eq!(fields.len(), 9);
        assert_eq!(fields[0], "2025-02-01");
        assert_eq!(fields[1], "gpt-4o");
        assert_eq!(fields[8], "$0.10");
    }

    #[test]
    fn test_parse_date_to_timestamp() {
        // ISO with milliseconds and Z (new Cursor format)
        let ts = parse_date_to_timestamp("2025-11-13T18:36:05.846Z");
        assert!(ts > 0);

        // ISO with Z
        let ts = parse_date_to_timestamp("2025-02-05T12:00:00Z");
        assert!(ts > 0);

        // Date only
        let ts = parse_date_to_timestamp("2025-02-05");
        assert!(ts > 0);

        // Invalid
        let ts = parse_date_to_timestamp("invalid");
        assert_eq!(ts, 0);
    }

    #[test]
    fn test_parse_cursor_csv_sample_old_format() {
        let csv = "Date,Model,Input (w/ Cache Write),Input (w/o Cache Write),Cache Read,Output Tokens,Total Tokens,Cost,Cost to you
2025-02-01,gpt-4o,10,5,0,15,30,$0.10,$0.10
2025-02-02,gpt-4o-mini,0,0,0,5,5,$0.05,$0.05";

        let temp_dir = tempfile::TempDir::new().unwrap();
        let file_path = temp_dir.path().join("usage.csv");
        std::fs::write(&file_path, csv).unwrap();

        let messages = parse_cursor_file(&file_path);
        assert_eq!(messages.len(), 2);

        assert_eq!(messages[0].client, "cursor");
        assert_eq!(messages[0].model_id, "gpt-4o");
        assert_eq!(messages[0].provider_id, "openai");
        assert_eq!(messages[0].tokens.input, 5);
        assert_eq!(messages[0].tokens.output, 15);
        assert_eq!(messages[0].tokens.cache_write, 10);
        assert!((messages[0].cost - 0.10).abs() < 0.001);
        assert_eq!(
            messages[0].cost_source,
            super::super::CostSource::ProviderReported
        );

        assert_eq!(messages[1].model_id, "gpt-4o-mini");
    }

    #[test]
    fn test_parse_cursor_csv_sample_new_format() {
        // Real format from Cursor API
        let csv = r#"Date,Kind,Model,Max Mode,Input (w/ Cache Write),Input (w/o Cache Write),Cache Read,Output Tokens,Total Tokens,Cost
"2025-11-13T18:36:05.846Z","Included","auto","No","28342","775","105891","21282","156290","0.19"
"2025-11-13T13:35:04.658Z","On-Demand","gpt-5-codex","No","0","8263","66964","1612","76839","0.03""#;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let file_path = temp_dir.path().join("usage.csv");
        std::fs::write(&file_path, csv).unwrap();

        let messages = parse_cursor_file(&file_path);
        assert_eq!(messages.len(), 2);

        // First message: auto model
        assert_eq!(messages[0].client, "cursor");
        assert_eq!(messages[0].model_id, "auto");
        assert_eq!(messages[0].provider_id, "cursor"); // unknown model -> cursor
        assert_eq!(messages[0].tokens.input, 775);
        assert_eq!(messages[0].tokens.output, 21282);
        assert_eq!(messages[0].tokens.cache_read, 105891);
        assert_eq!(messages[0].tokens.cache_write, 28342);
        assert!((messages[0].cost - 0.19).abs() < 0.001);
        assert_eq!(
            messages[0].cost_source,
            super::super::CostSource::ProviderReported
        );

        // Second message: gpt-5-codex
        assert_eq!(messages[1].model_id, "gpt-5-codex");
        assert_eq!(messages[1].provider_id, "openai"); // gpt -> openai
        assert_eq!(messages[1].tokens.input, 8263);
        assert_eq!(messages[1].tokens.cache_read, 66964);
    }

    #[test]
    fn test_parse_cursor_csv_luna_style_total_tokens() {
        let csv = r#"Date,Kind,Model,Max Mode,Input (w/ Cache Write),Input (w/o Cache Write),Cache Read,Output Tokens,Total Tokens,Cost
"2026-08-18T12:00:00.000Z","On-Demand","claude-sonnet-4","No","15000000","1000000","20000000","2000000","38000000","$9.50"
"2026-08-18T13:00:00.000Z","On-Demand","claude-sonnet-4","No","5000000","500000","8000000","660000","14160000","$3.54""#;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let file_path = temp_dir.path().join("usage.csv");
        std::fs::write(&file_path, csv).unwrap();

        let total_tokens: i64 = parse_cursor_file(&file_path)
            .iter()
            .map(|message| message.tokens.total())
            .sum();

        assert_eq!(total_tokens, 52_160_000);
    }

    #[test]
    fn test_parse_cursor_csv_sample_v3_format() {
        // v3 format includes Cloud Agent ID and Automation ID columns
        let csv = r#"Date,Cloud Agent ID,Automation ID,Kind,Model,Max Mode,Input (w/ Cache Write),Input (w/o Cache Write),Cache Read,Output Tokens,Total Tokens,Cost
"2026-04-09T20:01:10.528Z","bc-a380fb49-e1a5-414e-817d-6a85b6cdc51c","cc30782e-26cc-4359-bc22-7567efe282be","Included","composer-2","Yes","0","343446","29045760","915201","30304407","Included"
"2026-04-09T18:02:13.576Z","bc-19a9b74b-2af3-46e2-9f61-3ba1cdac46c8","1a0df38f-1474-4dfe-896b-70b841d4a833","On-Demand","composer-2","Yes","0","43478","420864","7957","472299","0.11"
"2026-04-09T07:39:09.091Z","bc-49262501-0ee0-49f9-b856-a5b0466deddb","","Errored, No Charge","composer-2","Yes","0","104504","985600","3666","1093770","-""#;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let file_path = temp_dir.path().join("usage.csv");
        std::fs::write(&file_path, csv).unwrap();

        let messages = parse_cursor_file(&file_path);
        assert_eq!(messages.len(), 3);

        // First message: "Included" cost should be 0
        assert_eq!(messages[0].client, "cursor");
        assert_eq!(messages[0].model_id, "composer-2");
        assert_eq!(messages[0].cost, 0.0);
        assert_eq!(messages[0].cost_source, super::super::CostSource::Unknown);
        assert_eq!(messages[0].tokens.cache_read, 29045760);

        // Second message: actual cost from "On-Demand"
        assert_eq!(messages[1].model_id, "composer-2");
        assert!((messages[1].cost - 0.11).abs() < 0.001);
        assert_eq!(
            messages[1].cost_source,
            super::super::CostSource::ProviderReported
        );

        // Third message: "-" cost should be 0 (Errored, No Charge)
        assert_eq!(messages[2].model_id, "composer-2");
        assert_eq!(messages[2].cost, 0.0);
        assert_eq!(messages[2].cost_source, super::super::CostSource::Unknown);
    }

    #[test]
    fn test_explicit_zero_cost_is_provider_reported() {
        let csv = r#"Date,Kind,Model,Max Mode,Input (w/ Cache Write),Input (w/o Cache Write),Cache Read,Output Tokens,Total Tokens,Cost
"2026-08-18T12:00:00.000Z","On-Demand","gpt-5","No","10","5","20","3","38","$0.00""#;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let file_path = temp_dir.path().join("usage.csv");
        std::fs::write(&file_path, csv).unwrap();

        let messages = parse_cursor_file(&file_path);

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].cost, 0.0);
        assert_eq!(
            messages[0].cost_source,
            super::super::CostSource::ProviderReported
        );
    }

    #[test]
    fn test_negative_cost_is_not_provider_reported() {
        let csv = r#"Date,Kind,Model,Max Mode,Input (w/ Cache Write),Input (w/o Cache Write),Cache Read,Output Tokens,Total Tokens,Cost
"2026-08-18T12:00:00.000Z","On-Demand","gpt-5","No","10","5","20","3","38","-$0.50""#;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let file_path = temp_dir.path().join("usage.csv");
        std::fs::write(&file_path, csv).unwrap();

        let messages = parse_cursor_file(&file_path);

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].cost, 0.0);
        assert_eq!(messages[0].cost_source, super::super::CostSource::Unknown);
    }

    #[test]
    fn test_parse_cursor_events_json_keys_by_conversation_id() {
        // Real shape from get-filtered-usage-events, aggregated by the CLI.
        let json = r#"{
            "totalUsageEventsCount": 2,
            "usageEventsDisplay": [
                {
                    "timestamp": "1788171994838",
                    "model": "cursor-grok-4.6-high",
                    "kind": "USAGE_EVENT_KIND_USAGE_BASED",
                    "chargedCents": 74.03765106201172,
                    "tokenUsage": {
                        "inputTokens": 22252,
                        "outputTokens": 4283,
                        "cacheReadTokens": 1379927,
                        "cacheWriteTokens": 512,
                        "totalCents": 74.03765106201172
                    },
                    "conversationId": "b92fdbf1-36d4-4d78-bd5b-afcb939eab16"
                },
                {
                    "timestamp": "1788171000000",
                    "model": "gpt-5-codex",
                    "kind": "USAGE_EVENT_KIND_USAGE_BASED",
                    "chargedCents": 3,
                    "tokenUsage": {
                        "inputTokens": 8263,
                        "outputTokens": 1612,
                        "cacheReadTokens": 66964,
                        "totalCents": 3
                    },
                    "conversationId": "b92fdbf1-36d4-4d78-bd5b-afcb939eab16"
                }
            ]
        }"#;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let file_path = temp_dir.path().join("usage.json");
        std::fs::write(&file_path, json).unwrap();

        let messages = parse_cursor_file(&file_path);
        assert_eq!(messages.len(), 2);

        // Session id is the real conversation UUID, not a synthetic timestamp id.
        assert_eq!(
            messages[0].session_id,
            "b92fdbf1-36d4-4d78-bd5b-afcb939eab16"
        );
        assert_eq!(messages[0].client, "cursor");
        assert_eq!(messages[0].model_id, "cursor-grok-4.6-high");
        assert_eq!(messages[0].tokens.input, 22252);
        assert_eq!(messages[0].tokens.output, 4283);
        assert_eq!(messages[0].tokens.cache_read, 1379927);
        assert_eq!(messages[0].tokens.cache_write, 512);
        // cost == chargedCents / 100, provider-reported.
        assert!((messages[0].cost - 0.7403765106201172).abs() < 1e-9);
        assert_eq!(
            messages[0].cost_source,
            super::super::CostSource::ProviderReported
        );
        assert!(messages[0].timestamp > 0);

        // cacheWriteTokens absent -> 0; integer chargedCents handled.
        assert_eq!(messages[1].tokens.cache_write, 0);
        assert!((messages[1].cost - 0.03).abs() < 1e-9);

        // Summed session cost equals sum(chargedCents)/100 (acceptance check).
        let session_cost: f64 = messages.iter().map(|m| m.cost).sum();
        assert!((session_cost - (74.03765106201172 + 3.0) / 100.0).abs() < 1e-9);
    }

    #[test]
    fn test_parse_cursor_events_json_plan_included_row_uses_metered_total_cents() {
        // Plan-included / free-credit rows debit the wallet nothing
        // (`chargedCents: 0`) while `tokenUsage.totalCents` still carries what
        // the usage metered. Reading only the charge threw that number away and
        // handed the row to local pricing, which refuses the router label `auto`
        // (#1062) — so the row landed at $0.00/Unknown and its tokens fell into
        // the unpriced bucket. The metered figure must win.
        let json = r#"{
            "usageEventsDisplay": [
                {
                    "timestamp": "1788171994838",
                    "model": "auto",
                    "kind": "USAGE_EVENT_KIND_FREE_CREDIT",
                    "chargedCents": 0,
                    "tokenUsage": {"inputTokens": 10, "outputTokens": 5, "totalCents": 6.2},
                    "conversationId": "11111111-2222-3333-4444-555555555555"
                }
            ]
        }"#;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let file_path = temp_dir.path().join("usage.json");
        std::fs::write(&file_path, json).unwrap();

        let messages = parse_cursor_file(&file_path);
        assert_eq!(messages.len(), 1);
        assert!((messages[0].cost - 0.062).abs() < 1e-9);
        assert_eq!(
            messages[0].cost_source,
            super::super::CostSource::ProviderReported
        );
        // The row must never depend on pricing the label, which is refused.
        assert!(crate::pricing::lookup::is_routing_label(
            &messages[0].model_id
        ));
    }

    #[test]
    fn test_parse_cursor_events_json_prefers_total_cents_over_charged_cents() {
        // When the two diverge the metered cost is what tokscale reports, the
        // same quantity the CSV `Cost` column has always carried. `chargedCents`
        // describes the credit card, not the usage.
        let json = r#"{
            "usageEventsDisplay": [
                {
                    "timestamp": "1788171994838",
                    "model": "composer-2",
                    "chargedCents": 1,
                    "tokenUsage": {"inputTokens": 10, "totalCents": 25},
                    "conversationId": "11111111-2222-3333-4444-555555555555"
                }
            ]
        }"#;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let file_path = temp_dir.path().join("usage.json");
        std::fs::write(&file_path, json).unwrap();

        let messages = parse_cursor_file(&file_path);
        assert_eq!(messages.len(), 1);
        assert!((messages[0].cost - 0.25).abs() < 1e-9);
        assert_eq!(
            messages[0].cost_source,
            super::super::CostSource::ProviderReported
        );
    }

    #[test]
    fn test_parse_cursor_events_json_falls_back_to_charged_cents() {
        // An event whose `tokenUsage` omits `totalCents` still has an
        // authoritative amount in `chargedCents`; it must not go unpriced.
        let json = r#"{
            "usageEventsDisplay": [
                {
                    "timestamp": "1788171994838",
                    "model": "gpt-5",
                    "chargedCents": 12.5,
                    "tokenUsage": {"inputTokens": 10, "outputTokens": 5},
                    "conversationId": "11111111-2222-3333-4444-555555555555"
                }
            ]
        }"#;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let file_path = temp_dir.path().join("usage.json");
        std::fs::write(&file_path, json).unwrap();

        let messages = parse_cursor_file(&file_path);
        assert_eq!(messages.len(), 1);
        assert!((messages[0].cost - 0.125).abs() < 1e-9);
        assert_eq!(
            messages[0].cost_source,
            super::super::CostSource::ProviderReported
        );
    }

    #[test]
    fn test_parse_cursor_events_json_rejects_negative_and_non_finite_cents() {
        // A negative or non-numeric metered cost is nonsense, not an
        // authoritative zero. It falls back to the charge when that is usable
        // and otherwise stays unknown, mirroring `parse_finite_cost` on the CSV
        // lane, so a bad figure never becomes immune to repricing.
        let json = r#"{
            "usageEventsDisplay": [
                {
                    "timestamp": "1788171994838",
                    "model": "composer-2",
                    "chargedCents": 4,
                    "tokenUsage": {"inputTokens": 10, "totalCents": -3},
                    "conversationId": "11111111-2222-3333-4444-555555555555"
                },
                {
                    "timestamp": "1788171994839",
                    "model": "composer-2",
                    "chargedCents": -1,
                    "tokenUsage": {"inputTokens": 10, "totalCents": -3},
                    "conversationId": "22222222-3333-4444-5555-666666666666"
                },
                {
                    "timestamp": "1788171994840",
                    "model": "composer-2",
                    "tokenUsage": {"inputTokens": 10, "totalCents": "not-a-number"},
                    "conversationId": "33333333-4444-5555-6666-777777777777"
                }
            ]
        }"#;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let file_path = temp_dir.path().join("usage.json");
        std::fs::write(&file_path, json).unwrap();

        let messages = parse_cursor_file(&file_path);
        assert_eq!(messages.len(), 3);

        // Negative metered cost -> usable charge wins.
        assert!((messages[0].cost - 0.04).abs() < 1e-9);
        assert_eq!(
            messages[0].cost_source,
            super::super::CostSource::ProviderReported
        );

        // Both unusable -> unknown, so local pricing may still estimate.
        assert_eq!(messages[1].cost, 0.0);
        assert_eq!(messages[1].cost_source, super::super::CostSource::Unknown);
        assert_eq!(messages[2].cost, 0.0);
        assert_eq!(messages[2].cost_source, super::super::CostSource::Unknown);
    }

    #[test]
    fn test_parse_cursor_events_json_explicit_zero_total_cents_is_provider_reported() {
        // A genuine metered zero is a fact Cursor stated, not missing data. The
        // CSV lane already retains an explicit `$0.00` as provider-reported
        // (`test_explicit_zero_cost_is_provider_reported`); the JSON lane agrees.
        let json = r#"{
            "usageEventsDisplay": [
                {
                    "timestamp": "1788171994838",
                    "model": "composer-2",
                    "tokenUsage": {"inputTokens": 10, "totalCents": 0},
                    "conversationId": "11111111-2222-3333-4444-555555555555"
                }
            ]
        }"#;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let file_path = temp_dir.path().join("usage.json");
        std::fs::write(&file_path, json).unwrap();

        let messages = parse_cursor_file(&file_path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].cost, 0.0);
        assert_eq!(
            messages[0].cost_source,
            super::super::CostSource::ProviderReported
        );
    }

    #[test]
    fn test_parse_cursor_events_json_missing_charged_cents_is_unknown() {
        // No chargedCents -> cost 0 with Unknown source so pricing can estimate.
        let json = r#"{
            "usageEventsDisplay": [
                {
                    "timestamp": "1788171994838",
                    "model": "composer-2",
                    "tokenUsage": {"inputTokens": 10},
                    "conversationId": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"
                }
            ]
        }"#;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let file_path = temp_dir.path().join("usage.json");
        std::fs::write(&file_path, json).unwrap();

        let messages = parse_cursor_file(&file_path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].cost, 0.0);
        assert_eq!(messages[0].cost_source, super::super::CostSource::Unknown);
    }

    #[test]
    fn test_parse_cursor_events_json_missing_conversation_id_falls_back_to_synthetic() {
        // An event with no conversation id must not be dropped: its cost still
        // lands under a synthetic per-day id so account totals stay correct.
        let json = r#"{
            "usageEventsDisplay": [
                {
                    "timestamp": "1788171994838",
                    "model": "gpt-5",
                    "chargedCents": 12.5,
                    "tokenUsage": {"inputTokens": 10, "outputTokens": 5}
                }
            ]
        }"#;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let file_path = temp_dir.path().join("usage.json");
        std::fs::write(&file_path, json).unwrap();

        let messages = parse_cursor_file(&file_path);
        assert_eq!(messages.len(), 1);
        assert!(messages[0].session_id.starts_with("cursor-active-"));
        assert!((messages[0].cost - 0.125).abs() < 1e-9);
    }

    #[test]
    fn test_parse_cursor_events_json_skips_empty_model_and_bad_timestamp() {
        let json = r#"{
            "usageEventsDisplay": [
                {"timestamp": "1788171994838", "model": "", "conversationId": "x"},
                {"timestamp": "not-a-number", "model": "gpt-5", "conversationId": "y"},
                {"timestamp": "1788171994838", "model": "gpt-5", "chargedCents": 1, "conversationId": "z"}
            ]
        }"#;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let file_path = temp_dir.path().join("usage.json");
        std::fs::write(&file_path, json).unwrap();

        let messages = parse_cursor_file(&file_path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].session_id, "z");
    }

    #[test]
    fn test_parse_cursor_events_json_secondary_account_synthetic_fallback_uses_account() {
        // Fallback synthetic id derives the account from the file name for a
        // per-account cache file.
        let json = r#"{
            "usageEventsDisplay": [
                {"timestamp": "1788171994838", "model": "gpt-5", "chargedCents": 1}
            ]
        }"#;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let file_path = temp_dir.path().join("usage.team-a.json");
        std::fs::write(&file_path, json).unwrap();

        let messages = parse_cursor_file(&file_path);
        assert_eq!(messages.len(), 1);
        assert!(messages[0].session_id.starts_with("cursor-team-a-"));
    }

    #[test]
    fn test_parse_cursor_events_json_skips_only_the_malformed_row() {
        // A single row with an unexpected shape (tokenUsage as a string) must be
        // skipped on its own rather than discarding every other event.
        let json = r#"{
            "usageEventsDisplay": [
                {"timestamp": "1788171994838", "model": "gpt-5", "chargedCents": 1, "tokenUsage": "oops", "conversationId": "bad"},
                {"timestamp": "1788171994838", "model": "gpt-5", "chargedCents": 1, "conversationId": "good"}
            ]
        }"#;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let file_path = temp_dir.path().join("usage.json");
        std::fs::write(&file_path, json).unwrap();

        let messages = parse_cursor_file(&file_path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].session_id, "good");
    }

    #[test]
    fn test_parse_cursor_events_json_tolerates_float_token_counts() {
        // Token counts arriving as floats (or numeric strings) must not drop the
        // row; they are coerced to integers.
        let json = r#"{
            "usageEventsDisplay": [
                {
                    "timestamp": "1788171994838",
                    "model": "gpt-5",
                    "chargedCents": "12.5",
                    "tokenUsage": {"inputTokens": 10.0, "outputTokens": "5"},
                    "conversationId": "float-row"
                }
            ]
        }"#;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let file_path = temp_dir.path().join("usage.json");
        std::fs::write(&file_path, json).unwrap();

        let messages = parse_cursor_file(&file_path);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.input, 10);
        assert_eq!(messages[0].tokens.output, 5);
        assert!((messages[0].cost - 0.125).abs() < 1e-9);
    }

    #[test]
    fn test_parse_cursor_events_json_accepts_iso8601_timestamp() {
        // The same instant, once as ISO-8601 and once as base-10 milliseconds,
        // must resolve to identical timestamps.
        let json = r#"{
            "usageEventsDisplay": [
                {"timestamp": "2026-08-18T12:00:00.000Z", "model": "gpt-5", "chargedCents": 1, "conversationId": "iso"},
                {"timestamp": "1787054400000", "model": "gpt-5", "chargedCents": 1, "conversationId": "ms"}
            ]
        }"#;

        let temp_dir = tempfile::TempDir::new().unwrap();
        let file_path = temp_dir.path().join("usage.json");
        std::fs::write(&file_path, json).unwrap();

        let messages = parse_cursor_file(&file_path);
        assert_eq!(messages.len(), 2);
        assert!(messages[0].timestamp > 0);
        assert_eq!(messages[0].timestamp, messages[1].timestamp);
    }
}
